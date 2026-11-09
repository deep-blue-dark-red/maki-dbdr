//! The registry flow end to end, on a scratch HOME: scaffold, implement,
//! test (with agentless promotion), run, show, list, delete. One test per
//! binary because it points the process's HOME at a temp dir.

use std::sync::Arc;

use maki_agent::AgentMode;
use maki_agent::tools::test_support::stub_ctx;
use maki_lua::PluginHost;
use serde_json::json;

const WORKFLOW_INIT: &str = include_str!("../../plugins/workflow/init.lua");

fn exec(reg: &maki_agent::tools::ToolRegistry, input: serde_json::Value) -> String {
    let entry = reg
        .get("workflow")
        .unwrap_or_else(|| panic!("workflow tool not registered"));
    let inv = entry.tool.parse(&input).expect("parse failed");
    let ctx = stub_ctx(&AgentMode::Build);
    // An is_error result reaches the model as the error text, so failures are
    // returned, not panicked on: the assertions decide which is expected.
    smol::block_on(async { inv.execute(&ctx).await })
        .output
        .map(|out| match out {
            maki_agent::ToolOutput::Plain(s) | maki_agent::ToolOutput::Markdown(s) => s.text,
            other => panic!("unexpected output: {other:?}"),
        })
        .unwrap_or_else(|e| e.to_string())
}

#[test]
fn scaffold_test_run_and_delete_round_trip() {
    let home = tempfile::tempdir().unwrap();
    // SAFETY: this binary holds exactly one test, so nothing else reads the
    // environment while HOME is redirected.
    unsafe { std::env::set_var("HOME", home.path()) };
    let config_dir = home.path().join(".maki");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("plugin.toml"),
        "[permissions]\nfs_read = true\nfs_write = true\nrun = true\nenv = true\n",
    )
    .unwrap();

    let reg = Arc::new(maki_agent::tools::ToolRegistry::new());
    let host = PluginHost::new(Arc::clone(&reg)).unwrap();
    host.send_run_init_lua(
        WORKFLOW_INIT.to_owned(),
        "test_init".to_owned(),
        Some(config_dir.clone()),
    )
    .unwrap();

    let scaffold = exec(
        &reg,
        json!({
            "action": "scaffold",
            "name": "echo_text",
            "description": "Echo the input text with its length.",
            "input_schema": {
                "type": "object",
                "properties": { "text": { "type": "string" } },
                "required": ["text"]
            },
            "output_schema": {
                "type": "object",
                "properties": {
                    "echo": { "type": "string" },
                    "n": { "type": "integer" }
                },
                "required": ["echo", "n"]
            }
        }),
    );
    assert!(scaffold.contains("created"), "{scaffold}");
    let dir = config_dir.join("workflows").join("echo_text");
    for rel in [
        "workflow.json",
        "README.md",
        "scripts/workflow.py",
        "tests/cases/example.json",
    ] {
        assert!(dir.join(rel).is_file(), "missing {rel}");
    }

    std::fs::write(
        dir.join("scripts/workflow.py"),
        "print(f\"echoing {INPUT['text']}\")\nreturn {\"echo\": INPUT[\"text\"], \"n\": len(INPUT[\"text\"])}\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("tests/cases/example.json"),
        "{\n  \"name\": \"hello\",\n  \"input\": {\"text\": \"hello\"},\n  \"expect\": {\"echo\": \"hello\", \"n\": 5}\n}\n",
    )
    .unwrap();

    let test = exec(&reg, json!({ "action": "test", "name": "echo_text" }));
    assert!(test.contains("1/1 passed"), "{test}");
    assert!(test.contains("agentless"), "{test}");

    let run = exec(
        &reg,
        json!({ "action": "run", "name": "echo_text", "input": { "text": "workflow" } }),
    );
    assert!(run.contains("status: ok"), "{run}");
    assert!(run.contains("\"n\":8"), "{run}");

    let bad_input = exec(
        &reg,
        json!({ "action": "run", "name": "echo_text", "input": {} }),
    );
    assert!(bad_input.contains("input does not match"), "{bad_input}");

    let runs_ndjson = std::fs::read_to_string(dir.join("logs/runs.ndjson")).unwrap();
    assert_eq!(runs_ndjson.lines().count(), 2, "one eval, one run");
    assert!(runs_ndjson.contains("\"agentless\":true") || !runs_ndjson.contains("\"agentless\""));

    let readme = std::fs::read_to_string(dir.join("README.md")).unwrap();
    assert!(
        readme.contains("agentless"),
        "metrics block refreshed: {readme}"
    );

    let list = exec(&reg, json!({ "action": "list" }));
    assert!(list.contains("echo_text"), "{list}");
    assert!(list.contains("agentless"), "{list}");

    let show = exec(&reg, json!({ "action": "show", "name": "echo_text" }));
    assert!(show.contains("Echo the input text"), "{show}");

    let deleted = exec(&reg, json!({ "action": "delete", "name": "echo_text" }));
    assert!(deleted.contains("deleted"), "{deleted}");
    assert!(!dir.exists());
}

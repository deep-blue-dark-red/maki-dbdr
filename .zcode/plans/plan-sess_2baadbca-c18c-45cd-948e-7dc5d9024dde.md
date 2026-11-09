# Workflows: registry, harness, trainer, `/workflows` screen

## Context

Maki already has the atoms: `/workflow` mode lets the monty sandbox call `subtask` (which produces schema-validated structured output), lua plugins can register tools/commands/pickers, and `~/.maki` hosts state folders (`cron/`, `sessions/`, `lua/`...). What's missing is the product built on those atoms: a **registry of named, harnessed agent processes with typed input/output contracts**, a **creation/retraining path** that iterates an agent toward a **fully non-agent executable**, and a **`/workflows` screen**. Goal per user: agent-taught automations that graduate to zero-token scripts, with per-workflow folder, logs, docs and tests under `~/.maki/workflows/<name>/`.

Decisions taken (recommended options; user did not answer the questions): main-agent-driven training via harness actions; distillation = logged runs + subtask-call counting + agentless promotion (no generic ML machinery); screen = browse/inspect + hand-off to chat; `/workflow` toggle and `/workflows` command coexist.

## Formal spec (v1)

### Lifecycle
1. **create**: user asks the agent; agent calls `workflow scaffold`, then writes `scripts/workflow.py` + test cases with its normal tools (create_plugin pattern).
2. **train/iterate**: `workflow test` runs all cases through the harness and reports per-case failures, `subtask_calls`, durations; the agent fixes until green. Old `logs/runs.ndjson` doubles as feedback data for retrains.
3. **promote**: when a script version passes all cases with **zero subtask calls**, harness sets `agentless = true` in the manifest (and `false` again if a later version uses the agent). All-pass on a changed script bumps `version`.
4. **run**: `workflow run` (agent/chat) or via the screen; every run is logged. Scheduling composes free with the existing `cronjob` plugin (`maki -p "run workflow X..."`).

### On-disk registry — `maki.env.config_dir()/workflows/<name>/` (= `~/.maki/workflows/...` on this machine)
```
workflow.json     manifest (below)
README.md         human docs; `<!-- maki:metrics -->` block auto-refreshed by test/run
scripts/workflow.py   entrypoint (monty python)
tests/cases/*.json    eval cases: {"name": "...", "input": {...}, "expect": {...}?}
logs/runs.ndjson      append-only run records (one JSON per line)
logs/<runid>.log      per-run stdout
docs/, data/          trainer-owned extras (design notes, weights.json, ...)
```
Name rule `^[a-z][a-z0-9_-]{1,63}$` (cronjob family; no path escape).

**workflow.json**: `name, description, version (int, starts 1), created, updated (ISO-8601), entrypoint ("scripts/workflow.py"), timeout_secs (default 60, 5..600), max_memory_mb (default 64), input_schema, output_schema (JSON Schema, root object), model? (hint for the trainer, not enforced), agentless (bool), tags?`.

**Run record** (runs.ndjson): `{id, ts, workflow, version, status: ok|error|invalid_output|timeout|cancelled, duration_ms, input, output?, error?, subtask_calls, eval (bool), script_hash}`. `script_hash` = djb2 hex of entrypoint source (pure-lua, ~6 lines).

### The `workflow` tool (lua plugin, action-based like `cronjob`)
- `scaffold{name, description, input_schema, output_schema, timeout_secs?}` → creates the folder tree + manifest + README stub + script stub + one sample case; `fs_write` permission scoped to the new folder (create_plugin precedent, `plugins/create_plugin/create_plugin_helpers.lua`); errors if exists. Reply lists files + next steps.
- `list{}` → for each workflow: name, description, version, agentless, runs/success-rate over last 50 records, last run age.
- `show{name, runs?}` → manifest, README head, last N run summaries.
- `run{name, input, timeout?}` → harness execution (below); returns validated output JSON + truncated stdout; no permission on the action itself (matches `code_execution`); refuses when `ctx:audience() ~= "main"` (no recursion).
- `test{name}` → runs every `tests/cases/*.json` with `eval=true`; per-case result + summary; on all-pass: version bump iff `script_hash` differs from last passing record, agentless promotion/demotion, README metrics refresh.
- `delete{name}` → removes the folder; `fs_write` scoped to it.

### Harness semantics (`run`/`test` share one runner)
- Tool bindings: `maki.agent.callable_tools(ctx)` filtered by audience like `plugins/code_execution/init.lua:170` `interpreter_tools`, but the `workflow` audience is **always unlocked** (running a registered workflow is the sanctioned context); every inner maki tool call still goes through the normal permission pipeline. The `subtask` binding is wrapped to count calls.
- Input injection: preamble = shared `gather()` preamble + `INPUT = json.loads(<json-encoded literal>)`; scripts print progress and **return** the output object; harness validates the return against `output_schema` (reuse `maki.json.schema_validator`), else status `invalid_output`.
- File access: sandbox `files` fns (code_execution `file_access` pattern) scoped to the workflow's own folder, no prompts inside it; other paths go through tools.
- Live view: script header + streamed stdout (ToolView, like code_execution); stdout buffered then written to `logs/<runid>.log` (also on cancel/cut via `maki.async.on_cancel`).
- Record appended to `runs.ndjson` on every terminal state; concurrency capped by a plugin-local semaphore (`plugins.workflow.max_concurrent`, default 2, `register_options` like subtask).

### `/workflows` screen (`picker.lua`, modeled on `plugins/subtask/picker.lua`)
- Registry rows: agentless badge, name, dim description, right-aligned `v3 · 92% · 2h ago`; TextInput filter + ListPicker libs; re-scan on 1s recv tick.
- `Enter` detail view (manifest, README head, last 10 runs), `Esc` back; `r` run hand-off: closes picker and `maki.session.prompt(...)` a run request (filter box parsed as input JSON if it parses, else `{}`) so the agent calls the tool with visible permissions; `n` composes a create conversation from the filter text; `e` opens the folder in `$EDITOR` (`maki.fn.jobstart`, /settings precedent).
- Registered via `maki.api.register_command` → appears in the `/` palette and in generated command docs automatically.

### Permissions/containment
`plugins/workflow/plugin.toml`: `fs_read/fs_write/run = true`. Path handling resolves strictly under the workflows root; names validated; `delete`/`scaffold` prompt with the folder as scope; nested `run` blocked by audience guard.

## Implementation steps

New files:
1. `plugins/workflow/init.lua` — tool registration, action validation/dispatch, `describe` + a `register_prompt_hint` pointing the agent at the create/train flow.
2. `plugins/workflow/workflow_lib.lua` — pure logic (cron_lib pattern): name/manifest validation, metrics fold over ndjson lines, version/promotion decision, README metrics renderer, djb2 hash, `expect` subset matcher. All headless-testable.
3. `plugins/workflow/harness.lua` — the runner (tool bindings, preamble, sandbox, live view, logging, record append).
4. `plugins/workflow/picker.lua` — the screen.
5. `plugins/workflow/plugin.toml`, `plugins/workflow/tests/spec.lua` (cronjob spec.lua pattern, `plugins/cronjob/tests/spec.lua`).
6. `site/docs/content/workflows/_index.md` — guide per `site/docs/AGENTS.md` style (lifecycle, layout, schemas, agentless distillation story incl. `data/weights.json` hand-trained-model pattern, cronjob tie-in); card in `site/docs/content/_index.md`.

Modified files:
7. `maki-lua/src/loader.rs` — add `BundledPlugin { name: "workflow", dir: include_dir!(.../plugins/workflow) }` to `BUNDLED_PLUGINS` (~line 70).
8. `maki-lua/tests/spec.rs` — add `#[test_case("workflow", include_str!(...))]`.
9. `maki-docgen/src/gen_tools.rs` — add `"workflow"` to `SECTIONS` ("Agent & Knowledge"); required, docgen test fails on unsectioned tools.
10. `plugins/lib/maki/sandbox_tools.lua` (new shared module) — extract `interpreter_tools` audience filter + `gather()` preamble from `plugins/code_execution/init.lua`; code_execution requires it (covered by `maki-lua/tests/code_execution_policy.rs`); harness reuses it with workflow-always-on.

## Verification
- `just check`, `just lint`, `just test` (includes `workflow_plugin_spec`); `just gen-docs` + `just gen-docs-check`.
- Manual E2E in the TUI: ask the agent to create a trivially agentless workflow (e.g. word-count) → scaffold → write script/case → `workflow test` (expect agentless promotion, version 1, README metrics block, runs.ndjson) → `workflow run` → `/workflows` screen shows it with badge/percent; then one subtask-using workflow to see `subtask_calls > 0`, `agentless` staying false, logs written; verify `~/.maki/workflows/<name>/` tree matches the spec.
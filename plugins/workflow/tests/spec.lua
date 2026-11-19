local lib = require("workflow_lib")
local harness = require("harness")
local th = require("maki.test_helpers")

local case = th.case
local eq = th.eq
local has = th.has

local function manifest(overrides)
  local mf = {
    name = "triage",
    description = "Triage open issues",
    version = 1,
    created = "2026-11-01T00:00:00Z",
    updated = "2026-11-01T00:00:00Z",
    entrypoint = lib.ENTRYPOINT,
    timeout_secs = 60,
    input_schema = { type = "object", properties = { text = { type = "string" } } },
    output_schema = { type = "object", properties = { label = { type = "string" } }, required = { "label" } },
    agentless = false,
  }
  for k, v in pairs(overrides or {}) do
    mf[k] = v
  end
  return mf
end

local function record(overrides)
  local r = {
    id = "20261101-120000-0001",
    ts = 1793000000,
    workflow = "triage",
    version = 1,
    status = lib.STATUS_OK,
    duration_ms = 1500,
    input = {},
    output = { label = "bug" },
    error = nil,
    subtask_calls = 1,
    eval = false,
    script_hash = "aaaaaaaa",
  }
  for k, v in pairs(overrides or {}) do
    r[k] = v
  end
  return r
end

case("validate_name_accepts_and_rejects", function()
  eq(lib.validate_name("triage"), nil)
  eq(lib.validate_name("a1_b-c"), nil)
  assert(lib.validate_name(""), "empty rejected")
  assert(lib.validate_name(nil), "nil rejected")
  assert(lib.validate_name("1abc"), "leading digit rejected")
  assert(lib.validate_name("Has Space"), "uppercase and space rejected")
  assert(lib.validate_name("a/b"), "slash rejected")
  assert(lib.validate_name("../outside"), "traversal rejected")
  assert(lib.validate_name(string.rep("a", 65)), "overlong rejected")
end)

case("dir_of_refuses_names_outside_the_registry", function()
  eq(lib.dir_of("../outside"), nil)
  eq(lib.dir_of("nested/name"), nil)
  eq(lib.dir_of(""), nil)
end)

case("as_table_decodes_stringified_objects_only", function()
  eq(lib.as_table('{"type":"object"}').type, "object")
  local t = { type = "object", properties = {} }
  eq(lib.as_table(t), t, "tables pass through by identity")
  eq(lib.as_table("not json"), "not json")
  eq(lib.as_table(nil), nil)
  eq(lib.as_table('["array"]')[1], "array")
end)

case("new_manifest_fills_defaults_and_validates", function()
  local mf, err = lib.new_manifest({
    name = "triage",
    description = "Triage open issues",
    input_schema = { type = "object" },
    output_schema = { type = "object" },
  }, "2026-11-01T00:00:00Z")
  eq(err, nil)
  eq(mf.version, 1)
  eq(mf.timeout_secs, 60)
  eq(mf.agentless, false)
  eq(mf.created, "2026-11-01T00:00:00Z")

  local _, name_err =
    lib.new_manifest({ description = "x", input_schema = { type = "object" }, output_schema = { type = "object" } })
  assert(name_err, "missing name rejected")
  local _, schema_err = lib.new_manifest({
    name = "triage",
    description = "x",
    input_schema = { type = "string" },
    output_schema = { type = "object" },
  })
  assert(schema_err and schema_err:find("input_schema", 1, true), "non-object schema rejected")
  local _, timeout_err = lib.new_manifest({
    name = "triage",
    description = "x",
    input_schema = { type = "object" },
    output_schema = { type = "object" },
    timeout_secs = 2,
  })
  assert(timeout_err and timeout_err:find("timeout", 1, true), "short timeout rejected")
end)

case("book_subtasks_counts_names_and_omits_an_empty_list", function()
  local ran = record()
  lib.book_subtasks(ran, { "classify", lib.UNNAMED_SUBTASK })
  eq(ran.subtask_calls, 2)
  eq(ran.subtasks[1], "classify")
  eq(ran.subtasks[2], lib.UNNAMED_SUBTASK)

  local agentless = record()
  lib.book_subtasks(agentless, {})
  eq(agentless.subtask_calls, 0)
  eq(agentless.subtasks, nil)
end)

case("costs_come_from_the_last_usage_line_of_each_call", function()
  eq(lib.parse_cost("12.3k↑ 1.2k↓ Σ$0.012"), 0.012)
  eq(lib.parse_cost("12.3k↑ 1.2k↓"), nil, "an unpriced model reports no cost")
  eq(lib.sum_costs({ [1] = "1k↑ 1k↓ Σ$0.250", [3] = "2k↑ 1k↓ Σ$0.500", [2] = "9↑ 9↓" }), 0.75)
  eq(lib.sum_costs({}), nil, "an agentless run carries no cost")
end)

case("case_from_record_pins_output_only_for_an_ok_run", function()
  local pinned = lib.case_from_record(record({ input = { text = "boom" } }))
  eq(pinned.name, "run-20261101-120000-0001")
  eq(pinned.input.text, "boom")
  eq(pinned.expect.label, "bug")

  local open = lib.case_from_record(record({ status = lib.STATUS_INVALID_OUTPUT, output = nil }))
  eq(open.expect, nil)
end)

case("find_record_returns_the_run_or_nil", function()
  local records = { record({ id = "a" }), record({ id = "b", version = 2 }) }
  eq(lib.find_record(records, "b").version, 2)
  eq(lib.find_record(records, "missing"), nil)
end)

case("fold_repeats_passes_only_when_every_repeat_does", function()
  local steady = lib.fold_repeats("c", {
    record({ subtask_calls = 1, duration_ms = 100, cost = 0.25 }),
    record({ subtask_calls = 2, duration_ms = 200, cost = 0.5 }),
  })
  eq(steady.pass, true)
  eq(steady.passes, 2)
  eq(steady.subtask_calls, 3)
  eq(steady.duration_ms, 300)
  eq(steady.cost, 0.75)
  eq(steady.status, lib.STATUS_OK)

  local flaky = lib.fold_repeats("c", {
    record({ subtask_calls = 0, cost = false }),
    record({ status = lib.STATUS_CHECK_FAILED, error = "too long", subtask_calls = 0, cost = false }),
  })
  eq(flaky.pass, false)
  eq(flaky.passes, 1)
  eq(flaky.runs, 2)
  eq(flaky.status, lib.STATUS_CHECK_FAILED)
  eq(flaky.error, "too long")
  eq(flaky.cost, nil)
end)

case("render_trace_lists_calls_with_results_and_skips_its_own", function()
  local trace, calls = lib.render_trace({
    { role = "user", kind = "turn", content = { { type = "text", text = "label the\nnew issues" } } },
    { role = "user", kind = "turn", hidden = true, content = { { type = "text", text = "nudge" } } },
    {
      role = "assistant",
      kind = "turn",
      content = {
        { type = "tool_use", id = "c1", name = "bash", input = { command = "gh issue list" } },
        { type = "tool_use", id = "c2", name = "workflow", input = { action = "list" } },
        { type = "tool_use", id = "c3", name = "read", input = { path = "/x" } },
      },
    },
    {
      role = "user",
      kind = "turn",
      content = {
        { type = "tool_result", tool_use_id = "c1", content = "12 open" },
        {
          type = "tool_result",
          tool_use_id = "c3",
          content = { { type = "text", text = "no such file" } },
          is_error = true,
        },
      },
    },
  })
  eq(calls, 2)
  has(trace, "> label the new issues")
  has(trace, '1. `bash` {"command":"gh issue list"}')
  has(trace, "   ok: 12 open")
  has(trace, "2. `read`")
  has(trace, "   error: no such file")
  assert(not trace:find("nudge", 1, true), "hidden turns stay out")
  assert(not trace:find("workflow", 1, true), "the capture's own tool stays out")
end)

case("hint_line_names_workflows_and_caps_the_list", function()
  eq(lib.hint_line({}), nil)
  eq(
    lib.hint_line({
      { name = "digest", manifest = manifest() },
      { name = "triage", manifest = manifest({ agentless = true }) },
    }),
    "digest, triage [agentless]"
  )
  local many = {}
  for i = 1, 23 do
    many[i] = { name = "w" .. i, manifest = manifest() }
  end
  has(lib.hint_line(many), "w20, and 3 more")
end)

case("run_id_is_timestamp_plus_hex", function()
  local id = lib.run_id(1793000000, 255)
  eq(id:match("^%d%d%d%d%d%d%d%d%-%d%d%d%d%d%d%-%x%x%x%x$") ~= nil, true, "shape: " .. id)
end)

case("metrics_folds_window_and_rate", function()
  local records = {}
  for _ = 1, 3 do
    records[#records + 1] = record({ status = lib.STATUS_OK })
  end
  records[#records + 1] = record({ status = lib.STATUS_ERROR, error = "boom" })
  local m = lib.metrics(records)
  eq(m.runs, 4)
  eq(m.ok, 3)
  eq(m.rate, 75)
  eq(m.last.status, lib.STATUS_ERROR)
  eq(m.subtask_calls, 4)

  local beyond = {}
  for _ = 1, 60 do
    beyond[#beyond + 1] = record({ status = lib.STATUS_OK, subtask_calls = 0 })
  end
  beyond[#beyond + 1] = record({ status = lib.STATUS_ERROR })
  local capped = lib.metrics(beyond)
  eq(capped.runs, 50, "window is capped at 50")
  eq(capped.ok, 49)

  local empty = lib.metrics({})
  eq(empty.runs, 0)
  eq(empty.rate, nil)
  eq(empty.last, nil)
end)

case("decide_promotion_bumps_version_only_on_changed_script", function()
  local passing_with_agent = { { pass = true, subtask_calls = 2 } }
  local d1 = lib.decide_promotion(passing_with_agent, "aaaaaaaa", "aaaaaaaa")
  eq(d1.promoted, true)
  eq(d1.version, nil, "same script does not bump")
  eq(d1.agentless, false)

  local d2 = lib.decide_promotion(passing_with_agent, "aaaaaaaa", "bbbbbbbb")
  eq(d2.version, true, "changed script bumps")

  local d3 = lib.decide_promotion({ { pass = true, subtask_calls = 0 } }, "aaaaaaaa", "bbbbbbbb")
  eq(d3.agentless, true, "zero subtask calls promotes")

  local d4 = lib.decide_promotion({ { pass = false, subtask_calls = 0 } }, "aaaaaaaa", "bbbbbbbb")
  eq(d4.promoted, false)
  eq(d4.agentless, nil)

  local d5 =
    lib.decide_promotion({ { pass = true, subtask_calls = 0 }, { pass = true, subtask_calls = 1 } }, nil, "bbbbbbbb")
  eq(d5.promoted, true)
  eq(d5.version, nil, "first passing test keeps version 1")
  eq(d5.agentless, false, "one subtask call blocks agentless")
end)

case("apply_metrics_block_replaces_and_appends", function()
  local readme = "# Triage\n\nintro\n\n" .. lib.METRICS_OPEN .. "\nold\n" .. lib.METRICS_CLOSE .. "\ntrail\n"
  local out = lib.apply_metrics_block(readme, "new block")
  has(out, "intro")
  has(out, "new block")
  eq(out:find("old", 1, true), nil, "old metrics replaced")
  has(out, "trail")

  local appended = lib.apply_metrics_block("# Triage\n\nintro", "fresh")
  has(appended, lib.METRICS_OPEN)
  has(appended, "fresh")
  has(appended, "intro")

  local again = lib.apply_metrics_block(appended, "fresh")
  eq(again, appended, "idempotent")
end)

case("render_metrics_lines", function()
  local mf = manifest({ version = 3, agentless = true })
  local block = lib.render_metrics(mf, lib.metrics({ record({}) }))
  has(block, "version: 3, agentless")
  has(block, "runs: 1 ok / 1")
  local none = lib.render_metrics(manifest(), lib.metrics({}))
  has(none, "runs: none yet")
end)

case("age_label_buckets", function()
  local now = 1793000000
  eq(lib.age_label(now - 30, now), "just now")
  eq(lib.age_label(now - 300, now), "5m ago")
  eq(lib.age_label(now - 7200, now), "2h ago")
  eq(lib.age_label(now - 3 * 86400, now), "3d ago")
  eq(lib.age_label(nil, now), "never")
end)

case("subset_match_recursive_and_tolerant_of_extras", function()
  eq(lib.subset_match({ a = 1, b = { c = 2 } }, { a = 1, b = { c = 2, d = 3 }, e = 4 }), true)
  eq(lib.subset_match({ a = 1 }, { a = 2 }), false)
  eq(lib.subset_match({ a = { c = 2 } }, { a = {} }), false)
  eq(lib.subset_match({ a = 1 }, {}), false)
  eq(lib.subset_match({}, { anything = true }), true)
end)

case("djb2_is_stable_and_sensitive", function()
  eq(lib.djb2("return INPUT"), lib.djb2("return INPUT"))
  eq(lib.djb2("return INPUT") == lib.djb2("return INPUT "), false, "changed source changes hash")
  eq(#lib.djb2("x"), 8)
end)

case("parse_case_shapes_and_errors", function()
  local c, err = lib.parse_case('{"name": "basic", "input": {"text": "hi"}, "expect": {"label": "bug"}}', "basic.json")
  eq(err, nil)
  eq(c.name, "basic")
  eq(c.expect.label, "bug")
  eq(c.input.text, "hi")

  local anon = lib.parse_case('{"input": {}}', "fallback.json")
  eq(anon.name, "fallback", "name falls back to the file name")

  local _, json_err = lib.parse_case("not json", "bad.json")
  assert(json_err, "invalid JSON rejected")
  local _, input_err = lib.parse_case('{"name": "x"}', "noinput.json")
  assert(input_err and input_err:find("input", 1, true), "missing input rejected")
end)

case("parse_case_keeps_a_check_and_rejects_a_non_string_one", function()
  local c = lib.parse_case('{"input":{},"check":"return True"}', "a.json")
  eq(c.check, "return True")
  local _, err = lib.parse_case('{"input":{},"check":5}', "a.json")
  has(err, "check must be a string")
end)

case("run_check_passes_on_true_and_explains_anything_else", function()
  eq(harness.run_check('return OUTPUT["n"] > INPUT["floor"]', { floor = 1 }, { n = 2 }), nil)
  has(harness.run_check('return OUTPUT["n"] > INPUT["floor"]', { floor = 5 }, { n = 2 }), "check returned")
  has(harness.run_check('assert OUTPUT["n"] == 3, "n is off"', {}, { n = 2 }), "check raised")
end)

case("resolve_in_dir_contains_paths", function()
  local dir = "/state/workflows/triage"
  eq(harness.resolve_in_dir(dir, "data/weights.json"), dir .. "/data/weights.json")
  eq(harness.resolve_in_dir(dir, "a/../b.txt"), dir .. "/b.txt")
  eq(harness.resolve_in_dir(dir, dir .. "/logs/runs.ndjson"), dir .. "/logs/runs.ndjson")
  eq(harness.resolve_in_dir(dir, "/etc/passwd"), nil, "absolute outside rejected")
  eq(harness.resolve_in_dir(dir, "../other/secret"), nil, "escape rejected")
  eq(harness.resolve_in_dir(dir, ""), nil, "empty rejected")
end)

th.report()

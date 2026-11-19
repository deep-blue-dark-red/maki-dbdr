-- The workflow registry: named, versioned processes with typed input/output
-- contracts under <config dir>/workflows/<name>/. The harness runs a
-- workflow's python entrypoint in the monty sandbox with the workflow
-- toolset (subtask callable), validates the return against output_schema,
-- and logs every run to logs/runs.ndjson. Creation and retraining are the
-- main agent's job: scaffold lays out the folder, the agent writes the script
-- and cases with its normal tools, and `test` grades it. A script that
-- passes every case without calling subtask is promoted to agentless.
-- workflow_picker.lua registers the /workflows screen from here, so tool and
-- screen always load together.

local lib = require("workflow_lib")
local harness = require("harness")
local output_limits = require("maki.output_limits")
local truncate = require("maki.truncate")
local ToolView = require("maki.tool_view")
require("workflow_picker")

local opts = maki.api.register_options(output_limits.extend({
  max_concurrent = {
    default = 2,
    min = 1,
    desc = "Max workflow scripts running at once.",
  },
}))
local semaphore = maki.async.semaphore(opts.max_concurrent)

local ACTIONS = { "scaffold", "capture", "list", "show", "run", "test", "case", "delete" }
local TRACE_FILE = "docs/trace.md"
local TRACE_HEADER_FMT =
  "# Trace for %s\n\nCaptured %s from session %s. The steps the agent took by hand, to be turned into `%s`.\n"
local ENTRYPOINT_STUB = [[
# %s: %s
# Print progress with print(); INPUT holds the parsed run input.
# Return a dict matching the output schema. This stub fails until implemented.
raise RuntimeError("not implemented")
]]
local CASE_STUB = '{\n  "name": "example",\n  "input": {}\n}\n'
local README_FMT = [[# %s

%s

Run: the `workflow` tool with action="run", name="%s", input={...}.
Retrain: edit `scripts/workflow.py` and `tests/cases/`, then action="test".

- input: %s
- output: %s

<!-- maki:metrics -->
- version: 1, agent in the loop
- runs: none yet
<!-- /maki:metrics -->

docs/ holds design notes, data/ scratch files, logs/ the run history.
]]
local NO_CONFIG_DIR_ERR = "cannot resolve the maki config directory"
local NOT_FOUND_FMT = "no workflow named '%s'. Existing: %s"
local EXISTS_FMT = "workflow '%s' already exists; edit it instead (existing: %s)"
local NO_CASES_ERR = "no test cases under " .. lib.CASES_DIR .. "; add at least one before testing"
local NO_ENTRYPOINT_ERR = "cannot read the entrypoint script"
local INPUT_INVALID_PREFIX = "input does not match input_schema:\n"
local DELETED_FMT = "deleted workflow '%s'"
local TIMEOUT_RANGE_FMT = "timeout must be an integer in %d..%d seconds"
local REPEAT_RANGE_FMT = "repeat must be an integer in 1..%d"
local NO_SESSION_ERR = "capture needs a session to read; there is none in this run"
local NO_STEPS_ERR = "this session has made no tool calls to capture yet"
local NO_RUN_ID_ERR = "case needs run_id: the id of a run listed by show"
local RUN_NOT_FOUND_FMT = "no run '%s' in the history of '%s'; show lists the recent ones"
local CASE_EXISTS_FMT = "%s already exists; edit it, or delete it to take the run again"
local CAPTURED_FMT = "wrote %s (%d tool calls)"
  .. "\nnext: generalise it into %s. What changed between runs becomes an INPUT field, each step a tool call,"
  .. " each judgement a subtask. Then save one real input and its result as a case and run test."
local CASE_PINNED_NOTE = "expect pins the output that run returned; loosen it to the fields that must not change"
local CASE_OPEN_NOTE =
  "the run ended %s, so the case has no expect; add the fields (or a check) the right answer must have"

local function now_iso()
  return os.date("!%Y-%m-%dT%H:%M:%SZ")
end

-- string.format("%d") rejects non-integral floats, so durations are split
-- into whole seconds and tenths by hand.
local function fmt_secs(ms)
  return string.format("%d.%ds", (ms or 0) // 1000, ((ms or 0) % 1000) // 100)
end

local function fmt_cost(cost)
  return cost and string.format(" $%.3f", cost) or ""
end

local function fail(msg)
  return { llm_output = msg, is_error = true }
end

local root, dir_of, load_manifest, read_records, scan, known_names =
  lib.root, lib.dir_of, lib.load_manifest, lib.read_records, lib.scan, lib.known_names

local function schema_fields(schema)
  local names = {}
  for k in pairs((schema and schema.properties) or {}) do
    names[#names + 1] = k
  end
  table.sort(names)
  if #names == 0 then
    return "object"
  end
  return "{" .. table.concat(names, ", ") .. "}"
end

local function read_source(dir, mf)
  local path = maki.fs.joinpath(dir, mf.entrypoint or lib.ENTRYPOINT)
  local text, err = maki.fs.read(path)
  if not text then
    return nil, NO_ENTRYPOINT_ERR .. " (" .. path .. "): " .. tostring(err)
  end
  return text
end

-- Keeps the README's metrics block in step with the run history; everything
-- outside the markers is the author's.
local function refresh_readme(dir, mf)
  local readme = maki.fs.read(maki.fs.joinpath(dir, "README.md")) or ""
  local updated = lib.apply_metrics_block(readme, lib.render_metrics(mf, lib.metrics(read_records(dir))))
  if updated ~= readme then
    maki.fs.write(maki.fs.joinpath(dir, "README.md"), updated)
  end
end

local function write_json(path, value)
  return maki.fs.write(path, maki.json.encode(value) .. "\n")
end

local function handle_scaffold(input)
  local mf, merr = lib.new_manifest(input, now_iso())
  if merr then
    return fail(merr)
  end
  local base = root()
  if not base then
    return fail(NO_CONFIG_DIR_ERR)
  end
  local entries = scan()
  for _, e in ipairs(entries) do
    if e.name == mf.name then
      return fail(string.format(EXISTS_FMT, mf.name, known_names(entries)))
    end
  end
  local dir = maki.fs.joinpath(base, mf.name)
  for _, sub in ipairs({ "", "scripts", lib.CASES_DIR, "logs", "docs", "data" }) do
    local made, err = maki.fs.mkdir(sub == "" and dir or maki.fs.joinpath(dir, sub), { parents = true })
    if not made then
      return fail("cannot create " .. dir .. ": " .. tostring(err))
    end
  end
  write_json(maki.fs.joinpath(dir, lib.MANIFEST_FILE), mf)
  maki.fs.write(
    maki.fs.joinpath(dir, "README.md"),
    string.format(
      README_FMT,
      mf.name,
      mf.description,
      mf.name,
      schema_fields(mf.input_schema),
      schema_fields(mf.output_schema)
    )
  )
  maki.fs.write(maki.fs.joinpath(dir, lib.ENTRYPOINT), string.format(ENTRYPOINT_STUB, mf.name, mf.description))
  maki.fs.write(maki.fs.joinpath(dir, lib.CASES_DIR, "example.json"), CASE_STUB)
  return {
    llm_output = "created "
      .. dir
      .. "\nworkflow.json, README.md, scripts/workflow.py, tests/cases/example.json, logs/, docs/, data/"
      .. "\nnext:\n0. if this session already did the work by hand, workflow capture saves its tool calls to "
      .. TRACE_FILE
      .. "."
      .. "\n1. implement scripts/workflow.py: read INPUT, print progress, return the output object."
      .. "\n2. add cases to tests/cases/ (input, optional expect subset of the output, optional check)."
      .. "\n3. workflow test until green; passing without subtask calls marks the workflow agentless."
      .. "\n4. run it any time with workflow run.",
  }
end

local function handle_list()
  local entries, err = scan()
  if err then
    return fail(err)
  end
  if #entries == 0 then
    return {
      llm_output = 'no workflows yet; scaffold one with action="scaffold" (name, description, input_schema, output_schema)',
    }
  end
  local lines = {}
  for _, e in ipairs(entries) do
    local m = lib.metrics(read_records(e.dir))
    local rate = m.rate ~= nil and (m.rate .. "% ok") or "no runs"
    lines[#lines + 1] = string.format(
      "- %s v%d%s — %s (%s)",
      e.name,
      e.manifest.version,
      e.manifest.agentless and " [agentless]" or "",
      e.manifest.description,
      rate
    )
  end
  return { llm_output = table.concat(lines, "\n") }
end

local function handle_show(input)
  local mf, err = load_manifest(input.name)
  if not mf then
    return fail(err)
  end
  local dir = dir_of(input.name)
  local lines = {
    string.format("%s v%d%s — %s", mf.name, mf.version, mf.agentless and " [agentless]" or "", mf.description),
    "input: " .. schema_fields(mf.input_schema),
    "output: " .. schema_fields(mf.output_schema),
    "timeout: " .. (mf.timeout_secs or 60) .. "s",
  }
  if mf.model then
    lines[#lines + 1] = "model hint: " .. mf.model
  end
  local readme = maki.fs.read(maki.fs.joinpath(dir, "README.md"))
  if readme then
    for _, line in ipairs(maki.split(readme, "\n")) do
      if #lines >= 12 then
        break
      end
      lines[#lines + 1] = line
    end
  end
  local records = read_records(dir)
  local want = math.min(input.runs or 10, #records)
  if want > 0 then
    lines[#lines + 1] = "runs:"
    local now = os.time()
    for i = #records, #records - want + 1, -1 do
      local r = records[i]
      lines[#lines + 1] = string.format(
        "- %s %s %s %d subtask%s %s%s",
        r.id,
        r.status,
        fmt_secs(r.duration_ms),
        r.subtask_calls or 0,
        fmt_cost(r.cost),
        lib.age_label(r.ts, now),
        r.session and (" session " .. r.session) or ""
      )
    end
  end
  return { llm_output = table.concat(lines, "\n"), format = "markdown" }
end

local function handle_capture(input, ctx)
  local mf, err = load_manifest(input.name)
  if not mf then
    return fail(err)
  end
  local session = ctx:session_id()
  if not session then
    return fail(NO_SESSION_ERR)
  end
  local messages, merr = maki.session.messages({ session = session })
  if not messages then
    return fail("cannot read the session: " .. tostring(merr))
  end
  local trace, calls = lib.render_trace(messages)
  if calls == 0 then
    return fail(NO_STEPS_ERR)
  end
  local entrypoint = mf.entrypoint or lib.ENTRYPOINT
  local path = maki.fs.joinpath(dir_of(input.name), TRACE_FILE)
  local _, werr =
    maki.fs.write(path, string.format(TRACE_HEADER_FMT, mf.name, now_iso(), session, entrypoint) .. trace .. "\n")
  if werr then
    return fail("cannot write " .. path .. ": " .. tostring(werr))
  end
  return { llm_output = string.format(CAPTURED_FMT, path, calls, entrypoint) }
end

local function handle_case(input)
  local mf, err = load_manifest(input.name)
  if not mf then
    return fail(err)
  end
  if type(input.run_id) ~= "string" or input.run_id == "" then
    return fail(NO_RUN_ID_ERR)
  end
  local dir = dir_of(input.name)
  local record = lib.find_record(read_records(dir), input.run_id)
  if not record then
    return fail(string.format(RUN_NOT_FOUND_FMT, input.run_id, mf.name))
  end
  local case = lib.case_from_record(record)
  local name_err = lib.validate_name(case.name)
  if name_err then
    return fail("invalid run id " .. input.run_id .. ": " .. name_err)
  end
  local path = maki.fs.joinpath(dir, lib.CASES_DIR, case.name .. ".json")
  if maki.fs.metadata(path) then
    return fail(string.format(CASE_EXISTS_FMT, path))
  end
  local ok, werr = write_json(path, case)
  if not ok then
    return fail("cannot write " .. path .. ": " .. tostring(werr))
  end
  local note = case.expect and CASE_PINNED_NOTE or string.format(CASE_OPEN_NOTE, record.status)
  return { llm_output = "wrote " .. path .. "\n" .. note }
end

local function validated_input(mf, input)
  local validator, err = maki.json.schema_validator(mf.input_schema)
  if err then
    return nil, "invalid input_schema: " .. err
  end
  local value = input or {}
  local errs = validator:validate(value)
  if errs then
    return nil, INPUT_INVALID_PREFIX .. table.concat(errs, "\n")
  end
  return value
end

local function handle_run(input, ctx)
  local mf, err = load_manifest(input.name)
  if not mf then
    return fail(err)
  end
  local dir = dir_of(input.name)
  local value, ierr = validated_input(mf, input.input)
  if ierr then
    return fail(ierr)
  end
  local timeout = input.timeout_secs or mf.timeout_secs or lib.DEFAULT_TIMEOUT_SECS
  if timeout < lib.MIN_TIMEOUT_SECS or timeout > lib.MAX_TIMEOUT_SECS or timeout % 1 ~= 0 then
    return fail(string.format(TIMEOUT_RANGE_FMT, lib.MIN_TIMEOUT_SECS, lib.MAX_TIMEOUT_SECS))
  end
  local source, serr = read_source(dir, mf)
  if not source then
    return fail(serr)
  end

  local permit = semaphore:acquire()
  local ok, out = pcall(harness.run, {
    ctx = ctx,
    dir = dir,
    manifest = mf,
    source = source,
    input = value,
    timeout = timeout,
    eval = false,
    live = true,
    on_record = harness.recorder(dir),
  })
  permit:release()
  if not ok then
    error(out, 0)
  end
  if out.is_error and out.llm_output and not out.record then
    return fail(out.llm_output)
  end
  refresh_readme(dir, mf)
  if out.cut then
    return out.cut
  end
  local max_lines, max_bytes = output_limits.resolve(opts, ctx)
  local body = string.format(
    "run %s status: %s (%s, %d subtask calls%s)",
    out.record.id,
    out.record.status,
    fmt_secs(out.record.duration_ms),
    out.record.subtask_calls,
    fmt_cost(out.record.cost)
  )
  if out.record.output ~= nil then
    body = body .. "\noutput: " .. maki.json.encode(out.record.output)
  end
  if out.record.error then
    body = body .. "\nerror: " .. tostring(out.record.error)
  end
  if out.stdout and out.stdout ~= "" and out.stdout ~= "(no output)" then
    body = body .. "\nstdout:\n" .. out.stdout
  end
  return {
    llm_output = truncate(body, max_lines, max_bytes),
    is_error = out.record.status ~= lib.STATUS_OK,
    body = out.buf,
  }
end

local function load_cases(dir)
  local cases = {}
  for _, entry in ipairs(maki.fs.dir(maki.fs.joinpath(dir, lib.CASES_DIR)) or {}) do
    local fname = entry[1]
    if fname:match("%.json$") then
      local case, err = lib.parse_case(maki.fs.read(maki.fs.joinpath(dir, lib.CASES_DIR, fname)), fname)
      if not case then
        return nil, err
      end
      cases[#cases + 1] = case
    end
  end
  if #cases == 0 then
    return nil, NO_CASES_ERR
  end
  table.sort(cases, function(a, b)
    return a.name < b.name
  end)
  return cases
end

local function last_passing_hash(records)
  for i = #records, 1, -1 do
    local r = records[i]
    if r.eval and r.status == lib.STATUS_OK then
      return r.script_hash
    end
  end
  return nil
end

local function handle_test(input, ctx)
  local mf, err = load_manifest(input.name)
  if not mf then
    return fail(err)
  end
  local dir = dir_of(input.name)
  local source, serr = read_source(dir, mf)
  if not source then
    return fail(serr)
  end
  local cases, cerr = load_cases(dir)
  if not cases then
    return fail(cerr)
  end

  local repeats = input["repeat"] or 1
  if type(repeats) ~= "number" or repeats < 1 or repeats > lib.MAX_REPEAT or repeats % 1 ~= 0 then
    return fail(string.format(REPEAT_RANGE_FMT, lib.MAX_REPEAT))
  end

  local before = read_records(dir)
  local hash = lib.djb2(source)
  local results = {}
  local permit = semaphore:acquire()
  for _, case in ipairs(cases) do
    local runs = {}
    for _ = 1, repeats do
      local ok, out = pcall(harness.run, {
        ctx = ctx,
        dir = dir,
        manifest = mf,
        source = source,
        input = case.input,
        timeout = mf.timeout_secs or lib.DEFAULT_TIMEOUT_SECS,
        eval = true,
        live = false,
        on_record = harness.recorder(dir),
        adjust = function(record, output)
          if case.expect and not lib.subset_match(case.expect, output) then
            record.status = lib.STATUS_EXPECT_FAILED
            record.error = "output does not match the case's expect subset"
            return
          end
          local why = case.check and harness.run_check(case.check, case.input, output)
          if why then
            record.status = lib.STATUS_CHECK_FAILED
            record.error = why
          end
        end,
      })
      if not ok then
        permit:release()
        error(out, 0)
      end
      if out.cut then
        permit:release()
        return out.cut
      end
      if out.is_error and out.llm_output and not out.record then
        permit:release()
        return fail(out.llm_output)
      end
      runs[#runs + 1] = out.record
    end
    results[#results + 1] = lib.fold_repeats(case.name, runs)
  end
  permit:release()

  local passed = 0
  local lines = {}
  for _, r in ipairs(results) do
    if r.pass then
      passed = passed + 1
    end
    lines[#lines + 1] = string.format(
      "- %s: %s%s (%s, %d subtask calls%s)%s",
      r.name,
      r.status,
      r.runs > 1 and string.format(" %d/%d", r.passes, r.runs) or "",
      fmt_secs(r.duration_ms),
      r.subtask_calls,
      fmt_cost(r.cost),
      r.pass and "" or ("\n  " .. tostring(r.error))
    )
  end

  local notes = {}
  local decision = lib.decide_promotion(results, last_passing_hash(before), hash)
  if decision.promoted then
    local changed = false
    if decision.version then
      mf.version = mf.version + 1
      changed = true
      notes[#notes + 1] = "version bumped to " .. mf.version
    end
    if mf.agentless ~= decision.agentless then
      mf.agentless = decision.agentless
      changed = true
      notes[#notes + 1] = decision.agentless and "promoted to agentless: no subtask calls across passing cases"
        or "back to agent in the loop: a case needed subtask"
    end
    if changed then
      mf.updated = now_iso()
      write_json(maki.fs.joinpath(dir, lib.MANIFEST_FILE), mf)
    end
  else
    notes[#notes + 1] = "fixing the failing cases above earns promotion; agentless needs zero subtask calls"
  end
  refresh_readme(dir, mf)

  return {
    llm_output = table.concat(lines, "\n")
      .. string.format("\n%d/%d passed", passed, #results)
      .. (#notes > 0 and ("\n" .. table.concat(notes, "; ")) or ""),
    is_error = passed < #results,
  }
end

local function handle_delete(input)
  local dir = dir_of(input.name)
  if not dir or not maki.fs.metadata(dir) then
    local entries = scan()
    return fail(string.format(NOT_FOUND_FMT, input.name or "?", known_names(entries)))
  end
  local ok, err = maki.fs.rm(dir, { recursive = true })
  if not ok then
    return fail("cannot delete " .. dir .. ": " .. tostring(err))
  end
  return { llm_output = string.format(DELETED_FMT, input.name) }
end

local description = [[
Create, run, and retrain registered workflows: named python processes with typed input/output contracts, stored under <config dir>/workflows/<name>/ (workflow.json manifest, README.md, scripts/, tests/cases/, logs/runs.ndjson).

Actions:
- scaffold: create a workflow folder from name, description, input_schema, output_schema (JSON Schema, root object); optional model is the default for its subtask calls. Then write scripts/workflow.py and test cases, and iterate with test.
- capture: save this session's tool calls so far (arguments, ok or error) to docs/trace.md of an existing workflow. Use it right after doing the work by hand, then write the script from the trace instead of from memory.
- list: every workflow with version, agentless badge, and success rate.
- show: manifest, README head, recent runs (runs=N, default 10) with the session each ran in. That session's log holds the run's subagent transcripts, named by the `description` of each subtask call; the names are in the run's record (`subtasks`) and logs/<run id>.log.
- run: execute with input (validated against input_schema); the script reads INPUT, prints progress, returns the output object (validated against output_schema). Subagents are callable via subtask(...); each call is counted and its cost recorded.
- test: run every case in tests/cases/. A case is input, an optional expect subset, and an optional check: python that sees INPUT and OUTPUT and returns True (`return len(OUTPUT["summary"]) < 200`). repeat=N runs each case N times and passes it only when all N do; use it while subtask is in the loop. All passing with zero subtask calls promotes the workflow to agentless (no tokens per run); a changed script bumps the version.
- case: turn a past run (run_id, from show or a run result) into tests/cases/run-<id>.json. A failed run in real use becomes the case that keeps it fixed.
- delete: remove the workflow folder.

Training loop: scaffold, capture, implement, test, fix until green, add a case for every run that goes wrong, then rework the script to drop its subtask calls (rules, or parameters in data/ fitted from logs/runs.ndjson). Use list first.]]

local VALID_ACTION = {}
for _, action in ipairs(ACTIONS) do
  VALID_ACTION[action] = true
end

local function handler(input, ctx)
  input.input_schema = lib.as_table(input.input_schema)
  input.output_schema = lib.as_table(input.output_schema)
  input.input = lib.as_table(input.input)
  if not VALID_ACTION[input.action] then
    return fail("action must be one of: " .. table.concat(ACTIONS, ", "))
  end
  if input.name ~= nil then
    local name_err = lib.validate_name(input.name)
    if name_err then
      return fail(name_err)
    end
  end
  if input.action == "scaffold" then
    return handle_scaffold(input)
  elseif input.action == "capture" then
    return handle_capture(input, ctx)
  elseif input.action == "case" then
    return handle_case(input)
  elseif input.action == "list" then
    return handle_list()
  elseif input.action == "show" then
    return handle_show(input)
  elseif input.action == "run" then
    return handle_run(input, ctx)
  elseif input.action == "test" then
    return handle_test(input, ctx)
  end
  return handle_delete(input)
end

maki.api.register_prompt_hint({
  prompt = "system",
  slot = "after_instructions",
  content = function()
    local line = lib.hint_line(scan())
    return line and ("\n\nWorkflows (workflow tool, `show` before `run`): " .. line .. "\n") or nil
  end,
})

maki.api.register_prompt_hint({
  slot = "tool_usage",
  content = [[
- Repeated automations belong in the `workflow` tool: scaffold once, capture the steps you just took, iterate with test, then run. Passing tests with zero subtask calls makes a workflow agentless (no tokens per run).]],
})

maki.api.register_tool({
  name = "workflow",
  description = description,
  kind = "execute",
  audiences = { "main", "interpreter" },
  schema = {
    type = "object",
    required = { "action" },
    additionalProperties = false,
    properties = {
      action = {
        type = "string",
        enum = ACTIONS,
        description = "scaffold, capture, list, show, run, test, case, or delete",
      },
      name = {
        type = "string",
        description = "Workflow name: lowercase letter first, then lowercase letters, digits, - and _",
      },
      description = {
        type = "string",
        description = "One sentence on what the workflow does (scaffold)",
      },
      input_schema = {
        description = "JSON Schema (root object) the run input must match (scaffold)",
      },
      output_schema = {
        description = "JSON Schema (root object) the returned output must match (scaffold)",
      },
      timeout_secs = {
        type = "integer",
        description = "Run budget in seconds, 5..600 (scaffold default 60; run override)",
      },
      input = {
        description = "Run input object, validated against input_schema (run)",
      },
      runs = {
        type = "integer",
        description = "How many recent runs to list (show, default 10)",
      },
      run_id = {
        type = "string",
        description = "Id of the past run to turn into a test case (case)",
      },
      ["repeat"] = {
        type = "integer",
        description = "Times to run each case, 1..10; a case passes when every repeat does (test, default 1)",
      },
      model = {
        type = "string",
        description = "Default model for the workflow's subtask calls (scaffold)",
      },
    },
  },
  permission = "run",
  permission_scopes = function(input)
    if input.action ~= "scaffold" and input.action ~= "delete" then
      return nil
    end
    local scope = "workflow " .. input.action
    if input.name and not lib.validate_name(input.name) then
      scope = scope .. " " .. input.name
    end
    return { scopes = { scope } }
  end,
  header = function(input)
    local h = "workflow " .. (input.action or "?")
    if input.name then
      h = h .. " " .. input.name
    end
    return h
  end,
  restore = function(_input, output, is_error, ctx)
    return ToolView.restore_markdown(output, is_error, {
      max_lines = ctx:tool_output_lines().workflow or 30,
      keep = "head",
      max_line_bytes = output_limits.DEFAULT_MAX_LINE_BYTES,
      width = math.max(maki.ui.terminal_size().cols - 4, 20),
    })
  end,
  handler = handler,
})

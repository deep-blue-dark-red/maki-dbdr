-- The workflow runner: builds the sandbox for one execution of a registered
-- workflow, streams its output, validates the returned value against the
-- manifest's output schema, and reports the run record. init.lua owns action
-- policy; o.on_record (wired there) writes the log file and runs.ndjson.

local sandbox = require("maki.sandbox_tools")
local lib = require("workflow_lib")
local ToolView = require("maki.tool_view")
local truncate = require("maki.truncate")
local partial = require("maki.partial")

local M = {}

local MAX_STDOUT_LINES = 2000
local MAX_STDOUT_BYTES = 50 * 1024
local SEPARATOR = "──────"
local NO_OUTPUT = "(no output)"
local CANCELLED_ERR = "cancelled"
local TIME_LIMIT_SUBSTR = "time limit exceeded"
local SUBTASK_TOOL = "subtask"
local SUBTASK_SEPARATOR = " | "
local SELF_TOOL = "workflow"
local CHECK_TIMEOUT_SECS = 10
local CHECK_MAX_MEMORY_MB = 64
local CHECK_PREAMBLE_FMT = "import re\nimport json\nINPUT = json.loads(%s)\nOUTPUT = json.loads(%s)\n"
local CHECK_PASSED = "true"
local CHECK_RETURNED_FMT = "check returned %s, not True"
local CHECK_RAISED_PREFIX = "check raised: "
local OUTSIDE_DIR_ERR = "path is outside the workflow folder: "
local INVALID_SCHEMA_ERR = "manifest output_schema does not compile: "
local NO_RETURN_ERR = "script returned no value"
local NOT_JSON_ERR = "returned value is not JSON: "
local INVALID_PREFIX = "output does not match output_schema:\n"
local INPUT_PREAMBLE_FMT = "%s\nINPUT = json.loads(%s)\n"
local MAX_SCHEMA_ERRORS = 3

-- Lexical containment: normalize ../ and ./ segments, then insist the result
-- stays under dir. An escape (.. past the root) collapses to "/" and fails.
function M.resolve_in_dir(dir, path)
  if type(path) ~= "string" or path == "" then
    return nil
  end
  local joined = path:sub(1, 1) == "/" and path or dir .. "/" .. path
  local parts = {}
  for seg in joined:gmatch("[^/]+") do
    if seg == ".." then
      table.remove(parts)
    elseif seg ~= "." then
      parts[#parts + 1] = seg
    end
  end
  local norm = "/" .. table.concat(parts, "/")
  if norm ~= dir and norm:sub(1, #dir + 1) ~= dir .. "/" then
    return nil
  end
  return norm
end

-- open() rides on direct fs access confined to the workflow's own folder, so
-- scripts read their data/ and write scratch files without a prompt per file.
local function sandbox_files(dir)
  local function resolve(path)
    local resolved = M.resolve_in_dir(dir, path)
    if not resolved then
      return nil, OUTSIDE_DIR_ERR .. tostring(path)
    end
    return resolved
  end
  return {
    read = function(path)
      local p, err = resolve(path)
      if not p then
        return nil, err
      end
      return maki.fs.read(p)
    end,
    write = function(path, content, append)
      local p, err = resolve(path)
      if not p then
        return nil, err
      end
      local ok
      if append then
        ok, err = maki.fs.append(p, content)
      else
        ok, err = maki.fs.write(p, content)
      end
      if err then
        return nil, err
      end
      return "written"
    end,
  }
end

-- The workflow audience is the grant that makes a registered workflow more
-- than a plain sandbox: subtask (and anything else reserved for workflow
-- mode) is callable. Every call still passes the normal permission pipeline.
-- The workflow tool itself is left out: a run holds a concurrency permit, so
-- a script that ran workflows of its own could wait on permits forever.
-- `spend` collects what the subtasks did: names in call order, and the last
-- usage line of each call.
local function sandbox_tools(ctx, audience, timeout, model, spend)
  local callable, err = maki.agent.callable_tools(ctx)
  if err then
    return nil, err
  end
  local out = {}
  for _, t in ipairs(sandbox.interpreter_tools(callable, audience, true)) do
    local bind = t.alias or t.name
    if t.name ~= SELF_TOOL and bind:match(sandbox.PY_IDENTIFIER) then
      local name = t.name
      out[bind] = function(tool_input)
        -- The script clock stops while a tool call is awaited, so an explicit
        -- longer timeout on the call has to win over the run budget.
        local explicit = type(tool_input) == "table" and tonumber(tool_input.timeout) or nil
        local opts = { timeout = math.max(timeout, explicit or 0) }
        if name == SUBTASK_TOOL then
          local call = #spend.names + 1
          local described = type(tool_input) == "table" and tool_input.description
          spend.names[call] = type(described) == "string" and described or lib.UNNAMED_SUBTASK
          opts.on_usage = function(usage)
            spend.usage[call] = usage
          end
          -- The manifest's model is the default for the workflow's subagents;
          -- a call that names its own model or tier keeps it.
          if model and type(tool_input) == "table" and not tool_input.model and not tool_input.model_tier then
            tool_input.model = model
          end
        end
        return maki.agent.call_tool(ctx, name, tool_input, opts)
      end
    end
  end
  return out
end

-- A case's `check` is python that sees INPUT and OUTPUT and returns True, for
-- outputs a model shaped and `expect` cannot pin: a length bound, a member of
-- a set, a relation between fields. It gets no tools and no files. Returns
-- nil when the check passes, else why it did not.
function M.run_check(check, input, output)
  local result, err = maki.interpreter.run(check, {
    timeout = CHECK_TIMEOUT_SECS,
    max_memory_mb = CHECK_MAX_MEMORY_MB,
    on_output = function() end,
    preamble = string.format(
      CHECK_PREAMBLE_FMT,
      maki.json.encode(maki.json.encode(input or {})),
      maki.json.encode(maki.json.encode(output))
    ),
    tools = {},
  })
  if err then
    return CHECK_RAISED_PREFIX .. err
  end
  if result.output ~= CHECK_PASSED then
    return string.format(CHECK_RETURNED_FMT, tostring(result.output))
  end
  return nil
end

local function bounded_errors(errors)
  local out = {}
  for i = 1, math.min(#errors, MAX_SCHEMA_ERRORS) do
    out[i] = errors[i]
  end
  return table.concat(out, "\n")
end

-- Double encoding: encode(input) is the JSON text, encoding that again is a
-- string literal valid as both Lua and Python source.
local function input_preamble(input)
  return string.format(INPUT_PREAMBLE_FMT, sandbox.PREAMBLE, maki.json.encode(maki.json.encode(input or {})))
end

-- o: { ctx, dir, manifest, source, input, timeout, eval, live, on_record,
--      adjust } where on_record(record, encoded_output, stdout) fires exactly
-- once on every terminal path, and adjust(record, output) lets the caller
-- restate an ok run (test expectations) before the record is written.
-- Returns { record, stdout, output, buf, is_error, llm_output, cut }; cut set
-- means the run was cancelled and the handler must return via ctx:finish.
-- Luau's os.clock is a high-resolution wall clock in seconds.
local function now_ms()
  return math.floor(os.clock() * 1000)
end

function M.run(o)
  local ctx, mf = o.ctx, o.manifest
  local started_ms = now_ms()

  local validator, cerr = maki.json.schema_validator(mf.output_schema)
  if cerr then
    return { is_error = true, llm_output = INVALID_SCHEMA_ERR .. cerr }
  end

  local buf = maki.ui.buf()
  local view = ToolView.new(buf, { max_lines = ctx:tool_output_lines().workflow or 30 })
  view:set_header({
    { { string.format("%s v%d", mf.name, mf.version), "accent" } },
    { { "input: " .. maki.json.encode(o.input or {}), "dim" } },
    { { SEPARATOR, "dim" } },
  })
  if o.live then
    ctx:live_buf(buf)
  end
  view:append({ { "Waiting for output...", "dim" } })

  local waiting = true
  local parts = {}
  local function show(line)
    if waiting then
      waiting = false
      view:clear()
    end
    view:append(line)
    parts[#parts + 1] = line
  end
  local stdout_text = function()
    return table.concat(parts, "\n")
  end
  local view_text = function()
    return truncate(stdout_text(), MAX_STDOUT_LINES, MAX_STDOUT_BYTES)
  end

  local ts = os.time()
  local record = lib.new_record({
    id = lib.run_id(ts, math.random(0, 0xffff)),
    ts = ts,
    workflow = mf.name,
    version = mf.version,
    status = lib.STATUS_ERROR,
    duration_ms = 0,
    input = o.input or {},
    output = nil,
    error = nil,
    subtask_calls = 0,
    session = ctx:session_id(),
    eval = o.eval == true,
    script_hash = lib.djb2(o.source),
  })

  -- Cancel hooks accumulate for the whole tool task (handle_test runs several
  -- cases in one), so a stale hook for an already-terminal record must do
  -- nothing rather than rewrite its ok line into runs.ndjson.
  local cut_reply
  local recorded = false
  local spend = { names = {}, usage = {} }
  local function book_spend()
    lib.book_subtasks(record, spend.names)
    record.cost = lib.sum_costs(spend.usage)
  end
  local function on_record(encoded, stdout)
    if recorded then
      return
    end
    recorded = true
    book_spend()
    o.on_record(record, encoded, stdout)
  end
  maki.async.on_cancel(function(reason)
    if recorded then
      return
    end
    cut_reply = cut_reply or partial.cut(view, view_text(), reason, o.timeout)
    record.duration_ms = now_ms() - started_ms
    record.status = lib.STATUS_CANCELLED
    on_record(nil, stdout_text())
    ctx:finish(cut_reply)
  end)

  local tools, terr = sandbox_tools(ctx, ctx:audience(), o.timeout, mf.model, spend)
  if terr then
    record.error = terr
    return { record = record, stdout = "", is_error = true, llm_output = terr }
  end

  local result, err = maki.interpreter.run(o.source, {
    timeout = o.timeout,
    max_memory_mb = mf.max_memory_mb,
    preamble = input_preamble(o.input),
    on_output = show,
    tools = tools,
    files = sandbox_files(o.dir),
  })
  record.duration_ms = now_ms() - started_ms
  book_spend()

  if cut_reply then
    return { record = record, stdout = stdout_text(), cut = cut_reply }
  end

  if err == CANCELLED_ERR then
    cut_reply = partial.cut(view, view_text(), "cancelled", o.timeout)
    record.status = lib.STATUS_CANCELLED
    on_record(nil, stdout_text())
    return { record = record, stdout = stdout_text(), cut = cut_reply }
  end

  if err then
    record.status = err:find(TIME_LIMIT_SUBSTR, 1, true) and lib.STATUS_TIMEOUT or lib.STATUS_ERROR
    record.error = err
    view:clear()
    view:append_text(err)
    view:finish()
    on_record(nil, stdout_text())
    return { record = record, stdout = stdout_text(), is_error = true, llm_output = err, buf = buf }
  end

  local output, oerr
  if result.output == nil then
    oerr = NO_RETURN_ERR
  else
    output, oerr = maki.json.decode(result.output)
    if output ~= nil then
      local errs = validator:validate(output)
      if errs then
        output, oerr = nil, INVALID_PREFIX .. bounded_errors(errs)
      end
    else
      oerr = NOT_JSON_ERR .. oerr
    end
  end
  if output == nil then
    record.status = lib.STATUS_INVALID_OUTPUT
    record.error = oerr
    view:clear()
    view:append_text(oerr)
    view:finish()
    on_record(nil, stdout_text())
    return { record = record, stdout = stdout_text(), is_error = true, llm_output = oerr, buf = buf }
  end

  record.status = lib.STATUS_OK
  record.output = output
  if o.adjust then
    o.adjust(record, output)
  end
  local encoded = maki.json.encode(output)
  if result.stdout == nil or result.stdout == "" then
    if waiting then
      waiting = false
      view:clear()
    end
    view:append_text(NO_OUTPUT)
  end
  view:finish()
  on_record(encoded, stdout_text())
  return { record = record, stdout = stdout_text(), output = output, buf = buf }
end

-- The on_record writer: the run's log file (full stdout, return value, error)
-- and one ndjson line in runs.ndjson. Full text goes to the log; truncation
-- only shapes what the model sees.
function M.recorder(dir)
  return function(record, encoded_output, stdout)
    local log = {
      "workflow " .. record.workflow .. " v" .. record.version .. " " .. record.id,
      "input: " .. maki.json.encode(record.input),
      stdout or "",
    }
    if encoded_output then
      log[#log + 1] = "return: " .. encoded_output
    end
    if record.error then
      log[#log + 1] = "error: " .. tostring(record.error)
    end
    if record.session then
      log[#log + 1] = "session: " .. record.session
    end
    if record.subtasks then
      log[#log + 1] = "subtasks: " .. table.concat(record.subtasks, SUBTASK_SEPARATOR)
    end
    if record.cost then
      log[#log + 1] = string.format("cost: $%.3f", record.cost)
    end
    log[#log + 1] = "status: " .. record.status .. " (" .. record.duration_ms .. "ms)"
    local _, werr = maki.fs.append(maki.fs.joinpath(dir, "logs", record.id .. ".log"), table.concat(log, "\n") .. "\n")
    if werr then
      maki.log.warn("workflow log write failed: " .. werr)
    end
    local _, aerr = maki.fs.append(maki.fs.joinpath(dir, lib.RUNS_FILE), maki.json.encode(record) .. "\n")
    if aerr then
      maki.log.warn("workflow record append failed: " .. aerr)
    end
  end
end

return M

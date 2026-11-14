-- Pure registry logic: manifest rules, run-record accounting, agentless
-- promotion, and the README metrics block. No host round-trips live here, so
-- every rule is testable headless (tests/spec.lua).

local M = {}

local NAME_PATTERN = "^%l[%l%d_-]*$"
local MAX_NAME_LEN = 64
local MIN_TIMEOUT_SECS = 5
local MAX_TIMEOUT_SECS = 600
local DEFAULT_TIMEOUT_SECS = 60
local DEFAULT_MAX_MEMORY_MB = 64
local METRICS_WINDOW = 50
local DAY_SECS = 86400
local HOUR_SECS = 3600
local MINUTE_SECS = 60

M.MANIFEST_FILE = "workflow.json"
M.ENTRYPOINT = "scripts/workflow.py"
M.RUNS_FILE = "logs/runs.ndjson"
M.CASES_DIR = "tests/cases"
M.METRICS_OPEN = "<!-- maki:metrics -->"
M.METRICS_CLOSE = "<!-- /maki:metrics -->"
M.MIN_TIMEOUT_SECS = MIN_TIMEOUT_SECS
M.MAX_TIMEOUT_SECS = MAX_TIMEOUT_SECS
M.DEFAULT_TIMEOUT_SECS = DEFAULT_TIMEOUT_SECS

M.STATUS_OK = "ok"
M.STATUS_ERROR = "error"
M.STATUS_INVALID_OUTPUT = "invalid_output"
M.STATUS_EXPECT_FAILED = "expect_failed"
M.STATUS_TIMEOUT = "timeout"
M.STATUS_CANCELLED = "cancelled"

local NAME_ERR = "name must start with a lowercase letter and keep only lowercase letters, digits, - and _"

function M.validate_name(name)
  if type(name) ~= "string" or #name == 0 or #name > MAX_NAME_LEN or not name:match(NAME_PATTERN) then
    return NAME_ERR
  end
  return nil
end

--- Untyped tool parameters can arrive JSON-encoded — models stringify object
--- arguments and the host only re-parses typed ones — so decode before use.
--- Anything that does not decode to a table passes through untouched.
function M.as_table(v)
  if type(v) == "string" then
    local ok, decoded = pcall(maki.json.decode, v)
    if ok and type(decoded) == "table" then
      return decoded
    end
  end
  return v
end

local function validate_schema(field, schema)
  if type(schema) ~= "table" or schema.type ~= "object" then
    return field .. " must be a JSON Schema with root type object"
  end
  return nil
end

-- The record a run leaves in logs/runs.ndjson, with every field present so a
-- late consumer never guesses at missing keys.
function M.new_record(fields)
  return {
    id = fields.id,
    ts = fields.ts,
    workflow = fields.workflow,
    version = fields.version,
    status = fields.status,
    duration_ms = fields.duration_ms,
    input = fields.input,
    output = fields.output,
    error = fields.error,
    subtask_calls = fields.subtask_calls,
    eval = fields.eval,
    script_hash = fields.script_hash,
  }
end

function M.run_id(ts, n)
  return os.date("%Y%m%d-%H%M%S", ts) .. string.format("-%04x", n % 0x10000)
end

function M.validate_manifest(m)
  local err = M.validate_name(m and m.name)
  if err then
    return err
  end
  if type(m.version) ~= "number" or m.version < 1 or m.version % 1 ~= 0 then
    return "version must be a positive integer"
  end
  if type(m.description) ~= "string" or m.description == "" then
    return "description must be a non-empty string"
  end
  err = validate_schema("input_schema", m.input_schema)
  if err then
    return err
  end
  err = validate_schema("output_schema", m.output_schema)
  if err then
    return err
  end
  local timeout = m.timeout_secs or DEFAULT_TIMEOUT_SECS
  if timeout < MIN_TIMEOUT_SECS or timeout > MAX_TIMEOUT_SECS or timeout % 1 ~= 0 then
    return string.format("timeout_secs must be an integer in %d..%d", MIN_TIMEOUT_SECS, MAX_TIMEOUT_SECS)
  end
  return nil
end

function M.new_manifest(input, now)
  local mf = {
    name = input.name,
    description = input.description,
    version = 1,
    created = now,
    updated = now,
    entrypoint = M.ENTRYPOINT,
    timeout_secs = input.timeout_secs or DEFAULT_TIMEOUT_SECS,
    max_memory_mb = input.max_memory_mb or DEFAULT_MAX_MEMORY_MB,
    input_schema = input.input_schema,
    output_schema = input.output_schema,
    model = input.model,
    agentless = false,
  }
  local err = M.validate_manifest(mf)
  if err then
    return nil, err
  end
  return mf
end

-- Fold the tail of runs.ndjson (already-decoded records) into the numbers the
-- list view and README report. A nil window means no runs yet.
function M.metrics(records)
  local window = {}
  local start = math.max(#records - METRICS_WINDOW + 1, 1)
  for i = #records, start, -1 do
    window[#window + 1] = records[i]
  end
  local m = { runs = #window, ok = 0, subtask_calls = 0, last = window[1] }
  for _, r in ipairs(window) do
    if r.status == M.STATUS_OK then
      m.ok = m.ok + 1
    end
    m.subtask_calls = m.subtask_calls + (r.subtask_calls or 0)
  end
  m.rate = m.runs > 0 and math.floor(100 * m.ok / m.runs + 0.5) or nil
  return m
end

-- The promotion rule: a script version that passes every case is agentless
-- when none of those runs needed the agent, and a changed script earns a
-- version bump over the last passing one.
function M.decide_promotion(results, last_passing_hash, hash)
  local all_pass, all_agentless = true, true
  for _, r in ipairs(results) do
    all_pass = all_pass and r.pass
    all_agentless = all_agentless and r.pass and (r.subtask_calls or 0) == 0
  end
  if not all_pass then
    return { promoted = false, version = nil, agentless = nil }
  end
  return {
    promoted = true,
    version = (last_passing_hash ~= nil and last_passing_hash ~= hash) and true or nil,
    agentless = all_agentless,
  }
end

function M.render_metrics(mf, m)
  local lines = {
    string.format(
      "- version: %d, %s",
      mf.version,
      mf.agentless and "agentless (no subtask calls)" or "agent in the loop"
    ),
  }
  if m.runs == 0 then
    lines[#lines + 1] = "- runs: none yet"
  else
    lines[#lines + 1] = string.format("- runs: %d ok / %d (last %d)", m.ok, m.runs, METRICS_WINDOW)
    local last = string.format("- last run: %s", m.last.status)
    if m.last.error then
      last = last .. " (" .. tostring(m.last.error) .. ")"
    end
    lines[#lines + 1] = last
  end
  return table.concat(lines, "\n")
end

-- Replace the metrics block in place, or append one to a README that never
-- had it. Everything outside the markers is the author's to edit. Markers
-- are found with plain search: they contain '-', a pattern quantifier.
function M.apply_metrics_block(readme, block)
  local body = readme or ""
  local wrapped = M.METRICS_OPEN .. "\n" .. block .. "\n" .. M.METRICS_CLOSE
  local s = body:find(M.METRICS_OPEN, 1, true)
  local e = s and body:find(M.METRICS_CLOSE, s + #M.METRICS_OPEN, true)
  if s and e then
    local before = body:sub(1, s - 1):gsub("\n+$", "")
    local after = body:sub(e + #M.METRICS_CLOSE):gsub("^\n+", "")
    if after == "" then
      return before .. "\n\n" .. wrapped .. "\n"
    end
    return before .. "\n\n" .. wrapped .. "\n\n" .. after
  end
  if body == "" then
    return wrapped .. "\n"
  end
  return body:gsub("\n+$", "") .. "\n\n" .. wrapped .. "\n"
end

function M.age_label(ts, now)
  if type(ts) ~= "number" then
    return "never"
  end
  local delta = math.max(now - ts, 0)
  if delta < MINUTE_SECS then
    return "just now"
  elseif delta < HOUR_SECS then
    return string.format("%dm ago", math.floor(delta / MINUTE_SECS))
  elseif delta < DAY_SECS then
    return string.format("%dh ago", math.floor(delta / HOUR_SECS))
  end
  return string.format("%dd ago", math.floor(delta / DAY_SECS))
end

-- Expectations are subsets: every key in expect must sit in actual with the
-- same value, recursively. Anything actual carries beyond expect is fine, so
-- an LLM-shaped output stays testable where it is deterministic.
function M.subset_match(expect, actual)
  if type(expect) == "table" and type(actual) == "table" then
    for k, v in pairs(expect) do
      if not M.subset_match(v, actual[k]) then
        return false
      end
    end
    return true
  end
  return expect == actual
end

function M.djb2(s)
  local h = 5381
  for i = 1, #s do
    h = (h * 33 + string.byte(s, i)) % 0x100000000
  end
  return string.format("%08x", h)
end

function M.parse_case(text, fname)
  local decoded, err = maki.json.decode(text)
  if err then
    return nil, fname .. ": " .. err
  end
  if type(decoded) ~= "table" then
    return nil, fname .. ": case must be a JSON object"
  end
  if type(decoded.input) ~= "table" then
    return nil, fname .. ": case needs an input object"
  end
  return { name = decoded.name or fname:gsub("%.json$", ""), input = decoded.input, expect = decoded.expect }
end

-- Registry access, shared by the tool in init.lua and the /workflows picker.

local NO_CONFIG_DIR_ERR = "cannot resolve the maki config directory"
local NOT_FOUND_FMT = "no workflow named '%s'. Existing: %s"

function M.root()
  local dir = maki.env.config_dir()
  return dir and maki.fs.joinpath(dir, "workflows") or nil
end

function M.dir_of(name)
  local base = M.root()
  return base and maki.fs.joinpath(base, name) or nil
end

function M.known_names(entries)
  local names = {}
  for _, e in ipairs(entries) do
    names[#names + 1] = e.name
  end
  return #names > 0 and table.concat(names, ", ") or "(none)"
end

function M.load_manifest(name)
  local dir = M.dir_of(name)
  if not dir then
    return nil, NO_CONFIG_DIR_ERR
  end
  local text = maki.fs.read(maki.fs.joinpath(dir, M.MANIFEST_FILE))
  if not text then
    return nil, string.format(NOT_FOUND_FMT, name, M.known_names(M.scan()))
  end
  local mf, derr = maki.json.decode(text)
  if not mf then
    return nil, "invalid manifest for '" .. name .. "': " .. tostring(derr)
  end
  local verr = M.validate_manifest(mf)
  if verr then
    return nil, "invalid manifest for '" .. name .. "': " .. verr
  end
  return mf, nil
end

function M.read_records(dir)
  local records = {}
  local text = maki.fs.read(maki.fs.joinpath(dir, M.RUNS_FILE))
  if not text then
    return records
  end
  for line in text:gmatch("[^\n]+") do
    local r = maki.json.decode(line)
    if type(r) == "table" then
      records[#records + 1] = r
    end
  end
  return records
end

function M.scan()
  local out = {}
  local base = M.root()
  if not base then
    return out, NO_CONFIG_DIR_ERR
  end
  for _, entry in ipairs(maki.fs.dir(base) or {}) do
    if entry[2] == "directory" then
      local mf = M.load_manifest(entry[1])
      if mf then
        out[#out + 1] = { name = entry[1], dir = maki.fs.joinpath(base, entry[1]), manifest = mf }
      end
    end
  end
  table.sort(out, function(a, b)
    return a.name < b.name
  end)
  return out
end

return M

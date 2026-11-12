-- Other agent harnesses' memory stores, read-only: listed beside maki's own
-- notes in the /memory picker and importable into a maki memories dir. The
-- source file is never touched; that harness keeps owning it.
--
-- Claude Code: <CLAUDE_CONFIG_DIR|~/.claude>/projects/<key>/memory/*.md, one
-- note per file under name/description/metadata frontmatter, MEMORY.md the
-- index. The key is the project path with '/', '.' and '_' folded into '-'
-- (lossy, so it is only ever encoded, never decoded).
--
-- Codex: <CODEX_HOME|~/.codex>/memories is one global store. Rollout
-- summaries carry a `cwd:` header that scopes them to a project; ad-hoc notes
-- and the user-profile summary apply everywhere. MEMORY.md and
-- raw_memories.md are consolidations of the summaries, so they are skipped.

local helpers = require("memory_helpers")

local M = {}

local CLAUDE_INDEX = "MEMORY.md"
local CODEX_SUMMARY = "memory_summary.md"
local MD_PATTERN = "%.md$"
local ISO_DATE = "^(%d%d%d%d%-%d%d%-%d%d)"
local HEADER_LINE = "^([%w_]+):[ \t]*([^\n]*)\n"
local ROLLOUT_PREFIX = "^%d%d%d%d%-%d%d%-%d%dT%d%d%-%d%d%-%d%d%-%w%w%w%w%-"
local NOTE_PREFIXES = { "^%d%d%d%d%-%d%d%-%d%dT%d%d%-%d%d%-%d%d%-", "^%d%d%d%d%d%d%d%d%-" }
local MAX_SUGGESTED_TAGS = 3

M.ORDER = { "claude", "codex" }
M.HARNESSES = {
  claude = { color = "#d97757", env = "CLAUDE_CONFIG_DIR", home = ".claude" },
  codex = { color = "#10a37f", env = "CODEX_HOME", home = ".codex" },
}

local function trim(s)
  return (s:match("^%s*(.-)%s*$"))
end

local function iso_date(value)
  return type(value) == "string" and value:match(ISO_DATE) or nil
end

-- Codex names files <timestamp>-<slug>; maki files the note under the slug.
local function strip_prefix(name, patterns)
  for _, p in ipairs(patterns) do
    local stripped = name:gsub(p, "")
    if stripped ~= name and stripped ~= "" then
      return stripped
    end
  end
  return name
end

local function stem(name)
  return (name:gsub("%.[^.]*$", ""))
end

-- Text as tag-shaped words between underscores, so a tag matches whole words.
local function as_words(text)
  return "_" .. text:lower():gsub("[^%a%d]+", "_") .. "_"
end

-- The tags {dir} already uses, most-used first.
function M.project_tags(dir)
  local tags = {}
  for i, g in ipairs((helpers.grouped_tags(dir))) do
    tags[i] = g.tag
  end
  return tags
end

-- Up to MAX_SUGGESTED_TAGS of the target project's tags that the note
-- mentions: those in its name first, then those in its text, each most-used
-- first. A note matching none falls back to its stem, maki's own write default.
-- Fresh stem tags each group one note and crowd the system-prompt tag line.
function M.suggest_tags(import_name, text, project_tags)
  local picked, seen = {}, {}
  for _, words in ipairs({ as_words(stem(import_name)), as_words(text) }) do
    for _, tag in ipairs(project_tags) do
      if #picked == MAX_SUGGESTED_TAGS then
        return picked
      end
      if not seen[tag] and words:find("_" .. tag .. "_", 1, true) then
        seen[tag] = true
        picked[#picked + 1] = tag
      end
    end
  end
  if #picked == 0 then
    picked = helpers.normalize_tags({ stem(import_name) })
  end
  return picked
end

function M.claude_project_key(path)
  return (path:gsub("[/._]", "-"))
end

-- The leading `key: value` lines of a rollout summary, then the body.
function M.split_codex_header(content)
  local header, pos = {}, 1
  while true do
    local _, stop, key, value = content:find(HEADER_LINE, pos)
    if not stop then
      break
    end
    header[key] = value
    pos = stop + 1
  end
  return header, trim(content:sub(pos))
end

-- Per source kind: the maki view of one note, { date?, body, cwd? }.
M.CONVERT = {
  claude = function(name, content)
    local fm, body = helpers.parse_frontmatter(content)
    local meta = type(fm.metadata) == "table" and fm.metadata or {}
    local desc = type(fm.description) == "string" and trim(fm.description) or ""
    if desc ~= "" and not body:find(desc, 1, true) then
      body = desc .. "\n\n" .. body
    end
    return { date = iso_date(meta.modified), body = body }
  end,
  codex_rollout = function(_, content)
    local header, body = M.split_codex_header(content)
    return { date = iso_date(header.updated_at), body = body, cwd = header.cwd }
  end,
  codex_note = function(_, content)
    return { body = trim(content) }
  end,
}

-- Store roots, honoring the harnesses' own override variables.
function M.roots()
  local home = maki.uv.os_homedir()
  local roots = {}
  for _, id in ipairs(M.ORDER) do
    local h = M.HARNESSES[id]
    roots[id] = maki.uv.os_getenv(h.env) or (home and maki.fs.joinpath(home, h.home))
  end
  return roots
end

local function md_entries(dir)
  local out = {}
  for _, f in ipairs(helpers.file_entries(dir)) do
    if f[1]:match(MD_PATTERN) then
      out[#out + 1] = f
    end
  end
  return out
end

local function new_note(harness, kind, dir, entry, import_name, project)
  return {
    harness = harness,
    kind = kind,
    name = entry[1],
    dir = dir,
    path = maki.fs.joinpath(dir, entry[1]),
    size = entry[2],
    fs_mtime = entry[3],
    import_name = import_name or entry[1],
    project = project,
  }
end

-- Body, date and cwd per source file, keyed on mtime and size like the maki
-- notes' cache. The body stays for tag suggestions; import re-reads the file.
local meta_cache = {}

local function describe(note)
  local c = meta_cache[note.path]
  if c and c.fs_mtime == note.fs_mtime and c.size == note.size then
    return c.info
  end
  local content = maki.fs.read(note.path)
  if not content then
    return nil
  end
  local converted = M.CONVERT[note.kind](note.import_name, content)
  local info = {
    body = converted.body,
    date = converted.date or helpers.epoch_date(note.fs_mtime),
    cwd = converted.cwd,
  }
  meta_cache[note.path] = { fs_mtime = note.fs_mtime, size = note.size, info = info }
  return info
end

local function claude_notes(root, scope)
  local projects = maki.fs.joinpath(root, "projects")
  local labels = {}
  for _, p in ipairs(scope.known or {}) do
    labels[M.claude_project_key(p)] = maki.fs.basename(p)
  end
  local keys, seen = {}, {}
  if scope.global then
    for _, e in ipairs(maki.fs.dir(projects) or {}) do
      if e[2] == "directory" then
        keys[#keys + 1] = e[1]
      end
    end
  else
    for _, p in ipairs(scope.paths) do
      local key = M.claude_project_key(p)
      if not seen[key] then
        seen[key] = true
        keys[#keys + 1] = key
      end
    end
  end
  local notes = {}
  for _, key in ipairs(keys) do
    local dir = maki.fs.joinpath(projects, key, "memory")
    for _, e in ipairs(md_entries(dir)) do
      if e[1] ~= CLAUDE_INDEX then
        notes[#notes + 1] = new_note("claude", "claude", dir, e, nil, labels[key] or (key:gsub("^%-+", "")))
      end
    end
  end
  return notes
end

local function within(cwd, path)
  return cwd == path or cwd:sub(1, #path + 1) == path .. "/"
end

local function in_scope(cwd, paths)
  for _, p in ipairs(paths) do
    if within(cwd, p) then
      return true
    end
  end
  return false
end

-- A session run from a subfolder still belongs to the project around it.
local function project_of(cwd, known)
  local best
  for _, p in ipairs(known) do
    if within(cwd, p) and (not best or #p > #best) then
      best = p
    end
  end
  return maki.fs.basename(best or cwd)
end

local function codex_notes(root, scope)
  local mem = maki.fs.joinpath(root, "memories")
  local notes = {}
  local rollouts = maki.fs.joinpath(mem, "rollout_summaries")
  for _, e in ipairs(md_entries(rollouts)) do
    local n = new_note("codex", "codex_rollout", rollouts, e, strip_prefix(e[1], { ROLLOUT_PREFIX }))
    local info = describe(n)
    if info and info.cwd and (scope.global or in_scope(info.cwd, scope.paths)) then
      n.project = project_of(info.cwd, scope.known or scope.paths)
      notes[#notes + 1] = n
    end
  end
  local ad_hoc = maki.fs.joinpath(mem, "extensions", "ad_hoc", "notes")
  for _, e in ipairs(md_entries(ad_hoc)) do
    notes[#notes + 1] = new_note("codex", "codex_note", ad_hoc, e, strip_prefix(e[1], NOTE_PREFIXES))
  end
  for _, e in ipairs(md_entries(mem)) do
    if e[1] == CODEX_SUMMARY then
      notes[#notes + 1] = new_note("codex", "codex_note", mem, e)
    end
  end
  return notes
end

local COLLECT = { claude = claude_notes, codex = codex_notes }

-- Every foreign note in scope as a picker file record: the maki fields
-- (name, dir, label, size, tags, date) plus harness, kind, path and
-- import_name. {scope}: { paths, known?, global, target? }; paths are the
-- current project's root and cwd, known the folders labelling Claude keys,
-- target the memories dir an `imported` flag is checked against and whose
-- tags the rows suggest.
function M.list(roots, scope)
  local out = {}
  local project_tags = scope.target and M.project_tags(scope.target) or {}
  for _, id in ipairs(M.ORDER) do
    local root = roots[id]
    if root then
      for _, n in ipairs(COLLECT[id](root, scope)) do
        local info = describe(n)
        if info then
          n.tags = M.suggest_for(n, project_tags)
          n.date = info.date
          local where = scope.global and n.project and (n.project .. "/") or ""
          n.label = id .. "/" .. where .. n.import_name
          n.imported = scope.target ~= nil and maki.fs.metadata(maki.fs.joinpath(scope.target, n.import_name)) ~= nil
          out[#out + 1] = n
        end
      end
    end
  end
  return out
end

-- suggest_tags for a listed {note}, from its cached body.
function M.suggest_for(note, project_tags)
  local info = describe(note)
  return M.suggest_tags(note.import_name, info and info.body or "", project_tags)
end

-- Copies {note} into {target_dir} as a maki note tagged {tags} (normalized;
-- suggest_tags when none survive), dated by the source. Never
-- overwrites a note already there.
function M.import(note, target_dir, tags)
  local to, err = helpers.safe_resolve(target_dir, note.import_name)
  if not to then
    return nil, err
  end
  if maki.fs.metadata(to) then
    return nil, "the target project already has a '" .. note.import_name .. "'"
  end
  local content, read_err = maki.fs.read(note.path)
  if not content then
    return nil, "read error: " .. tostring(read_err)
  end
  local converted = M.CONVERT[note.kind](note.import_name, content)
  local size_err = helpers.validate_write_size(converted.body)
  if size_err then
    return nil, size_err
  end
  tags = tags and (helpers.normalize_tags(tags)) or {}
  if #tags == 0 then
    tags = M.suggest_tags(note.import_name, converted.body, M.project_tags(target_dir))
  end
  local date = converted.date or helpers.epoch_date(note.fs_mtime) or os.date(helpers.DATE_FMT)
  local _, mkdir_err = maki.fs.mkdir(target_dir, { parents = true })
  if mkdir_err then
    return nil, "mkdir error: " .. tostring(mkdir_err)
  end
  local ok, write_err = maki.fs.write(to, helpers.encode_frontmatter(tags, date, date) .. converted.body .. "\n")
  if not ok then
    return nil, "write error: " .. tostring(write_err)
  end
  return to
end

return M

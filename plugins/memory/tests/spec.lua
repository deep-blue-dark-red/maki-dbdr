local h = require("memory_helpers")

local project_id = h.project_id
local safe_resolve = h.safe_resolve
local normalize_tag = h.normalize_tag
local parse_frontmatter = h.parse_frontmatter
local extract_tags = h.extract_tags
local extract_dates = h.extract_dates
local tags_for_file = h.tags_for_file
local format_tag_line = h.format_tag_line
local encode_frontmatter = h.encode_frontmatter
local format_list = h.format_list
local format_read = h.format_read
local cap_read_output = h.cap_read_output
local validate_write_tags = h.validate_write_tags
local validate_write_size = h.validate_write_size
local validate_input = h.validate_input
local move_to_project = h.move_to_project
local stamp_dates = h.stamp_dates

local NO_MATCH_MSG = "no memory files matched any of the given tags; use `list` to see available tags"

local failures = {}

local function case(name, fn)
  local ok, err = pcall(fn)
  if not ok then
    table.insert(failures, name .. ": " .. tostring(err))
  end
end

local function eq(actual, expected, msg)
  if actual ~= expected then
    error((msg or "") .. "\nexpected: " .. tostring(expected) .. "\n  actual: " .. tostring(actual))
  end
end

local _tmpdir_counter = 0
-- time + clock + counter keeps dirs unique even across parallel test runs
local function mktmpdir()
  _tmpdir_counter = _tmpdir_counter + 1
  local name = "/tmp/maki_spec_" .. os.time() .. "_" .. tostring(os.clock()):gsub("%.", "") .. "_" .. _tmpdir_counter
  maki.fs.mkdir(name)
  return name
end

-- hands fn a fresh tmpdir and removes it even when the case fails
local function case_tmp(name, fn)
  case(name, function()
    local dir = mktmpdir()
    local ok, err = pcall(fn, dir)
    maki.fs.rm(dir, { recursive = true })
    if not ok then
      error(err, 0)
    end
  end)
end

local function write_mem(dir, name, tags, body, ctime, mtime)
  maki.fs.write(maki.fs.joinpath(dir, name), encode_frontmatter(tags, ctime, mtime) .. body)
end

case("safe_resolve_rejects_bad_paths", function()
  local bad = {
    { nil, "required" },
    { "", "required" },
    { "/etc/passwd", "must be relative" },
    { "bad\0path", "must be relative" },
    { "..", "traversal" },
    { "../escape", "traversal" },
    { "a/../../escape", "traversal" },
    { "inside/../../../etc/shadow", "traversal" },
    { "C:\\foo", "must be relative" },
    { "c:foo", "must be relative" },
    { "\\escape", "must be relative" },
  }
  for _, v in ipairs(bad) do
    local _, err = safe_resolve("/tmp/mem", v[1])
    assert(
      err and err:find(v[2]),
      "input " .. tostring(v[1]) .. " should match '" .. v[2] .. "', got: " .. tostring(err)
    )
  end
end)

case("safe_resolve_accepts_good_paths", function()
  local s = "[/\\\\]"
  local good = {
    { "notes.md", "notes%.md" },
    { "sub/deep/notes.md", "sub" .. s .. "deep" .. s .. "notes%.md" },
    { "./notes.md", "notes%.md" },
  }
  for _, v in ipairs(good) do
    local p, err = safe_resolve("/tmp/mem", v[1])
    assert(p, "input " .. v[1] .. " should be accepted, got error: " .. tostring(err))
    assert(p:find(v[2]), "result should match pattern '" .. v[2] .. "', got: " .. p)
  end
end)

case("project_id", function()
  local id = project_id("/home/user/my-project")
  assert(id:match("^my%-project%-%x+$"), "should be basename-hex, got: " .. id)
  eq(#id:match("%-(%x+)$"), 16, "hash should be 16 hex chars")

  local root_id = project_id("/")
  assert(root_id:match("^root%-"), "/ should use 'root' as basename")

  assert(project_id("/home/alice/myapp") ~= project_id("/home/bob/myapp"), "same basename, different paths")
end)

case_tmp("format_list_empty_or_missing_says_no_memories", function(dir)
  eq(format_list(dir), h.NO_MEMORIES_MSG)
  eq(format_list(dir .. "_missing"), h.NO_MEMORIES_MSG)
end)

case_tmp("format_list_groups_sorted_by_freq_no_bodies", function(dir)
  write_mem(dir, "a.md", { "rare" }, "A body")
  write_mem(dir, "b.md", { "common" }, "B")
  write_mem(dir, "c.md", { "common" }, "C")
  write_mem(dir, "d.md", { "common" }, "D")

  local result, err = format_list(dir)
  eq(err, nil)
  local common_pos = result:find("common %(3%)")
  local rare_pos = result:find("rare %(1%)")
  assert(common_pos and rare_pos and common_pos < rare_pos, "groups sorted by frequency")
  assert(result:find("  %- b%.md %(%d+ bytes%)"), "files listed under their tag")
  assert(not result:find("A body"), "index has no bodies")
end)

case_tmp("format_list_stem_pseudo_tag", function(dir)
  maki.fs.write(maki.fs.joinpath(dir, "notes.md"), "no frontmatter")
  assert(format_list(dir):find("notes %(1%)"), "untagged file grouped under its stem")
  local filtered, err = format_list(dir, { "notes" })
  eq(err, nil)
  assert(filtered:find("notes%.md %(%d+ bytes%)"), "stem works as a filter tag too")
end)

case_tmp("format_list_filters_by_tag_union", function(dir)
  write_mem(dir, "a.md", { "auth" }, "A")
  write_mem(dir, "b.md", { "sessions" }, "B")
  write_mem(dir, "c.md", { "storage" }, "C")

  local result, err = format_list(dir, { "auth", "sessions" })
  eq(err, nil)
  assert(result:find("a%.md") and result:find("b%.md"), "union of requested tags")
  assert(not result:find("c%.md"), "other tags filtered out")

  eq(format_list(dir, { "nope" }), NO_MATCH_MSG)
end)

case_tmp("format_list_shows_dates_newest_first", function(dir)
  write_mem(dir, "a.md", { "t" }, "A", "2001-01-02", "2001-01-02")
  write_mem(dir, "b.md", { "t" }, "B", "2099-01-02", "2099-01-02")

  local result = format_list(dir)
  local bpos = result:find("b%.md %(%d+ bytes%) 2099%-01%-02")
  local apos = result:find("a%.md %(%d+ bytes%) 2001%-01%-02")
  assert(bpos and apos and bpos < apos, "rows carry their mtime date, newest first")
end)

case_tmp("format_list_invalid_tags", function(dir)
  write_mem(dir, "a.md", { "auth" }, "A")

  local result, err = format_list(dir, { "!!!", "", "  " })
  eq(result, nil)
  assert(err:find("no valid tags") and err:find("!!!", 1, true), "all-invalid errors and names the raw values")

  local partial, perr = format_list(dir, { "auth", "!!!" })
  eq(perr, nil)
  local wpos = partial:find("warning: ignored invalid tag")
  local bpos = partial:find("a%.md")
  assert(wpos and bpos and wpos < bpos, "partial invalid warns first, then lists matches")
  assert(partial:find("!!!", 1, true), "warning names the rejected tag")
end)

case_tmp("format_list_prune_advisory_only_unfiltered_over_cap", function(dir)
  for i = 1, h.MAX_TAGS + 1 do
    write_mem(dir, "f" .. i .. ".md", { "tag" .. i }, "body" .. i)
  end
  assert(format_list(dir):find("to stay under " .. h.MAX_TAGS .. " tags"), "advisory when over the tag cap")
  assert(not format_list(dir, { "tag1" }):find("stay under"), "no advisory on a filtered list")
end)

case_tmp("format_list_caps_oversized_output", function(dir)
  local stem = string.rep("a", 180)
  for i = 1, 130 do
    maki.fs.write(maki.fs.joinpath(dir, stem .. i .. ".md"), "x")
  end
  local result = format_list(dir)
  assert(#result <= h.MAX_FILE_BYTES + 200, "list output stays near the cap")
  assert(result:find("truncated at", 1, true), "oversized list is capped")
  assert(result:find(h.CAP_HINT_FILTER, 1, true), "cap hint suggests tag filtering")
end)

case("format_rejected", function()
  eq(h.format_rejected({}), nil)
  eq(h.format_rejected(nil), nil)
  assert(h.format_rejected({ "bad!tag", "" }):find("bad!tag"), "lists rejected tag names")
  local w = h.format_rejected({ string.rep("x", 200) })
  eq(#w, 64 + 3, "long values truncated to 64 chars plus ellipsis")
  eq(w:sub(-3), "...")
end)

case("normalize_tag", function()
  eq(normalize_tag("Auth Flow"), "auth_flow")
  eq(normalize_tag("auth-flow"), "auth_flow")
  eq(normalize_tag("  AUTH_FLOW  "), "auth_flow")
  eq(normalize_tag("auth--flow"), "auth_flow", "repeated separators collapse")
  eq(normalize_tag("auth!flow"), "auth_flow", "punctuation coerced")
  eq(normalize_tag("a,b"), "a_b")
  eq(normalize_tag(nil), nil)
  eq(normalize_tag(""), nil)
  eq(normalize_tag("   "), nil)
  eq(normalize_tag("!?"), nil, "nothing salvageable returns nil")
  eq(normalize_tag(string.rep("a", 65)), string.rep("a", 64), "over 64 chars truncated")
  eq(normalize_tag(string.rep("a", 64)), string.rep("a", 64), "exactly 64 ok")
end)

case("normalize_tags_dedupes_and_reports", function()
  local out, rejected = h.normalize_tags({ "Auth Flow", "auth_flow", "Sessions", "", "auth-flow" })
  eq(#out, 2, "variants dedupe to one normalized form")
  eq(out[1], "auth_flow")
  eq(out[2], "sessions")
  eq(#rejected, 1, "empty string rejected")

  local out2, rejected2, coerced = h.normalize_tags({ "valid", "bad!tag", "!", "" })
  eq(#out2, 2)
  eq(out2[2], "bad_tag")
  eq(#rejected2, 2)
  eq(#coerced, 1)
  eq(coerced[1], "bad!tag -> bad_tag")

  eq(#h.normalize_tags({}), 0)
end)

case("validate_write_size", function()
  local max = h.MAX_FILE_BYTES
  eq(validate_write_size(string.rep("a", max)), nil, "content exactly at cap accepted")
  local err = validate_write_size(string.rep("x", max + 1))
  assert(err and err:find("exceeds " .. max) and err:find("got " .. (max + 1)), "over cap rejected with both sizes")
end)

case("validate_write_tags", function()
  local tags, err, note = validate_write_tags({ "auth_flow", "sessions" })
  eq(err, nil)
  eq(tags[1], "auth_flow")
  eq(tags[2], "sessions")
  eq(note, nil, "no note when nothing coerced")

  local ctags, cerr, cnote = validate_write_tags({ "auth/login" })
  eq(cerr, nil)
  eq(ctags[1], "auth_login")
  eq(cnote, "normalized: auth/login -> auth_login")

  local etags, eerr = validate_write_tags({})
  eq(eerr, nil, "empty tag list is valid, stem fallback")
  eq(#etags, 0)

  local rtags, rerr = validate_write_tags({ "good", "!", "??" })
  eq(rtags, nil, "any unsalvageable tag rejects the write")
  assert(rerr:find("!, ??", 1, true) and not rerr:find("good", 1, true), "error lists only the bad tags")
end)

case("parse_frontmatter_extracts_tags_and_body", function()
  local fm, body = parse_frontmatter("---\ntags:\n  - auth\n  - sessions\n---\n# Body\nText")
  eq(fm.tags[1], "auth")
  eq(fm.tags[2], "sessions")
  eq(body, "# Body\nText")
end)

case("parse_frontmatter_falls_back_to_whole_content", function()
  local inputs = {
    "Just content",
    "---\ntags:\n  - a\nbody without close",
    "---\n---\nbody",
  }
  for _, input in ipairs(inputs) do
    local fm, body = parse_frontmatter(input)
    eq(body, input, "invalid frontmatter keeps content intact: " .. ("%q"):format(input:sub(1, 24)))
    eq(next(fm), nil)
  end
end)

case("parse_frontmatter_malformed_yaml_keeps_body", function()
  local fm, body = parse_frontmatter("---\ntags: [unterminated\n---\nbody")
  eq(body, "body", "body survives a YAML decode failure")
  eq(extract_tags(fm), nil)
end)

case("parse_frontmatter_empty_tags_and_mid_body_rule", function()
  local fm, body = parse_frontmatter("---\ntags:\n  - a\n---\npara1\n---\npara2")
  eq(body, "para1\n---\npara2", "mid-body thematic rule is not a closing fence")
  eq(fm.tags[1], "a")

  local fm2, body2 = parse_frontmatter("---\ntags: []\n---\nbody text")
  eq(body2, "body text")
  eq(extract_tags(fm2), nil, "empty tags list extracts to nil, stem fallback")
end)

case("extract_tags", function()
  local tags = extract_tags({ tags = { "Auth Flow", "auth_flow", "Sessions", "" } })
  eq(#tags, 2, "normalized and deduped")
  eq(tags[1], "auth_flow")
  eq(tags[2], "sessions")
  eq(extract_tags({ tags = "single_tag" })[1], "single_tag", "bare string coerced to list")
  eq(extract_tags({}), nil)
  eq(extract_tags(nil), nil)
  eq(extract_tags({ tags = 42 }), nil, "non-table/string ignored")
end)

case("tags_for_file_uses_frontmatter", function()
  local tags = tags_for_file("arch.md", "---\ntags:\n  - architecture\n  - rust\n---\nMicroservices")
  eq(#tags, 2)
  eq(tags[1], "architecture")
  eq(tags[2], "rust")
end)

case("tags_for_file_stem_fallbacks", function()
  local vectors = {
    { "architecture.md", "no frontmatter", "architecture" },
    { "config.local.md", "no tags", "config_local" },
    { ".bashrc", "no tags", "bashrc" },
    { "...md", "no tags", "untagged" },
    { "notes.md", "---\ntags: []\n---\nbody", "notes" },
    { "deep/nested/Notes.md", "x", "notes" },
  }
  for _, v in ipairs(vectors) do
    local tags = tags_for_file(v[1], v[2])
    eq(#tags, 1, v[1])
    eq(tags[1], v[3], v[1])
  end
end)

case("tags_for_file_propagates_read_errors", function()
  local tags, err = tags_for_file("Notes.md", nil)
  eq(tags[1], "notes", "stem fallback still works without content")
  eq(err, "read error")

  local _, err2 = tags_for_file("Notes.md", nil, "disk error")
  eq(err2, "disk error", "explicit read error wins over the default")
end)

case_tmp("format_tag_line_sorted_by_freq", function(dir)
  eq(format_tag_line(dir, 50), nil, "empty dir renders no line")

  write_mem(dir, "a.md", { "rare" }, "A")
  write_mem(dir, "b.md", { "common" }, "B")
  write_mem(dir, "c.md", { "common" }, "C")
  write_mem(dir, "d.md", { "common" }, "D")
  maki.fs.write(maki.fs.joinpath(dir, "untagged.md"), "no tags")

  local line = format_tag_line(dir, 50)
  local common_pos = line:find("common", 1, true)
  local rare_pos = line:find("rare", 1, true)
  assert(common_pos and rare_pos and common_pos < rare_pos, "most used tag first")
  assert(line:find("untagged", 1, true), "stem pseudo-tag included")
end)

case_tmp("format_tag_line_truncates_above_cap", function(dir)
  for i = 1, 5 do
    write_mem(dir, "f" .. i .. ".md", { "tag" .. i }, tostring(i))
  end
  local line = format_tag_line(dir, 3)
  assert(line:find("^tag1, tag2, tag3 "), "first three tags shown in order")
  assert(line:find("2 tags omitted") and line:find("use `list` to see all"), "omission hint with count")
end)

local function with_read_stub(stub, fn)
  local orig = maki.fs.read
  maki.fs.read = stub
  local ok, err = pcall(fn)
  maki.fs.read = orig
  if not ok then
    error(err, 0)
  end
end

case_tmp("grouped_tags_serves_unchanged_files_from_cache", function(dir)
  write_mem(dir, "a.md", { "auth" }, "body")
  local groups = h.grouped_tags(dir)
  eq(groups[1].tag, "auth")

  with_read_stub(function()
    error("cache miss: unchanged file was re-read")
  end, function()
    local cached = h.grouped_tags(dir)
    eq(cached[1].tag, "auth")
    eq(#cached[1].files, 1)
  end)
end)

case_tmp("grouped_tags_cache_invalidated_when_file_changes", function(dir)
  write_mem(dir, "a.md", { "auth" }, "body")
  eq(h.grouped_tags(dir)[1].tag, "auth")

  write_mem(dir, "a.md", { "storage" }, "a longer body so size differs too")
  local groups = h.grouped_tags(dir)
  eq(groups[1].tag, "storage", "rewrite must evict the cached tags")
  eq(#groups, 1)
end)

case_tmp("grouped_tags_never_caches_unreadable_files", function(dir)
  write_mem(dir, "a.md", { "auth" }, "body")

  with_read_stub(function()
    return nil, "boom"
  end, function()
    local groups, warnings = h.grouped_tags(dir)
    eq(#groups, 0, "unreadable file forms no group")
    eq(#warnings, 1)
    assert(warnings[1]:find("boom"), "warning carries the read error")
  end)

  local groups, warnings = h.grouped_tags(dir)
  eq(groups[1].tag, "auth", "transient failure must not pin stale stem tags")
  eq(#warnings, 0)
end)

case_tmp("format_list_and_tag_line_warn_when_all_files_unreadable", function(dir)
  write_mem(dir, "a.md", { "auth" }, "body")
  with_read_stub(function()
    return nil, "boom"
  end, function()
    local out = format_list(dir)
    assert(out:find("unreadable memory files: a.md: boom", 1, true), "list must not hide unreadable files")
    assert(out:find(h.NO_MEMORIES_MSG, 1, true))
    eq(format_tag_line(dir, 50), "(unreadable: 1)", "tag line surfaces unreadable-only dirs")
  end)
end)

case_tmp("format_read_matches_on_cached_tags_and_reads_fresh_content", function(dir)
  write_mem(dir, "a.md", { "auth" }, "old")
  eq(h.grouped_tags(dir)[1].tag, "auth")

  with_read_stub(function()
    return "fresh body without frontmatter"
  end, function()
    local out = format_read(dir, { "auth" })
    assert(
      out:find("fresh body without frontmatter", 1, true),
      "match must come from cached tags, content from a fresh read"
    )
  end)
end)

case_tmp("format_read_warns_when_matched_file_unreadable_at_read_time", function(dir)
  write_mem(dir, "a.md", { "auth" }, "body")
  eq(h.grouped_tags(dir)[1].tag, "auth")

  with_read_stub(function()
    return nil, "boom"
  end, function()
    local out = format_read(dir, { "auth" })
    assert(out:find("unreadable memory files: a.md: boom", 1, true), "content read failure surfaces as warning")
    assert(out:find(NO_MATCH_MSG, 1, true), "no bodies means the no-match message")
  end)
end)

case("cap_read_output_caps_and_picks_hint", function()
  local max = h.MAX_FILE_BYTES
  local small = string.rep("a", 100)
  eq(cap_read_output(small, h.CAP_HINT_REWRITE), small, "under the cap returned unchanged")

  local big = string.rep("x", max + 50)
  local out = cap_read_output(big, h.CAP_HINT_REWRITE)
  assert(out:find("truncated at " .. max .. " bytes", 1, true), "marker renders the cap")
  assert(out:sub(1, max) == string.rep("x", max), "prefix preserved up to the cap")
  assert(out:find(h.CAP_HINT_REWRITE, 1, true), "caller-chosen hint rendered")
  local narrow = cap_read_output(big, h.CAP_HINT_NARROW)
  assert(
    narrow:find(h.CAP_HINT_NARROW, 1, true) and not narrow:find(h.CAP_HINT_REWRITE, 1, true),
    "only the requested hint appears"
  )
end)

case("cap_read_output_never_splits_utf8_codepoint", function()
  local max = h.MAX_FILE_BYTES
  -- "é" is 2 bytes; the odd ASCII prefix forces the cap to land mid-codepoint
  local big = "x" .. string.rep("\195\169", max)
  local out = cap_read_output(big, h.CAP_HINT_REWRITE)
  local prefix = out:match("^(.-)\n%.%.%. %(output truncated")
  assert(prefix, "truncation marker present")
  eq(#prefix, max - 1, "backs off one byte to the last codepoint boundary")
  eq(prefix:byte(#prefix), 0xA9, "prefix ends on a complete codepoint")
end)

case("encode_frontmatter_round_trips", function()
  local fm = encode_frontmatter({ "auth", "sessions" }, "2026-01-02", "2026-03-04")
  assert(fm:find("^%-%-%-\n") and fm:find("\n%-%-%-\n$"), "fenced frontmatter")
  local parsed = parse_frontmatter(fm .. "body")
  local tags = extract_tags(parsed)
  eq(tags[1], "auth")
  eq(tags[2], "sessions")
  local ctime, mtime = extract_dates(parsed)
  eq(ctime, "2026-01-02", "dates survive the YAML round-trip")
  eq(mtime, "2026-03-04")

  local no_dates = extract_dates(parse_frontmatter(encode_frontmatter({}) .. "body"))
  eq(no_dates, nil, "dates stay optional")
  eq(extract_tags(parse_frontmatter(encode_frontmatter({}) .. "body")), nil, "empty tags round-trip to stem fallback")
end)

case("extract_dates_drops_malformed_values", function()
  local ctime, mtime = extract_dates({ ctime = "2026-01-02", mtime = "2026-03-04" })
  eq(ctime, "2026-01-02")
  eq(mtime, "2026-03-04")

  local bad_c, bad_m = extract_dates({ ctime = "20260102", mtime = "not a date" })
  eq(bad_c, nil, "wrong format is ignored")
  eq(bad_m, nil)
  eq((extract_dates({})), nil)
  eq((extract_dates(nil)), nil)
end)

case_tmp("stamp_dates_keeps_ctime_across_rewrites", function(dir)
  local path = maki.fs.joinpath(dir, "a.md")
  local ctime, mtime = stamp_dates(path)
  eq(ctime, os.date(h.DATE_FMT), "new note is created today")
  eq(mtime, os.date(h.DATE_FMT))

  maki.fs.write(path, "legacy note without frontmatter")
  local legacy_ctime, legacy_mtime = stamp_dates(path)
  eq(legacy_ctime, os.date(h.DATE_FMT), "legacy note claims the file mtime as its created date")
  eq(legacy_mtime, os.date(h.DATE_FMT))

  maki.fs.write(path, encode_frontmatter({ "t" }, "2001-01-02", "2002-03-04") .. "body")
  local kept, bumped = stamp_dates(path)
  eq(kept, "2001-01-02", "a rewrite keeps the original ctime")
  eq(bumped, os.date(h.DATE_FMT), "a rewrite stamps today as mtime")
end)

case_tmp("format_read_union_headers_and_no_match", function(dir)
  write_mem(dir, "a.md", { "auth" }, "A body")
  write_mem(dir, "b.md", { "sessions" }, "B body")
  write_mem(dir, "c.md", { "auth", "sessions" }, "C body")

  local result, err = format_read(dir, { "auth" })
  eq(err, nil)
  assert(result:find("a%.md %(%d+ bytes%) %[auth%]"), "header shows size and tags")
  assert(result:find("c%.md %(%d+ bytes%) %[auth, sessions%]"), "match on any tag shows all tags")
  assert(not result:find("b%.md"), "non-matching file excluded")
  assert(result:find("A body") and not result:find("tags:"), "bodies included, frontmatter stripped")

  local union = format_read(dir, { "auth", "sessions" })
  assert(union:find("a%.md") and union:find("b%.md") and union:find("c%.md"), "tags select the union")

  eq(format_read(dir, { "nope" }), NO_MATCH_MSG)
end)

case_tmp("format_read_orders_matches_newest_first", function(dir)
  write_mem(dir, "old.md", { "t" }, "old body", "2001-01-02", "2001-01-02")
  write_mem(dir, "new.md", { "t" }, "new body", "2099-01-02", "2099-01-02")

  local out = format_read(dir, { "t" })
  local new_pos = out:find("new%.md")
  local old_pos = out:find("old%.md")
  assert(new_pos and old_pos and new_pos < old_pos, "newest body first, so caps drop the stale ones")
end)

case_tmp("format_read_normalizes_request_and_stem", function(dir)
  write_mem(dir, "a.md", { "auth_flow" }, "A")
  maki.fs.write(maki.fs.joinpath(dir, "notes.md"), "no frontmatter")

  assert(format_read(dir, { "Auth-Flow", "AUTH FLOW" }):find("a%.md"), "request tags normalized before matching")

  local result = format_read(dir, { "notes" })
  assert(result:find("notes%.md") and result:find("no frontmatter"), "stem pseudo-tag readable")
end)

case_tmp("format_read_invalid_tags", function(dir)
  write_mem(dir, "a.md", { "auth" }, "A")

  local result, err = format_read(dir, { "!!!", "" })
  eq(result, nil)
  assert(err:find("no valid tags") and err:find("!!!", 1, true), "all-invalid errors and names the raw values")

  local partial, perr = format_read(dir, { "auth", "!!!" })
  eq(perr, nil)
  local wpos = partial:find("warning: ignored invalid tag")
  assert(wpos and wpos < partial:find("a%.md"), "partial invalid warns before the matches")
end)

case_tmp("format_read_oversized_picks_hint_by_match_count", function(dir)
  local max = h.MAX_FILE_BYTES
  local one = maki.fs.joinpath(dir, "one")
  local many = maki.fs.joinpath(dir, "many")
  maki.fs.mkdir(one)
  maki.fs.mkdir(many)
  write_mem(one, "big.md", { "bulk" }, string.rep("x", max + 50))
  local half = math.floor(max / 2) + 100
  write_mem(many, "a.md", { "bulk" }, string.rep("a", half))
  write_mem(many, "b.md", { "bulk" }, string.rep("b", half))

  local single = format_read(one, { "bulk" })
  assert(single:find("truncated at", 1, true), "single oversized match truncated")
  assert(
    single:find(h.CAP_HINT_REWRITE, 1, true) and not single:find(h.CAP_HINT_NARROW, 1, true),
    "one match asks for a rewrite"
  )

  local concat = format_read(many, { "bulk" })
  assert(concat:find("truncated at", 1, true), "concat over the cap truncated")
  assert(
    concat:find(h.CAP_HINT_NARROW, 1, true) and not concat:find(h.CAP_HINT_REWRITE, 1, true),
    "many matches ask to narrow"
  )
end)

case("format_read_entry", function()
  local formatted = h.format_read_entry("arch.md", 42, "---\ntags:\n  - auth\n  - sessions\n---\n# Body\ntext")
  assert(formatted:find("^arch%.md %(42 bytes%) %[auth, sessions%]"), "header carries size and tags")
  assert(formatted:find("\n# Body\ntext$") and not formatted:find("%-%-%-"), "body follows, fences stripped")

  eq(
    h.format_read_entry("notes.md", 12, "just a body"),
    "notes.md (12 bytes)\n\njust a body",
    "no brackets when untagged"
  )
end)

case("validate_input", function()
  local ok_inputs = {
    { command = "list" },
    { command = "read", tags = { "auth" } },
    { command = "read", path = "a.md" },
    { command = "write", path = "a.md", content = "x" },
    { command = "write", path = "a.md", content = "x", tags = {} },
    { command = "delete", path = "a.md" },
  }
  for i, input in ipairs(ok_inputs) do
    eq(validate_input(input), nil, "ok input #" .. i .. " (" .. input.command .. ")")
  end

  local bad = {
    { { command = "find" }, "unknown command" },
    { { command = "read" }, "path.*or.*tags" },
    { { command = "read", path = "a.md", tags = { "auth" } }, "not both" },
    { { command = "read", tags = "auth" }, "must be an array" },
    { { command = "write" }, "path" },
    { { command = "write", path = "a.md" }, "content" },
    { { command = "delete" }, "path" },
  }
  for _, v in ipairs(bad) do
    local err = validate_input(v[1])
    assert(err and err:find(v[2]), "expected error matching '" .. v[2] .. "', got: " .. tostring(err))
  end
end)

case_tmp("files_with_tags_lists_every_file_once", function(dir)
  eq(#h.files_with_tags(dir), 0, "empty dir lists nothing")

  write_mem(dir, "b.md", { "gotchas", "architecture" }, "body", "2001-01-02", "2001-01-02")
  write_mem(dir, "a.md", { "architecture" }, "longer body here", "2001-01-02", "2001-01-02")

  local files = h.files_with_tags(dir)
  eq(#files, 2, "one entry per file, not per tag")
  eq(files[1].name, "a.md", "same mtime ties break by name")
  eq(files[2].name, "b.md")
  eq(files[1].size, #encode_frontmatter({ "architecture" }, "2001-01-02", "2001-01-02") + #"longer body here")
  eq(table.concat(files[2].tags, ","), "gotchas,architecture", "frontmatter tag order is kept")
end)

case_tmp("files_with_tags_sorts_by_mtime_newest_first", function(dir)
  write_mem(dir, "old.md", { "t" }, "old", "2001-01-02", "2001-01-02")
  write_mem(dir, "new.md", { "t" }, "new", "2099-01-02", "2099-01-02")
  write_mem(dir, "legacy.md", { "t" }, "legacy")

  local files = h.files_with_tags(dir)
  eq(files[1].name, "new.md")
  eq(files[2].name, "legacy.md", "a note without dates sorts on the file mtime")
  eq(files[3].name, "old.md", "stale notes sink")
end)

case("group_by_tag_sorts_by_count_then_name", function()
  local files = {
    { name = "a.md", size = 1, tags = { "zeta", "shared" } },
    { name = "b.md", size = 2, tags = { "alpha", "shared" } },
  }
  local groups = h.group_by_tag(files)
  eq(#groups, 3)
  eq(groups[1].tag, "shared", "most used tag first")
  eq(#groups[1].files, 2)
  eq(groups[1].files[1].size, 1, "a grouped row still knows its size")
  eq(groups[2].tag, "alpha", "ties broken by tag name")
  eq(groups[3].tag, "zeta")
end)

case("format_size_switches_unit_at_one_kib", function()
  eq(h.format_size(1023), "1023B")
  eq(h.format_size(1024), "1.0K")
  eq(h.format_size(1536), "1.5K")
end)

case("detail_parts_end_with_the_size_and_truncate_the_tags", function()
  local parts = h.detail_parts(1234, { "gotchas", "architecture" })
  eq(parts[1][1], "gotchas, architecture")
  eq(parts[1][2], "keybind_section", "tags wear the color the grouped view puts on its tag headers")
  eq(parts[1].elastic, true, "tags are what a narrow row truncates")
  eq(parts[2][1], " · 1.2K", "the size ends the row, so the picker lands it against the border")
  eq(parts[2][2], "dim")
  eq(parts[2].elastic, nil, "only the tags give up cells")

  local bare = h.detail_parts(12, {})
  eq(bare[1][1], "12B", "no separator without tags")
  eq(bare[2], nil)
end)

case_tmp("move_to_project_rekeys_the_note", function(dir)
  local state = maki.fs.joinpath(dir, "state")
  local src_mem = maki.fs.joinpath(dir, "src_mem")
  local target_root = maki.fs.joinpath(dir, "target_proj")
  maki.fs.mkdir(src_mem)
  write_mem(src_mem, "old.md", { "gotchas" }, "the body", "2001-01-02", "2002-03-04")

  eq(move_to_project(src_mem, "old.md", target_root, state), true)
  local content = maki.fs.read(maki.fs.joinpath(state, "projects", h.project_id(target_root), "memories", "old.md"))
  assert(content:find("the body"), "body should survive the move")
  assert(content:find("gotchas"), "frontmatter should survive the move")
  local ctime, mtime = extract_dates(parse_frontmatter(content))
  eq(ctime, "2001-01-02", "a move must not change ctime")
  eq(mtime, "2002-03-04", "a move must not change mtime")
  assert(not maki.fs.metadata(maki.fs.joinpath(src_mem, "old.md")), "source should be gone")
end)

case_tmp("move_to_project_rejects_bad_moves", function(dir)
  local state = maki.fs.joinpath(dir, "state")
  local src_mem = maki.fs.joinpath(dir, "src_mem")
  local target_root = maki.fs.joinpath(dir, "target_proj")
  maki.fs.mkdir(src_mem)
  write_mem(src_mem, "a.md", { "t" }, "body")
  write_mem(maki.fs.joinpath(src_mem), "b.md", { "t" }, "other")
  maki.fs.mkdir(maki.fs.joinpath(state, "projects", h.project_id(target_root), "memories"), { parents = true })
  maki.fs.write(maki.fs.joinpath(state, "projects", h.project_id(target_root), "memories", "b.md"), "already there")

  local _, err = move_to_project(src_mem, "b.md", target_root, state)
  assert(err and err:find("already has"), "clash with target note, got: " .. tostring(err))

  local _, err = move_to_project(src_mem, "ghost.md", target_root, state)
  assert(err and err:find("does not exist"), "missing source, got: " .. tostring(err))

  local _, err = move_to_project(src_mem, "sub/a.md", target_root, state)
  assert(err and err:find("not a memory file name"), "path target, got: " .. tostring(err))

  assert(maki.fs.metadata(maki.fs.joinpath(src_mem, "a.md")), "a failed move keeps the source")
end)

-- Two projects' memories dirs, named the way the state dir names them, so the
-- joined labels exercise the project-id stripping.
local function project_mem(state, id)
  local mem = maki.fs.joinpath(state, "projects", id, "memories")
  maki.fs.mkdir(mem, { parents = true })
  return mem
end

case_tmp("all_memory_dirs_collects_every_project", function(dir)
  local state = maki.fs.joinpath(dir, "state")
  eq(#h.all_memory_dirs(state), 0, "no projects dir yields no dirs")
  eq(#h.all_memory_dirs(nil), 0)

  local a = project_mem(state, h.project_id("/code/alpha"))
  local b = project_mem(state, h.project_id("/code/beta"))
  maki.fs.mkdir(maki.fs.joinpath(state, "projects", "empty-proj"), { parents = true })

  local dirs = h.all_memory_dirs(state)
  eq(#dirs, 2, "only projects with a memories dir")
  eq(dirs[1], a)
  eq(dirs[2], b, "sorted, so joined output is stable")
end)

case_tmp("files_with_tags_joins_dirs_with_project_labels", function(dir)
  local a = project_mem(dir, "alpha-0123456789abcdef")
  local b = project_mem(dir, "beta-0123456789abcdef")
  write_mem(a, "note.md", { "shared" }, "A body", "2001-01-02", "2001-01-02")
  write_mem(b, "note.md", { "shared" }, "B body", "2099-01-02", "2099-01-02")

  local single = h.files_with_tags(a)
  eq(single[1].label, "note.md", "one dir keeps the bare name")
  eq(single[1].dir, a)
  eq(single[1].name, "note.md")

  local joined = h.files_with_tags({ a, b })
  eq(#joined, 2)
  eq(joined[1].label, "beta/note.md", "joined labels carry the project, hash stripped")
  eq(joined[1].dir, b)
  eq(joined[2].label, "alpha/note.md", "same-named notes stay distinct")
  eq(joined[2].dir, a)
end)

case_tmp("format_list_and_read_join_across_dirs", function(dir)
  local a = project_mem(dir, "alpha-0123456789abcdef")
  local b = project_mem(dir, "beta-0123456789abcdef")
  write_mem(a, "a.md", { "auth" }, "A body")
  write_mem(b, "b.md", { "auth", "sessions" }, "B body", "2099-01-02", "2099-01-02")
  local scope = { a, b }

  local list, err = format_list(scope)
  eq(err, nil)
  assert(list:find("auth %(2%)"), "the tag group counts both projects' files")
  assert(list:find("beta/b%.md %(%d+ bytes%) 2099%-01%-02"), "joined rows carry the project prefix")
  assert(list:find("alpha/a%.md"), "and each project's files are listed")
  assert(list:find("sessions %(1%)"), "a tag from one project still groups")

  local read, rerr = format_read(scope, { "auth" })
  eq(rerr, nil)
  assert(read:find("beta/b%.md %(%d+ bytes%) %[auth, sessions%]"), "read headers carry the project prefix")
  assert(read:find("A body") and read:find("B body"), "bodies from every project join")
  local bpos = read:find("beta/b%.md")
  local apos = read:find("alpha/a%.md")
  assert(bpos and apos and bpos < apos, "newest note first across projects")
end)

case_tmp("quarantine_moves_note_into_trash_kept_readable", function(dir)
  write_mem(dir, "a.md", { "t" }, "keep me", "2001-01-02", "2001-01-02")
  local rel, err = h.quarantine(dir, "a.md")
  eq(err, nil)
  assert(rel:find("^%.trash/a%.md%.%d+$"), "lands in .trash with an epoch stamp: " .. tostring(rel))
  eq(maki.fs.metadata(maki.fs.joinpath(dir, "a.md")), nil, "note left the memories dir")
  local kept = maki.fs.read(maki.fs.joinpath(dir, rel))
  assert(kept:find("keep me", 1, true), "content survives the quarantine")
  eq(#h.files_with_tags(dir), 0, "the trash is invisible to listings")
  local _, qerr = h.quarantine(dir, "nope.md")
  assert(qerr and qerr:find("does not exist"), "missing note errors: " .. tostring(qerr))
end)

case_tmp("quarantine_never_overwrites_an_earlier_copy", function(dir)
  write_mem(dir, "a.md", { "t" }, "first", "2001-01-02", "2001-01-02")
  local first, ferr = h.quarantine(dir, "a.md", 1000)
  eq(ferr, nil)
  write_mem(dir, "a.md", { "t" }, "second", "2001-01-02", "2001-01-02")
  local second, serr = h.quarantine(dir, "a.md", 1000)
  eq(serr, nil)
  assert(first ~= second, "same-stamp deletes get distinct names")
  assert(maki.fs.read(maki.fs.joinpath(dir, first)):find("first", 1, true), "first copy intact")
  assert(maki.fs.read(maki.fs.joinpath(dir, second)):find("second", 1, true), "second copy intact")
end)

local hs = require("memory_harnesses")

local CLAUDE_NOTE = [[---
name: key-dates
description: "Lease ends 1 Apr 2027"
metadata:
  type: project
  modified: 2026-09-25T20:48:14.238Z
---

Notice must be received 60 days before the end.
]]

local CODEX_ROLLOUT = [[thread_id: 01a0
updated_at: 2026-09-29T12:32:10+00:00
cwd: %s
git_branch: main

# Optimized tool descriptions

Rollout context: tool descriptions only.
]]

local function put(path, content)
  maki.fs.mkdir(maki.fs.dirname(path), { parents = true })
  maki.fs.write(path, content)
end

-- A Claude and a Codex store under {root}, scoped to project /work/app.
local function seed_stores(root)
  local claude = maki.fs.joinpath(root, "claude")
  local codex = maki.fs.joinpath(root, "codex")
  local mem = maki.fs.joinpath(claude, "projects", hs.claude_project_key("/work/my_app"), "memory")
  put(maki.fs.joinpath(mem, "MEMORY.md"), "- [Key dates](key-dates.md)\n")
  put(maki.fs.joinpath(mem, "key-dates.md"), CLAUDE_NOTE)
  local other = maki.fs.joinpath(claude, "projects", hs.claude_project_key("/work/other"), "memory")
  put(maki.fs.joinpath(other, "elsewhere.md"), CLAUDE_NOTE)
  local rollouts = maki.fs.joinpath(codex, "memories", "rollout_summaries")
  put(
    maki.fs.joinpath(rollouts, "2026-09-29T12-10-47-FWSO-tool_descriptions.md"),
    CODEX_ROLLOUT:format("/work/my_app/sub")
  )
  put(maki.fs.joinpath(rollouts, "2026-09-30T12-10-47-AbCd-unrelated.md"), CODEX_ROLLOUT:format("/work/my_appx"))
  put(
    maki.fs.joinpath(codex, "memories", "extensions", "ad_hoc", "notes", "2026-08-31T11-52-36-no-nextest.md"),
    "Never run nextest.\n"
  )
  put(maki.fs.joinpath(codex, "memories", "MEMORY.md"), "consolidated\n")
  return { claude = claude, codex = codex }
end

local function labels_of(notes)
  local out = {}
  for _, n in ipairs(notes) do
    out[#out + 1] = n.label
  end
  table.sort(out)
  return table.concat(out, " ")
end

case("claude_project_key_folds_separators", function()
  eq(hs.claude_project_key("/Users/mcp/git/maki_working"), "-Users-mcp-git-maki-working")
  eq(hs.claude_project_key("/a/b.c"), "-a-b-c")
end)

case("split_codex_header_stops_at_first_non_header_line", function()
  local header, body = hs.split_codex_header(CODEX_ROLLOUT:format("/w"))
  eq(header.cwd, "/w")
  eq(header.updated_at, "2026-09-29T12:32:10+00:00")
  assert(body:find("^# Optimized"), "body starts after the header: " .. body)
  eq(header["Rollout context"], nil)
end)

case("claude_convert_keeps_description_and_date", function()
  local c = hs.CONVERT.claude("key-dates.md", CLAUDE_NOTE)
  eq(c.date, "2026-09-25")
  assert(c.body:find("^Lease ends 1 Apr 2027\n\nNotice"), "description leads the body: " .. c.body)
end)

case("suggest_tags_prefers_name_then_text_matches_in_usage_order", function()
  local project = { "async", "lease", "ui", "notice", "dates", "end" }
  eq(table.concat(hs.suggest_tags("key-dates.md", "Lease ends; Notice", project), ","), "dates,lease,notice")
  eq(table.concat(hs.suggest_tags("x.md", "the asynchronous lease", project), ","), "lease", "whole words only")
  eq(table.concat(hs.suggest_tags("key-dates.md", "nothing here", {}), ","), "key_dates", "stem fallback")
end)

case_tmp("list_scopes_each_store_to_the_project", function(dir)
  local roots = seed_stores(dir)
  local notes = hs.list(roots, { paths = { "/work/my_app" }, global = false })
  eq(labels_of(notes), "claude/key-dates.md codex/no-nextest.md codex/tool_descriptions.md")
  for _, n in ipairs(notes) do
    assert(n.tags and #n.tags > 0 and n.date, "every note is tagged and dated: " .. n.label)
  end
end)

case_tmp("list_global_labels_projects_by_known_basename", function(dir)
  local roots = seed_stores(dir)
  local notes = hs.list(roots, { paths = { "/work/my_app" }, known = { "/work/my_app" }, global = true })
  eq(
    labels_of(notes),
    "claude/my_app/key-dates.md claude/work-other/elsewhere.md codex/my_app/tool_descriptions.md "
      .. "codex/my_appx/unrelated.md codex/no-nextest.md"
  )
end)

case_tmp("import_writes_a_maki_note_once_and_flags_it", function(dir)
  local roots = seed_stores(dir)
  local target = maki.fs.joinpath(dir, "maki", "memories")
  local function find(label)
    for _, n in ipairs(hs.list(roots, { paths = { "/work/my_app" }, target = target })) do
      if n.label == label then
        return n
      end
    end
  end
  put(maki.fs.joinpath(target, "lease.md"), h.encode_frontmatter({ "lease" }, "2026-01-01", "2026-01-01") .. "x\n")
  local note = find("claude/key-dates.md")
  eq(note.imported, false)
  eq(table.concat(note.tags, ","), "lease", "rows suggest the target's own tags")
  local path, err = hs.import(note, target, { "Key Dates", "lease" })
  eq(err, nil)
  local content = maki.fs.read(path)
  local tags, warn, mtime = tags_for_file(path, content)
  eq(warn, nil)
  eq(table.concat(tags, ","), "key_dates,lease", "given tags are normalized")
  eq(mtime, "2026-09-25")
  local source = maki.fs.read(note.path)
  eq(source, CLAUDE_NOTE, "the source note is untouched")
  eq(find("claude/key-dates.md").imported, true)
  local _, again = hs.import(note, target)
  assert(again and again:find("already has"), "a second import refuses: " .. tostring(again))

  local rollout = find("codex/tool_descriptions.md")
  local rpath = hs.import(rollout, target)
  local fm, body = parse_frontmatter(maki.fs.read(rpath))
  eq(table.concat(fm.tags, ","), "tool_descriptions", "no project tag matches: the stem")
  assert(body:find("^# Optimized"), "the codex header is dropped: " .. body)
end)

if #failures > 0 then
  error(#failures .. " case(s) failed:\n\n" .. table.concat(failures, "\n\n"))
end

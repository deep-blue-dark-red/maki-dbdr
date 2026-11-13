-- The /workflows screen: the registry with version, agentless badge, success
-- rate, and last-run age; a detail view per workflow; and hand-offs that
-- compose a chat prompt (run, create) so every execution still passes the
-- normal permission flow. init.lua loads this file with the tool, so the
-- command cannot exist without it.

local TextInput = require("maki.text_input")
local ListPicker = require("maki.list_picker")
local lib = require("workflow_lib")

local TITLE = " Workflows "
local DETAIL_TITLE = " Workflow "
local FILTER_PREFIX = "❯ "
local TICK_MS = 1000
local AGENTLESS_ICON = "✓ "
local AGENT_ICON = "● "
local RUNNING_ICON = "· "
local DETAIL_RUNS = 10
local DETAIL_README_LINES = 8
local NO_MATCHES_HINT = "  No matches"
local RUN_PROMPT_FMT = 'Run the workflow "%s" with the workflow tool (action="run"), input: %s. Report the outcome.'
local NEW_PROMPT_PREFIX =
  "Create a new workflow with the workflow tool: scaffold, write scripts/workflow.py and cases, test until green."
local NEW_PROMPT_HINT = "\nName and purpose: "
local EDITOR_FALLBACK = "vi"
local STATUS_ICONS = {
  ok = { "✓ ", "success" },
  expect_failed = { "✗ ", "error" },
  invalid_output = { "✗ ", "error" },
  error = { "✗ ", "error" },
  timeout = { "⏱ ", "error" },
  cancelled = { "· ", "dim" },
}
local FOOTER_LIST = {
  { "Enter", "details" },
  { "Ctrl+R", "run" },
  { "Ctrl+N", "new" },
  { "Ctrl+E", "folder" },
  { "Esc", "close" },
}
local FOOTER_DETAIL = { { "Ctrl+R", "run" }, { "Ctrl+E", "folder" }, { "Esc", "back" } }

local board = nil

local function dispw(s)
  return utf8.len(s) or #s
end

-- Rows carry what a scan plus a records tail can tell; the two reads are one
-- round-trip the recv loop can afford per tick.
local function row_of(entry)
  local m = lib.metrics(lib.read_records(entry.dir))
  local mf = entry.manifest
  local right = "no runs"
  if m.runs > 0 then
    right = string.format("v%d · %d%% · %s", mf.version, m.rate, lib.age_label(m.last.ts, os.time()))
  end
  return { name = mf.name, dir = entry.dir, manifest = mf, metrics = m, right = right }
end

local function refresh()
  local this_board = board
  local entries, err = lib.scan()
  if board ~= this_board then
    return
  end
  if err then
    maki.ui.flash(err)
    return
  end
  this_board.entries = entries
  this_board.rows = {}
  for _, e in ipairs(entries) do
    this_board.rows[#this_board.rows + 1] = row_of(e)
  end
end

local function rebuild()
  local words = ListPicker.split_words(board.input:value())
  local kept, sel = {}, nil
  for _, row in ipairs(board.rows or {}) do
    local hay = (row.name .. " " .. row.manifest.description):lower()
    local matched = true
    for _, w in ipairs(words) do
      if not hay:find(w, 1, true) then
        matched = false
        break
      end
    end
    if matched then
      if board.sel_name and row.name == board.sel_name then
        sel = #kept + 1
      end
      kept[#kept + 1] = row
    end
  end
  board.filtered = kept
  board.sel = sel or math.min(board.sel or 1, math.max(#kept, 1))
  board.sel_name = kept[board.sel] and kept[board.sel].name or nil
end

local function render_list()
  local lines = {}
  local inner = board.width - 4
  local reserved = ListPicker.render_header(board.win, lines, board.input, FILTER_PREFIX, inner)
  local cursor_line = reserved
  for i, row in ipairs(board.filtered) do
    local mf = row.manifest
    local selected = i == board.sel
    local base = selected and "selected" or "item"
    local icon = mf.agentless and AGENTLESS_ICON or AGENT_ICON
    local icon_style = mf.agentless and "success" or "accent"
    if selected then
      icon_style = "selected"
    end
    local line = { { "  ", base }, { icon, icon_style } }
    for _, span in
      ipairs(
        ListPicker.highlight_spans(
          row.name,
          ListPicker.split_words(board.input:value()),
          base,
          selected and "match_selected" or "match"
        )
      )
    do
      line[#line + 1] = span
    end
    local used = 2 + dispw(icon) + dispw(row.name)
    local gap = board.width - used - dispw(row.right)
    if gap > 1 then
      line[#line + 1] = { string.rep(" ", gap), base }
      line[#line + 1] = { row.right, selected and "selected" or "dim" }
    else
      local trail = board.width - used
      if trail > 0 then
        line[#line + 1] = { string.rep(" ", trail), base }
      end
    end
    lines[#lines + 1] = line
    if selected then
      cursor_line = #lines
    end
    if mf.description ~= "" then
      local desc = "    " .. mf.description
      local desc_line = { { desc, "dim" } }
      local trail = board.width - dispw(desc)
      if trail > 0 then
        desc_line[#desc_line + 1] = { string.rep(" ", trail), base }
      end
      lines[#lines + 1] = desc_line
    end
  end
  if #board.filtered == 0 then
    lines[#lines + 1] = { { NO_MATCHES_HINT, "dim" } }
  end
  board.buf:set_lines(lines)
  board.win:set_cursor(cursor_line)
end

local function render_detail()
  local row = board.detail
  local mf = row.manifest
  local m = row.metrics
  local lines = {
    {
      { string.format("%s  v%d", mf.name, mf.version), "accent" },
      { " " .. (mf.agentless and "agentless" or "agent in the loop"), mf.agentless and "success" or "dim" },
    },
    { { mf.description, "item_desc" } },
    {
      {
        string.format(
          "timeout %ds · %d runs · %d%% ok",
          mf.timeout_secs or lib.DEFAULT_TIMEOUT_SECS,
          m.runs,
          m.rate or 0
        ),
        "dim",
      },
    },
    { { "README", "keybind_section" } },
  }
  local readme = maki.fs.read(maki.fs.joinpath(row.dir, "README.md"))
  local shown = 0
  if readme then
    for line in readme:gmatch("[^\n]+") do
      if shown >= DETAIL_README_LINES then
        break
      end
      if line ~= "" then
        shown = shown + 1
        lines[#lines + 1] = { { "  " .. line, "item" } }
      end
    end
  end
  local records = lib.read_records(row.dir)
  if #records > 0 then
    lines[#lines + 1] = { { "recent runs", "keybind_section" } }
    local now = os.time()
    local from = math.max(#records - DETAIL_RUNS + 1, 1)
    for i = #records, from, -1 do
      local r = records[i]
      local icon = STATUS_ICONS[r.status] or { RUNNING_ICON, "dim" }
      lines[#lines + 1] = {
        { "  ", "item" },
        { icon[1], icon[2] },
        {
          string.format(
            "%s  v%d  %d.%ds  %d subtask  %s",
            os.date("%m-%d %H:%M", r.ts),
            r.version,
            (r.duration_ms or 0) // 1000,
            ((r.duration_ms or 0) % 1000) // 100,
            r.subtask_calls or 0,
            lib.age_label(r.ts, now)
          ),
          r.status == lib.STATUS_OK and "item" or "error",
        },
      }
    end
  end
  board.buf:set_lines(lines)
  board.win:set_cursor(1)
end

local function render()
  if board.mode == "detail" then
    render_detail()
  else
    render_list()
  end
end

local function set_mode(mode)
  board.mode = mode
  if mode == "detail" then
    board.win:set_config({ title = DETAIL_TITLE, footer = FOOTER_DETAIL })
  else
    board.win:set_config({ title = TITLE, footer = FOOTER_LIST })
  end
  render()
end

-- The only exit. Unless the user committed, close the window.
local function finish()
  if not board then
    return
  end
  local closing = board
  board = nil
  closing.win:close()
end

local function selected_row()
  return board.filtered and board.filtered[board.sel] or nil
end

-- Runs go through the chat: the composed prompt makes the agent call the
-- workflow tool, so permissions and the transcript stay honest. A filter that
-- parses as JSON rides along as the input.
local function compose_run(row)
  local text = board.input:value():gsub("^%s+", ""):gsub("%s+$", "")
  local input = {}
  if text ~= "" then
    local decoded, err = maki.json.decode(text)
    if type(decoded) == "table" then
      input = decoded
    elseif err then
      maki.ui.flash("filter is not JSON; running with input {}")
    end
  end
  return string.format(RUN_PROMPT_FMT, row.name, maki.json.encode(input))
end

local function hand_off(prompt)
  local _, err = maki.session.prompt(prompt)
  finish()
  if err then
    maki.ui.flash(err)
  end
end

local function open_folder(dir)
  local editor = maki.uv.os_getenv("EDITOR") or EDITOR_FALLBACK
  local id = maki.fn.jobstart(editor .. " " .. dir)
  if not id then
    maki.ui.flash("cannot start " .. editor)
  end
end

local function handle_key(key)
  local row = board.mode == "detail" and board.detail or selected_row()
  if key == "<C-c>" then
    finish()
  elseif key == "<C-r>" then
    if row then
      hand_off(compose_run(row))
    end
  elseif key == "<C-e>" then
    if row then
      open_folder(row.dir)
    end
  elseif key == "<C-n>" then
    local hint = board.input:value():gsub("^%s+", ""):gsub("%s+$", "")
    hand_off(NEW_PROMPT_PREFIX .. (hint ~= "" and (NEW_PROMPT_HINT .. hint) or ""))
  elseif key == "<Esc>" then
    if board.mode == "detail" then
      set_mode("list")
    elseif board.input:is_empty() then
      finish()
    else
      board.input:clear()
      rebuild()
      render()
    end
  elseif key == "<Up>" then
    if board.mode == "list" then
      board.sel = board.sel == 1 and #board.filtered or board.sel - 1
      board.sel_name = board.filtered[board.sel] and board.filtered[board.sel].name
      render()
    end
  elseif key == "<Down>" then
    if board.mode == "list" then
      board.sel = board.sel == #board.filtered and 1 or board.sel + 1
      board.sel_name = board.filtered[board.sel] and board.filtered[board.sel].name
      render()
    end
  elseif key == "<PageUp>" or key == "<PageDown>" then
    if board.mode == "list" then
      local page = math.max(board.height - 4, 1)
      local delta = key == "<PageUp>" and -page or page
      board.sel = ((board.sel - 1 + delta) % #board.filtered) + 1
      board.sel_name = board.filtered[board.sel] and board.filtered[board.sel].name
      render()
    end
  elseif key == "<CR>" then
    if board.mode == "list" then
      local picked = selected_row()
      if picked then
        board.detail = picked
        set_mode("detail")
      end
    end
  elseif board.mode == "list" and board.input:handle_key(key) ~= "ignored" then
    rebuild()
    render()
  end
end

local function open()
  if board then
    return
  end
  local buf = maki.ui.buf()
  local win = maki.ui.open_win(buf, {
    title = TITLE,
    width = "70%",
    height = "70%",
    border = "rounded",
    focus = true,
    footer = FOOTER_LIST,
  })
  board = {
    win = win,
    buf = buf,
    width = win.width,
    height = win.height,
    input = TextInput.new(),
    mode = "list",
    entries = {},
    rows = {},
    filtered = {},
    sel = 1,
    sel_name = nil,
    detail = nil,
  }
  refresh()
  rebuild()
  render()

  while board do
    local ev = board.win:recv(TICK_MS)
    if not ev or ev.type == "close" then
      finish()
    elseif ev.type == "timeout" then
      -- The registry lives on disk, so a cheap rescan keeps the list honest
      -- while it is on screen; the detail view is a snapshot.
      if board.mode == "list" then
        refresh()
        rebuild()
        render()
      end
    elseif ev.type == "key" then
      handle_key(ev.key)
    elseif ev.type == "paste" then
      if board.mode == "list" then
        board.input:insert_text(ev.text)
        rebuild()
        render()
      end
    elseif ev.type == "resize" then
      board.width = ev.width
      board.height = ev.height
      render()
    end
  end
end

maki.api.register_command({
  name = "/workflows",
  description = "Browse the workflow registry (run, inspect, create)",
  handler = open,
})

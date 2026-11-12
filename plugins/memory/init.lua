local ToolView = require("maki.tool_view")
local helpers = require("memory_helpers")
local harnesses = require("memory_harnesses")
local DirPicker = require("maki.dir_picker")
local ListPicker = require("maki.list_picker")
local shorten_path = require("maki.shorten_path")
local TextInput = require("maki.text_input")
local Toast = require("maki.toast")

local WRITE_TOOLS = { "write", "edit", "multiedit", "edit_lines", "insert_lines", "ast_grep_replace", "create_plugin" }
local VIEW_PREF_FILE = "picker_view"
local GLOBAL_PREF_FILE = "global"
local IMPORTED_MARK = "imported · "
local IMPORT_KEY = "<M-i>"
local TAG_PROMPT = "tags: "
local TAG_WORD = "[^,]+"
local SHOWN_PROJECT_TAGS = 12
local TAG_PROMPT_HEIGHT = 4

local opts = maki.api.register_options({
  global = {
    default = false,
    desc = "Join every project's memories in the memory tool and the /memory picker.",
  },
})

-- A toast and not a flash, because this feedback has to stay readable while
-- the picker is still covering the screen. Kept local on purpose: claiming the
-- global `maki.notify` slot here would put a "memory" toast in front of every
-- other plugin's notices too.
local function notify(msg)
  Toast.show(msg, { title = "memory" })
end

local function project_root()
  local cwd = maki.uv.cwd()
  return maki.fs.root(cwd, ".git") or cwd, cwd
end

local function memories_path_suffix()
  return "projects/" .. helpers.project_id(project_root()) .. "/memories"
end

local function legacy_dir_if_exists(suffix)
  local legacy = maki.env.legacy_dir()
  if not legacy then
    return nil
  end
  local dir = maki.fs.joinpath(legacy, suffix)
  local meta = maki.fs.metadata(dir)
  if meta and meta.is_dir then
    return dir
  end
end

-- A preference, not project data, so like the picker view it lives with maki's
-- other state. Absent file falls back to the plugins.memory.global default.
local function pref_path(name)
  local state = maki.env.state_dir()
  return state and maki.fs.joinpath(state, "memory", name)
end

local function global_on()
  local path = pref_path(GLOBAL_PREF_FILE)
  local saved = path and maki.fs.read(path)
  if saved == "on" then
    return true
  end
  if saved == "off" then
    return false
  end
  return opts.global == true
end

local function set_global(on)
  local path = pref_path(GLOBAL_PREF_FILE)
  if not path then
    return
  end
  local _, err = maki.fs.mkdir(maki.fs.dirname(path), { parents = true })
  if not err then
    _, err = maki.fs.write(path, on and "on" or "off")
  end
  if err then
    maki.log.warn("memory: cannot save the global preference to " .. path .. ": " .. tostring(err))
  end
end

-- Notes live outside cwd, where file-write tools normally prompt; pre-allow
-- them here so the agent can edit notes directly. Reads may come from the
-- legacy dir while writes go to the state dir, so cover both. Global memory
-- pre-allows the other projects' memories too, as of this load: the popup
-- toggle persists, and the rules catch up on the next start.
local function register_write_rules()
  local suffix = memories_path_suffix()
  local dirs = { legacy_dir_if_exists(suffix) }
  local state = maki.env.state_dir()
  if state then
    dirs[#dirs + 1] = maki.fs.joinpath(state, suffix)
    if global_on() then
      for _, d in ipairs(helpers.all_memory_dirs(state)) do
        dirs[#dirs + 1] = d
      end
    end
  end
  for _, dir in ipairs(dirs) do
    for _, tool in ipairs(WRITE_TOOLS) do
      -- The edit sub-tools are opt-in, and a rule naming an unregistered tool
      -- is dropped with a warning. Ask first, or a default config logs that
      -- warning at every startup.
      if maki.api.get_tool(tool) then
        maki.api.register_permission_rule({ tool = tool, scope = dir .. "/**" })
      end
    end
  end
end
register_write_rules()

local function resolve_dir(check_legacy)
  local suffix = memories_path_suffix()
  if check_legacy then
    local dir = legacy_dir_if_exists(suffix)
    if dir then
      return dir
    end
  end
  local state = maki.env.state_dir()
  if not state then
    return nil, "cannot resolve state dir"
  end
  return maki.fs.joinpath(state, suffix)
end

-- The dirs list/read join: this project's memories alone, or every project's
-- when global memory is on. The current dir joins even when it does not exist
-- on disk yet, so a fresh project still sees the join.
local function scope_dirs(dir)
  if not global_on() then
    return { dir }
  end
  local dirs = {}
  for _, d in ipairs(helpers.all_memory_dirs(maki.env.state_dir())) do
    if d ~= dir then
      dirs[#dirs + 1] = d
    end
  end
  dirs[#dirs + 1] = dir
  return dirs
end

maki.api.register_prompt_hint({
  prompt = "system",
  slot = "after_instructions",
  content = function()
    local dir = resolve_dir(true)
    if not dir then
      return nil
    end
    local tag_line = helpers.format_tag_line(scope_dirs(dir), helpers.MAX_TAGS)
    if not tag_line then
      return nil
    end
    return "\n\nMemory tags (memory tool, `read tags=[...]`): " .. tag_line .. "\n"
  end,
})

maki.api.register_prompt_hint({
  slot = "tool_usage",
  content = "- Proactively save non-obvious project gotchas and architecture decisions to **memory**.",
})

local function render_content(content, path, ctx)
  local buf = maki.ui.buf()
  local tol = ctx:tool_output_lines()
  local view = ToolView.new(buf, {
    max_lines = (tol and tol.other) or 20,
    keep = "head",
  })
  buf:on("click", function()
    view:toggle()
  end)

  local ext = path:match("%.([^%.]+)$") or "md"
  if not view:set_highlight(content, ext) then
    view:append_text(content)
  end
  view:finish()
  return buf
end

local function cmd_read(path, dir, ctx)
  local file_path, err = helpers.safe_resolve(dir, path)
  if not file_path then
    return nil, err
  end
  local content, err = maki.fs.read(file_path)
  if not content then
    return nil, "read error: " .. err
  end
  local formatted =
    helpers.cap_read_output(helpers.format_read_entry(path, #content, content), helpers.CAP_HINT_REWRITE)
  return {
    llm_output = formatted,
    body = render_content(formatted, path, ctx),
  }
end

local function cmd_write(path, content, tags, dir, ctx)
  local file_path, err = helpers.safe_resolve(dir, path)
  if not file_path then
    return nil, err
  end

  local size_err = helpers.validate_write_size(content)
  if size_err then
    return nil, size_err
  end
  local normalized, tag_err, note = helpers.validate_write_tags(tags or {})
  if tag_err then
    return nil, tag_err
  end
  local ctime, mtime = helpers.stamp_dates(file_path)
  local full = helpers.encode_frontmatter(normalized, ctime, mtime) .. content
  maki.fs.mkdir(dir, { parents = true })
  local ok, write_err = maki.fs.write(file_path, full)
  if not ok then
    return nil, "write error: " .. tostring(write_err)
  end
  return {
    llm_output = "wrote "
      .. path
      .. " (tags: "
      .. (#normalized > 0 and table.concat(normalized, ", ") or "none")
      .. ")"
      .. (note and ("; " .. note) or ""),
    body = render_content(content, path, ctx),
  }
end

local function cmd_delete(path, dir)
  local trash, err = helpers.quarantine(dir, path)
  if not trash then
    return nil, err
  end
  return "deleted " .. path .. " (recoverable from " .. trash .. ")"
end

local function with_dir(res, dir, scope)
  local prefix = "dir: " .. dir
  if scope and #scope > 1 then
    prefix = prefix .. " (global memory on: joined across " .. #scope .. " projects; write/delete by path stay here)"
  end
  prefix = prefix .. "\n\n"
  if type(res) == "string" then
    return prefix .. res
  end
  res.llm_output = prefix .. res.llm_output
  return res
end

maki.api.register_tool({
  name = "memory",
  description = "Save and retrieve concise project facts across sessions. Reuse relevant tags from the system prompt. "
    .. "Update or delete stale facts. list/read return the notes directory; "
    .. "use edit on <dir>/<path> for targeted updates. With global memory on, "
    .. "list and read-by-tags join every project's notes (prefixed <project>/); "
    .. "path-based read/write/delete stay in the current project.",

  schema = {
    type = "object",
    properties = {
      command = {
        type = "string",
        enum = { "list", "read", "write", "delete" },
        description = "Action name only: list, read, write, or delete. Pass arguments in separate fields. "
          .. "list: optional tags, returns index. read: tags (all matching bodies) or path (one file); tags win. "
          .. "write: path and content, optional tags, creates or overwrites. delete: path.",
        required = true,
      },
      path = {
        type = "string",
        description = "Relative path, e.g. 'architecture.md'.",
      },
      content = { type = "string", description = "Body for write (frontmatter added automatically)." },
      tags = {
        type = "array",
        items = { type = "string" },
        description = "snake_case tags. Filter for list/read; assigned on write (defaults to filename stem).",
      },
    },
  },

  header = function(input)
    local parts = { input.command or "" }
    if input.path then
      parts[#parts + 1] = input.path
    elseif input.tags then
      parts[#parts + 1] = table.concat(input.tags, ",")
    end
    return table.concat(parts, " ")
  end,

  restore = function(input, output, _is_error, ctx)
    local content = (input.command == "write" and input.content) or output
    return render_content(content, input.path or "memory.md", ctx)
  end,

  handler = function(input, ctx)
    if type(input.tags) == "string" then
      input.tags = { input.tags }
    end
    local verr = helpers.validate_input(input)
    if verr then
      return { llm_output = "error: " .. verr, is_error = true }
    end
    local cmd = input.command
    local dir, dir_err = resolve_dir(cmd == "list" or cmd == "read")
    if not dir then
      return { llm_output = "error: " .. dir_err, is_error = true }
    end

    local result, err
    local scope = scope_dirs(dir)
    if cmd == "list" then
      result, err = helpers.format_list(scope, input.tags)
    elseif cmd == "read" then
      if input.tags and #input.tags > 0 then
        result, err = helpers.format_read(scope, input.tags)
      else
        result, err = cmd_read(input.path, dir, ctx)
      end
    elseif cmd == "write" then
      result, err = cmd_write(input.path, input.content, input.tags, dir, ctx)
    elseif cmd == "delete" then
      result, err = cmd_delete(input.path, dir)
    end
    if err then
      return { llm_output = "error: " .. err, is_error = true }
    end
    if cmd == "list" or cmd == "read" then
      return with_dir(result, dir, scope)
    end
    return result
  end,
})

-- Foreign rows wear their harness color and say when this project already
-- holds an import of them.
local function foreign_style(f)
  return f.harness and { fg = harnesses.HARNESSES[f.harness].color } or nil
end

local function with_mark(f, detail)
  if f.imported then
    table.insert(detail, 1, { IMPORTED_MARK, "dim" })
  end
  return detail
end

local function row(f, detail, section, section_detail)
  return {
    label = f.label or f.name,
    detail = with_mark(f, detail),
    style = foreign_style(f),
    section = section,
    section_detail = section_detail,
    name = f.name,
    dir = f.dir,
    path = maki.fs.joinpath(f.dir, f.name),
    foreign = f.harness and f or nil,
  }
end

local function flat_rows(files)
  local items = {}
  for i, f in ipairs(files) do
    items[i] = row(f, helpers.detail_parts(f.size, f.tags))
  end
  return items
end

-- No tags on the row: the section header names the tag, and the tint shows
-- which other sections hold the same file.
local function grouped_rows(files)
  local items = {}
  for _, g in ipairs(helpers.group_by_tag(files)) do
    for _, f in ipairs(g.files) do
      items[#items + 1] = row(f, { { helpers.format_size(f.size), "dim" } }, g.tag, "(" .. #g.files .. ")")
    end
  end
  return items
end

local VIEWS = {
  { id = "flat", rows = flat_rows },
  { id = "grouped", rows = grouped_rows },
}

-- Remembered across runs, so /memory opens the way you left it.
local function view_pref_path()
  return pref_path(VIEW_PREF_FILE)
end

local function load_view()
  local path = view_pref_path()
  local saved = path and maki.fs.read(path)
  for i, v in ipairs(VIEWS) do
    if v.id == saved then
      return i
    end
  end
  return 1
end

local function save_view(view)
  local path = view_pref_path()
  if not path then
    return
  end
  local _, err = maki.fs.mkdir(maki.fs.dirname(path), { parents = true })
  if not err then
    _, err = maki.fs.write(path, VIEWS[view].id)
  end
  if err then
    maki.log.warn("memory: cannot save the picker view to " .. path .. ": " .. tostring(err))
  end
end

-- The folders the move picker offers first: the project roots maki
-- remembers, minus the one being moved from.
local function known_folders(origin_id)
  local folders = {}
  local state = maki.env.state_dir()
  if state then
    for _, k in ipairs(helpers.known_projects(state)) do
      if k.id ~= origin_id then
        folders[#folders + 1] = { path = k.path }
      end
    end
  end
  return folders
end

-- The other harnesses' notes for the picker, scoped like maki's own.
local function foreign_files(global, target)
  local root, cwd = project_root()
  local state = maki.env.state_dir()
  local known = { root }
  for _, k in ipairs(state and helpers.known_projects(state) or {}) do
    known[#known + 1] = k.path
  end
  return harnesses.list(harnesses.roots(), { paths = { root, cwd }, known = known, global = global, target = target })
end

-- The suggested tags, editable before the import, under the target project's
-- own most-used tags, comma-separated. Nil when cancelled; an emptied line
-- keeps the suggestion.
local function prompt_tags(item, target_dir)
  local project_tags = harnesses.project_tags(target_dir)
  local input = TextInput.new()
  input:insert_text(table.concat(harnesses.suggest_for(item.foreign, project_tags), ", "))
  local hint = #project_tags == 0 and "the target project has no tags yet"
    or "project tags: " .. table.concat(project_tags, ", ", 1, math.min(#project_tags, SHOWN_PROJECT_TAGS))
  local buf = maki.ui.buf()
  local win = maki.ui.open_win(buf, {
    title = " Import " .. item.label .. " ",
    footer = { { "Enter", "import" }, { "Esc", "cancel" } },
    height = TAG_PROMPT_HEIGHT,
  })
  local width = win.width
  local function draw()
    local lines = input:render(TAG_PROMPT, #TAG_PROMPT, width).lines
    lines[#lines + 1] = { { hint, "dim" } }
    buf:set_lines(lines)
  end
  draw()
  local ok, tags = pcall(function()
    while true do
      local ev = win:recv()
      if ev == nil or ev.type == "close" then
        return nil
      elseif ev.type == "resize" then
        width = ev.width
        draw()
      elseif ev.type == "key" then
        if ev.key == "<Esc>" or ev.key == "<C-c>" then
          return nil
        elseif ev.key == "<CR>" then
          local words = {}
          for w in input:value():gmatch(TAG_WORD) do
            words[#words + 1] = w
          end
          return words
        elseif input:handle_key(ev.key) ~= TextInput.Result.IGNORED then
          draw()
        end
      end
    end
  end)
  win:close()
  if not ok then
    error(tags, 0)
  end
  return tags
end

local function import_note(item, target_dir, target_name)
  local tags = prompt_tags(item, target_dir)
  if not tags then
    return
  end
  local _, err = harnesses.import(item.foreign, target_dir, tags)
  if err then
    notify("Import failed: " .. tostring(err))
  else
    notify("Imported " .. item.label .. " -> " .. target_name)
  end
end

maki.api.register_command({
  name = "/memory",
  description = "View, edit, move, and delete memory files; import Claude Code and Codex memories (G toggles global memory)",
  handler = function()
    local dir = resolve_dir(true)
    if not dir then
      maki.ui.flash("Cannot resolve memory directory")
      return
    end

    local view = load_view()
    local global = global_on()
    local picker_win
    local function title()
      return global and " Memory Files (all projects) " or " Memory Files "
    end
    -- The only place rows are built, so the two views can never disagree about
    -- what is on disk.
    local function build()
      local files, warnings = helpers.files_with_tags(global and scope_dirs(dir) or { dir })
      if #warnings > 0 then
        notify(#warnings .. " unreadable memory file(s)")
      end
      for _, f in ipairs(foreign_files(global, dir)) do
        files[#files + 1] = f
      end
      table.sort(files, helpers.by_recency)
      return VIEWS[view].rows(files)
    end

    local items = build()
    if #items == 0 then
      maki.ui.flash("No memories yet")
      return
    end
    local last_cursor = 1
    while true do
      local event = ListPicker.open(items, {
        title = title(),
        cursor = last_cursor,
        key = function(item)
          return item.label
        end,
        submit_keys = { "<C-o>" },
        -- C-m is Enter on terminals without the kitty keyboard protocol; M-m works everywhere.
        action_keys = { "<C-m>", "<M-m>", IMPORT_KEY },
        on_open = function(win)
          picker_win = win
        end,
        live_keys = {
          ["<Tab>"] = function()
            view = view % #VIEWS + 1
            save_view(view)
            return build()
          end,
          -- Uppercase so a lowercase g still feeds the filter.
          ["G"] = function()
            global = not global
            set_global(global)
            if picker_win then
              picker_win:set_config({ title = title() })
            end
            return build()
          end,
        },
        footer = {
          { "Enter", "open" },
          { "Ctrl+O", "edit" },
          { "Alt+M", "move" },
          { "Alt+I", "import" },
          { "Ctrl+D", "delete" },
          { "Tab", "switch view" },
          { "G", "global memory" },
        },
      })

      if event.type == "close" then
        break
      end

      last_cursor = event.index
      if event.type == "choice" then
        if maki.ui.open_editor(event.item.path) == 0 then
          items = build()
        end
      elseif event.type == "delete" and event.item.foreign then
        notify(event.item.foreign.harness .. " owns " .. event.item.label .. "; delete it there")
      elseif event.type == "delete" then
        local ok, err = maki.fs.rm(event.item.path)
        if ok then
          notify("Deleted " .. event.item.label)
          items = build()
          if #items == 0 then
            break
          end
        else
          notify("Delete failed: " .. tostring(err))
        end
      elseif event.type == "key" and event.key == IMPORT_KEY then
        local item = event.item
        if item and item.foreign then
          import_note(item, resolve_dir(false), "this project")
          items = build()
        elseif item then
          notify(item.label .. " is already a maki memory")
        end
      elseif event.type == "key" and (event.key == "<C-m>" or event.key == "<M-m>") then
        local item = event.item
        if item and item.foreign then
          local target = DirPicker.open({
            title = " Import " .. item.label .. " to project ",
            folders = known_folders(nil),
            folder_label = "maki projects",
          })
          if target then
            import_note(item, helpers.memories_dir_for(maki.env.state_dir(), target), shorten_path(target))
          end
        elseif item then
          local origin_id = maki.fs.basename(maki.fs.dirname(item.dir))
          local target = DirPicker.open({
            title = " Move " .. item.label .. " to project ",
            folders = known_folders(origin_id),
            folder_label = "maki projects",
          })
          if target then
            local ok, err = helpers.move_to_project(item.dir, item.name, target, maki.env.state_dir())
            if ok then
              notify("Moved " .. item.label .. " -> " .. shorten_path(target))
            else
              notify("Move failed: " .. tostring(err))
            end
          end
        end
        items = build()
      else
        break
      end
    end
  end,
})

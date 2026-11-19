+++
title = "Tools"
weight = 4
[extra]
group = "Reference"
+++

# Tools

Maki ships with 29 built-in tools in this reference (28 on by default, 1 opt-in via plugin options). Tools marked **opt-in** are off until you enable them under `plugins` in [Configuration](/docs/configuration/).

## File Operations

### `bash` {#bash}

Execute a non-interactive bash command. Runs in <cwd> by default; set workdir instead of cd. Join dependent commands with &&. Use tail=N instead of piping to tail, so live output is kept. Output is capped at 2000 lines or 50KB by default. Do not use shell output to talk to the user.
Output above 398B is compressed before it reaches you, and only when that cuts at least a fifth of it: `line [xN]` stands for N lines that differed only in volatile values (clock timestamps, uuids, epoch values, temp paths); a run of uniform JSON objects becomes a `<rec cols>` header and TSV rows; a random-looking run of 160+ chars (base64/hex bodies, keys, tokens) becomes `[masked n=<len>]`; spans repeated across lines (a shared path or log prefix) move into a lead legend referenced as `<n>`. Paths, identifiers, digests, versions, error codes, counters and code-looking lines (indented, or ending `;`/`{`/`}`) stay verbatim.

| Parameter | Type | Required | Default | Description |
|-----------|------|----------|---------|-------------|
| `command` | string | yes |  | The bash command to execute |
| `description` | string | no |  | Short description (3-5 words) of what the command does |
| `tail` | integer | no |  | Return only the last N lines |
| `timeout` | integer | no | 120 | Timeout in seconds |
| `workdir` | string | no | cwd | Working directory |

### `list` {#list}

List one directory: names sorted alphabetically, directories first with a trailing /. Hides AGENTS.md, CLAUDE.md, and COPILOT.md.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `path` | string | yes | Absolute path to the directory |

### `read` {#read}

Read a file range with 1-based line numbers: path, offset (first line), and limit (line count; 0 reads to EOF, capped at 2000 lines by default). Absolute, relative, and ~/ paths are accepted; draft:<path> reads a draft you fenced earlier. Follow truncation hints to continue.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `limit` | integer | yes | Max number of lines to read. Use 0 to read until end of file (capped at 2000 lines). |
| `offset` | integer | yes | Line number to start from (1-indexed). Use 1 for the first line. |
| `path` | string | yes | File path: absolute, relative, or ~/ |

### `write` {#write}

Create a new file with content; creates parent directories. Overwrites an existing file unless append=true. Omit content to write the draft you fenced with this path earlier (```lang <path>).

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `append` | boolean | no | Add content to the end of the file instead of replacing it |
| `content` | string | no | Complete content for a new file; when append=true, only the text to add. Omit to use the draft fenced with this path |
| `path` | string | yes | Absolute path to the file |

### `edit` {#edit}

Replace exact text in an existing file. Copy old_string from read output without line numbers, preserving whitespace, with enough context to match once; replace_all=true replaces every occurrence. An empty new_string deletes. If matching fails, re-read the target range and retry once. A draft:<path> edits a draft you fenced earlier, before it is written.

| Parameter | Type | Required | Default | Description |
|-----------|------|----------|---------|-------------|
| `new_string` | string | yes |  | Replacement string |
| `old_string` | string | yes |  | Exact string to find (must match uniquely unless replace_all is true) |
| `path` | string | yes |  | Absolute path to the file |
| `replace_all` | boolean | no | false | Replace all occurrences |

### `multiedit` {#multiedit}

Apply several exact-text edits to one file atomically: they run in order, each against the previous result, and if any fails nothing is written. Copy each old_string from read output without line numbers, preserving whitespace; each must match once unless replace_all=true. On failure, re-read the target range and retry once.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `edits` | array | yes | Array of edit operations to apply sequentially |
| `path` | string | yes | Absolute path to the file |

### `edit_lines` {#edit_lines}

Replace the inclusive 1-based range start..end with new_string; an empty string deletes it. Line numbers must be current: earlier edits shift them. Prefer edit for exact-text changes. Do not call through batch.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `end` | integer | yes | Last line, inclusive |
| `new_string` | string | yes | Replacement text |
| `path` | string | yes | Absolute path to the file |
| `start` | integer | yes | First line (1-indexed) |

### `insert_lines` <span class="badge badge-optin">opt-in</span> {#insert_lines}

Insert `new_string` after line `line`, or at the top with 0. Only include new lines, never lines already in the file. Do not use with the batch tool.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `line` | integer | yes | Line number to insert after (1-indexed). Use 0 to insert at the top. |
| `new_string` | string | yes | Text to insert |
| `path` | string | yes | Absolute path to the file |

### `glob` {#glob}

Find files by name or path pattern, e.g. **/*.rs. Respects .gitignore; returns paths newest first.

| Parameter | Type | Required | Default | Description |
|-----------|------|----------|---------|-------------|
| `path` | string | no | cwd | Directory to search in |
| `pattern` | string | yes |  | Glob pattern (e.g. **/*.rs, src/**/*.ts) |

### `grep` {#grep}

Search file contents by regex. Returns line-numbered matches grouped by file, newest files first; respects .gitignore. Pass the regex without shell quotes, with normal JSON escaping (a literal [ is "\\[" in JSON). Multiline matching activates for \n, (?s), or (?m).

| Parameter | Type | Required | Default | Description |
|-----------|------|----------|---------|-------------|
| `context_after` | integer | no |  | Context lines after match |
| `context_before` | integer | no |  | Context lines before match |
| `include` | string | no |  | File glob filter (e.g. *.c) |
| `limit` | integer | no |  | Max match groups (a match plus its context lines) to return |
| `path` | string | no | cwd | File or directory to search |
| `pattern` | string | yes |  | Regex pattern |

### `ast_grep` {#ast_grep}

Search code by syntax structure. Supply one of `pattern` (a single complete AST node with metavariables, e.g. `fn $F() { $BODY }`) or `kind` (a tree-sitter node kind, e.g. `function_item`); if both are given, pattern wins and kind is ignored. Pattern rules: one complete node per call — a truncated node (e.g. Python `def $F($$$ARGS):` with no body) or a multi-node sequence matches nothing without warning (put sequences in a construct, e.g. `if $C { $$$BODY }`); metavariables are `$NAME`/`$$$NAME` only, never rustc `$($A:tt)*`; no leading `.` fragments; parens match literally — `$A..$B` also matches a parenthesized `(0..n)`, while a parenthesized pattern requires source parens. Returns matched lines and metavariable bindings. Language is inferred from extensions unless lang is set; respects .gitignore. Requires ast-grep on PATH.

| Parameter | Type | Required | Default | Description |
|-----------|------|----------|---------|-------------|
| `include` | string | no |  | File glob filter (e.g. *.rs) |
| `kind` | string | no |  | Tree-sitter node kind (snake_case, per language): rust `function_item`, `impl_item`, `match_expression`, `closure_expression`, `macro_invocation`; ts `function_declaration`, `call_expression`. A word that is not a real node kind (e.g. `pointer`) just matches nothing. Ignored when pattern is set. |
| `lang` | string | no |  | Language name (e.g. rust, ts, tsx, python). Inferred from extensions when omitted. |
| `limit` | integer | no |  | Max matches to return |
| `path` | string | no | cwd | Directory or file to search in |
| `pattern` | string | no |  | AST snippet: exactly one complete node — `fn $F() { $BODY }`, `$X.lock()`, `if $C { $$$BODY }`; a truncated node (e.g. Python `def $F($$$ARGS):` with no body) matches nothing. Metavariables `$NAME`/`$$$NAME` only; must match source text as written. |
| `strictness` | string | no |  | Pattern strictness: cst (exact) \| smart (default, skips trivial syntax) \| ast (named nodes only) \| relaxed (ignores comments) \| signature (kinds only) \| template (text only) |
| `timeout` | integer | no | 60 | Timeout in seconds |

### `ast_grep_replace` {#ast_grep_replace}

Rewrite every AST match under an absolute file or directory path. Takes one of pattern/kind, as ast_grep does (pattern wins if both are given), and a rewrite that may reuse metavariables such as $X. Run the same scope and pattern with ast_grep first: every match is changed, and limit caps only the matches displayed. Returns the replacements and the applied count. Requires ast-grep on PATH.

| Parameter | Type | Required | Default | Description |
|-----------|------|----------|---------|-------------|
| `include` | string | no |  | File glob filter (e.g. *.rs) |
| `kind` | string | no |  | Tree-sitter node kind (snake_case, per language): rust `function_item`, `impl_item`, `match_expression`, `closure_expression`, `macro_invocation`; ts `function_declaration`, `call_expression`. A word that is not a real node kind (e.g. `pointer`) just matches nothing. Ignored when pattern is set. |
| `lang` | string | no |  | Language name (e.g. rust, ts, tsx, python). Inferred from extensions when omitted. |
| `limit` | integer | no |  | Max matches to display (all matches are rewritten) |
| `path` | string | yes |  | Absolute path to the file or directory to rewrite |
| `pattern` | string | no |  | AST snippet: exactly one complete node — `fn $F() { $BODY }`, `$X.lock()`, `if $C { $$$BODY }`; a truncated node (e.g. Python `def $F($$$ARGS):` with no body) matches nothing. Metavariables `$NAME`/`$$$NAME` only; must match source text as written. |
| `rewrite` | string | yes |  | Replacement snippet, may use the pattern's metavariables |
| `strictness` | string | no |  | Pattern strictness: cst (exact) \| smart (default, skips trivial syntax) \| ast (named nodes only) \| relaxed (ignores comments) \| signature (kinds only) \| template (text only) |
| `timeout` | integer | no | 60 | Timeout in seconds |

### `outline` {#outline}

Return a file outline: imports, types, and function signatures with [line numbers]. Supports source code and Markdown; for other files use read.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `path` | string | yes | Absolute path to the file |

### `view_image` {#view_image}

View an image file (png, jpeg, gif, webp) as vision input; read cannot show images. Accepts absolute, relative, and ~/ paths. Oversized images are downscaled; animated gif/webp keep only the first frame.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `path` | string | yes | Path to the image file |

### `create_plugin` {#create_plugin}

Scaffold a personal plugin in the maki config directory. Creates lua/<name>.lua (and plugin.toml if missing), then reports the remaining wiring steps; loaded by /reload, no rebuild.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `description` | string | no | What the scaffolded tool should do, in one sentence |
| `name` | string | yes | New plugin name: lowercase letters, digits and underscores, starting with a letter |
| `path` | string | no | Config directory to scaffold into (a .maki directory); defaults to the global config dir (~/.maki) |

## Execution & Control

### `async` {#async}

Run tool calls as background jobs; spawn returns job ids at once.

| Parameter | Type | Required | Default | Description |
|-----------|------|----------|---------|-------------|
| `action` | string | no |  | One of "spawn" (default), "status", "wait", "cancel" |
| `job_ids` | array | no | all unfinished jobs | wait/cancel: job ids or names |
| `jobs` | array | no |  | spawn: jobs to queue, each { tool, parameters, name?, timeout_seconds? } or flat { tool, ...params } |
| `timeout_seconds` | integer | no | 300; 0 returns immediately | wait: seconds to block before returning current statuses |
| `workers` | integer | no |  | spawn: concurrent jobs for this spawn call, clamped to the plugin's workers option; extra jobs queue |

### `batch` {#batch}

Run 1-25 independent tool calls in parallel and wait for all results. Each item: {tool: name, parameters: arguments}. Calls must not depend on each other's results or modify the same file. Do not nest batch.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `tool_calls` | array | yes | Array of tool calls to execute in parallel |

### `code_execution` {#code_execution}

Run restricted Python that calls maki tools; only printed output reaches the conversation. The interpreter is monty, not CPython: f-strings are the only string formatting (no `%` operator, no str.format()); generator expressions materialize to lists. Await every call with keyword arguments, e.g. `r = await read(path='/project/file.py', offset=10, limit=40)`. Tools return strings. For concurrency, use `await gather(outline(path='/project/a.py'), grep(pattern='TODO'))` with direct tool calls, not async def wrappers; check each result for errors: a failed call raises RuntimeError, and `gather` turns it into an `[ERROR] ...` string. Stdlib is limited to re, asyncio, sys, os, json, collections, math, itertools, datetime, pathlib, typing, dataclasses, unicodedata; no network access. open() reads and writes text files under the same rules as the read and write tools. Budget: 30s by default, not counting tool waits.

| Parameter | Type | Required | Default | Description |
|-----------|------|----------|---------|-------------|
| `code` | string | yes |  | Python script. Await tools, use their required arguments, and print the results you need to see. |
| `timeout` | integer | no | 30 | Execution budget in seconds, excluding tool waits |

### `question` {#question}

Ask the user for missing requirements or a decision needed to proceed. Group related questions in one call. Put the recommended option first, labelled "(Recommended)". Free-text answers are always available, so omit catch-all options. Set multiSelect=true only when several choices can apply. Returns the selected labels per question.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `questions` | array | yes | List of questions to ask the user |

### `workflow` {#workflow}

Create, run, and retrain registered workflows: named python processes with typed input/output contracts, stored under <config dir>/workflows/<name>/ (workflow.json manifest, README.md, scripts/, tests/cases/, logs/runs.ndjson).

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `action` | string | yes | scaffold, capture, list, show, run, test, case, or delete |
| `description` | string | no | One sentence on what the workflow does (scaffold) |
| `input` | string | no | Run input object, validated against input_schema (run) |
| `input_schema` | string | no | JSON Schema (root object) the run input must match (scaffold) |
| `model` | string | no | Default model for the workflow's subtask calls (scaffold) |
| `name` | string | no | Workflow name: lowercase letter first, then lowercase letters, digits, - and _ |
| `output_schema` | string | no | JSON Schema (root object) the returned output must match (scaffold) |
| `repeat` | integer | no | Times to run each case, 1..10; a case passes when every repeat does (test, default 1) |
| `run_id` | string | no | Id of the past run to turn into a test case (case) |
| `runs` | integer | no | How many recent runs to list (show, default 10) |
| `timeout_secs` | integer | no | Run budget in seconds, 5..600 (scaffold default 60; run override) |

## Agent & Knowledge

### `subtask` {#subtask}

Delegate a self-contained subgoal to a new agent that starts with no context: put the objective, relevant context, file scope, and expected result in prompt. research (default) is read-only; general can implement. Run independent subgoals in one batch, giving implementation agents separate files. Ask for a concise result with file:line references; the user does not see it, so summarize what matters.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `description` | string | yes | Short (3-5 words) description of the task |
| `model` | string | no | Exact model spec, e.g. "openrouter/glm-5.3". Overrides model_tier; set thinking for its reasoning level. |
| `model_tier` | string | no | Model tier: strong for complex reasoning, medium for implementation, weak for simple search or edits. Omit to inherit; capped at the current tier. |
| `output_schema` | string | no | JSON Schema (object) the subagent's final result must match. When set, the result is returned as a validated JSON string. |
| `prompt` | string | yes | Detailed task prompt for the agent |
| `subagent_type` | string | no | Subagent type: "research" (read-only, default) or "general" (can modify files) |
| `thinking` | string | no | Thinking: off\|adaptive\|minimal\|low\|medium\|high\|xhigh\|max\|int budget. Omit to inherit parent; capped at parent unless model is set. |

### `todo_write` {#todo_write}

Track work of 3+ steps. Every call replaces the whole list, so include every item with its current status. Create the list before starting, update it after each completed step, and mark every item completed or cancelled before finishing.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `todos` | array | yes | The updated todo list |

### `memory` {#memory}

Save and retrieve concise project facts across sessions. Reuse relevant tags from the system prompt. Update or delete stale facts. list/read return the notes directory; use edit on <dir>/<path> for targeted updates. With global memory on, list and read-by-tags join every project's notes (prefixed <project>/); path-based read/write/delete stay in the current project.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `command` | string | yes | Action name only: list, read, write, or delete. Pass arguments in separate fields. list: optional tags, returns index. read: tags (all matching bodies) or path (one file); tags win. write: path and content, optional tags, creates or overwrites. delete: path. |
| `content` | string | no | Body for write (frontmatter added automatically). |
| `path` | string | no | Relative path, e.g. 'architecture.md'. |
| `tags` | array | no | snake_case tags. Filter for list/read; assigned on write (defaults to filename stem). |

### `custom_tools` {#custom_tools}

Persist helper tools across sessions: scripts (bash, python) or small projects in any language, built wherever you like inside the project with write/edit, then registered here so later sessions can find and run them from bash. When you are about to write a script for a task you may face again (project-specific build/test/search/git chores), build it in the project, register it once, and reuse it instead of reinventing it. Tools can also be global: pass global=true on write to register under ~/.agents/custom_tools so every project sees the tool; list/read/info cover both scopes, and a project registration shadows a same-named global one. Before writing a new helper, `list` existing ones to avoid duplicates; `info` shows metadata and help without the source; `read` returns the source. A file tool must run from bash, support `--help`, and document its arguments. A command tool is defined by its `body` and needs no project file. Register one only when it saves tokens and will be reused in later sessions or more than three times in this session; do not build tools for their own sake. list: optional tags, query, and group_by='tag'; returns one row per tool by default. info: path, tags, or query; returns description, tags, and help or the command body without the source. read: path or tags; returns source or command body. write: registers an existing project file (path relative to the project root); omitted tags are derived from the path and an omitted description from the leading comment; it verifies `--help` and warns on failure. Pass `body` to define a command tool instead: the body is a shell command and no project file is required. Re-registering updates tags/description/body without re-sending the file. delete: unregisters; the file stays. Edit a registered tool directly with write/edit; re-register only to change tags or description.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `body` | string | no | write: shell command defining a command tool; no project file is required. Omit to keep an existing body or register a file. |
| `command` | string | yes | Action name only: list, read, info, write, or delete. Pass arguments in separate fields. list: optional tags, query, and group_by; one row per tool by default. read: tags (all matching sources) or path (one tool); tags win. info: path, tags, or query; metadata and help or the command body without the source. write: registers an existing project file, defines a command tool when body is set, or updates its tags/description/body. delete: unregisters; the file stays. |
| `description` | string | no | One-line summary of what the tool does and when to use it. Optional on first write: derived from the file's leading comment when omitted. |
| `global` | boolean | no | write/delete: target the global registry (~/.agents/custom_tools) so every project sees the tool, instead of this project. list/read/info always cover both scopes. |
| `group_by` | string | no | list: 'tool' (default) shows one row per tool; 'tag' groups rows under tag sections. |
| `path` | string | no | Path relative to the project root, e.g. 'scripts/commit-helper.sh'. |
| `query` | string | no | list/info: case-insensitive substring filter over path, description, and tags. |
| `tags` | array | no | snake_case categories. Filter for list/read/info; derived from the path when omitted on write. |

### `skill` {#skill}

Load instructions for a task-specific skill. Pass name to load it; omit name to list available skills.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `name` | string | no | Skill name; omit to list available skills |

### `tool_help` {#tool_help}

Show a built-in tool's full description and argument schema. Without a name, list the callable tools. An unknown name returns the callable tools.

| Parameter | Type | Required | Description |
|-----------|------|----------|-------------|
| `name` | string | no | Tool name to look up; omit to list callable tools |

### `transcript` {#transcript}

Your own earlier output: search it, preview what a ⟦first…last⟧ quote pastes, or list drafts and clips. search: regex over everything you wrote, newest first, each hit tagged with where it is. copy: resolve a quote and show the text; with name, save it so ⟦@name⟧ pastes it later. list: drafts (draft:<path>) and clips (@name).

| Parameter | Type | Required | Default | Description |
|-----------|------|----------|---------|-------------|
| `command` | string | yes |  | search: pattern (regex), optional limit. copy: quote, optional name. list: no arguments |
| `limit` | integer | no | 20 | Most hits to return |
| `name` | string | no |  | Save the copied text as a clip pasted with ⟦@name⟧ |
| `pattern` | string | no |  | Regex matched against each line you wrote |
| `quote` | string | no |  | A ⟦first…last⟧ or ⟦@name⟧ quote, literal text allowed around it |

## Web

### `webfetch` {#webfetch}

Fetch a URL as markdown (default), text, html, or json. HTTP is upgraded to HTTPS. Maximum response 5MB; timeout up to 120s (default 30s). For large pages, call it from code_execution and print only the relevant sections.

| Parameter | Type | Required | Default | Description |
|-----------|------|----------|---------|-------------|
| `format` | string | no |  | Output format: markdown (default), text, html, or json |
| `timeout` | integer | no | 30, max 120 | Timeout in seconds |
| `url` | string | yes |  | URL to fetch (http:// or https://) |

### `websearch` {#websearch}

Search the web using Exa AI. Today's date is YYYY-MM-DD. Returns titles, URLs, and snippets.

| Parameter | Type | Required | Default | Description |
|-----------|------|----------|---------|-------------|
| `num_results` | integer | no | 8 | Number of results to return |
| `query` | string | yes |  | Search query |
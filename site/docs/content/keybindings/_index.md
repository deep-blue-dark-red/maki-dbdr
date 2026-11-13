+++
title = "Keybindings"
weight = 9
[extra]
group = "Reference"
+++

# Keybindings

On macOS, some bindings use Option or Fn keys instead (run `/help` for exact keybindings).

## General

| Key | Action |
|-----|--------|
| configurable | Quit / clear input |
| configurable | Show keybindings |
| configurable | Next / previous task chat |
| configurable | Search messages |
| configurable | File picker |
| configurable | Change working directory |
| configurable | Toggle verbose mode |
| configurable | Open sessions list |
| configurable | Switch to next session |
| configurable | Switch to previous session |
| configurable | Open plan in editor |
| configurable | Toggle plan panel |
| configurable | Open subtasks |
| configurable | Model picker |

## Editing

| Key | Action |
|-----|--------|
| `Enter` | Submit prompt |
| `Shift+Enter` / `Ctrl+Enter` / `Ctrl+J` / `Alt+Enter` | Newline |
| `Tab` | Toggle mode |
| `/command` | Open command palette |
| configurable | Delete word backward |
| `Alt+←` / `Alt+→` | Move word left / right |
| configurable | Jump to start of line |
| `Home` / `End` | Jump to start/end of line |
| configurable | Scroll half page up / down |
| `PageUp` / `PageDown` | Scroll page up / down |
| configurable | Jump to end of line |
| configurable | Scroll to top |
| configurable | Scroll to bottom |
| configurable | Pop queue |
| `Esc Esc` | Rewind |
| configurable | Edit input in external editor |

### macOS-specific

| Key | Action |
|-----|--------|
| `Ctrl+Del` / `⌥Del` | Delete word forward |
| configurable | Delete to end of line |

## While Streaming

| Key | Action |
|-----|--------|
| `↑` / `↓` | Navigate input history |
| `Esc Esc` | Cancel agent |

## Form

| Key | Action |
|-----|--------|
| `↑` / `↓` | Navigate options |
| `Enter` | Select option |
| `Esc` | Close |

## Pickers

| Key | Action |
|-----|--------|
| `↑` / `↓` | Navigate |
| `Enter` | Select |
| `Esc` | Close |
| `Type` | Filter |
| `PageUp` / `PageDown` | Scroll page up / down |
| `Ctrl+U` / `Ctrl+D` | Scroll half page up / down |

## Context-Specific

Some pickers add extra bindings on top of the defaults:

| Context | Key | Action |
|---------|-----|--------|
| Queue | `Enter` | Remove item |
| Commands | `Tab` | Complete command |
| Model Picker | `!/@/#/$` | Set tier (strong/medium/weak/compaction) |
| Model Picker | `R/T` | Set default thinking level (R lower, T raise) |
| Session Picker | `Ctrl+N` | New session |
| Session Picker | `Ctrl+R` | Rename session |
| Session Picker | `Ctrl+D` | Delete session (press twice) |
| Thinking Picker | `↑`/`↓` | Move between effort levels |
| Thinking Picker | `0`-`9` | Type a token budget |
| Thinking Picker | `Enter` | Apply and close |
| Thinking Picker | `Esc` | Close without changing anything |

## Plugins

Built-in plugins register these themselves, and your own plugins can add more with `maki.keymap.set`:

| Key | Action |
|-----|--------|
| `Ctrl+P` | Input history |
| `Ctrl+X` | Open tasks |
| `Ctrl+T` | Thinking effort |
| `Ctrl+G` | Inspect background jobs |

## Context Inheritance

Child contexts inherit their parent's bindings and add their own.

- **Pickers** is the base for: Rewind Picker, Goto Picker, Theme Picker, Settings Picker, Model Picker, Queue, Commands, Search, File Picker

## Overriding Keybindings

Plugins and `init.lua` can rebind keys at runtime with `maki.keymap.set` and `maki.keymap.del`. The tables above are the built-in defaults. An override on the same key wins, unless a modal or overlay is open (help, plan form, permission prompt).

Precedence, high to low:

1. **Suspend** (`Ctrl+Z`, Unix). Always wins.
2. **Modal and overlay keys.** An open modal or picker consumes its keys first, so they cannot be shadowed while open.
3. **Lua overrides** from `maki.keymap.set`. The last set wins. Shadowing another plugin's binding logs a warning, and the shadowed binding returns when the plugin on top deletes it or unloads.
4. **Command keybinds** from `user.config`. See below.
5. **Built-in defaults.** Any override on the same key shadows them, and the default returns once every override on it is gone. A plugin's `maki.keymap.del` only removes its own binding.

### Command keybinds

Any menu command can take a key. In `user.config`:

```
keybind = ctrl+n=/new
```

Pressing the key runs `/new` as if typed, including arguments (`keybind = f2=/model zhipu`). A key or command can be listed only once; the later line wins. `/help` lists active command keybinds under Commands.

`Ctrl+C` and `Ctrl+Z` cannot be rebound, so quit and suspend always work. Only single-key bindings can be overridden. Multi-key combinations and non-key rows (like `Type` to filter) cannot.

The `/help` modal and the splash show default labels, not live overrides, but pressing the key still runs the override.

### Recovering from a bad keymap

If an override leaves Maki stuck (a modal that does not close, a plugin that throws on load), boot without user `init.lua`:

```bash
maki --no-plugins
```

Skips user `init.lua` files (global and project) but keeps the Lua host and builtin plugins running, so tools still work. Custom commands and skills still load, and the project permission rules and env file follow [folder trust](/docs/folder-trust/).

The default keymap lives in Rust, not Lua, so `--no-plugins` never drops it.

## Shell and images

These are input conventions, not remappable key rows:

- Prefix a line with `!` to run a shell command yourself (5 minute timeout). Use `!!` to hide the command and its output from the agent.
- Prefix a line with `$` to call a tool yourself, the same tools the agent uses (`$grep TODO`, `$read src/main.rs`). Arguments are `key=value` pairs or a JSON object, and bare values fill the tool's string parameters in order. `$$` hides the call and its output from the agent. Typing `$` opens a popup of tool names, and after the name it offers the tool's parameters: `Tab` or `Enter` completes the selected row inline (Enter with nothing typed submits the call), `Up`/`Down` move, `Esc` closes. custom_tools registrations are in the list too, completing to the `$bash` line that runs them.
- `Ctrl+V` pastes an image from the clipboard into the prompt when the model supports vision. You can also paste image file paths.
- Middle-click inserts the PRIMARY selection, the same text middle-click pastes in a shell. Linux only, since other platforms have no PRIMARY selection. On Wayland the compositor must support it.

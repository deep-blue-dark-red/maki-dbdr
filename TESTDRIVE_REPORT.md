# Testdrive Report — maki 0.5.7 (dbdr fork)

*First-time evaluator pass, 2026-11-10. Built from source at the current working tree
(which includes uncommitted audit fixes). ~35 min of wall-clock effort.*

## 1. What this project is (as understood from docs alone)

Maki is a terminal AI coding agent (ratatui TUI, no JavaScript) optimized for context-token
economy. It supports ~19 providers including two local ones (Ollama, llama.cpp) driven by env
vars, a Lua plugin system ("neovim-like"), ACP server mode for editors like Zed, and a
Claude-Code-compatible headless mode (`--print --output-format stream-json`). This fork adds
stats/tooling on top of upstream. Promised features I set out to verify:

- Build from source with `cargo build --release` and run the shipped binary
- First-run onboarding without credentials (auth status, provider hints)
- A full agent turn offline (local provider), including a multi-turn **tool call**
- Permission enforcement in headless mode (default vs `--yolo`)
- Session persistence: list, resume, delete; `session: <id>` on stderr in text mode
- Output formats: `text` / `json` / `stream-json` (Claude-Code compatibility)
- Folder-trust behavior for untrusted project `.maki/` config in headless mode
- ACP: `initialize` → `session/new` → `session/prompt` over ndjson stdio
- Offline debug helpers: `prompt`, `outline`, `models`

## 2. Actions undertaken

| # | Action | Outcome |
|---|--------|---------|
| 1 | Read README, quick-start, CLI, headless, configuration docs | Documented front door clear; env-var list has no state-dir override |
| 2 | `cargo build --release` (background) | OK in 1m 44s (warm cache), zero warnings; produced `maki` (105 MB) only |
| 3 | Install `maki` to `/tmp/maki/testdrive/bin/`; all runs use `HOME=/tmp/maki/testdrive/home` scratch home | Isolation worked; `~/.maki` created fresh there |
| 4 | Start fake OpenAI-compatible provider on `127.0.0.1:41543` (scripted SSE: text → bash tool call → summary), wire as `OLLAMA_HOST` | Fake provider serves `/v1/models` + streaming `/v1/chat/completions` |
| 5 | `maki --version` | `maki 0.5.7`, exit 0 |
| 6 | `maki auth status` | Full per-provider table with `✗` + exact next-step command per provider; models.dev catalog fetched live |
| 7 | `maki session list` (empty dir) | Helpful empty-state: "No sessions found… (try --global)" |
| 8 | `maki prompt` / `prompt --tools --names` | Rendered system prompt; 28 tool names incl. the new `workflow` tool |
| 9 | `maki outline main.rs` | Tree-sitter skeleton printed |
| 10 | `maki -p "Say hello" -m ollama/testdrive-model --output-format json` | **Full agent turn offline**: 40 ms, `"result":"Hello from the testdrive fake model…"`, usage `{input:100, output:20}`, `session: <id>` on stderr, exit 0 |
| 11 | `maki -c` (no `-p`) | TUI launch attempted, **panicked** (no tty), exit 101 — see finding 1 |
| 12 | `maki -c -p -m ollama/testdrive-model --yolo` | **Multi-turn tool loop**: 2 turns — bash tool call dispatched, executed, result fed back; usage 200/40 |
| 13 | `maki -p "Say hello"` (no `-m`, `OLLAMA_HOST` set) | **"no provider available"** — see finding 2 |
| 14 | `maki models` | Lists `ollama/testdrive-model` live from the fake host |
| 15 | text + stream-json formats | text: reply + `session:` on stderr only; stream-json: `system/init` (with tool list) → `assistant` → `result`, Claude-Code-shaped |
| 16 | `maki session list` after 3 runs | 3 sessions, newest first, titles + relative ages |
| 17 | `maki session delete <id> -f` | Deleted; gone from list |
| 18 | Headless run with untrusted project `.maki/init.lua` | Run proceeds; stderr warning: "skipped shared project config… run `maki trust add --yes PATH`… or pass `--trust`" — exactly as documented |
| 19 | Gated `bash` tool call **without** `--yolo` (proof: tool command writes a file) | Tool **denied** — proof file absent, run continued 2 turns, `is_error:false` |
| 20 | Same call **with** `--yolo` | Tool **executed** — proof file present |
| 21 | ACP round-trip via ndjson script | `initialize` → capabilities + `agentInfo`; `session/new` → sessionId + build/plan modes + model config options; `session/prompt` → streamed `session/update` (`agent_message_chunk`, `usage_update`) → `stopReason: end_turn` |
| 22 | Cleanup | Fake server killed (port checked dead), scratch kept under `/tmp/maki/testdrive` for log references |

Deliberately skipped: interactive TUI journey (no tty in this harness), MCP OAuth flows,
real paid providers, `maki update`/`rollback` (network installer), Nix path, plugin-manager UI.

## 3. Impressions & feedback

- **Onboarding friction is low.** Everything I tried before having a key produced a useful
  answer, not an error wall. `auth status` telling you the exact command per provider, and the
  empty `session list` suggesting `--global`, are the right touches.
- **The documented headless contract holds.** `session: <id>` lands on stderr keeping stdout
  pipe-clean; JSON matches the documented field list; stream-json events are Claude-Code-shaped
  (a drop-in replacement is plausible).
- **Permissions are honest in headless.** With no terminal to prompt on, a gated bash call is
  denied (verified by file side-effect), and `--yolo` is the explicit escape hatch. The trust
  warning for untracked `.maki/` config is exemplary: it names the exact remediation flags.
- **It is fast.** Agent turns round-tripped in tens of milliseconds against a local fake;
  startup for subcommands felt instant.
- Two rough edges (below) both concern the boundary between interactive and scripted use —
  the area where a first-time scripter actually lives.

## 4. Substantive issues

1. **TUI launch without a tty panics (annoyance).** `maki -c` in a non-interactive shell
   (the documented resume flag) produced:
   ```
   The application panicked (crashed).
   Message: failed to initialize terminal: Os { code: 6, ... "Device not configured" }
   Location: ratatui-0.30.2/src/init.rs:366
   ```
   exit 101. Expected: a clean `maki: interactive mode requires a terminal` and exit 1 —
   scripts that try the TUI path shouldn't see a panic. (Credit where due: the terminal was
   restored *before* the panic report printed, so the message was visible — the panic hook
   ordering works.) Fix: check `IsTerminal` early in the TUI run path and bail with a proper
   error.
2. **Provider auto-detect misses documented local providers (annoyance).** With
   `OLLAMA_HOST=http://127.0.0.1:41543` set: `maki models` lists `ollama/testdrive-model`, but
   `maki -p "…"` (no `-m`) fails with `no provider available - set an API key (e.g.
   ANTHROPIC_API_KEY), run 'maki auth login', or use -m to specify a model`. The error's hints
   never mention local hosts, and `maki auth status` shows ollama as ✗. A local-only user
   following the README ("Ollama - `OLLAMA_HOST` for local") hits a dead end on their first
   headless run. Fix: probe documented local hosts in the model fallback chain, and/or extend
   the error hint with "or set OLLAMA_HOST/LLAMA_CPP_HOST and pass -m".
3. **stream-json reports a bare model id (cosmetic).** `system/init` carries
   `"model":"testdrive-model"` rather than the provider-qualified `ollama/testdrive-model`
   used everywhere else. Claude-Code-compat scripts matching on model strings may notice.
4. **No documented state-dir isolation (docs/ops gap).** Testing/CI against a scratch state
   requires an undocumented trick (this review used `HOME=`). A documented `MAKI_STATE_DIR`
   (or an `--state-dir` flag) would make sandboxed runs, tests, and multi-account use
   straightforward.
5. **Stalled/malformed stream keeps maki waiting (observation, low severity).** When my fake
   server first sent malformed chunked framing (raw bytes after the final chunk), maki made
   two provider POSTs then sat with no output for the full 180 s window instead of failing on
   the inactivity deadline. Harness bug on my side, so treat as an edge case — but a stream
   that is open-and-garbled should hit the documented stream deadline rather than hang.
6. **README stale claim (docs, cosmetic).** README says wire logs are "viewed through the
   `mlog` binary", but FORK.md records the `mlog` viewer binary was removed; `cargo build
   --release` produces only `maki`.

## 5. Overall opinion

**Delivers the README promise.** Build → install → first run → offline agent turn → tool
loop → session management → ACP all worked through the documented front door, with no
credentials and no source-peeking. The two genuinely impressive parts from a new-user seat:
the permission/trust system behaves exactly as documented with actionable remediation hints,
and the headless output contract is precise enough to script against on day one. The
identified issues are boundary polish (non-tty error, local-provider auto-detect, one stale
README line), not structural problems. Priority order for fixes: #2 (local-provider
auto-detect — it blocks the documented local-user path), #1 (non-tty panic), then the rest.

*Evidence artifacts (server script, logs, scratch state) were captured under
`/tmp/maki/testdrive/` and removed after the review per scratch hygiene; key evidence is
quoted inline.*

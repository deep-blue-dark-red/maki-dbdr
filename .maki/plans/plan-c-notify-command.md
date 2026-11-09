# Plan C: `ui.notify_command` — external notifier

## 1. Goal & non-goals

**Goal**: new config key `ui.notify_command` (string). When set, maki spawns the command (OS shell, event payload on stdin) on notable events, fire-and-forget. Primary motivation: headless runs (`src/print.rs`) get an exit ping for cron/automation, which OSC9 cannot provide; TUI users get push/log/desktop hooks (e.g. `ntfy`, `osascript`, `jq | telegram`).

**Non-goals**: arbitrary event subscriptions/filtering (future work), webhooks, argv templating of event data into the command line, changes to existing OSC9/bell behavior, the run-budgets feature itself (`budget_exhausted` variant ships but has no emit site until run-budgets lands — noted dependency).

## 2. Design overview (incl. layering decision)

**Verified layering facts**: `src/print.rs` already depends on `maki_ui` (image loading, src/print.rs:54-56). `Notification` (the five TUI messages) is `pub(crate)` in `maki-ui/src/app/mod.rs:248`, so the bin cannot name it. TUI emit site: `emit_notifications()` at `maki-ui/src/event_loop.rs:1242` (suppression via `reconcile` + `self.focus.allows(n)`); terminal notifier is `TerminalNotifier` in `maki-ui/src/terminal.rs:60`.

**Decision: the emitter lives in `maki-ui/src/notify.rs`** (new module, ~120 lines):
- `NotifyEvent` enum + `spawn_notify(command, event)` free function.
- Rationale: both entry points can reach maki-ui (bin depends on it); alternatives fail — emitter in the bin would force an opaque callback across the boundary (TUI can't map to a bin-private type), and maki-config must not spawn processes. maki-ui already owns the notifications domain (terminal.rs), so process-based notification belongs beside it. No new crate, no new dependency direction.
- Config parsing stays in maki-config (new key); `src/cmd/tui.rs` and `src/print.rs` each read the resolved value and hand it down — no callback plumbing.

**Execution**: `smol::process::Command::new("sh").arg("-c").arg(command)` — command string executed verbatim; JSON payload written to child stdin (never argv, so event values can never become shell). Detached smol task per event; 5s kill timeout; failures logged, never fatal. Windows: `#[cfg(unix)]` gate; on non-unix log one `warn!` ("notify_command is unsupported on this platform") and do nothing — no `cmd /c` emulation (quoting hazards, and maki's Windows story is new/experimental).

## 3. File-by-file changes

1. **maki-config/src/lib.rs**
   - `UiFileConfig` (line 614): add `pub notify_command: Option<String>`.
   - Add `notify_command` to the `merge_option!` list (line 637).
   - Resolved `Ui` struct (line ~1278 sibling of `notifications`): `pub notify_command: Option<String>` (default `None`); wire through `into_config` (line ~1355), trimming to `None` on empty string.
   - Tests: TOML parses `[ui] notify_command = "..."`; empty string → `None`; merge overlay wins.
2. **maki-ui/src/notify.rs** (new)
   - `pub enum NotifyEvent` with variants below; `serde::Serialize`, `#[serde(tag = "event", rename_all = "snake_case")]`, per-variant fields `rename_all = "snake_case"`.
   - `pub fn spawn_notify(command: &str, event: &NotifyEvent)` — no-op on `#[cfg(not(unix))]` (one warn), otherwise spawns smol task → `run_notify(cmd, event, NOTIFY_KILL_TIMEOUT)`, swallows+logs errors.
   - `const NOTIFY_KILL_TIMEOUT: Duration = Duration::from_secs(5);`
   - Private `async fn run_notify(command, event, timeout) -> Result<(), NotifyError>` (thiserror): spawn child with piped stdin, write payload + drop stdin (EOF), race child wait vs smol::Timer; on timeout `child.kill()`; non-zero exit → `warn!` only (still success for caller).
3. **maki-ui/src/event_loop.rs**
   - `EventLoopParams` (line 103): add `pub notify_command: Option<String>`.
   - `emit_notifications()` (line 1242): before the existing filtered terminal call, emit unfiltered: `if let Some(cmd) = &self.notify_command { if let Some(n) = &selected { spawn_notify(cmd, &n.into()) } }`. Existing `focus.allows`-filtered `notifier.notify` call and its disable-on-failure logic stay untouched.
   - `impl From<&Notification> for NotifyEvent` maps the five variants (TurnComplete preview = existing `message()`-adjacent capped response, i.e. the `NOTIFICATION_PREVIEW_CHARS`-capped value already computed — reuse, no new capping logic).
4. **src/cmd/tui.rs** (line 479 EventLoopParams literal): pass `notify_command: config.ui.notify_command` (follow however `notifications` is threaded).
5. **src/print.rs**
   - `PrintParams` (struct at lines 161-192): add `notify_command: Option<String>`; thread from main.rs the same way tui.rs gets it.
   - After `total_cost_usd` is computed (~line 498), before the `format` match (so it fires for text and JSON): on error emit `NotifyEvent::RunEnded { stop_reason: None, ... }` or `RunEnded { stop_reason: Some(stop_reason.to_string()), cost_usd: total_cost_usd, session_id, cwd }`; `stop_reason: None` on error/cancel. (BudgetExhausted emit site is added by the run-budgets plan.)
6. **Cargo.toml**: ensure `smol`, `serde_json`, `thiserror`, `tempfile` (dev) available to maki-ui (workspace deps per AGENTS.md; maki-ui almost certainly has smol/serde already).

## 4. Payload JSON schema

One JSON object on the child's stdin, UTF-8. **Privacy (carried over from site/docs/content/notifications/_index.md): no tool arguments, permission scopes, question bodies, plan content, prompt text, or error details.**

| event | fields | emitted from |
| --- | --- | --- |
| `turn_complete` | `preview: string \| null` (≤200 chars, existing cap) | TUI |
| `permission` | `tool: string \| null` (tool name only) | TUI |
| `question` | (none) | TUI |
| `plan_ready` | (none) | TUI |
| `auth_required` | (none) | TUI |
| `run_ended` | `stop_reason: string \| null`, `cost_usd: number`, `session_id: string`, `cwd: string` | print.rs |
| `budget_exhausted` | `spent_usd: number`, `cap_usd: number` | run-budgets plan (variant only today) |

Examples: `{"event":"turn_complete","preview":"Done — tests pass"}`, `{"event":"permission","tool":"bash"}`, `{"event":"run_ended","stop_reason":"end_turn","cost_usd":0.12,"session_id":"...","cwd":"/tmp/proj"}`.

## 5. Semantics & edge cases (explicit decisions)

- **Suppression**: `notify_command` does NOT obey the focus/watch suppression that hides turn-complete OSC9s. The heuristic answers "is the user looking at this terminal"; an external notifier (push service, log, cron job) cannot see the terminal, and the user opted in by configuring a command. Urgent prompts already always fire for OSC9, so behavior is a superset, not a contradiction. Documented in docs.
- **Headless vs TUI**: TUI fires the five mapped events (through the TUI's existing dedup); headless fires only `run_ended` (+ later `budget_exhausted`), always, unconditionally — headless has no watcher heuristic.
- **Spawn storms**: TUI already coalesces to at most one notification per reconcile cycle via `select_notification`, so the emitter is called ≤1×/frame-batch; headless fires ≤1 run_ended per run. No throttling/debouncing (would be invented complexity). A pathological `notify_command` that emits maki commands is the user's own foot.
- **Timeout kill**: 5s; child killed (SIGKILL via smol process kill), stderr/stdout inherited (goes to maki's stderr — visible in logs, not swallowed). Payload written before the race starts; a slow reader still gets EOF after payload.
- **Child env/cwd**: inherit maki's environment and cwd. No sanitization (the command string already implies arbitrary execution — it is explicitly a shell hook, gated by the user's own config).
- **Failures without recursion**: all failures are `tracing::warn!`-logged with `command`, `event`, `error` fields; no notification is emitted on notify failure (no loops). Unlike the terminal notifier, the command notifier does NOT self-disable on first failure (spawn failures are transient, e.g. shell typo vs broken pipe).
- **Zero cost when unset**: `Option<String>` guard at the top of both emit sites; nothing allocated or spawned when `None`.
- **Windows**: unsupported, one-time warn at first would-be emit.

## 6. Tests

- **maki-config/src/lib.rs** `#[cfg(test)]`: `notify_command_parses`, `notify_command_empty_is_none`, `notify_command_merge_overlay_wins` (style-match `notifications_deserialize` at line 3029).
- **maki-ui/src/notify.rs** `#[cfg(test)]`:
  - `notify_command_writes_payload_to_child_stdin`: `run_notify("cat > {tmpfile}", event, 5s)` awaited directly (inner fn is awaitable — no detached task in tests), then assert file contents equal expected JSON. No sleeps; await child completion.
  - `notify_command_kills_on_timeout`: command `sleep 30`, timeout param 100ms (passed explicitly — const stays prod-only), assert `run_notify` returns the timeout error and the child is gone (awaited kill, deterministic).
  - `notify_event_serializes_snake_case_fields`: `serde_json::to_value` per variant, assert exact field names (`stop_reason`, `cost_usd`, `spent_usd`, `cap_usd`, `tool`, `preview`).
  - `notify_command_maps_tui_notifications`: `From<&Notification>` round-trips all five variants.
- **event_loop.rs** existing tests pattern: add one test asserting `From` mapping used in emit path stays total (all five variants) — only if it doesn't duplicate the From test above; skip if tautological.

## 7. Docs

- **site/docs/content/notifications/_index.md** (hand-written — must follow `site/docs/AGENTS.md`; read before editing): new "External command" section — key, stdin-only payload contract (shell injection safety note), always-fires (no focus suppression), unix-only, `run_ended` for headless/cron, updated privacy promise paragraph.
- **Generated config docs**: run `just gen-docs` (maki-docgen picks up the config field); `just gen-docs-check` green in CI.
- Note in plan execution: docs diffs must pass the site docs style rules.

## 8. Risks & open questions

- **print.rs config threading**: PrintParams holds `AgentConfig`/`ProjectConfig`; the resolved `Ui` (with `notifications`) lives elsewhere. Expected fix is a one-field thread from main.rs into PrintParams — verified tui.rs does the equivalent at src/cmd/tui.rs:479; if main.rs resolution differs, follow it (small).
- **stop_reason type**: print.rs has `DoneReason` (maki-agent); serializing it directly couples the payload to the agent enum — decision above uses `Option<String>` to keep the payload schema stable and maki-ui independent of maki-agent's enum churn (From-conversion at the print.rs call site).
- **smol::process availability**: if maki-ui lacks the smol feature, use `std::process::Command` + `smol::unblock` for the wait; same semantics, slightly more code.
- **BudgetExhausted dead variant**: acceptable per agreed sketch (explicit dependency note in docs); serde can't emit what's never constructed.
- Open question for implementer: should `run_ended` fire on cancel? Decision above: yes, with `stop_reason: null` + `is_error`-style absent (cron wants "run finished" regardless); if review disagrees, gate on `!cancelled` — one-line change.

## 9. Effort estimate

**M**. Reasoning: one new ~120-line module + a ~15-line emit hook in two entry points, but cross-crate plumbing (maki-config field + merge + resolution, EventLoopParams, PrintParams, main.rs/tui.rs wiring), a timeout-race async primitive that must be tested without flakiness, and docs (hand-written page section + generated config docs). No algorithmic risk; the cost is surface area, not difficulty. Roughly: notify.rs+tests ~0.5d, config+plumbing ~0.5d, print.rs+docs ~0.5d.

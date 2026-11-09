# Plan B: Unattended stop, last mile

Verified against the tree 2026-11-10. Docs edits must follow `site/docs/AGENTS.md` (style/tone/structure) before writing.

## 1. Goal & non-goals

Goals
1. `maki session stop <id>`: from a second shell, gracefully stop a live run (headless `maki -p`, SDK mode, or interactive TUI — all three drain control commands) that owns session `<id>`: publish `Command::Cancel` on a haunt control ring, wait for the `MakiAck`, exit 0 (Ok) / 1 (no running session) / 2 (no ack in time).
2. SIGTERM (and SIGINT) in one-shot `maki -p` behave exactly like a shmem cancel: OR a signal flag into the same `cancelled` check the shmem path uses (src/print.rs:342, :480, apply_headless_commands at :534), so both paths converge: cancelled → `stop_reason = Cancelled` → `task.cancel()` → session saved (print.rs:488-493).
3. Text mode announces cancellation once on stderr, `maki: run cancelled` (today it stops silently; JSON/stream modes already carry `stop_reason`, print.rs:512).

Non-goals
- Relaying `Command::Prompt` to headless runs (headless acks it `Rejected` already, print.rs:548; actual relay = future work).
- SIGTERM handling in `src/sdk_mode.rs` (same pattern applies; follow-up once print.rs is proven).
- New session subcommands beyond `stop`.

## 2. Design overview

Topology (verified, maki-shmem/src/control.rs:1-5): the **client** ("haunt") side publishes a per-client ring `haunt-<pid>.brng` in the ring dir; **every** maki process polls all haunt rings and keeps commands addressed to sessions it owns (`Incoming.target`, control.rs:26-31); acks travel back as `MakiAck` records on the owner's own status ring, matched by `request_id` (broadcast.rs:172). All commands are HMAC-signed with `AuthKey::load_or_create()`.

- **Stop client**: reuse `Commander` (control.rs:215-263) — `Commander::start()` creates the ring, spawns the heartbeat/signing thread (it loads the AuthKey itself, control.rs:267), `send(target, Cancel) -> request_id`. Note `ATTACH_WINDOW` = 1s before the first publish (control.rs:230, 297).
- **Owner discovery**: scan `ring::session_ring_paths()` for the status ring carrying session `<id>` (same visitor pattern as maki-ui/src/attach.rs:296-316), then liveness via `ring.peer_health()` (fresh beat, not `Status::Stopped` — same check as control.rs:115-119).
- **Ack wait**: attach to the owner's status ring and poll for a `MakiAck` with our `request_id` (templates: broadcast.rs:614 full two-way round-trip test; attach.rs:313 visitor acks; broadcast.rs:653 finds acks by request_id).
- **SIGTERM**: one thread on `signal_hook::iterator::Signals` (`forever()` over [SIGINT, SIGTERM]); first signal sets an `AtomicBool`; any further signal `std::process::exit(128 + sig)` (hard-kill escape hatch). print.rs ORs the flag into `cancelled` at the two existing poll sites — no new wakeups, worst-case latency = the existing 250ms tick (`COMMAND_POLL`, print.rs:46).

## 3. File-by-file changes

- `src/cli.rs` (`enum SessionAction`, :323): add
  `Stop { /// Session ID (see `maki session list`) #[arg(value_name = "SESSION_ID")] session_id: String }`.
- `src/cmd/mod.rs` (:237 dispatch): `SessionAction::Stop { session_id } => session::stop(&session_id)?`.
- `src/cmd/session.rs`: `pub fn stop(session_id: &str) -> Result<()>` (no StateDir needed — liveness comes from rings, not session files): discover owner → dead/absent: eprintln + `exit(1)`; live: `Commander::start()` + `send(id, Cancel)` + bounded wait for ack → map outcome. Extract pure `fn stop_outcome(ack: Option<AckResult>) -> (ExitCode, &'static str)` for testing. Constants at top: `STOP_TIMEOUT: Duration = 5s` (must exceed ATTACH_WINDOW 1s + 250ms poll + cancel/save time) and the stderr message strings.
- `src/print.rs`: `install_signal_handlers()` at one-shot startup (cfg(unix)); `static SIGNALLED: AtomicBool` + `fn signal_cancelled() -> bool`; add `cancelled |= signal_cancelled();` at :342 (tick branch) and :480 (after events); in the `OutputFormat::Text` arm (:501) `if cancelled { eprintln!("maki: run cancelled"); }` before printing `result_text`.
- Root `Cargo.toml` + bin `Cargo.toml`: `signal-hook = "0.3"` with `workspace = true` (per AGENTS.md dependency rule).
- `maki-shmem/src/control.rs`, `broadcast.rs`: **no changes** — Commander, ack, and ring primitives suffice.
- Docs: `site/docs/content/cli/_index.md` (extend `### maki session`, :123) and `site/docs/content/headless/_index.md` (Sessions section ~:48 + new "Stopping a run" paragraph).

## 4. CLI/wire behavior

```
maki session stop <SESSION_ID>
```
- Ack Ok: exit 0, stderr `maki: session <id> stopped`.
- No owner (no ring carries `<id>`, or owner ring stale/stopped): exit 1, stderr `maki: no running session <id>`.
- Ack NoSession / Rejected (defensive — Cancel should never get these): exit 1, stderr `maki: session <id> refused the stop`.
- No ack within 5s: exit 2, stderr `maki: session <id> did not acknowledge stop`.
- No stdout output. Wire is unchanged: existing `MakiCommand` (signed, `target_session` = id) and `MakiAck` records.

## 5. Semantics & edge cases

- **No live owner of the id**: exit 1 before sending anything (ring scan + `peer_health`). Ended sessions keep their status ring file on disk, so liveness must come from health, not file existence.
- **Mid-turn vs between-turns**: one path for both — the 250ms tick (print.rs:334) guarantees the flag is seen within ~250ms even mid-model-call; `cancelled → break → stop_reason=Cancelled → task.cancel()`; partial turn is saved. Between events, :480 catches it immediately.
- **Two stops racing**: each client has its own haunt ring and matches its own `request_id`, so no ack-slot race. First gets Ok → exit 0; the second may find the owner already tearing down (no ack) → exit 2, or NoSession → exit 1. Cancel is idempotent on the owner. Documented; no locking.
- **SIGINT vs SIGTERM**: today terminal Ctrl-C = default SIGINT kill (verified: no signal handling anywhere; only libc::raise(SIGTSTP) in maki-ui/terminal.rs:317) — no save, child_guard never runs. Decision: both signals share the graceful path; second signal → `exit(128+sig)` (130/143) so a hung cancel is still escapable. Interactive TUI Ctrl-C handling is untouched (crossterm key events).
- **Session already ended**: owner process dead → exit 1 (stale health). Owner alive but session id never existed → no ring carries it → exit 1.
- **SDK-mode run owns the session**: sdk_mode.rs drains commands (verified via grep) → stop works; its stream already reports `stop_reason: cancelled`.
- **TUI-owned sessions**: maki-ui/src/event_loop.rs drains commands (verified) → stop works; it cancels the current run, session stays open. Attach-viewer sessions (no claim) are unaffected.
- **Second stop while owner saves**: owner acks `Ok` immediately on seeing Cancel (print.rs:544-547) before the save completes — stop returns 0 while teardown finishes in the owner; acceptable (the ack means "cancel accepted").
- **Windows**: signal handling is `#[cfg(unix)]`; on other targets `install_signal_handlers` is a no-op and `session stop` still works (ring path needs no signals).

## 6. Tests

Patterns verified: broadcast.rs:614 runs the full two-way round trip in-process (haunt ring `haunt-test-cmd-roundtrip.brng` → owner drain → ack found by request_id, no sleeps); control.rs:337 provides test-ring naming; attach.rs:520 `follows_a_live_owner_and_cancels_over_the_control_ring` is the closest end-to-end template. Waiting is done by bounded polling of ring state with deadlines, never fixed sleeps.

- `src/cmd/session.rs` `#[cfg(test)]`:
  - `stop_outcome_maps_acks_to_exit_codes`: Ok→(0, stopped), None→(2, no-ack), NoSession/Rejected→(1, refused) — assert against the shared message consts.
  - `stop_returns_ok_when_owner_acks`: build an owner `Broadcaster` on a test session ring + publish a signed `Cancel` record via `command_record` + `AuthKey` on a test haunt ring (control.rs:337 helper), run the stop internals with an injected short timeout, assert Ok outcome. Owner drains once on a thread/loop step, mirroring attach.rs:520.
  - `stop_reports_no_session_without_owner`: no matching status ring → NoSession outcome (exit 1 path) without creating a Commander.
- `src/print.rs` `#[cfg(test)]`:
  - `signal_flag_is_set_by_sigterm`: call `install_signal_handlers()`, `libc::kill(getpid(), SIGTERM)`, spin-read the flag until set with a 1s deadline (async delivery — bounded spin, not a sleep), assert true.
- Existing print/attach/shmem tests stay green; no maki-shmem changes so no new shmem tests.

## 7. Docs

- `site/docs/content/cli/_index.md`: under `### maki session` add `stop <SESSION_ID>`: what it does (sends a signed cancel over the control rings, like `maki attach`'s `c`), the stderr lines, and the 0/1/2 exit codes.
- `site/docs/content/headless/_index.md`: in the Sessions section add a "Stopping a run" paragraph: `maki session stop`, SIGTERM/SIGINT both cancel gracefully (session saved, `stop_reason: cancelled` in JSON; one `maki: run cancelled` stderr line in text mode), second signal hard-exits, and that the stop command itself exits 0/1/2.
- Read `site/docs/AGENTS.md` first; match its tone/structure rules.

## 8. Risks & open questions

- **Dependency justification**: no signal crate exists in the tree (grep-verified) and smol has none. Raw `libc::sigaction` + atomics is unsafe and easy to get wrong; `signal-hook` 0.3 is the maintained, tiny, runtime-agnostic wrapper. Deliberately **not** `signal-hook-smol` — the 250ms poll loop already exists, so a plain `AtomicBool` + one blocking thread is simpler (KISS). One new dep, no feature flags.
- **Stop latency floor**: `ATTACH_WINDOW` (1s) delays the first publish by design (control.rs:212-214) — a stop always takes ≥1s; STOP_TIMEOUT 5s leaves headroom for a mid-tool cancel + save. If that proves slow in practice, a follow-up could allow reusing an existing haunt ring, out of scope here.
- **Haunt ring cleanup**: the stop client's `haunt-<pid>.brng` lingers until owners' stale check drops it (5s, control.rs:18) — same as today's TUI/attach behavior; no cleanup code added.
- **Explicit `process::exit` in `session::stop`**: deliberate for exit codes 1/2 with controlled stderr text (main.rs maps errors to exit 1); it's a leaf command with nothing to flush.
- **SIGINT behavior change**: Ctrl-C on `maki -p` becomes graceful (was: instant kill). Called out in docs; escape hatch is the second signal.
- Open question: whether `install_signal_handlers` should also cover sdk_mode in the same PR — default is no (scope), trivial follow-up.

## 9. Effort estimate

**M** — all primitives exist (Commander, signed records, acks, drain path, cancel save path); new code is ~100 lines in `session::stop` (discover + wait + mapping), ~30 lines of signal plumbing in print.rs, ~10 lines CLI/dispatch, plus tests (~120 lines) and two doc sections. The only genuinely new mechanics are owner discovery via status rings and the bounded ack wait, both with in-repo templates to copy.

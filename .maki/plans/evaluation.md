# Evaluation: Plans A, B, C

Evaluated 2026-11-10 against the tree at `/Users/mcp/git/maki_working`, per `AGENTS.md` rules (KISS, minimal bloat, no unnecessary state, tests-in-same-file, dep frugality). Every load-bearing line-number anchor was spot-checked; discrepancies noted inline.

## Plan A — Run budgets (`--max-cost`, `--max-time`)

### 1. Implementation difficulty — 4/5
The agent-loop core is genuinely small and the plan's anchors are real: `turns_exhausted` check at `maki-agent/src/agent/run.rs:418` (helper at :406), `DoneReason` at `maki-agent/src/types.rs:600`, `ledger.totals().cost` is `Option<f64>` (`types.rs:1158`, field at :703), compaction spend already lands in the ledger (`run.rs` ~1156), supervisor spend likewise (`supervisor/mod.rs:808`), and `CancelToken::child()` exists at `maki-agent/src/cancel.rs:123`. Cost enforcement is two loop-top predicates; time enforcement is one child cancel token plus a flag. The bulk is surface plumbing, exactly as the plan says: two CLI→config paths (`sdk_mode.rs:568-570` verified; print path `HeadlessParams` spawn at `print.rs:232` verified), exit-code 3 threading through `print::run` → `cmd::dispatch` (`cmd/mod.rs:196` verified), exhaustive-match sweep, ~6 tests, 3 doc pages. The M (1–2 days) estimate is fair. Deductions: the `AbortSignal` abort-flag plumbing is left as an open design choice, and the plan's "remove the new flags from any ignored list" is imprecise — `warn_ignored_flags` (`src/cli.rs:188`) only warns flags explicitly listed; the real work is plumbing before that call. The estimate does not account for the flag collision below.

### 2. Usefulness — 5/5
This is the stated #1 pain: cron fires unattended `maki -p` with yolo defaults and no cap, so a runaway loop burns real money with no ceiling and a hang burns wall-clock forever. Enforcement in the run loop means every path obeys — one-shot, SDK mode, cron, TUI — with zero per-path enforcement code. CI and SDK orchestrators get a machine-readable signal (`stop_reason` + exit 3). Highest frequency × severity of the three plans.

### 3. Generality & extendability — 4/5
`RunLimits` as a struct on `AgentConfig` is the right abstraction: per-session/per-day budgets, config-file budgets, and per-subagent budgets all become "fill the struct from another source" with no loop changes. Per-turn cost granularity (documented overshoot of one in-flight turn) is the correct v1 tradeoff. Not 5 because v1 has no config-file surface, so the extension points exist but are not yet exercised.

### 4. Plan quality — 3/5
Anchor accuracy is excellent (I found only trivial drift), the semantics section is strong (check ordering before compaction, unpriced-model no-op, supervisor spend counted, per-turn overshoot documented, timer-as-cancel-child with session reuse preserved), and the tests target real behavior. But there is one genuine hole: **`--max-budget-usd` already exists** (`src/cli.rs:178`, hidden, parsed, and listed in `warn_ignored_flags` at ~line 200 — verified: accepted but ignored today). Plan A adds `--max-cost` for the same concept without mentioning it, creating two user-facing flags for one idea — exactly the bloat `AGENTS.md` forbids. Also weak: AgentConfig location hedged ("wherever it lives"), TUI story vague ("if the TUI builds AgentConfig from the same Cli"), cron-path verification deferred to implementation, abort-flag design unpinned.

### Interdependency notes
Standalone value is complete: exit 3 + `stop_reason` are detectable by cron/CI scripts today, no other plan needed. Plan C's `budget_exhausted` variant and `run_ended.stop_reason` become meaningful only once A's new `DoneReason` values exist.

### Re-scoping to shippable v1
Do not add `--max-cost`. Plumb the existing hidden `--max-budget-usd`: parse the string, remove it from the ignored list, set `run_limits.max_cost_usd`. One flag, SDK-compatible naming (it mirrors the Claude Code flag), zero new surface. Keep `--max-time`, the two `DoneReason` variants, and exit 3; cut the compaction-ordering test if the compact mocks make it expensive.

---

## Plan B — `maki session stop` + SIGTERM/SIGINT graceful stop

### 1. Implementation difficulty — 4/5
Every primitive it needs exists and is already tested in-repo: `Commander` (control.rs:208+, `ATTACH_WINDOW` = 1s at :230 verified), signed `command_record`, `MakiAck` matched by `request_id` (`broadcast.rs:172` `pub fn ack`; round-trip test at :618 with ack-by-request_id at :653 — plan's :614/:653 both effectively exact), owner discovery via `ring::session_ring_paths()` with the visitor pattern (`maki-ui/src/attach.rs:296` verified) and `peer_health` liveness (`ring.rs:343`, `attach.rs:424`), the e2e template `follows_a_live_owner_and_cancels_over_the_control_ring` at `attach.rs:520` (exact), and the drain/cancel/save path in print.rs (`COMMAND_POLL` 250ms at :46, cancelled checks at :342/:480, `Cancel → AckResult::Ok` at :544-547 — all verified character-for-character). New code is ~140 lines plus tests; the only genuinely new mechanics are owner-by-id discovery and the bounded ack wait, both with templates. New dep `signal-hook` is already in `Cargo.lock` as a transitive dep, so the tree pays nothing. Not 5 because the signal test (self-kill + bounded spin) and the racing-stop semantics need care, and `signal-hook` is still a new direct dependency.

### 2. Usefulness — 4/5
Fixes two real defects at once. First, the "no graceful external stop" pain: scripts, cron wrappers, and CI today can only SIGKILL `maki -p`, losing the session save and skipping `child_guard` — and the plan verified there is no signal handling anywhere in the tree (only `libc::raise(SIGTSTP)` in maki-ui), so today's Ctrl-C on `maki -p` destroys unsaved state. Second, `maki session stop <id>` gives orchestrators a kill switch with honest exit codes (0/1/2). The attach TUI can already cancel, so the marginal beneficiary is unattended-run operators — slightly narrower than Plan A's audience, but it closes a data-loss bug in the bargain.

### 3. Generality & extendability — 4/5
This is the first CLI consumer of the control channel outside attach, and the machinery it builds (discover owner by session id → publish signed command → bounded ack wait → map outcome) is exactly what any future `session prompt`, `session status`, or remote control command needs — the plan correctly defers `Command::Prompt` relay while reusing its substrate. The `stop_outcome` pure function keeps the mapping testable. Not 5 because v1 ships one command; the generality is latent, not delivered.

### 4. Plan quality — 5/5
The most rigorous of the three: every single anchor I checked was exact, including obscure ones (`print.rs:544-547` ack-Ok-on-Cancel, `ATTACH_WINDOW` at `control.rs:230`, the test name at `attach.rs:520`). Edge cases are enumerated and decided, not hand-waved: racing stops (per-client rings + own `request_id` mean no ack-slot race), stale rings vs dead owners, ack-before-save semantics (documented as "cancel accepted"), second-signal `exit(128+sig)` escape hatch, Windows gating, TUI/SDK ownership of the drain paths (verified: `event_loop.rs:940/963`, `sdk_mode.rs:1059/1064`). The dependency justification is honest and — better than claimed — costs no lock growth. The SIGINT behavior change is called out with an escape hatch. Tests use bounded polling, no sleeps. The one stop-latency floor (≥1s from `ATTACH_WINDOW`) is disclosed rather than hidden.

### Interdependency notes
Fully independent of A and C. Complementary to A: A stops runs on self-imposed limits, B on operator command; both converge on the existing cancel path and produce `stop_reason: cancelled`, so no interaction conflicts either build order.

### Re-scoping to shippable v1
Nothing structural to cut — the plan is already minimal. If forced: defer the one-line text-mode stderr message and the SIGINT-graceful change (ship SIGTERM-only) if the Ctrl-C behavior change worries review, but both are cheap and the escape hatch makes them safe. Keep everything else.

---

## Plan C — `ui.notify_command` external notifier

### 1. Implementation difficulty — 3/5
The emitter module itself is easy (~120 lines, `smol::process` + timeout race), but it has the broadest surface of the three: a maki-config field with parse/merge/resolve wiring (`UiFileConfig` at `maki-config/src/lib.rs:614`, `merge_option!` at :637, resolved `Ui` sibling of `notifications` at :1278, `from_file` at :1350 — all verified), `EventLoopParams` (`event_loop.rs:103` verified), `PrintParams` (`print.rs:155`), threading from `main.rs`, a `From<&Notification>` mapping over a `pub(crate)` enum (`app/mod.rs:248` verified — the bin really cannot name it, and `print.rs` really does depend on `maki_ui` at :54-56), plus a flake-sensitive timeout-race test. The M (~1.5d) estimate is honest about this, but it touches four crates and both entry points, and the emit-site hook in `print.rs` lands next to `total_cost_usd` at :498 (verified exactly). Layering decision (emitter in maki-ui) is sound and well-argued — no new dep direction, maki-ui already owns the notifications domain (`TerminalNotifier`, `terminal.rs:61`).

### 2. Usefulness — 4/5
Closes the notification gap that OSC9 structurally cannot: headless/cron runs end silently today (OSC9/bell are TUI-only — verified), so a cron user has no exit ping without polling. One config key gives every run `run_ended` with cost and session id, and TUI users get push/log/desktop hooks (ntfy, osascript). Slightly below A because A prevents the bad outcome while C reports it, and below B because the headless `run_ended` case overlaps with what exit codes + `stop_reason` (which exist today) already give a shell script — C's unique value is out-of-band push and the TUI events.

### 3. Generality & extendability — 4/5
`NotifyEvent` as a serde-tagged enum with a stdin-JSON contract is a real subscription substrate: new events are new variants, no argv templating means the contract grows without shell-quoting hazards. The emitter is event-source-agnostic (TUI mapping today, print.rs and A's budget variant tomorrow). Not 5: no filtering/selection in v1 means every subscriber receives every event (documented non-goal — fine), and the `From<&Notification>` coupling means TUI event shape is frozen into the wire schema early.

### 4. Plan quality — 4/5
Anchors exact across four crates; privacy contract correctly carried over from the existing notifications docs; the suppression reasoning (external notifier cannot see the terminal, so no focus filtering) is correct and well-justified; honest about the dead `budget_exhausted` variant, the smol-process feature fallback, and the open cancel-fires-`run_ended` question with a one-line fallback. Weak spots: the print.rs config threading rests on an assumption about `main.rs` resolution ("follow it if different" — small but unverified); `run_ended.stop_reason: null` on error/cancel conflates two distinct outcomes for cron consumers (a budget/exited distinction would matter more once A lands); and the plan ships a serde variant nothing can emit yet, which is dead weight under AGENTS.md minimalism even when disclosed.

### Interdependency notes
Partial dependency on A: the `budget_exhausted` variant has no emit site until A lands, and `run_ended.stop_reason` only ever carries `budget_exhausted`/`timed_out` after A exists. Alone, C still delivers `run_ended` (with today's `end_turn`/`cancelled`/`max_turns` values) and the five TUI events — valuable, but its budget story is deferred. Built after A, the emit site and the schema complete in the same change.

### Re-scoping to shippable v1
Drop the `budget_exhausted` variant entirely until Plan A lands — a never-constructed variant is exactly the dead weight AGENTS.md bans, and the variant is a two-line addition later. That alone shrinks the schema, the tests, and the dependency note. Keep TUI five events + `run_ended`.

---

## Ranking

| Rank | Plan | Total | Why |
| --- | --- | --- | --- |
| 1 | B — graceful stop | 17/20 | Best plan quality (every anchor exact, edge cases decided) and it fixes an actual data-loss bug (Ctrl-C/SIGKILL skips save) plus the external-stop gap, at the smallest risk. |
| 2 | A — run budgets | 16/20 | Highest usefulness — directly closes the #1 pain (uncapped unattended cron spend) — but the plan as written collides with the existing `--max-budget-usd` flag and leaves two design decisions unpinned. |
| 3 | C — notify_command | 15/20 | Real value for cron/TUI users, but the broadest cross-crate surface and its budget event is unusable until A exists. |

## Recommended build order

**B → A (re-scoped) → C.**

- **B first**: fully independent, tightest blast radius, fixes silent data loss, and every primitive is pre-tested — fastest shippable win per unit of risk.
- **A second, re-scoped around `--max-budget-usd`**: the dominant pain (cron budgets), and re-scoping it removes the flag collision and the naming debate before code is written.
- **C third**: build after A so `budget_exhausted` gets its emit site in the same series and `run_ended.stop_reason` carries the full vocabulary from day one. If C must go first, ship it without the budget variant.

Sequence bonus: A+B together make unattended runs both self-limiting (A) and externally stoppable (B) with one consistent cancel path underneath; C then reports on all of it through one schema.

## Per-plan re-scope summary

- **A**: replace the new `--max-cost` flag with plumbing the existing hidden `--max-budget-usd` (parse string → f64, remove from `warn_ignored_flags`); keep `--max-time`, the two `DoneReason` variants, exit 3; pin the abort-flag design (plain `Arc<AtomicBool>` on `AbortSignal`) and the cron-path config construction before implementation.
- **B**: no structural cuts; optionally defer SIGINT-graceful (ship SIGTERM-only) if the Ctrl-C behavior change needs review buy-in, keeping the second-signal escape hatch.
- **C**: cut the `budget_exhausted` variant until A lands; decide `run_ended` on cancel explicitly (recommended: emit with `stop_reason: null` only on error, `cancelled` on cancel, so cron consumers can distinguish the two).

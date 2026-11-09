# Plan A: Run budgets (`--max-cost`, `--max-time`)

## 1. Goal & non-goals

Goal: cap a run by spend (USD) and/or wall-clock time. Enforcement lives in the agent loop (`maki-agent`), so every run path obeys automatically: one-shot `maki -p` (print path), SDK stream mode, cron fires, and TUI-driven runs — because they all funnel through the same `AgentConfig`/run loop.

Non-goals (future work): per-session/per-day budgets, budget settings in maki-config files, per-subagent budgets, mid-turn cost checks, TUI budget widgets or warnings.

## 2. Design overview (runtime behavior)

- New `RunLimits { max_cost_usd: Option<f64>, max_time_seconds: Option<u64> }` field on `AgentConfig`, defaulting to none — zero behavior change when unset.
- **Cost**: checked at the top of the run loop each iteration (next to the existing `turns_exhausted` check, `maki-agent/src/agent/run.rs:418`) against `self.ledger.totals().cost`. This is per-turn granularity: the run stops BEFORE the next provider request. Because compaction (`run.rs:1157`) and supervisor spend (`supervisor/mod.rs:808`) both `add` into the same ledger, they are counted with no extra code.
- **Time**: deadline computed from `Instant::now()` at run start; a racing timer task fires a run-scoped abort signal at the deadline, cancelling in-flight work the same way user cancel does (children die via `child_guard`, session is saved). A loop-top `deadline_passed()` check catches the between-turns case.
- New `DoneReason::BudgetExhausted` and `DoneReason::TimedOut` variants; they serialize as `budget_exhausted` / `timed_out` (existing `strum` + `serde rename_all = "snake_case"` derives do this for free).
- On abort: behave exactly like cancel, but with the distinguishing `stop_reason`. Process exit code 3 (0 ok, 1 agent error today). JSON result shape unchanged — `stop_reason` is the signal.

## 3. File-by-file changes

All paths absolute from repo root.

### `maki-agent/src/types.rs`
- Add `RunLimits` struct near `DoneReason` (line ~595): `#[derive(Debug, Clone, Default, PartialEq)] pub struct RunLimits { pub max_cost_usd: Option<f64>, pub max_time_seconds: Option<u64> }`. No `Copy` (two fields).
- Add variants to `DoneReason` (line 600):
  ```rust
  /// The run's cost budget was spent; checked between turns.
  BudgetExhausted,
  /// The run's wall-clock deadline fired mid-run.
  TimedOut,
  ```
- Update the doc comment on the enum to mention budget endings.

### `maki-agent/src/agent/mod.rs` (wherever `AgentConfig` lives)
- Add `pub run_limits: RunLimits` field with `Default` giving `None`/`None`.

### `maki-agent/src/agent/run.rs`
- Fields on the run struct: `started_at: Instant`, `abort: Option<AbortSignal>` where
  ```rust
  struct AbortSignal { trigger: CancelTrigger, timed_out: bool }
  ```
  (`timed_out` distinguishes time abort from cost abort in the `Cancelled` mapping; use a small shared cell — e.g. the flag lives behind the same `Arc` shared state as `cancel.rs::Shared`, or a plain `Arc<AtomicBool>` on `AbortSignal`).
- `run()` (entry that calls `run_loop`, ~line 340-380):
  - If `config.run_limits.max_time_seconds` is set, spawn a `smol` timer task that sleeps until the deadline, sets `timed_out = true`, then fires the abort trigger. Register the abort trigger as a **child of the run cancel token** (`CancelToken::child()` at `maki-agent/src/cancel.rs:123`) so firing it cancels the run exactly like user cancel; drop/abort the task when the run ends.
  - In the `Err(AgentError::Cancelled)` arm (line 373-376): if the abort signal is set, return `DoneReason::TimedOut` (timer) instead of `Cancelled`; still run `sanitize_cancelled_history` — history cleanup is identical.
- New helper next to `turns_exhausted` (line 406):
  ```rust
  fn budget_exhausted(&self) -> bool {
      self.config.run_limits.max_cost_usd
          .is_some_and(|max| self.ledger.totals().cost.unwrap_or(0.0) >= max)
  }
  fn deadline_passed(&self) -> bool { /* started_at + max_time elapsed */ }
  ```
- `run_loop` (line 412): right after the `turns_exhausted` check add, in order: `budget_exhausted` → `Ok(DoneReason::BudgetExhausted)`, then `deadline_passed` → `Ok(DoneReason::TimedOut)`. Order matters: budget check before `try_auto_compact` so an over-budget run doesn't spend again on compaction.
- Fix any now-exhaustive `match`es over `DoneReason` this crate exposes.

### `maki-agent/src/cancel.rs`
- Possibly expose `is_cancelled` on `CancelTrigger`-held shared state or a tiny `abort_flag()` accessor if `Shared` gets the flag field. Keep additions minimal.

### `src/cli.rs` (next to `max_turns` at line 130)
```rust
/// Stop the run once its spend reaches this many USD
#[arg(long)]
pub max_cost: Option<f64>,
/// Stop the run after this many seconds of wall-clock time
#[arg(long)]
pub max_time: Option<u64>,
```

### `src/sdk_mode.rs` (~line 569)
- Extend the existing block:
  ```rust
  if let Some(max) = cli.max_turns { config.max_turns = Some(max); }
  config.run_limits.max_cost_usd = cli.max_cost;
  config.run_limits.max_time_seconds = cli.max_time;
  ```
- Check `cli.warn_ignored_flags()` (called just above): remove the new flags from any "ignored" list so they are honored in SDK mode.

### `src/print.rs` / `src/cmd/tui.rs` (print path; `cmd/tui.rs:428` calls `print::run`)
- Set `config.run_limits` from `cli` wherever the print path builds `AgentConfig` (the `HeadlessParams.config` at `print.rs:232`).
- Exit code 3: `print::run` already captures `stop_reason` (`print.rs:305, 471, 489, 512`). Change its return to carry the outcome (e.g. return `(PrintResult-ish, stop_reason)` or a small `PrintOutcome` enum) so `dispatch` (`src/cmd/mod.rs:196`) can `std::process::exit(3)` when `stop_reason` is `BudgetExhausted | TimedOut`. Text format: one stderr line, e.g. `run stopped: budget exhausted ($1.03 spent)`. JSON/stream formats: nothing extra — `stop_reason` is already serialized in the result event (`print.rs:599`).
- Keep the JSON `PrintResult` fields unchanged (`print.rs:70-82`).

### TUI interactive runs
- No new UI. If the TUI builds `AgentConfig` from the same parsed `Cli`, the flags apply; budget abort ends the run like a stop with a visible `DoneReason` in the existing done/reason rendering. No bespoke budget UX (non-goal).

## 4. Data shapes

- `stop_reason` serialization (snake_case via existing derives): `end_turn`, `max_tokens`, `max_turns`, `cancelled`, `compact`, `dropped`, `supervised`, **`budget_exhausted`**, **`timed_out`**.
- JSON result event (print path): unchanged fields (`type`, `subtype: "success"|"error"`, `is_error`, `duration_ms`, `num_turns`, `result`, `stop_reason`, `session_id`, `total_cost_usd`, `usage`). `is_error` stays `false` on budget/time aborts; `subtype` stays `"success"`; exit code 3 is the process-level signal, `stop_reason` the in-band one.

## 5. Semantics & edge cases (decided)

- **Per-turn overshoot**: cost is only checked between turns; the final in-flight request may push spend past `--max-cost`. Documented behavior ("stop before the NEXT request"), not fixed.
- **Timer vs cancel token**: the timer fires a run-scoped child of the run cancel token, so mid-turn it behaves identically to user cancel (provider request aborted, `child_guard` kills children, session saved); only the `DoneReason` differs (`TimedOut` vs `Cancelled`) via the abort flag checked in the `Cancelled` arm. Between turns the loop-top `deadline_passed()` check short-circuits without ever entering a turn. Firing the session-level token is deliberately avoided so the session stays usable after a timed-out run.
- **Cost on unpriced models**: `totals.cost` is `None`/0 on unpriced models (`run.rs:497` comment, "Zero on an unpriced model"), so `--max-cost` is a no-op there — documented; `--max-time` still works.
- **Budget hit while subagents run**: subagent/tool spend lands in the same ledger (`ledger.add` at `run.rs:617` folds child usage), so it is seen at the next turn boundary; mid-run, only the time limit can cut a turn short (via cancel), and that kills children through the existing `child_guard` path.
- **Supervisor spend**: added to the same ledger (`supervisor/mod.rs:808`), so it counts toward `--max-cost` automatically. If the supervisor halts first, its existing `Supervised` reason wins (first cause to fire).
- **Which run paths accept the flags**: top-level `Cli` flags applied in both `sdk_mode.rs` and the print path. Rationale: `--max-turns` is nominally SDK-only only because the print path never applied it — an accident of plumbing, not a design; `run_limits` enforcement sits in the loop anyway, so both paths honor it once config is set. TUI interactive runs get it for free if they share the `AgentConfig` construction; otherwise they're unaffected (no TUI flag surface).
- **Ordering in `run_loop`**: budget/time checks sit after `turns_exhausted` and before supervision delivery and `try_auto_compact`, so nothing spends once a limit is already hit.
- **Exit codes**: 0 = ran to completion (any `DoneReason` that is not an abort), 3 = budget/time abort, 1 = agent error (existing). `Cancelled` keeps exiting 0 as today (user-initiated, not a failure).

## 6. Tests

All in existing `#[cfg(test)]` modules, `#[test_case]`, snake_case, no sleeps beyond a short real deadline against a parking provider (no `thread::sleep`).

### `maki-agent/src/types.rs`
- `done_reason_serializes_budget_and_timeout`: assert `serde_json::to_string(&DoneReason::BudgetExhausted)` == `"budget_exhausted"` and `TimedOut` == `"timed_out"` (shared consts for the strings).

### `maki-agent/src/agent/run.rs` (existing mock infra: `run_agent(provider, max_turns)` at line 1634, `stop_continuations_are_bounded` at 2921)
- `cost_budget_stops_before_next_request`: MockProvider priced so turn 1 crosses `max_cost_usd`; assert `DoneReason::BudgetExhausted` and `num_turns == 1`.
- `cost_budget_unset_runs_to_completion`: same provider, `RunLimits::default()`, assert `EndTurn`.
- `cost_budget_ignores_unpriced_model`: MockProvider with `cost: None`; assert the run reaches `EndTurn` despite a tiny `max_cost_usd`.
- `time_budget_reason_maps_from_cancelled_abort`: fire the abort trigger with `timed_out = true` mid-turn (provider parks on the cancel token, no sleep needed — it completes when cancellation fires); assert `DoneReason::TimedOut`, not `Cancelled`.
- `timer_fires_time_budget`: `max_time_seconds` small (e.g. 1s) with a provider that blocks until cancelled; assert `TimedOut` and that total spend is bounded (no second request).
- `budget_check_ordering_does_not_compact_over_budget` (if cheap with existing compact mocks): over-budget run does not trigger another compaction.

### `src/print.rs` (if exit-code logic is unit-testable; otherwise covered by the dispatch change)
- `stop_reason_maps_budget_abort_to_exit_three`: assert the outcome→exit-code mapping fn returns 3 for `BudgetExhausted`/`TimedOut`, 0 for `EndTurn`/`Cancelled`.

## 7. Docs

Hand-written docs must follow `site/docs/AGENTS.md` (read it before writing; its style/tone/structure rules govern wording).

- `site/docs/content/cli/_index.md`: add `--max-cost <USD>` and `--max-time <SECONDS>` next to where flags are listed; remove the claim that `--max-turns` is the only run limit / note these apply to one-shot and SDK runs.
- `site/docs/content/headless/_index.md`: document exit codes (0 ok, 3 budget/time abort, 1 error) and the new `stop_reason` values `budget_exhausted` / `timed_out`; state the per-turn overshoot guarantee ("spend can exceed the cap by at most one in-flight turn") and that `--max-cost` is inert on unpriced models.
- `site/docs/content/token-economy/_index.md`: one short paragraph on run budgets if the page discusses spend control (check when editing; skip if it does not fit the page's structure).

## 8. Risks & open questions

- **Abort-flag plumbing**: wiring the timer's abort through `cancel.rs::Shared` vs a separate `Arc<AtomicBool>` — small design choice at implementation time; the mapping test pins the behavior either way.
- **Exhaustive `DoneReason` matches** beyond the grepped sites (TUI rendering, sdk_mode mapping, status feed) will surface at `cargo check`; all need a sane arm (render like `Cancelled`/generic).
- **Timer task lifetime**: must be aborted on run end or it can fire into the next run of a reused agent; registering the trigger as a run-scoped child plus dropping the task handle in `run()` covers it — worth a focused test.
- **Cron path**: verify during implementation that cron-driven runs build `AgentConfig` through the same construction the flags reach, or explicitly document that cron budgets come later (config-file budgets = future work).
- **Sub-second `--max-time`**: documented minimum granularity is seconds; fractional values are truncated (u64).

## 9. Effort estimate

**M (1–2 days).** The agent-loop core is small (one struct, two loop-top checks, one cancel-arm remap, a timer task — all inside an existing, well-tested file with mock infrastructure ready: `run.rs:1634`). The bulk is plumbing and surface: CLI flags into two run paths, exit-code 3 threading through `print::run` → `cmd::dispatch`, sweeping exhaustive `DoneReason` matches, ~6 tests, and three doc pages.

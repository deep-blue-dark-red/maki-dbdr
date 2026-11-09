# Remediation Plan: Audit P0 + P1 Fixes

## Context
A 9-subagent audit (performance & correctness) of the full 252K-line workspace + Lua plugins found 2 P0s, 17 P1s, ~40 P2s. Both P0s crash the new uncommitted `plugins/workflow/` on normal paths. The full report was delivered in-session; this plan fixes P0 + P1 only (P2s remain report-only). Each fix was verified by reading the actual code (quotes in the audit).

## P0 — plugins/workflow (uncommitted work)
1. **`plugins/workflow/harness.lua:270`** — no-output path calls `show({ { NO_OUTPUT, "dim" } })`; `show` pushes the span *table* into `parts` which `stdout_text()` `table.concat`s → throws, `on_record` never fires. **Fix:** don't route through `show` — call `view:append_text(NO_OUTPUT)` directly (pattern already used in the invalid-output path at :255), keeping `parts`/`stdout_text()` text-only.
2. **`plugins/workflow/harness.lua:116`** — `MAX_SCHEMA_ERRORS` is an undefined global (only exists as a local in `plugins/subtask/init.lua:21`). **Fix:** define `local MAX_SCHEMA_ERRORS = 3` near the other harness constants.

## P1 — providers (streaming + auth)
3. **`maki-providers/src/providers/openai_compat.rs:661`** — every SSE chunk parsed twice (`sse_error` full-parse sniff before the real parse). **Fix:** cheap `data.contains("\"error\"")` prefilter before calling `sse_error` (behavior preserved, halves per-token parse cost).
4. **`google.rs:603-614`** — Gemini mid-stream errors + `promptFeedback.blockReason` swallowed as empty-Ok turns. **Fix:** detect error objects (serde `Option` field or gated sniff) → return the Api error; detect `blockReason` → finish turn with a descriptive error so retry logic sees the cause.
5. **EOF-as-success** (`anthropic/mod.rs:617`, `openai_compat.rs:652`, `bedrock.rs:647`) — clean EOF without the completion sentinel (`message_stop` / `data: [DONE]` / bedrock end marker) returns Ok with a partial message; truncated tool calls can execute with `{}` args. **Fix:** track sentinel-seen per stream; on EOF without it, return a retryable stream-truncated error.
6. **OAuth tokens deleted on transient failure** (`openai/auth.rs:301`, `xai/auth.rs:220`) — any refresh error → `delete_tokens`. **Fix:** classify refresh errors: only `invalid_grant`/`invalid_client` (and 400-family credential rejections) delete tokens; transient (network, 429, 5xx) logs a warning and falls through to API-key fallback with tokens kept. Add a small `is_credential_rejection(&AgentError)` helper next to the existing `RetryState`/`retry_kind` classification in `error.rs`.

## P1 — maki-agent
7. **`agent/history.rs:181`** — `publish()` deep-clones the whole `Vec<Message>` per push (O(n²)/session). **Fix:** reuse the previously published `Arc<Vec<Message>>` when `Arc::strong_count == 1` (no live readers) and `Arc::make_mut`-push into it; only deep-clone when a consumer still holds the old snapshot. Appends become O(new data) when idle.
8. **`types.rs:900`** — `SharedBuf::append` uses `Arc::make_mut` per line while the UI holds a snapshot → O(n²) streaming output. **Fix:** keep the plain `Vec` as source of truth; publish an `Arc` snapshot on `read_if_dirty` (per-tick copy) instead of make_mut-per-line.
9. **`tools/grep.rs:96-156`** — `limit` applied only after the whole walk; unbounded accumulation. **Fix:** shared `AtomicUsize` of collected groups; once the limit is hit, stop matching and raise `WalkState::Exit` (mechanism already exists in the walk).

## P1 — maki-lua
10. **`runtime.rs:1153-1199`** — keybind/autocmd/describe scopes run detached (`CancelToken::none()`), so the 50 ms watchdog never interrupts them; one plugin infinite loop wedges the TUI permanently. **Fix:** arm the existing `kill_due` infra on these detached scopes with a generous deadline (constant, e.g. `DETACHED_KILL_DEADLINE`; describe keeps its existing 3 s outer bound) so the watchdog can raise an interrupt.
11. **Lua `print` corrupts ACP stdout** (`runtime.rs` VM spawn vs `maki-acp/src/server.rs:122`) — stock `print` writes raw text to process stdout. **Fix:** in the maki-lua runtime setup, replace global `print` with a version routed to `tracing` (fixes ACP framing and TUI garbling in one place).

## P1 — maki-ui
12. **`lib.rs:108`** — no panic hook; panics restore the terminal invisibly. **Fix:** `std::panic::set_hook` before `TerminalGuard::init` that restores the terminal then prints the panic info to stderr.
13. **`components/input.rs:823` + `app/mod.rs:874`** — `TextBuffer::value()` (`lines.join`) re-allocates every loop iteration; height/wrap computed twice per frame uncached. **Fix:** memoize `value()` on `buffer.revision()`, and cache `total_visual_lines`/wrap on (revision, width) like the existing render cache.

## P1 — maki-config
14. **`providers.rs:386`** — `save()` uses bare `fs::write`. **Fix:** `maki_storage::atomic_write` (crate pattern used everywhere else).
15. **`providers.rs:339`** — exiting `load()` called from mid-session paths. **Fix:** switch the mid-session callers (`maki-providers/src/providers/model.rs:372`, `zai/mod.rs:214`, `openai/platform.rs:471`) to `load_or_default()` with a `warn!`.

## P1 — text / shmem crates
16. **`maki-markdown/src/render.rs:211`** — memoized `highlight_block` has zero production callers; per-frame re-highlight + `.to_vec()` clone. **Fix:** route `code_segments` through `maki_highlight::highlight_block` (theme-keyed memo), avoid the per-frame deep clone on the incremental path.
17. **`maki-shmem/src/broadcast.rs:352`** — chunked chat drops trailing bytes when char-boundary backoff shrinks pieces below the assumed 480 B. **Fix:** build the pieces first, then publish with the actual piece count (reserve slack in `count` or derive `count` post-split).

## P1 — workflow plugin (beyond P0s)
18. **`plugins/workflow/init.lua:359`** — `handle_test` runs `harness.run` without `pcall`; throws strand semaphore permits (P0 #2 guarantees throws during authoring). **Fix:** pcall per case + `permit:release()` on error, mirroring `handle_run`.
19. **`plugins/workflow/harness.lua:194`** — cancel hooks accumulate per task; cancelling mid-test rewrites completed cases' ok records to "cancelled" and appends falsified ndjson lines. **Fix:** add a `recorded` flag set once `on_record` has fired; the on_cancel hook becomes a no-op for terminal records (making accumulated hooks idempotent).

## Bonus one-liner (uncommitted-diff residual)
20. **`maki-storage/src/sessions.rs`** — add `#[serde(default)]` to `ScannedHeader.created_at` so old `scan_cache.json` files still parse (avoids a one-time full rescan of every session dir on upgrade).

## Verification
- `just check` → `just lint` → `just test` (workspace, per AGENTS.md ordering)
- Workflow plugin: `cargo test -p maki-lua workflow` (the uncommitted spec harness covers it); manual sanity: a workflow returning a value with no print, and one failing schema validation, must both record correctly in runs.ndjson
- Providers: targeted `cargo test -p maki-providers` (streaming parsers have existing fixtures; add none unless required by the sentinel change)
- P2 findings from the audit remain documented in the session report for later triage

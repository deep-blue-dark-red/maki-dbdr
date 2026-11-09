# v7-upstream-mining backlog (SYN, rev 1)

Scores: impact/effort 1-5. Source reports: tasks/R1..R6/attempt-1.md.

## Tier 1 — implement now (waves A/B/C)

| id | item | upstream | I/E | files |
|----|------|----------|-----|-------|
| T1 | fuzzy_replace linear (byte-identical base, verbatim port + tests) | 8afd76cd | 4/1 | plugins/lib/maki/fuzzy_replace.lua, plugins/edit/tests |
| T2 | deny unanswerable permission prompts + deny-rule reason naming | 9c22cc2c, 0e0557f2 | 4/1-2 | maki-agent/src/permissions.rs, run.rs, maki-lua/src/api/agent.rs |
| T3 | anthropic model paging (has_more default + stuck cursor) + auth expires_at=0 | 71c3c814, 548ef349, a15c6db8 | 2/1 | maki-providers anthropic/mod.rs, maki-storage auth.rs |
| T4 | safeenv + sleep(0) yield + htmd off lua thread | 6b750320, 824fead9(sub), 571d970b | 3/1 | maki-lua runtime.rs, api/async.rs, api/text.rs |
| T5 | doom-loop input normalization + sync_model full compare | b9147e7c, 8aa4e812 | 3/2 | maki-agent tool_dispatch.rs, run.rs (after T2) |
| T6 | interpreter abs-path writes + memory edit hint + code_exec append check + bash cwd un-bake | 8f4415c5, dfd90b0d, affe0f06, c18221ed(sub) | 3/1 | maki-interpreter runner.rs, plugins/{memory,code_execution,bash} |
| T7 | session list --json + just install + killpg warn | 931c72b9, ababf8c6, 05a29528 | 2/1 | src/cmd/session.rs, cli.rs, justfile, maki-agent child_guard.rs, mcp/mod.rs |
| T8 | per-provider top_p | d54dddd0 | 3/2 | maki-config providers.rs, maki-providers body builders |
| T9 | SessionTitleChanged autocmd (+title in status feed) | 7337dc8c | 3/2 | maki-ui event_loop.rs, maki-lua api/autocmd.rs |
| T10 | draft parking on chat switch | c8553875 | 3/2 | maki-ui chat.rs, app/mod.rs |
| T11 | MCP oauth https callback (base byte-identical) | 25b3d512+0c820969 | 2/2 | maki-agent mcp/config.rs, oauth/* |

## Tier 2 — status after run 2 (2026-11-02)
- DONE (run 2): MCP deferred tools (T12, run 1); spawn+watchdog 8c4132e7/824fead9 (D1); (nil,err) convention 72e73de6 (D2); deadline pause de927f2b + Esc user_message 6db2fe69 + jiff 6aa5d82e (D3); pending_thinking 31394541 + tips 6808229d + delete-current-session 1e290d8b (D4); delete completed tasks ad0f7d15 (D5)
- STILL OPEN:
- MCP deferred tools cache warm c18221ed (I5/E3; biggest cache win, fork is cache-obsessed)
- plugins/async rewrite on spawn (primitives landed in D1): delete defer_fn workaround, manual runner bookkeeping, KILL_QUEUED_MSG path
- background spend accounting d822928f (I3/E4: needs BackgroundSessions foundation; fork-side attribution fix in maki-ui app/mod.rs TurnComplete possible standalone)
- notify-rust ff00bf41 (I3/E3, dep decision: dbus/objc system deps vs fork minimal-dep stance)
- aeaeb494 tips per loaded plugin (near-moot for fork builtins)
- dep hygiene: smol re-exports 4d8d6c95 (2 lines in now-unlocked api/async.rs), rustix de3176e2, std equivalents 312b92b6 (needs MSRV 1.88->1.89 policy decision); jiff DONE

## Tier 3 — rejected / fork-better / moot (with reasons)
- live_session registry + background sessions + Permission::Agent (a0c12f8b/c52ef5b5/e556697a): right direction but E4 architectural; fork listen/steer UX at parity; do after spawn lands
- provider Lua plugins registry (a47f16f4 etc.): E5; fork Rust providers + wire_log present_better for debugging; staged adoption later for merge convergence
- streaming segments refactor 11de835f: fork already caches WrapIndex + slices pre-Paragraph
- thinking persistence a7b1e412: fork present_better (per-folder + session_defaults)
- image drops 203fbb5f: fork present_better (batch shell_words)
- hide context updates ad6e15a8 + provider-scripts popup d4e235e1: moot, fork never got those mechanisms
- net.connect/net_hosts 18896adc/c5b319a8: no fork consumer
- pack lock retry e8bb9d71, ACP auth 2e58ed8d, plugin token refresh 899813e2: already present / N/A
- /tasks background section 8573f0ec: depends on background sessions (Tier 2 chain)

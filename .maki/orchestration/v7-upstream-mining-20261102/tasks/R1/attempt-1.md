# R1 attempt 1 — lua-async comparison (accepted evidence pending spot-check)
Worker: zhipuai-coding-plan/glm-5.3-flash, thinking high. Model: inherit.
Key claims:
- Watchdog slice-kill (824fead9): fork partial. Fork runtime.rs:1077-1133 watchdog lacks per-poll slice tracking; upstream SLICE_WARN=1s/SLICE_KILL=5s runtime.rs:103-109, begin/end_slice in ScopedFuture::poll :1686,1696, Blame/PluginEnvs :1299-1360. impact 4 effort 3.
- maki.async.spawn (8c4132e7): fork absent; plugins/async works around via defer_fn (init.lua:10-13, pump 167-176, slots/kill bookkeeping 120-176). Upstream api/async.rs:150-164 spawn/cancel, SpawnedTasks CancelMap runtime.rs:1818,2114-2195. impact 4 effort 3.
- ActiveTask RAII fix (same commit): fork present_worse — TaskScope::new keeps persistent install (fork runtime.rs:1210-1233, stale-handle caveat :1195-1198). impact 3 effort 2. Prereq for spawn.
- sleep(0) yield fix: fork absent, api/async.rs:214-217 vs upstream :277-281. impact 2 effort 1.
- net.connect / net_hosts ports: absent, low impact for fork today (no consumer). skip.
- safeenv (6b750320): absent, one line runtime.rs build_env fork :2482-2499. impact 3 effort 1.
- (nil,err) convention (72e73de6): absent; fork fs.read throws (fs.rs:124), bash plugin bare jobstart probe plugins/bash/init.lua:112-118. impact 3 effort 2.
- Background sessions registry (c52ef5b5) in background.rs: overlaps fork async/subtask concepts; defer to R2.
Verdict: fork plugins/async COMPLEMENTS upstream primitives; spawn+watchdog would make it simpler+safer.

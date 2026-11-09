# R2 attempt 1 — task/subagent system comparison
Worker: zhipuai-coding-plan/glm-5.3-flash, thinking high.
Architecture: upstream = Rust BackgroundSessions registry (maki-lua/src/background.rs:17-105) on per-session live registry (maki-agent/src/live_session.rs:22-241, SessionMailbox+AgentSeed), SubagentInbox (inbox.rs:44-52), TurnBilling -> UiAction::BackgroundUsage, /tasks Background section + Ctrl+D delete. Fork = Lua session object + steering channel: plugins/subtask listen() (api/agent.rs:1223-1243) -> drive_session, submit_to_subagent (app/mod.rs:2196-2245), per-task flume SteerSource, Esc pause. Fork async = model-facing fire-and-forget jobs (upstream lacks). No entanglement with fork's deleted/renamed files — both sides rewrote the same hot files instead.
Top findings:
- 9c22cc2c deny unanswerable permission prompts: fork absent, impact 4 effort 1 — fork session() always creates fresh answer channel (api/agent.rs:656); run.rs:908 only reauth checks None. HIGHEST value/effort. COPY FIRST.
- c52ef5b5 ctx-less background sessions: fork partial impact 4 effort 4 (needs live_session.rs). adapt later.
- d822928f background spend in totals: fork partial impact 3 effort 2 — fork bills any envelope at app/mod.rs:2473, misattributes across /new; port UiAction::BackgroundUsage + session-keyed billing, bypasses stale run_id gate (event_loop.rs:1009). copy.
- 8573f0ec /tasks background section: absent impact 3 effort 3; cherry-pick into fork plugins/subtask picker; do NOT restore upstream plugins/task (name collision /tasks + C-x, picker.lua shared require namespace).
- fabeab6d message queueing: fork present_worse — mechanism exists (submit_to_subagent->SteerSource->interrupt), only polish missing (images refused, no inbox panel, no dropped notice). skip core.
- c8553875 draft parking: absent impact 3 effort 2 (one Chat field + save/restore). copy.
- e556697a Permission::Agent gate: conflicts (fork gates structurally — agent.* only inside tool handler). adapt when background lands.
- a0c12f8b live_session registry: present_worse impact 4 effort 3; foundation refactor; fork still ships mailbox.rs (no seed, no plan-write block). adapt.
- ad0f7d15 delete completed tasks + storage purge: absent impact 2 effort 2; guard vs 588bd592 resurrect race and sessionlog rewrite. copy.

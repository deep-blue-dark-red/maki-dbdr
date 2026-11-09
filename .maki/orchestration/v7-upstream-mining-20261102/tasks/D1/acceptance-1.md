# D1 acceptance 1 — ACCEPTED
- D1-a spawn/watchdog semantics: PASS — V1 rubric 2/3/4 pass with citations (no gate slot, no deadline inheritance, drain_barrier held-only, clear cancel+PluginEnvs remove, revive on load, error flash dedup vs stuck kill; core fns byte-identical to upstream per reviewer diff).
- Integrated gate: cargo test -p maki-lua (286 plugin_host incl. 9 new spawn/watchdog/flood tests) + -p maki-agent green; just check/lint green.
- Deviations accepted: fork kept let _gate_guard shape (no SlotCovered semantics change), GATE_WAIT_REPORT_THRESHOLD moved into admit, dispatcher delivery pump wrapped via scope_future, api/util/dispatch.rs + docs.rs touched (required by contract change), AGENTS.md hunk deferred to plugins/async rewrite.

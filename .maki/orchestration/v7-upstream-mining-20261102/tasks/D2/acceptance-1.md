# D2 acceptance 1 — ACCEPTED
- D2-a: PASS — all listed APIs return (nil, stable-string) on runtime failure; throws preserved where upstream keeps them; 10 integration tests in NEW api_errors.rs; V1 rubric 7 pass.
- Repair (coordinator, from V1 must_fix): plugins/ast_grep/init.lua pair-convention guards (2 sites), plugins/bash/init.lua rtk nil-id guards; stylua + spec green.
- Cross-worker seam fixed by coordinator: plugin_host.rs jobstart test rewritten to pair probe.
- Follow-ups recorded: aeaeb494 tips-per-plugin; hooks doc moot in fork (lua-api regenerated with pair convention).

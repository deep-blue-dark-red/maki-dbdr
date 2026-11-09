# D3 acceptance 1 — ACCEPTED
- D3-a: PASS — cancel_during_user_message_layer_keeps_the_message_out + time_on_a_permission_prompt_does_not_spend_the_deadline green; V1 rubric 5/6 pass (deadline.rs byte-identical to upstream; infinite approval wait is upstream's deliberate design, cancellable via ctx.cancel).
- humantime dropped workspace-wide (Cargo.lock clean); maki.ui.humantime Lua name kept; format change >=1 day renders hours, no test asserted old format.
- Queued-command call site left bare '?' matching upstream — Cancelled reaches finish() via run()'s result.

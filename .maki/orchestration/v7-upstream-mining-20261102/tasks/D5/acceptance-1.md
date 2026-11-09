# D5 acceptance 1 — ACCEPTED
- D5-a: PASS — main/running refusals via consts, storage rewrite only when changed, focus/chat_index shifts tested (drops-everywhere, refuses-without-touching, shift-keeps-focus, draft-restore); V1 rubric 9 pass incl. docgen match.
- Two required one-line out-of-scope edits accepted (TaskRequest::Remove in api/util/command.rs, dispatch arm in event_loop.rs) — fork layout.
- Bundled upstream picker reorder (newest-first) ported with spec updates; ad0f7d15 file_picker test hunk omitted (test-only, fork diverges).

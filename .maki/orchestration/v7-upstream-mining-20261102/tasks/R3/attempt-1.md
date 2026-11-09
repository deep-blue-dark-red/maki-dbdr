# R3 attempt 1 — provider Lua plugins analysis
Worker: zhipuai-coding-plan/glm-5.3-flash, thinking high.
Upstream arch: codecs stay in Rust (providers/codec.rs:433 dispatch); providers become maki.provider.register(decl) Lua plugins (api/provider.rs:624-780): static table (slug, codec|base, base_url, api_key_env, models, pricing, thinking dialect) + hooks (auth/list_models/build_body/map_error/fetch_usage/login/logout). Two-generation registry (plugin.rs, 2918 lines; PROVIDERS atomic swap :483-521, append-only AUTH :466-471). plugin.toml net_hosts. providers.toml plugin='<owner>' ownership. Builtins -> plugins/ Lua (~50-130 lines each), ~4k Rust lines deleted, goldens replace tests.
Fork: pre-refactor — providers.d scripts (dynamic.rs 1105 lines), Rust builtins incl. fork tensorx.rs, no maki.provider API, no top_p, no plugin owner field.
Findings:
- Registry+API: impact 4 effort 5 — adapt staged, not now.
- Builtins->Lua: conflicts (fork tensorx.rs 324 lines vendor-prefix logic); adapt opportunistically per-provider (openrouter, deepseek first). Value = merge convergence, not features.
- plugin ownership: skip until registry.
- top_p (d54dddd0): impact 3 effort 2 — independently portable now: config field + top_p_for() + thinking-gated body lines. COPY.
- migrate providers cmd: skip until script runner deleted.
- wire_log vs goldens: fork present_better — wire_log sits BELOW codec layer (providers/mod.rs:489-530, TeeBody :543) so survives Lua migration for chat traffic; only ctx.get_json side-calls bypass. KEEP.
- aa_scores: orthogonal, flows through same spec() path. no action.

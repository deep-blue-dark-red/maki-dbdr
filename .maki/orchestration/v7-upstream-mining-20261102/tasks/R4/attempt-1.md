# R4 attempt 1 — performance audit
Worker: zhipuai-coding-plan/glm-5.3-flash, thinking high.
- 8afd76cd fuzzy_replace linear: fork plugins/lib/maki/fuzzy_replace.lua BYTE-IDENTICAL to upstream pre-fix (diff vs 8afd76cd^ = 0). Four quadratic spots: per-char utf8.codes normalize :205-236, indentation_flexible slice+strip :400-404, block_anchor O(n^2) :451-461, normalize_whitespace(joined) per window :513. impact 4 effort 1. COPY VERBATIM + upstream tests.
- c18221ed MCP deferred tools cache: fork absent — client-mode deferral pushes loaded defs into tools array (mcp/mod.rs:372-410) rewriting cached prefix per load; fork also bakes cwd into bash description (plugins/bash/init.lua:174,256). Upstream measured 29k cache-write tokens/turn -> 267. impact 5 effort 3, adapt (fork drifted 135-402 lines). EASY SUB-PART: un-bake cwd from bash description.
- 6b750320 safeenv: fork absent, one line runtime.rs:2487-2497. impact 2-3 effort 1. COPY.
- 11de835f streaming segments: fork partial — already caches WrapIndex (segment.rs:59,108-114) and slices before Paragraph (render.rs:110-142); upstream commit now structural only. SKIP.
- 4d4d6c95 smol re-exports: fork Cargo.toml:152-156 declares async-io/lock/process. effort 2 impact 1. copy low prio.
- de3176e2 rustix: fork partial (rustix already dep Cargo.toml:146, only maki-lua uses). effort 2 impact 2. adapt.
- 312b92b6 std equivalents (fs4->try_lock, EXDEV->ErrorKind, isatty->IsTerminal, serde_json dev-dep): needs rust-version 1.88->1.89 (toolchain 1.99). effort 2 impact 1. copy low prio.
- 6aa5d82e jiff durations: user-visible format change (1day->24h). effort 1 impact 1. copy low prio.
- 05a29528 killpg warn: fork child_guard.rs:59-65, mcp/mod.rs:1332-1335 ignore results. effort 1 impact 1. copy.

# Paste-by-Reference: Related Work and Break-Even Analysis

Status: RESEARCH NOTE (2026-11-12). Positioning and economics for the
`paste`-by-reference primitive in this harness, not a claim of novelty.

Read-side analogue in the sibling `dotmodel2vec` repo: `Automatic row dedupe on
long documents (repeated rows gathered once)` (`README.md:40`, `README.md:208`)
and `rose`'s `row-ID streams` (`README.md:28`). Those paths are relative to that
repo, not this one.

---

## 1. Mechanism

The harness gives the model an action that expands a reference into text the
model has already emitted. The model prospectively marks a span at its first
occurrence; the harness stores it in a session-scoped reference table; later the
model emits `paste(ref)` instead of the tokens.

```
emit : "... see README.md for setup ..."      + mark(p1, "README.md")
later: "... see " + paste(p1) + " and docs/"   -> "... see README.md and docs/"
```

Formally this is **common-subexpression elimination over the output token
stream**, or an LZ78-style explicit dictionary whose phrases the model
registers prospectively. It differs from LZ77 in three ways: the encoder (model)
chooses the phrase boundaries, references are stable names rather than
`(distance, length)` back-references, and the decoder (harness) is deterministic.

Three properties follow from `paste` being a **discrete action outside the
vocabulary** rather than a sampled token:

- no model changes, fine-tuning, or verification step;
- expansion is byte-exact (the span never re-passes through generation);
- no probability mass is split across multiple encodings of the same string.

That last point is the main design argument; see §3.1.

## 2. What this is not

| Layer | Examples | Who finds the duplicate |
|---|---|---|
| Inference engine | prefix caching / RadixAttention, PLD, REST, SuffixDecoding, CopySpec | the system |
| Input-side token compression | LTSC, zip2zip (first zip), Campos et al., `delta` | an external compressor |
| Learned copy actions | Copy That!, CopyNext, CopyNet, CPLM | the model, from the **input** |
| Harness clipboard / handles | Agent-clipboard, ContextPack, DTOC, TOAP, ClawVM | the model, from **tool results / context** |
| **This primitive** | `mark` + `paste` | the model, from **its own output history** |

The inference-level literature is surveyed separately; it is not prior art for
this mechanism. The dividing line is who chooses the reference and where the
source span lives.

## 3. Related work

### 3.1 Model-chosen copy and span actions (peer-reviewed anchors)

- **Copy That!** (`arXiv:2006.04771`, AAAI 2021) is the closest academic
  ancestor. It extends a seq2seq decoder with `Gen(t)` and `Copy(i:j)` actions,
  where `[[Copy(i:j)]] = in_i...in_{j-1}`, cutting the number of decoder steps
  on editing tasks. Its core subtlety is that one output can be produced by many
  action sequences, so the training objective marginalises over them. A harness
  does not need this: the resolver is deterministic.
- **CopyNext** (`arXiv:2010.15266`, SPNLP 2020) introduces a `CN` symbol meaning
  "copy the next token after the last copied one", with an FSM masking illegal
  actions and hard token-level alignment. Closest single-symbol analogue of
  `paste`.
- Softer ancestors: CopyNet (`arXiv:1603.06393`), SeqCopyNet
  (`arXiv:1807.02301`), Pointer Networks / Pointer-Generator
  (`arXiv:1506.03134`, `arXiv:1704.04368`).
- All copy **from the input**, and all require a trained decoder.
- **Seq2MacroAction** (AAAI) is the older "macro action" precedent: mine frequent
  phrases, emit one action that expands into a sub-structure; logical-token
  sequence length drops 28 -> 5.
- **Strategies for Span Labeling with LLMs** (`arXiv:2601.16946`) states the
  underlying problem directly: generative models "lack an explicit mechanism to
  refer to specific parts of their input".

### 3.2 Output-side dictionary tokens (why an action beats a token)

- **LTSC** (`arXiv:2506.00307`) replaces repeated subsequences with meta-tokens
  and prepends a `<Dict>` of `(meta-token, subsequence)` pairs. Its
  §"Generating Meta-tokens" reports that putting meta-tokens in the **output**
  did not work: "significant distribution shift" and "probability mass for a
  given character sequence becomes distributed over multiple tokens since
  meta-tokens make it possible to represent the underlying character sequence
  in multiple ways".
- **zip2zip** (`arXiv:2506.01084`, NeurIPS 2025) does make output-side
  hypertokens work, but only by uptraining the model on LZW-compressed
  sequences (~10 H100 GPU-hours) and adding a dynamic embedding/unembedding
  layer. Its "second zip" is the closest trained analogue of this primitive.
- **Campos et al.** (`arXiv:2604.13066`) use a training-free, batch-specific
  dictionary placed in the system prompt, with `<M#>` meta-tokens interpreted
  in-context.
- **ContextPack** (`contextpack-ai`, 2026) is the closest to "model marks it,
  harness expands it": a *negotiated session codebook* where the harness
  proposes `[CP_1] = <chunk>`, the model acknowledges, later turns send the
  symbol, and symbols appearing in the response are expanded before the client
  sees them. Input-side, but structurally the same relationship.

Together: the learned/vocabulary route either fails (LTSC) or needs training
(zip2zip). A tool call sits outside the softmax and avoids both failure modes.

### 3.3 Harness-level reference tables and clipboards (agent literature)

- **Agent-clipboard** (GitHub + write-up, 2025): `copy` extracts tool-result
  content into named slots; `template_invoke` resolves `{{slot}}` in tool calls.
  The harness moves the bytes; the model never regenerates them. Reports ~38%
  output-token saving on a 500-byte function and argues the real win is
  eliminating **mutation risk** (byte-exact transfer). Explicitly notes the
  substitution "must happen at the harness layer".
- **DTOC** (`arXiv:2609.26121`, 2026): explicit, *reversible* agent-level
  context operations. `manage_context(enable, disable)` swaps full tool outputs
  for compact placeholders keyed by tool id, with on-demand restoration. Frames
  it as "agents reference resources via handles rather than raw content".
- **TOAP** (Zenodo `10.5281/zenodo.20671082`, 2026): measures
  "send-once / refer-many" reference-minimization against summarization and KV
  cache. Honest results: references are lossless where summaries drop facts,
  but a competent summarizer saves *more* tokens; "symbolic opcodes save 50% of
  bytes but only 0-17% of tokens". Concedes the mechanism itself is not novel
  (blackboard systems, A2A artifacts, ADOL, SEP-1576).
- **ClawVM** (`10.1145/3805621.3807648`, 2026): harness-managed virtual memory;
  typed pages degrade to a **pointer** under token pressure, with
  minimum-fidelity invariants and validated writeback.
- **Agency** (`arXiv:2611.12122`, 2026) and **HarnessMM**
  (`arXiv:2610.32813`, 2026): harness interposition / guarded decision reuse;
  Agency finds harness-side variation drives cost (up to 2.6x) far more than
  accuracy. This is the systems framing the primitive belongs to.
- **SWE-agent ACI** (`arXiv:2405.15793`) and **aider edit formats**: the
  practitioner version of "don't re-emit the unchanged span". `edit n m`,
  `str_replace`, and `diff` reference existing content; the gap between
  `whole` and `diff` is roughly 20x output tokens for a 5-line edit in a
  400-line file. aider's benchmarks also show `whole` wins on correctness for
  weaker models because a diff can fail to apply — format compliance, not
  compression ratio, is the binding constraint.
- **Fast ECoT** (`arXiv:2506.07639`): caches recurring reasoning segments
  across agent timesteps (91.6% of a planning module unchanged) and reuses
  them instead of regenerating.

### 3.4 The system finds the duplicate (contrast)

**CopySpec** (`arXiv:2502.08923`, EMNLP 2025) maintains a hash map of
γ-token subsequences from chat history and speculatively copy-pastes the
continuation; output is token-identical to baseline. It is exactly "reference
table lookup for duplicate token sequences", but the *harness* detects the
match and the model never marks anything. Same for LLMA, PLD, REST,
Lookahead Decoding and SuffixDecoding.

### 3.5 The gap

No peer-reviewed work found implements all three of: (1) the model
prospectively marks a span **it just emitted**, (2) the harness stores it under
a stable reference, (3) the model later invokes `paste(ref)` as a tool action.
Copy That! is the strongest academic anchor; TOAP's concession that shared
stores and references predate it means the *general* idea is not novel. The
defensible contribution is the specific composition (model-authored references
into its own output history, expanded by a deterministic resolver) plus
measured economics — §4 is that measurement framework.

### 3.6 Caveats on sources

- **Copy-as-Decode** (`arXiv:2604.18170`) is the closest published description
  of a copy grammar (`<copy lines="i-j"/>` + `<gen>`, FSM, deterministic
  resolver), but it was **withdrawn** by its author over authorship/contribution
  review. Do not cite as established work; its resolver design (line indices
  reference the original document, no renumbering) is still a useful lesson.
- Most 2026 items (DTOC, CPLM, ClawVM, Agency, HarnessMM, TOAP, Notation
  Matters) are recent preprints/reports, not peer reviewed.
- Agent-clipboard, passbyReference, ContextPack and aider are practitioner
  artifacts, not papers.
- Peer-reviewed anchors: Copy That! (AAAI 2021), CopyNext (SPNLP 2020),
  CopySpec (EMNLP 2025), zip2zip (NeurIPS 2025), SGLang/prefix-caching and
  SWE-agent lines.

### 3.7 Complete inventory of adjacent literature

Sections 3.1-3.6 cover the direct prior art. This section completes the
inventory with every other relevant paper located across both literature
searches, grouped by layer. None is prior art for `mark`/`paste` itself; they
are the surrounding work needed to position the primitive and to avoid
re-deriving known results. All appear in the bibliography (§6).

**Lossy and learned prompt compression (input side; no reference table).**
These delete or rewrite tokens rather than deduplicating them, so they are
lossy and need no lookup table.

- LLMLingua (`arXiv:2310.05736`, EMNLP 2023), LongLLMLingua
  (`arXiv:2310.06839`, ACL 2024), LLMLingua-2 (`arXiv:2403.12968`, Findings
  ACL 2024): perplexity / data-distillation token pruning, up to 20x.
- Selective-Context (`arXiv:2310.06201`, EMNLP 2023): self-information pruning.
- Surveys and comparisons: Prompt Compression for LLMs
  (`arXiv:2410.12388`), Characterizing Prompt Compression Methods
  (`arXiv:2407.08892`), Efficient Prompting Methods (`arXiv:2404.01077`).
- Soft-prompt compression (continuous vectors, lossy, requires fine-tuning):
  Gist tokens (`arXiv:2304.08467`), AutoCompressors (`arXiv:2305.14788`),
  ICAE (`arXiv:2307.06945`). Contrast case for §4.5: these change the model,
  while `paste` is model-agnostic.

**Model-chosen copy actions (additional).**

- Seq2MacroAction (AAAI 2020): mined frequent phrases become single macro
  actions; logical-token sequence length drops 28 -> 5.
- Copy-Paste Language Models (`arXiv:2610.19247`): CP head, dedicated gate
  token, sink fallback.
- Large Language Model as Token Compressor and Decompressor
  (`arXiv:2603.25340`): Z-tokens, discrete variable-length latent codes that
  can also be generated autoregressively.
- Copy Suppression (BlackboxNLP 2024): attention heads actively suppress
  naive copying — evidence that models will not reuse spans unaided.
- ReCall / self-referencing causal cycles (ACL 2025) and Copying Under
  Repetition (`arXiv:2610.26722`): pointer-as-token behaviour and why exact
  repetition is hard for transformers.

**Prefix / KV-cache reuse and compression (reading side).**

- SGLang RadixAttention (`arXiv:2312.07104`), vLLM PagedAttention
  (`arXiv:2309.06180`) + automatic prefix caching, Prompt Cache
  (`arXiv:2311.04934`, MLSys 2024), ChunkAttention (`arXiv:2402.15220`,
  ACL 2024), ContextPilot (`arXiv:2511.03475`, MLSys 2026).
- Non-prefix / fuzzy reuse: CacheBlend (`arXiv:2405.16444`, EuroSys 2025),
  KVShare (`arXiv:2503.16525`), KVLink (`arXiv:2502.16002`), SemShareKV
  (`arXiv:2509.24832`), KV-Compress (`arXiv:2410.00161`), RadixMLP
  (`arXiv:2601.15013`).
- Speculative / theoretical: Probabilistic Language Tries
  (`arXiv:2604.06228`) and Sequential KV Cache Compression via PLTs
  (`arXiv:2604.15356`), which claims ~914,000x theoretical compression with
  no implementation — treat as unverified. Merlin (`arXiv:2605.09990`) is a
  byte-exact dedup microbenchmark, not token-sequence reference lookups.

**Speculative decoding and retrieval-based drafting (writing side).**

- Foundations: Leviathan et al. (`arXiv:2211.17192`, ICML 2023), Chen et al.
  (`arXiv:2302.01318`).
- LLMA (`arXiv:2304.04487`), PLD (Saxena 2023), REST (`arXiv:2311.08252`,
  NAACL 2024), CREST (`arXiv:2408.04678`), Lookahead Decoding
  (`arXiv:2402.02057`, ICML 2024), The N-Grammys (`arXiv:2411.03786`,
  ENLSP 2024), Token Recycling (`arXiv:2408.08696`), SuffixDecoding
  (`arXiv:2411.04975`, NeurIPS 2025), CopySpec (`arXiv:2502.08923`,
  EMNLP 2025).
- Retrieval-enhanced follow-ups: RASD (`arXiv:2503.03434`, Findings ACL
  2025), DReSD (`arXiv:2502.15572`, Findings ACL 2025), ReSpec / "When,
  What, and How" (`arXiv:2511.01282`). In all of these the *system* detects
  the duplicate; the model never marks a span.

**Foundations: string algorithms and redundancy.**

- Ziv & Lempel 1977 (LZ77), Ziv & Lempel 1978 (LZ78), Storer & Szymanski
  1982 (LZSS), Welch 1984 (LZW); Weiner 1973 (suffix tree), Manber & Myers
  1993 (suffix array), Ukkonen 1995 (online suffix-tree construction).
- Lee et al. (`arXiv:2107.06499`, ACL 2022): suffix-array ExactSubstr and
  MinHash NearDup for finding duplicate token sequences at corpus scale.
- LZ Penalty (`arXiv:2504.20131`): LZ77 codelengths as a repetition penalty.
- Shannon 1951: the redundancy premise underlying all of the above.

**Agent-harness systems and practitioner artifacts.**

- aider edit formats, passbyReference (Mastra SDK), `delta`
  (Triage-Sec/delta), `drtc` (Portfoligno/drtc), ContextPack, Agent-clipboard.
- SWE-agent ACI (`arXiv:2405.15793`), ClawVM
  (`10.1145/3805621.3807648`), Agency (`arXiv:2611.12122`), HarnessMM
  (`arXiv:2610.32813`), DTOC (`arXiv:2609.26121`), TOAP (Zenodo), Fast ECoT
  (`arXiv:2506.07639`), Notation Matters (`arXiv:2605.29676`).
- Act While Thinking / PASTE (`arXiv:2603.18897`) is speculative *tool*
  execution for agent latency; its acronym is unrelated to this primitive.
- Copy-as-Decode (`arXiv:2604.18170`) is withdrawn; see §3.6.

---

## 4. Break-even analysis

### 4.1 Cost model

All costs in **output-token equivalents**. Let `r = w_in / w_out` (so `r ≈ 0.2`
when output tokens cost 5x input tokens).

```
L      span length in tokens
K      number of times the span would be emitted (K >= 2 for any reuse)
a_out  output tokens per mark/paste action (call syntax, ref id, delimiters)
a_in   input tokens injected per action (tool result / ack in the next turn)
g      a_out + r * a_in          effective per-action cost
```

The `mark` happens once at the first emission; `paste` happens `K-1` times, so
there are `K` actions total. The first literal emission still costs `L`: unlike
LTSC, the harness does not move the span out of the stream into a dictionary.

```
C_base  = K * L
C_paste = L + K * g
S       = C_base - C_paste = (K - 1) * L - K * g
```

### 4.2 Break-even inequality

```
S > 0   <=>   K > L / (L - g)        (requires L > g)
         <=>   K > 1 + g / (L - g)
```

Two consequences: if `L <= g` the primitive **never** pays at any reuse count,
and `g` (the encoding of the reference) dominates the economics. `K` is unknown
at mark time, so the model is effectively betting `E[S] = (E[K]-1)L - E[K]g`;
a mark that is never pasted costs exactly `g`.

### 4.3 Worked numbers

`K_min` = smallest `K` with `S > 0`. Two reference encodings: a light inline
reference (`@p1`, `a_out=3`, `a_in=0`, `g=3`) and a full tool call
(`a_out=12`, `a_in=4`, `r=0.2`, `g=12.8`).

| `L` (span tokens) | inline `g=3` | tool call `g=12.8` | note |
|---|---|---|---|
| 3 | never | never | `README.md` territory |
| 4 | 5 | never | |
| 5 | 3 | never | |
| 8 | 2 | never | |
| 13 | 2 | 66 | just above tool-call threshold |
| 16 | 2 | 6 | |
| 20 | 2 | 3 | |
| 30 | 2 | 2 | |
| 50 | 2 | 2 | |
| 100 | 2 | 2 | |

**`README.md` is ~3-5 tokens. Under a full tool-call `paste` it never pays,
however many times it recurs.** Under a ~3-token inline reference it needs
3-5 uses. The high-value targets are long repeated blocks — code snippets,
boilerplate, paths with long shared prefixes, tool-output excerpts — not short
identifiers.

### 4.4 When expansion must re-enter model context

If the harness echoes the expanded span into the next model turn, each paste
injects `L` **input** tokens (cheap) instead of emitting `L` **output** tokens
(expensive). With `a_out=12`, ack `e=4`, `r=0.2`:

```
C_paste = L + (12 + 0.2*e) + (K-1) * (12 + 0.2*L + 0.2*e)
```

| `L` | `K` | `C_base` | `C_paste` | saving |
|---|---|---|---|---|
| 20 | 3 | 60 | 66.4 | -6.4 (loss) |
| 20 | 5 | 100 | 100.0 | 0 |
| 20 | 10 | 200 | 184.0 | +16 |
| 100 | 2 | 200 | 145.6 | +54 |
| 100 | 3 | 300 | 178.4 | +122 |

So even in the worst case, the 5x price asymmetry makes long spans pay off at
`K=2`. But the harness should still avoid injecting the expansion when it is
render-only (Agent-clipboard's design): §4.3 is strictly better than §4.4.

### 4.5 Comparison with LTSC

LTSC stores the span once in a dictionary prefix (`N+1` tokens: `N` for the
span, 1 for the label) and replaces all `K` occurrences with 1-token
meta-tokens:

```
C_LTSC = (N + 1) + K
break-even:  K > (N + 1) / (N - 1)
```

Hence their published cases `N>=4,K>=2`, `N=3,K>=3`, `N=2,K>=4`. The harness
pays more (`L` in the body *plus* a mark) because it cannot remove the first
occurrence from the stream, but in exchange needs no vocabulary extension, no
fine-tuning, and no dictionary that the model must interpret in context. The
two are not competing algorithms; LTSC is a prompt rewrite, this is an action
space.

### 4.6 Consequences for the design

1. Gate registration on `L * expected K`, with a hard floor at `L > g`.
2. Make the reference cheap — `g` is the dominant parameter. A 3-token inline
   reference vs a 12-token tool call changes `K_min` from 2-5 to 3-66.
   Avoid one full round trip per paste.
3. Do not echo the expansion into model context unless the agent needs it.
4. Because `K` is unknown prospectively, consider harness-side detection of
   repeated spans with model confirmation (ContextPack's "negotiated codebook"),
   or retroactive registration after the second occurrence.
5. Instrument `L`, realized `K`, `a_out`, `a_in` and paste acceptance. Without
   those, `g` cannot be fitted and under-use cannot be distinguished from
   negative economics.

---

## 5. Design recommendations from the literature

1. **Stable IDs, never positions.** Copy-as-Decode's off-by-one perturbation
   dropped exact match 100% -> 15.48%; its resolver deliberately indexes the
   original document with no renumbering after edits.
2. **Validate and repair refs.** Format compliance is capability-dependent:
   aider's `whole` beats `diff` for weaker models; Notation Matters
   (`arXiv:2605.29676`) finds output-side compact notation causes cascading
   multi-turn parsing failures at 9-14 pp accuracy cost.
3. **Sell byte-exactness, not just tokens.** Content that never re-passes
   through generation cannot drift (Agent-clipboard's mutation-risk argument).
   For paths, identifiers, config and code, that is a correctness guarantee.
4. **No post-hoc lever.** Once a token is streamed it is billed; paste must be
   request-side, expanded by the harness before render. If a table is injected
   into the prompt, append it after the last cache breakpoint so the cached
   prefix stays byte-identical.
5. **Provenance and lifetime.** TOAP treats reference ids as an attack surface
   (capability lattice over origin x capability). Decide session scoping,
   eviction, and whether `paste` can reach another session's spans.
6. **Expect under-use without training.** Agent-clipboard reports natural
   adoption with Sonnet 4; aider shows the opposite for weaker models. Prompt
   the affordance explicitly and measure adoption separately from savings.

---

## 6. Bibliography

```bibtex
@inproceedings{panthaplackel2021copythat,
  title     = {Copy That! Editing Sequences by Copying Spans},
  author    = {Panthaplackel, Sheena and Allamanis, Miltiadis and Brockschmidt, Marc},
  booktitle = {Proceedings of the AAAI Conference on Artificial Intelligence},
  year      = {2021},
  doi       = {10.1609/aaai.v35i15.17606},
  eprint    = {2006.04771}
}

@inproceedings{singh2020copynext,
  title     = {CopyNext: Explicit Span Copying and Alignment in Sequence to Sequence Models},
  author    = {Singh, Abhinav and Xia, Patrick and Qin, Guanghui and Yarmohammadi, Mahsa and Van Durme, Benjamin},
  booktitle = {Proceedings of the 6th Workshop on Structured Prediction for NLP},
  year      = {2020},
  eprint    = {2010.15266}
}

@inproceedings{gu2016copynet,
  title     = {Incorporating Copying Mechanism in Sequence-to-Sequence Learning},
  author    = {Gu, Jiatao and Lu, Zhengdong and Li, Hang and Li, Victor O. K.},
  booktitle = {Proceedings of ACL 2016},
  year      = {2016},
  eprint    = {1603.06393}
}

@misc{zhou2018seqcopynet,
  title  = {Sequential Copying Networks},
  author = {Zhou, Qingyu and others},
  year   = {2018},
  eprint = {1807.02301}
}

@inproceedings{see2017pointergenerator,
  title     = {Get To The Point: Summarization with Pointer-Generator Networks},
  author    = {See, Abigail and Liu, Peter J. and Manning, Christopher D.},
  booktitle = {Proceedings of ACL 2017},
  year      = {2017},
  eprint    = {1704.04368}
}

@inproceedings{vinyals2015pointer,
  title     = {Pointer Networks},
  author    = {Vinyals, Oriol and Fortunato, Meire and Jaitly, Navdeep},
  booktitle = {Advances in Neural Information Processing Systems 28},
  year      = {2015},
  eprint    = {1506.03134}
}

@misc{harvill2025ltsc,
  title  = {Lossless Token Sequence Compression via Meta-Tokens},
  author = {Harvill, John and Fan, Ziwei and Wang, Hao and Huan, Luke and Deoras, Anoop and Sun, Yizhou and Ding, Hao},
  year   = {2025},
  eprint = {2506.00307}
}

@misc{campos2026dictionary,
  title  = {Lossless Prompt Compression via Dictionary-Encoding and In-Context Learning},
  author = {Campos, Andresa Rodrigues de and Lee, David and Kissos, Imry and Paritosh, Piyush},
  year   = {2026},
  eprint = {2604.13066}
}

@inproceedings{geng2025zip2zip,
  title     = {zip2zip: Inference-Time Adaptive Tokenization via Online Compression},
  author    = {Geng, Saibo and Ranchin, Nathan and Yao, Yunzhen and Peyrard, Maxime and Wendler, Chris and Gastpar, Michael and West, Robert},
  booktitle = {Advances in Neural Information Processing Systems 38},
  year      = {2025},
  eprint    = {2506.01084}
}

@misc{yang2023llma,
  title  = {Inference with Reference: Lossless Acceleration of Large Language Models},
  author = {Yang, Nan and Ge, Tao and Wang, Liang and Jiao, Binxing and Jiang, Daxin and Yang, Linjun and Majumder, Rangan and Wei, Furu},
  year   = {2023},
  eprint = {2304.04487}
}

@inproceedings{he2024rest,
  title     = {REST: Retrieval-Based Speculative Decoding},
  author    = {He, Zhenyu and Zhong, Zexuan and Cai, Tianle and Lee, Jason D. and He, Di},
  booktitle = {Proceedings of NAACL 2024 (Long Papers)},
  year      = {2024},
  eprint    = {2311.08252}
}

@inproceedings{dumitru2025copyspec,
  title     = {CopySpec: Accelerating LLMs with Speculative Copy-and-Paste Without Compromising Quality},
  author    = {Dumitru, Razvan-Gabriel and others},
  booktitle = {Proceedings of EMNLP 2025},
  year      = {2025},
  eprint    = {2502.08923}
}

@misc{saxena2023pld,
  title = {Prompt Lookup Decoding},
  author = {Saxena, Apoorv},
  year = {2023},
  howpublished = {\url{https://github.com/apoorvumang/prompt-lookup-decoding}}
}

@inproceedings{fu2024lookahead,
  title     = {Break the Sequential Dependency of LLM Inference Using Lookahead Decoding},
  author    = {Fu, Yichao and Bailis, Peter and Stoica, Ion and Zhang, Hao},
  booktitle = {Proceedings of ICML 2024},
  year      = {2024},
  eprint    = {2402.02057}
}

@inproceedings{oliaro2025suffixdecoding,
  title     = {SuffixDecoding: Extreme Speculative Decoding for Emerging AI Applications},
  author    = {Oliaro, Gabriele and Jia, Zhihao and Campos, Daniel and Qiao, Aurick},
  booktitle = {Advances in Neural Information Processing Systems 38},
  year      = {2025},
  eprint    = {2411.04975}
}

@misc{ho2024crest,
  title  = {CREST: Effectively Compacting a Datastore For Retrieval-Based Speculative Decoding},
  author = {Ho, Sophia and Park, Jinsol and Wang, Patrick and others},
  year   = {2024},
  eprint = {2408.04678}
}

@misc{zheng2023sglang,
  title  = {SGLang: Efficient Execution of Structured Language Model Programs},
  author = {Zheng, Lianmin and Yin, Liangsheng and Xie, Zhiqiang and Huang, Jeff and Sun, Chuyue and others},
  year   = {2023},
  eprint = {2312.07104}
}

@inproceedings{gim2024promptcache,
  title     = {Prompt Cache: Modular Attention Reuse for Low-Latency Inference},
  author    = {Gim, In and Chen, Guojun and Lee, Seung-seob and Sarda, Nikhil and Khandelwal, Anurag and Zhong, Lin},
  booktitle = {Proceedings of MLSys 2024},
  year      = {2024},
  eprint    = {2311.04934}
}

@inproceedings{ye2024chunkattention,
  title     = {ChunkAttention: Efficient Self-Attention with Prefix-Aware KV Cache and Two-Phase Partition},
  author    = {Ye, Lu and Tao, Ze and Huang, Yong and Li, Yang},
  booktitle = {Proceedings of ACL 2024},
  year      = {2024},
  eprint    = {2402.15220}
}

@inproceedings{kwon2023pagedattention,
  title     = {Efficient Memory Management for Large Language Model Serving with PagedAttention},
  author    = {Kwon, Woosuk and Li, Zhuohan and Zhuang, Siyuan and Sheng, Ying and Cohen, Lianmin Zheng and others},
  booktitle = {Proceedings of SOSP 2023},
  year      = {2023},
  eprint    = {2309.06180}
}

@inproceedings{jiang2026contextpilot,
  title     = {ContextPilot: Fast Long-Context Inference via Context Reuse},
  author    = {Jiang, Yinsicheng and Huang, Yeqi and Cheng, Liang and Deng, Cheng and Sun, Xuan and Mai, Luo},
  booktitle = {Proceedings of MLSys 2026},
  year      = {2026},
  eprint    = {2511.03475}
}

@misc{yang2024sweagent,
  title  = {SWE-agent: Agent-Computer Interfaces Enable Automated Software Engineering},
  author = {Yang, John and others},
  year   = {2024},
  eprint = {2405.15793}
}

@inproceedings{lee2022deduplicating,
  title     = {Deduplicating Training Data Makes Language Models Better},
  author    = {Lee, Katherine and Ippolito, Daphne and Nystrom, Andrew and Zhang, Chiyuan and Eck, Douglas and Callison-Burch, Chris and Carlini, Nicholas},
  booktitle = {Proceedings of ACL 2022},
  year      = {2022},
  eprint    = {2107.06499}
}

@misc{godey2026cplm,
  title  = {Copy-Paste Language Models},
  author = {Godey, Nathan and others},
  year   = {2026},
  eprint = {2610.19247}
}

@misc{chaturvedi2026dtoc,
  title  = {DTOC: Dynamic Tool Output Compression for Adaptive Context Management in AI Agents},
  author = {Chaturvedi, Abhay and others},
  year   = {2026},
  eprint = {2609.26121}
}

@misc{sharma2026toap,
  title = {TOAP: Reference, Summary, or KV Cache? Measuring How Multi-Agent Systems Should Share Context},
  author = {Sharma, Trilochan},
  year = {2026},
  doi = {10.5281/zenodo.20671082}
}

@misc{park2026agency,
  title  = {System Optimizations for Cost-Efficient Agent Harnesses},
  author = {Park, Jongseok and Yu, Jiaxiang and Zhou, Eric and Hong, Tony and Kim, Sunga},
  year   = {2026},
  eprint = {2611.12122}
}

@misc{gao2026harnessmm,
  title  = {HarnessMM: Recursive Self-Improvement for Harness Token Efficiency},
  author = {Gao, Feifei and others},
  year   = {2026},
  eprint = {2610.32813}
}

@misc{notationmatters2026,
  title = {Notation Matters: A Benchmark Study of Token-Optimized Formats in Agentic AI Systems},
  key = {NotationMatters2026},
  year = {2026},
  eprint = {2605.29676}
}

@misc{liu2026copyasdecode,
  title  = {Copy-as-Decode: Grammar-Constrained Parallel Prefill for LLM Editing},
  author = {Liu, Ziyang},
  year   = {2026},
  eprint = {2604.18170},
  note   = {Withdrawn by the author over authorship/contribution review; do not cite as established work}
}

@misc{spanlabeling2026,
  title = {Strategies for Span Labeling with Large Language Models},
  key = {SpanLabeling2026},
  year = {2026},
  eprint = {2601.16946}
}

@misc{lu2025fastecot,
  title = {Fast ECoT: Accelerating Embodied Chain-of-Thought via Thought Reuse},
  key = {FastECoT2025},
  year = {2025},
  eprint = {2506.07639}
}

@misc{agentclipboard2025,
  title = {Copy and Paste for AI Agents: An Experimental Primitive},
  key = {AgentClipboard2025},
  year = {2025},
  howpublished = {\url{https://github.com/TJ-Codes/Agent-clipboard}}
}

@misc{contextpack2026,
  title = {ContextPack: Negotiated Session Codebook Compression for LLMs},
  key = {ContextPack2026},
  year = {2026},
  howpublished = {\url{https://pypi.org/project/contextpack-ai/}}
}

@article{ziv1977lz77,
  title   = {A Universal Algorithm for Sequential Data Compression},
  author  = {Ziv, Jacob and Lempel, Abraham},
  journal = {IEEE Transactions on Information Theory},
  volume  = {23}, number = {3}, pages = {337--343}, year = {1977}
}

@article{storer1982lzss,
  title   = {Data Compression via Textual Substitution},
  author  = {Storer, James A. and Szymanski, Thomas G.},
  journal = {Journal of the ACM},
  volume  = {29}, number = {4}, pages = {928--951}, year = {1982}
}

@article{welch1984lzw,
  title   = {A Technique for High-Performance Data Compression},
  author  = {Welch, Terry A.},
  journal = {IEEE Computer},
  volume  = {17}, number = {6}, pages = {8--19}, year = {1984}
}

@article{manber1993suffix,
  title   = {Suffix Arrays: A New Method for On-Line String Searches},
  author  = {Manber, Udi and Myers, Gene},
  journal = {SIAM Journal on Computing},
  volume  = {22}, number = {5}, pages = {935--948}, year = {1993}
}

@inproceedings{jiang2023llmlingua,
  title     = {LLMLingua: Compressing Prompts for Accelerated Inference of Large Language Models},
  author    = {Jiang, Huiqiang and Wu, Qianhui and Lin, Chin-Yew and Yang, Yuqing and Qiu, Lili},
  booktitle = {Proceedings of EMNLP 2023},
  year      = {2023},
  eprint    = {2310.05736}
}

@inproceedings{jiang2024longllmlingua,
  title     = {LongLLMLingua: Accelerating and Enhancing LLMs in Long Context Scenarios via Prompt Compression},
  author    = {Jiang, Huiqiang and Wu, Qianhui and Luo, Xufang and Li, Dongsheng and Lin, Chin-Yew and Yang, Yuqing and Qiu, Lili},
  booktitle = {Proceedings of ACL 2024},
  year      = {2024},
  eprint    = {2310.06839}
}

@inproceedings{pan2024llmlingua2,
  title     = {LLMLingua-2: Data Distillation for Efficient and Faithful Task-Agnostic Prompt Compression},
  author    = {Pan, Zhuoshi and Wu, Qianhui and Jiang, Huiqiang and Xia, Menglin and Luo, Xufang and Zhang, Jue and Lin, Qingwei and R{\"u}hle, Victor and Yang, Yuqing and Lin, Chin-Yew and Zhao, H. Vicky and Qiu, Lili and Zhang, Dongmei},
  booktitle = {Findings of ACL 2024},
  year      = {2024},
  eprint    = {2403.12968}
}

@inproceedings{li2023selectivecontext,
  title     = {Compressing Context to Enhance Inference Efficiency of Large Language Models},
  author    = {Li, Yucheng and Dong, Bo and Guerin, Frank and Lin, Chenghua},
  booktitle = {Proceedings of EMNLP 2023},
  year      = {2023},
  eprint    = {2310.06201}
}

@misc{li2024promptcompressionsurvey,
  title  = {Prompt Compression for Large Language Models: A Survey},
  author = {Li, Zongqian and Liu, Yinhong and Su, Yixuan and Collier, Nigel},
  year   = {2024},
  eprint = {2410.12388}
}

@misc{jha2024characterizing,
  title  = {Characterizing Prompt Compression Methods for Long Context Inference},
  author = {Jha, Siddharth and Erdogan, Lutfi Eren and Kim, Sehoon and Keutzer, Kurt and Gholami, Amir},
  year   = {2024},
  eprint = {2407.08892}
}

@misc{efficientprompting2024,
  title = {Efficient Prompting Methods for Large Language Models: A Survey},
  key   = {EfficientPrompting2024},
  year  = {2024},
  eprint = {2404.01077}
}

@inproceedings{mu2023gist,
  title     = {Learning to Compress Prompts with Gist Tokens},
  author    = {Mu, Jesse and Li, Xiang Lisa and Goodman, Noah},
  booktitle = {Advances in Neural Information Processing Systems 36},
  year      = {2023},
  eprint    = {2304.08467}
}

@misc{chevalier2023autocompressors,
  title  = {Adapting Language Models to Compress Contexts},
  author = {Chevalier, Alexis and Wettig, Alexander and Ajith, Anirudh and Chen, Danqi},
  year   = {2023},
  eprint = {2305.14788}
}

@inproceedings{ge2024icae,
  title     = {In-context Autoencoder for Context Compression in a Large Language Model},
  author    = {Ge, Tao and Hu, Jing and Wang, Lei and Wang, Xun and Chen, Si-Qing and Wei, Furu},
  booktitle = {International Conference on Learning Representations},
  year      = {2024},
  eprint    = {2307.06945}
}

@inproceedings{chen2020macro,
  title     = {Learning to Map Frequent Phrases to Sub-Structures of Meaning Representation for Neural Semantic Parsing},
  author    = {Chen, Bo and Han, Xianpei and He, Ben and Sun, Le},
  booktitle = {Proceedings of the AAAI Conference on Artificial Intelligence},
  volume    = {34}, number = {5}, pages = {7546--7553},
  year      = {2020},
  doi       = {10.1609/aaai.v34i05.6253}
}

@inproceedings{mcdougall2024copysuppression,
  title     = {Copy Suppression: Comprehensively Understanding a Motif in Language Model Attention Heads},
  author    = {McDougall, Callum Stuart and Conmy, Arthur and Rushing, Cody and McGrath, Thomas and Nanda, Neel},
  booktitle = {Proceedings of the 7th BlackboxNLP Workshop},
  pages     = {337--363},
  year      = {2024},
  doi       = {10.18653/v1/2024.blackboxnlp-1.22}
}

@inproceedings{nwadike2025recall,
  title     = {Library-Like Behavior In Language Models is Enhanced by Self-Referencing Causal Cycles},
  author    = {Nwadike, Munachiso S and Iklassov, Zangir and Aremu, Toluwani and Hiraoka, Tatsuya and Heinzerling, Benjamin and Bojkovic, Velibor and AlQuabeh, Hilal and Tak{\'a}{\v{c}}, Martin and Inui, Kentaro},
  booktitle = {Proceedings of ACL 2025 (Long Papers)},
  pages     = {25365--25377},
  year      = {2025},
  doi       = {10.18653/v1/2025.acl-long.1232}
}

@misc{guo2026copyingunderrepetition,
  title  = {Copying Under Repetition: From Prefix Matching to Position Hashing},
  author = {Guo, Anxin and Huang, Tianlong and Yang, Chenxiao and Li, Zhiyuan},
  year   = {2026},
  eprint = {2610.26722}
}

@misc{li2026ztokens,
  title  = {Large Language Model as Token Compressor and Decompressor},
  author = {Li, Wenbing and Song, Zikai and Zhang, Jielei and Zhao, Tianhao and Lin, Junkai and Wang, Yiran and Yang, Wei},
  year   = {2026},
  eprint = {2603.25340}
}

@inproceedings{leviathan2023speculative,
  title     = {Fast Inference from Transformers via Speculative Decoding},
  author    = {Leviathan, Yaniv and Kalman, Matan and Matias, Yossi},
  booktitle = {Proceedings of the 40th International Conference on Machine Learning},
  pages     = {19274--19286},
  year      = {2023},
  eprint    = {2211.17192}
}

@misc{chen2023speculativesampling,
  title  = {Accelerating Large Language Model Decoding with Speculative Sampling},
  author = {Chen, Charlie and Borgeaud, Sebastian and Irving, Geoffrey and Lespiau, Jean-Baptiste and Sifre, Laurent and Jumper, John},
  year   = {2023},
  eprint = {2302.01318}
}

@inproceedings{stewart2024ngrammys,
  title     = {The N-Grammys: Accelerating Autoregressive Inference with Learning-Free Batched Speculation},
  author    = {Stewart, Lawrence and Trager, Matthew and Gonugondla, Sujan and Soatto, Stefano},
  booktitle = {Proceedings of The 4th NeurIPS Efficient Natural Language and Speech Processing Workshop},
  pages     = {322--335},
  year      = {2024},
  eprint    = {2411.03786}
}

@misc{luo2024tokenrecycling,
  title  = {Turning Trash into Treasure: Accelerating Inference of Large Language Models with Token Recycling},
  author = {Luo, Xianzhen and Wang, Yixuan and Zhu, Qingfu and Zhang, Zhiming and Zhang, Xuanyu and Yang, Qing and Xu, Dongliang},
  year   = {2024},
  eprint = {2408.08696}
}

@inproceedings{quan2025rasd,
  title     = {RASD: Retrieval-Augmented Speculative Decoding},
  author    = {Quan, Guofeng and Feng, Wenfeng and Hao, Chuzhan and Jiang, Guochao and Zhang, Yuewei and Wang, Hao},
  booktitle = {Findings of ACL 2025},
  year      = {2025},
  eprint    = {2503.03434},
  doi       = {10.18653/v1/2025.findings-acl.320}
}

@inproceedings{gritta2025dresd,
  title     = {DReSD: Dense Retrieval for Speculative Decoding},
  author    = {Gritta, Milan and Xue, Huiyin and Lampouras, Gerasimos},
  booktitle = {Findings of ACL 2025},
  pages     = {19822--19832},
  year      = {2025},
  eprint    = {2502.15572},
  doi       = {10.18653/v1/2025.findings-acl.1017}
}

@misc{fang2025respec,
  title  = {When, What, and How: Rethinking Retrieval-Enhanced Speculative Decoding},
  author = {Fang, Min and Fu, Zhihui and Zhao, Qibin and Wang, Jun},
  year   = {2025},
  eprint = {2511.01282}
}

@inproceedings{yao2025cacheblend,
  title     = {CacheBlend: Fast Large Language Model Serving for RAG with Cached Knowledge Fusion},
  author    = {Yao, Jiayi and Li, Hanchen and Liu, Yuhan and Ray, Siddhant and Cheng, Yihua and Zhang, Qizheng and Du, Kuntai and Lu, Shan and Jiang, Junchen},
  booktitle = {Proceedings of EuroSys 2025},
  year      = {2025},
  eprint    = {2405.16444},
  doi       = {10.1145/3689031.3696098}
}

@misc{yang2025kvshare,
  title  = {KVShare: An LLM Service System with Efficient and Effective Multi-Tenant KV Cache Reuse},
  author = {Yang, Huan and Zhang, Renji and Huang, Mingzhe and Wang, Weijun and Tang, Yin and Li, Yuanchun and Liu, Yunxin and Zhang, Deyu},
  year   = {2025},
  eprint = {2503.16525}
}

@misc{kvlink2025,
  title = {KVLink: Accelerating Large Language Models via Efficient KV Cache Reuse},
  key   = {KVLink2025},
  year  = {2025},
  eprint = {2502.16002}
}

@misc{zhao2025semsharekv,
  title  = {SemShareKV: Efficient KVCache Sharing for Semantically Similar Prompts via Token-Level LSH Matching},
  author = {Zhao, Xinye and Mastorakis, Spyridon},
  year   = {2025},
  eprint = {2509.24832}
}

@misc{rehg2024kvcompress,
  title  = {KV-Compress: Paged KV-Cache Compression with Variable Compression Rates per Attention Head},
  author = {Rehg, Isaac},
  year   = {2024},
  eprint = {2410.00161}
}

@misc{feil2026radixmlp,
  title  = {RadixMLP - Intra-batch Deduplication for Causal Transformers},
  author = {Feil, Michael and Lipp, Julius},
  year   = {2026},
  eprint = {2601.15013}
}

@misc{magarshak2026plt,
  title  = {Probabilistic Language Tries: A Unified Framework for Compression, Decision Policies, and Execution Reuse},
  author = {Magarshak, Gregory},
  year   = {2026},
  eprint = {2604.06228},
  note   = {Speculative theoretical preprint; no implementation}
}

@misc{magarshak2026sequentialkv,
  title  = {Sequential KV Cache Compression via Probabilistic Language Tries: Beyond the Per-Vector Shannon Limit},
  author = {Magarshak, Gregory},
  year   = {2026},
  eprint = {2604.15356},
  note   = {Unverified theoretical claims (~914,000x); no implementation}
}

@misc{schelpe2026merlin,
  title  = {Merlin: Deterministic Byte-Exact Deduplication for Lossless Context Optimization in Large Language Model Inference},
  author = {Schelpe, Sietse},
  year   = {2026},
  eprint = {2605.09990}
}

@misc{ginart2025lzpenalty,
  title  = {LZ Penalty: An information-theoretic repetition penalty for autoregressive language models},
  author = {Ginart, Antonio A. and Kodali, Naveen and Lee, Jason and Xiong, Caiming and Savarese, Silvio and Emmons, John R.},
  year   = {2025},
  eprint = {2504.20131}
}

@article{ziv1978lz78,
  title   = {Compression of Individual Sequences via Variable-Rate Coding},
  author  = {Ziv, Jacob and Lempel, Abraham},
  journal = {IEEE Transactions on Information Theory},
  volume  = {24}, number = {5}, pages = {530--536}, year = {1978}
}

@inproceedings{weiner1973suffixtree,
  title     = {Linear Pattern Matching Algorithms},
  author    = {Weiner, Peter},
  booktitle = {Proceedings of the 14th Annual IEEE Symposium on Switching and Automata Theory},
  pages     = {1--11},
  year      = {1973}
}

@article{ukkonen1995suffixtree,
  title   = {On-line Construction of Suffix Trees},
  author  = {Ukkonen, Esko},
  journal = {Algorithmica},
  volume  = {14}, number = {3}, pages = {249--260}, year = {1995}
}

@article{shannon1951,
  title   = {Prediction and Entropy of Printed English},
  author  = {Shannon, Claude E.},
  journal = {Bell System Technical Journal},
  volume  = {30}, number = {1}, pages = {50--64}, year = {1951}
}

@misc{aider2024editformats,
  title = {Edit formats},
  key   = {Aider2024},
  year  = {2024},
  howpublished = {\url{https://aider.chat/docs/more/edit-formats.html}}
}

@misc{passbyreference2025,
  title = {Pass-by-reference pattern for multi-turn agents (Mastra SDK)},
  key   = {PassByReference2025},
  year  = {2025},
  howpublished = {\url{https://github.com/vivek100/passbyRefernceMastraSDK}}
}

@misc{delta2026,
  title = {delta: Lossless token-sequence compression with a prefix dictionary},
  key   = {Delta2026},
  year  = {2026},
  howpublished = {\url{https://github.com/Triage-Sec/delta}}
}

@misc{drtc2026,
  title = {drtc: Token-count-optimized lossless text compression},
  key   = {DRTC2026},
  year  = {2026},
  howpublished = {\url{https://github.com/Portfoligno/drtc}}
}

@inproceedings{rafique2026clawvm,
  title     = {ClawVM: Harness-Managed Virtual Memory for Stateful Tool-Using LLM Agents},
  author    = {Rafique, Mofasshara Binte and Bindschaedler, Laurent},
  booktitle = {Proceedings of the 2026 ACM International Conference on the Foundations of Software Engineering},
  year      = {2026},
  doi       = {10.1145/3805621.3807648}
}

@misc{sui2026paste,
  title  = {Act While Thinking: Accelerating LLM Agents via Pattern-Aware Speculative Tool Execution},
  author = {Sui, Yifan and Zhao, Han and Ma, Rui and He, Zhiyuan and Wang, Hao and Li, Jianxun and Yang, Yuqing},
  year   = {2026},
  eprint = {2603.18897},
  note   = {Its PASTE acronym is speculative tool execution, unrelated to paste-by-reference}
}
```

---

## 7. Search terms for further work

`span-copy decoding actions`, `explicit copy / macro actions`, `reference
minimization / pass-by-reference agent context`, `handle-based progressive
disclosure`, `negotiated codebook`, `clipboard semantics for agents`, `lossless
output-side dictionary encoding`, `common subexpression elimination over token
streams`, `harness interposition for token cost`, `format compliance in
agent edit formats`.

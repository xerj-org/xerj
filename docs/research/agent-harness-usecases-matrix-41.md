# XERJ agent-harness use-case matrix (41 use cases)

**Grounded in the 2026 harness landscape:** Claude Code, OpenAI Codex CLI, Cursor, Windsurf/Devin, Cline/Roo, Antigravity, MCP Tool Search, Git Worktrees, Subagents/Swarms, Lifecycle Hooks (`UserPromptSubmit`, `PreToolUse`, `PostToolUse`), Context Compaction, and Agentic Taint/Security Audits.

Every use case below is mapped to a reusable, cold-run check in [`scripts/bench/neon-suite/`](../../scripts/bench/neon-suite/) (machine-readable index: [`usecases_41.json`](../../scripts/bench/neon-suite/usecases_41.json)). A mapping says which category exercises the use case; it is not a claim that XERJ beats the built-in tool on it. Measured results are in [neon-rc107-benchmarks-and-blog.md](./neon-rc107-benchmarks-and-blog.md).

---

## Domain A — Reference Coding & Corpus Hub (5 Use Cases)

| ID | Use Case | Real Harness Pattern | Built-in Tools Failure Mode | XERJ Primitive | Test Suite |
|---|---|---|---|---|---|
| **UC-01** | Hub catalogue discovery & repo evaluation | Checking `hub.xerj.org` before coding to pick vetted peers | Guessing URLs, cloning blind without checking licence/pin | `xerj hub sync` + `xerj hub find --json` / `xerj_hub_find` | `cat12_reference_coding` |
| **UC-02** | Signed pre-indexed pack lookup | Zero-clone retrieval of pinned libraries/specs | Cloning GB-scale repos locally or hallucinating APIs | `xerj ask` / `xerj hub pull` / `xerj_hub_ask` | `cat12_reference_coding` |
| **UC-03** | Multi-repo peer corpus with licence guard | Comparing Apache-2.0 vs GPL/AGPL peers before implementing | Accidental copyleft copy-paste; manual `LICENSE` checks | `xerj corpus add/index` + `xerj code` / `xerj_code_search` | `cat12_reference_coding` |
| **UC-04** | Private/internal SDK reference corpus | Querying proprietary sibling repos without false `UNKNOWN` licence warnings | Full-repo grep noise; no symbol-scoped passages | `xerj corpus add --own` + `xerj code` | `cat12_reference_coding` |
| **UC-05** | Staleness refusal & pinned rebuild | Preventing agents from coding against 30+ day old snapshots | Silently reading stale checkouts | `xerj corpus add --from` + 30d staleness gate + `--stale-ok` | `cat12_reference_coding` |

---

## Domain B — From-Scratch / Greenfield Multi-Session Coding (5 Use Cases)

| ID | Use Case | Real Harness Pattern | Built-in Tools Failure Mode | XERJ Primitive | Test Suite |
|---|---|---|---|---|---|
| **UC-06** | Session-1 Initializer bootstrap | Writing architecture ground rules, tech stack & initial task manifest | Scattered notes lost on session end | `POST /_memory/{ns}` / `xerj memory store` + `roadmap.json` | `cat13_greenfield_multisession` |
| **UC-07** | Session-2 Worker cold resume | Waking up blank in Session 2 and recovering active phase, blockers & rejected approaches | Re-reading whole repo or repeating failed approaches | `xerj prefetch --memory` + `xerj memory recall/list` | `cat13_greenfield_multisession` |
| **UC-08** | Zero-wait search on fast-growing repo | Searching freshly written code on Turn 1 without waiting for upfront indexing | Either 0 search or slow re-indexing loop | Stage-0 `xerj prefetch` / `xerj rg` (the check's bound: 150 ms) | `cat8_progressive_autoindex`, `cat13_greenfield_multisession` |
| **UC-09** | Multi-session decision supersession | Pivoting architecture (`SQLite → Postgres`, `v1 → v2`) across sessions | Flat `MEMORY.md` returns obsolete `v1` alongside `v2` | Recency-weighted `/_memory/_recall` + `supersedes@1` | `cat7_memory_mcp`, `cat13_greenfield_multisession` |
| **UC-10** | Context-compaction checkpoint & recovery | Pre-compaction state flush → post-compaction exact recovery of invariants & open tasks | Summarization loses exact file:line, ports, or error codes | Typed checkpoint upsert `POST /_memory/{ns}` (`id: "checkpoint-active"`) | `cat13_greenfield_multisession` |

---

## Domain C — Security Review & Large-Codebase Audit (6 Use Cases)

| ID | Use Case | Real Harness Pattern | Built-in Tools Failure Mode | XERJ Primitive | Test Suite |
|---|---|---|---|---|---|
| **UC-11** | Instant multi-sink vulnerability sweep | Auditing SQLi, command exec, `eval`, SSRF, deserialization in 1 call | Sequential `grep` per sink floods context with tests/comments | `xerj batch-search` / `xerj_batch_search` across sink patterns | `cat14_security_audit_taint` |
| **UC-12** | Cross-file source→sink taint tracing | Following untrusted HTTP param → helper → dangerous sink across modules | Reading files one by one costs many turns and tokens | `xerj search` + `xerj refs` + `xerj def` chain | `cat14_security_audit_taint` |
| **UC-13** | Hidden malicious / supply-chain backdoor trace | Finding obfuscated exfil/beacon block buried inside noisy 50+ file repo | Buried under `.min.js`/`.log`/generated JSON noise | `xerj search` (noise demotion) + `xerj refs` | `cat14_security_audit_taint` |
| **UC-14** | Auth-bypass & insecure-path audit | Finding routes skipping auth middleware or `unsafe` / `--insecure` bypasses | `grep` misses semantic/multi-word auth-skip comments & handlers | `xerj search` + `xerj def` + `xerj refs` | `cat14_security_audit_taint` |
| **UC-15** | Hardcoded secret / credential leak sweep | Detecting embedded API keys, private keys, or bypass tokens before commit | Drowned by lockfiles, test fixtures, and base64 blobs | `xerj rg` / `xerj search` with noise demotion | `cat14_security_audit_taint` |
| **UC-16** | Dependency CVE & advisory blast radius | Mapping exact `CVE-*` / `RUSTSEC-*` advisory to affected call sites | Slow manual lookup + missed transitive callers | Exact-ID `xerj batch-search` + `xerj refs` | `cat14_security_audit_taint` |

---

## Domain D — Day-to-Day Coding, Monorepo & Refactoring (6 Use Cases)

| ID | Use Case | Real Harness Pattern | Built-in Tools Failure Mode | XERJ Primitive | Test Suite |
|---|---|---|---|---|---|
| **UC-17** | Partial camelCase / snake_case go-to-def | Jumping to `replaceLiveDocumentHtml` from `replaceLiveDocument` | Exact `grep` misses the longer name, or floods the answer with log lines | `xerj def` / `xerj_def` (`lang: "rs"` parity) | `cat3_coding_ast`, `cat9_ts_monorepo_why_not_ru` |
| **UC-18** | Blast-radius caller analysis | Finding all callers of a function before refactoring signature | `grep` mixes definitions, comments, tests, and logs | `xerj refs` / `xerj_references` | `cat3_coding_ast` |
| **UC-19** | Dirty PR / uncommitted working-tree search | Querying symbols just edited in working tree before reindex | Stale index misses newly added symbols | `xerj prefetch` / `xerj search` live disk floor | `cat10_incremental_pr_drift` |
| **UC-20** | Incremental PR drift (add/delete/unchanged) | Re-indexing after branch switch / PR merge without ghosts or duplicates | Full re-index too slow; naive index leaves deleted ghosts | `xerj autoindex --state-dir` incremental journal | `cat10_incremental_pr_drift` |
| **UC-21** | Long-file (>1,000 lines) prod + test deepening | Editing a 2,000-line file safely with both impl and test in view | Truncated snippets hide tests or file length | `deepen.rs` prod+test + `(of N lines)` extent cue | `cat3_coding_ast` |
| **UC-22** | Explicit `NOT FOUND` abstention | Trusting tool when a symbol/feature genuinely does not exist | Fuzzy search returns noise, forcing agent to re-verify with `rg` | `NOT FOUND` (CLI) / `not_found: true, hits: []` (MCP) | `cat4_multiturn_abstention`, `cat9_ts_monorepo_why_not_ru` |

---

## Domain E — Modern Harness Architecture: Hooks, Worktrees, Subagents & MCP (6 Use Cases)

| ID | Use Case | Real Harness Pattern | Built-in Tools Failure Mode | XERJ Primitive | Test Suite |
|---|---|---|---|---|---|
| **UC-23** | Multi-turn conversational follow-up abstention | `UserPromptSubmit` hook skipping `"looks good, run tests"` | Blind retrieval injects kilobytes of unrelated text on every turn | `xerj prefetch` intent gate (0 bytes on a follow-up) | `cat4_multiturn_abstention` |
| **UC-24** | Parallel Git worktree isolation | Running 2+ agents in parallel git worktrees on same repo | Shared default `ax` prefix collides or overwrites index | Per-worktree `--prefix` + collision refusal + `autoindex remove` | `cat15_harness_modern_patterns` |
| **UC-25** | Multi-agent swarm shared memory handoff | Coordinator + parallel workers sharing discoveries without transcript bloat | Passing huge markdown blobs between agents | Shared `/_memory/{swarm_ns}` store/recall | `cat15_harness_modern_patterns` |
| **UC-26** | Lean MCP tool list | Keeping tool schemas out of the context before turn 1 (the idea behind MCP Tool Search) | Every tool schema loaded up front (all 25: 52,128 bytes of `tools/list` on the rc.107 development build's default) | `xerj mcp --profile core`: 5 tools, 13,580 bytes, other tools refused (rc.106's default listed 10 tools in 8,013 bytes) | `cat7_memory_mcp`, `cat15_harness_modern_patterns` |
| **UC-27** | On-demand `SKILL.md` & `AGENTS.md` retrieval | Indexing modular project skills and loading only relevant skill | Stuffing all skills into system prompt | `xerj autoindex` + `xerj search` / `xerj_map` | `cat15_harness_modern_patterns` |
| **UC-28** | Native zero-Node hooks + subdirectory `cwd` | Installing `UserPromptSubmit` + `PostToolUse` + `PreToolUse` hooks | Node dependency breaks minimal containers; exact-cwd breaks subdirs | `xerj init --hooks --mode prefetch,memory` | `cat7_memory_mcp`, `cat15_harness_modern_patterns` |

---

## Domain F — Corp Brain, Second Brain & Knowledge Vaults (5 Use Cases)

| ID | Use Case | Real Harness Pattern | Built-in Tools Failure Mode | XERJ Primitive | Test Suite |
|---|---|---|---|---|---|
| **UC-29** | Policy / ADR supersession with Markdown tables | Finding current 30-day policy over deprecated 7-day policy | `grep` returns both equally; sniffer bug breaks table `.md` | `supersedes@1` + Markdown table preservation | `cat5_corp_brain`, `cat6_second_brain` |
| **UC-30** | Turn-1 1-hop Second Brain link expansion | Discovering linked canonical docs with zero query overlap | `grep` cannot follow Markdown/wikilink edges | `xerj prefetch` / `xerj_search` `linked:` lines | `cat6_second_brain` |
| **UC-31** | Relative `pathcite` precision | Resolving `../README.md` without poisoning root `AGENTS.md` | Naive regex links every prose mention to root files | `pathcite@1` relative resolver | `cat6_second_brain` |
| **UC-32** | File-level `ego?path=` & readable `/overview` | Traversing all outbound links of a multi-section doc in 1 call | Opaque hex IDs + section fragmentation force N+1 calls | `GET /_graph/{brain}/ego?path=` & `/overview` | `cat6_second_brain` |
| **UC-33** | Canonical-vs-scrape noise suppression | Keeping company findings above raw Reddit/Slack JSONL dumps | `grep` flooded by third-party JSONL feedback | Noise-sponge demotion + exact filename-stem boost | `cat5_corp_brain` |

---

## Domain G — Ops, CI/CD, Log Analytics & Incident Triage (4 Use Cases)

| ID | Use Case | Real Harness Pattern | Built-in Tools Failure Mode | XERJ Primitive | Test Suite |
|---|---|---|---|---|---|
| **UC-34** | Structured JSONL log filtering + `terms` aggs | Filtering `level=ERROR` + grouping by `service` & `_index` | `jq` lacks cross-file `_index` aggs & scales linearly | `POST /{prefix}-*/_search` bool + `terms` aggs | `cat11_jsonl_logs_and_rag` |
| **UC-35** | Cross-format incident triage (logs + runbooks) | One query surfaces remediation runbook `#1` + matching error rows | Requires separate `jq` + `grep` pipelines | `xerj search --prefix ops` | `cat11_jsonl_logs_and_rag` |
| **UC-36** | Noisy CI / build log root-cause isolation | Compressing huge build/test logs to first error line | Raw log dump blows agent context window | `xerj rg --budget` smart reranking | `cat2_rg_rerank` |
| **UC-37** | Incident postmortem memory correlation | Recalling past outage fixes alongside live error symptoms | Manual wiki search across disconnected tools | `/_memory/{ops_ns}` + `xerj search` | `cat15_harness_modern_patterns` |

---

## Domain H — Enterprise Mixed-Format, Multilingual RAG & Scale Hygiene (4 Use Cases)

| ID | Use Case | Real Harness Pattern | Built-in Tools Failure Mode | XERJ Primitive | Test Suite |
|---|---|---|---|---|---|
| **UC-38** | Multilingual CJK + English compound & statute RAG | Exact legal/compliance recall (`信用取引委託保証金`, `第147条`) | Standard tokenizers split CJK poorly or drop snippets | CJK run phrases + `xerj search` | `cat11_jsonl_logs_and_rag` |
| **UC-39** | Ordered batch retrieval with token budget | Fanning out 5–50 structured sub-queries in 1 round-trip | N sequential tool calls burn latency & turns | `xerj batch-search` / `xerj_batch_search` | `cat14_security_audit_taint`, `cat15_harness_modern_patterns` |
| **UC-40** | Deterministic NL-to-DSL planner (`/_ask`) | Grounding natural-language filter into validated ES DSL or `422` | LLM hallucinates unmapped field names | `POST /_ask` / `xerj_plan` | `cat15_harness_modern_patterns` |
| **UC-41** | Cold HNSW kNN hydration and payload caps | Bounded cold prefetch latency and semantic-leg payload on a large corpus | Candidates hydrated one at a time and whole documents in the payload stall the agent | Batched HNSW hydration + `_passage.line_offset` + in-memory deepen | `cat1_cold_latency` |

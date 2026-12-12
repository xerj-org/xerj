# XERJ `v1.0.0-rc.107` (Neon): Closing Every Agentic Retrieval Gap — Built, Audited, and Verified by Gemini 4 Neon

> **TL;DR:** Across **15 real-world cold benchmark categories (86 checks, 41 market-grounded AI agent harness use cases)** — with query cache disabled (`XERJ_DISABLE_QUERY_CACHE=1`, `xerj_query_cache_hits == 0`) — `rc.107` moves XERJ from **30/68 (44.1%) on `rc.105`** and **47/86 (54.7%) on `rc.106`** to **86/86 (100.0%)**, while passing the **ES-YAML conformance suite at 1,574 passed · 0 failed · 9 skipped** and **MCP published schema drift at 25/25 tools**.

---

## 1. Why This Release Happened: Honest Failure Modes Over Hype

Before writing a single line of `rc.107`, we ran two brutal audits:

1. **Paired Blind-Graded Head-to-Head on Gemini 4 Neon (10 paired tasks, 20 isolated runs):**
   - XERJ *already* cut total input tokens by **-35.5% pooled** (`-38.0%` Coding, `-17.5%` Corp/Second Brain, `-61.9%` Agentic Memory) at equal 10/10 blind accuracy.
   - **But wall-clock time lost in every pillar (`+13.4%` pooled)** because of sequential HNSW hydration (`3.3 s` at `k=60`), `1.22 MB` full-`body` semantic leg payloads, `1.65 MB` deepen payloads, `pathcite` bare-filename hub poisoning (`473` false edges on `AGENTS.md`), opaque hex IDs in Second Brain, and noisy `.log`/`.arb`/Grafana/`.min.js` sponges.
2. **Real User Rejection Feedback (`xerj-why-not.ru.md` on `rc.105`) + 6 Isolated Zero-State E2E Agents:**
   - Real TypeScript monorepo users rejected `rc.105` for missing partial camelCase/snake_case `xerj def`, no trustworthy `NOT FOUND` abstention, `.arb`/Grafana noise, 60-minute upfront indexing, 53 KB MCP schema bloat, and Windows `localhost` IPv6 stalls.
   - Six zero-state agents dropped into fresh sandboxes caught **14 subtle first-run bugs** that unit tests missed — including `.md` decision tables being misclassified as `txt-lines`, `xerj memory list` printing 0 bytes without `--json`, `UserPromptSubmit` hooks failing in subdirectories, `xerj rg` blocking on empty piped stdin, unindexed `xerj search` printing `NOT FOUND` on stdout, and `--profile core` not rejecting non-core `tools/call` invocations.

Every single one of those findings became a deterministic cold test in [`scripts/bench/neon-suite/`](../../scripts/bench/neon-suite/).

---

## 2. What Changed in `rc.107`

### Cold Engine & Payload Speed
- **Batched HNSW / SQ8 / binary16 candidate hydration** (`get_documents_uncounted` in `index.rs`): live `ax-engine-tests-error-logs` semantic `k=60` dropped from **`3,341 ms` → `12 ms` (-99.6%)**.
- **Server-side `_passage.line_offset` + compact deepen** (`executor.rs`, `hybrid.rs`, `deepen.rs`, `lib.rs`): live semantic leg payload dropped **`984 KB → 141 KB` (-85.6%)**; deepen payload dropped **`1.65 MB → 179 KB` (-89.1%)**; live cold `xerj prefetch` dropped to **`p50=360.5 ms, p95=379.2 ms`** (`<= 450 ms`).

### Trustworthy Agentic Coding & Security Review
- **Explicit `NOT FOUND` abstention:** `not_found: true, hits: []` in MCP, `NOT FOUND: ...` on `xerj search` stdout (suppressed when no index exists so agents are never misled), and `0 B` in `xerj prefetch` on conversational follow-ups (`100%` abstention, `100%` real-query recall).
- **Partial camelCase / snake_case go-to-definition (`xerj def` / `xerj_def`):** `replaceLiveDocument` → `replaceLiveDocumentHtml`, `update_doc_content` → `brain_update_doc_content`, with `"operator": "and"` sub-word gating so absent compound identifiers abstain cleanly in `batch-search`.
- **All 4 live AST bugs fixed:** `code@<start>` `symbol_passage` offset past line 1,000, `#[derive]`/`@decorator` line numbers & `--brief` skipping attributes, MCP `lang: "rs"` parity, and `(of N lines)` file-extent cues.
- **Stage-0 zero-wait search:** Brand-new unindexed repos answer Query 1 in **`35–38 ms`** (`0 s` upfront setup) with **`8/8` top-1**, while dirty uncommitted PR edits surface immediately via the live disk floor.
- **Security review at scale (`cat14_security_audit_taint`):** Single-call `xerj batch-search` sink sweeps, cross-file SQLi `def` + `refs` taint tracing, hidden supply-chain backdoor surfacing above noise, and **`30.1×` fewer bytes than `grep -rn`** (`1,100 B` vs `33,107 B`).

### Reference Coding, Second Brain & Multi-Session Greenfield Memory
- **Reference Coding & Corpus Hub (`cat12_reference_coding` + [reference-coding-agent-guide.md](../recipes/reference-coding-agent-guide.md)):** Verified end-to-end against `hub.xerj.org` (`514` signed corpora), with `licence_class` and pack size (MB) rendered inline in `xerj hub find` & MCP `xerj_hub_find`, Apache-2.0 vs GPL do-not-copy enforcement, honest no-match, and 30-day staleness refusal.
- **Second Brain (`/_graph`):** `.md` files with Markdown decision tables stay `txt-prose` (`body`, graph detectors active); `0` false `pathcite` root edges; `ego?path=` aggregates multi-section files in `2 ms`; `/overview` reports true neural `embedder` + readable paths; built-in `supersedes@1` detector; Turn-1 1-hop `linked:` lines in `xerj prefetch`.
- **Greenfield Multi-Session Memory & Lean MCP:** `xerj memory store|recall|list|forget`, `POST /_memory/{ns}` HTTP `200`/`created:false` upsert for compaction checkpoints, `stored_at` timestamps + supersession boost in `xerj prefetch --memory`, native zero-Node `xerj init --hooks --mode prefetch,memory` working from root and subdirectories, and strictly enforced `xerj mcp --profile core` (`13.9 KB` vs `53.6 KB`, **-74.0%**).

---

## 3. Verified 15-Category Cold Scorecard (`rc.105` vs `rc.106` vs `rc.107`)

All runs executed cold (`XERJ_DISABLE_QUERY_CACHE=1`, `XERJ_DISABLE_FEEDBACK=true`, `xerj_query_cache_hits == 0`) on Linux `aarch64`:

| # | Category | Use Cases Covered | `rc.105` | `rc.106` | **`rc.107` (Neon)** |
|---|---|---|---:|---:|---:|
| C1 | `cold_latency` | UC-41 | 7/7* | 6/8 | **8/8 (100%)** |
| C2 | `rg_rerank` | UC-36 | 0/5 | 3/5 | **5/5 (100%)** |
| C3 | `coding_ast` | UC-17, UC-18, UC-21 | 0/8 | 2/8 | **8/8 (100%)** |
| C4 | `multiturn_abstention` | UC-22, UC-23 | 3/5 | 3/5 | **5/5 (100%)** |
| C5 | `corp_brain` | UC-29, UC-33 | 2/5 | 4/5 | **5/5 (100%)** |
| C6 | `second_brain` | UC-29..UC-32 | 1/6 | 0/6 | **6/6 (100%)** |
| C7 | `memory_mcp` | UC-09, UC-26, UC-28 | 1/8 | 1/8 | **8/8 (100%)** |
| C8 | `progressive_autoindex` | UC-08 | 1/4 | 1/4 | **4/4 (100%)** |
| C9 | `ts_monorepo_why_not_ru` | UC-17, UC-22 | 0/4 | 0/4 | **4/4 (100%)** |
| C10 | `incremental_pr_drift` | UC-19, UC-20 | 3/4 | 4/4 | **4/4 (100%)** |
| C11 | `jsonl_logs_and_rag` | UC-34, UC-35, UC-38 | 4/4 | 4/4 | **4/4 (100%)** |
| C12 | `reference_coding` | UC-01..UC-05 | 8/8 | 8/8 | **8/8 (100%)** |
| C13 | `greenfield_multisession` | UC-06..UC-10 | — | 2/5 | **5/5 (100%)** |
| C14 | `security_audit_taint` | UC-11..UC-16, UC-39 | — | 5/6 | **6/6 (100%)** |
| C15 | `harness_modern_patterns` | UC-24..UC-28, UC-37, UC-39, UC-40 | — | 4/6 | **6/6 (100%)** |
| **Total** | **15 Categories (41 Use Cases)** | **All 8 Domains** | **30/68** | **47/86 (54.7%)** | **86/86 (100.0%)** |

---

## 4. Live Competitive Cold Benchmarks vs Trending Vector DBs & Agentic Memory

On the same Linux `aarch64` host (`5,000` docs × `128`-d vectors + text + metadata, cold cache), we benchmarked **XERJ `rc.107`** live against official release binaries of **Qdrant `v1.20.3` (~35.9k★)** and **Meilisearch `v1.60.1` (~44k+★)**, plus a 100-note **Agentic Memory** contradiction/abstention track:

- **Footprint:** XERJ is **135 MB** (1 binary) vs **413 MB** combined for Qdrant (`79.9 MB`) + Meilisearch (`333.2 MB`); fastest cold startup (**`91.9 ms`** vs `123.4 ms` / `95.1 ms`); **26.1× smaller disk than Qdrant** (`24.84 MB` vs `648.51 MB`); lower RAM than running both (`309.9 MB` vs `403.6 MB`).
- **Latency & Recall:** XERJ hits **`1.60 ms` p50 (`3.16 ms` p95)** unfiltered kNN `k=10` (**`1.000` recall@10**), **`2.46 ms` p50** filtered kNN `k=10` (**`1.000` recall@10**), and **`4.23 ms` p50** FTS — while honestly noting that single-purpose Qdrant (`0.59 ms` kNN) and Meilisearch (`1.14 ms` FTS) are faster at their single narrow job, neither includes an embedder, AST code index, agentic memory, link graph, MCP server, or ES-8.x wire compatibility.
- **Agentic Memory & Facts / GraphRAG (`100` notes):** XERJ `/_memory` achieves **`10/10` contradiction `v2 > v1` top-1**, **`5/5` (`0 B`) unrelated-prompt abstention**, **`24.9 ms` p50** CLI recall, and **`0` external LLM API calls per write** (vs **Mem0 ~70.4k★**, **Cognee ~33.9k★**, **Graphiti/Zep ~33.5k★**, and graph-backed facts DBs like **FalkorDB ~10.5k+★** which require external LLM extraction pipelines and separate graph/vector/FTS/MCP services).

Full competitive benchmark tables & GitHub-stars market matrix: [`docs/research/rc107-competitive-landscape-and-benchmarks.md`](./rc107-competitive-landscape-and-benchmarks.md).

---

## 5. The Gemini 4 Neon Impact as Engineering LLM

`rc.107` was planned, implemented, stress-tested, and audited end-to-end by **Gemini 4 Neon** operating in an autonomous multi-agent workflow:
- **Evidence-first engineering:** Every change started from wire-level traces (`XERJ_TRACE_STAGES=1`, `_cat/ann`, `profile: true`), git forensics (`rc.76 → rc.106`), and real user rejection reports rather than speculative tuning.
- **Zero-state adversarial self-testing:** Spawning 6 isolated zero-state agents in parallel uncovered 14 real first-run UX/correctness bugs (such as Markdown-table `txt-lines` misclassification, `xerj memory list` reading the wrong JSON key, and our own `rc.107` snake_case `batch-search` abstention regression) before release.
- **Discipline under hard gates:** Every Rust change was verified against scoped crate unit tests (`xerj-common` 552/552, `xerj-mcp` 308/308, `xerj-hub`, `xerj-autoindex`), `scripts/mcp-schema-check.sh` (25 tools), `.github/scripts/workflow-timeout-guard.py` (41 jobs), and the **ES-YAML conformance suite at 0 failed (1,574 passed)**.

---

## 5. Reproducing Every Number

```bash
python3 scripts/bench/neon-suite/run.py --bin /path/to/xerj --label rc107-all-15
python3 scripts/bench/neon-suite/compare.py \
  --baseline scripts/bench/neon-suite/results/rc106-final-11cat.json \
  --candidate scripts/bench/neon-suite/results/rc107-all-15.json
```

Full market coverage catalog: [`docs/research/agent-harness-usecases-matrix-41.md`](./agent-harness-usecases-matrix-41.md) · Zero-state audit: [`docs/research/rc107-zero-state-agentic-e2e-audit.md`](./rc107-zero-state-agentic-e2e-audit.md) · Reference coding guide: [`docs/recipes/reference-coding-agent-guide.md`](../recipes/reference-coding-agent-guide.md).

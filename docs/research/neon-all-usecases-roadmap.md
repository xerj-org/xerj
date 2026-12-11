# XERJ All-Use-Cases Iteration Roadmap & Validation Contract

**Branch:** `neon-all-usecases` (branched from `rc106-candidate3` @ `cf55051c8`)
**Goal:** Make XERJ unmistakably worth using across **every** core agent and search use case — **All Repos** (small & huge, Q&A + edits + ref coding + multi-turn), **Corp Brain**, **Second Brain (`/_graph`)**, and **Agentic Memory (`/_memory`)** — with zero upfront indexing barrier, honest cold benchmarks, and reproducible before/after validation at every iteration.

---

## 1. Evidence Grounding (Why This Roadmap Exists)

This roadmap is grounded in four verified pre-implementation audits on `rc106-candidate3`:

1. **Full Live Feature Audit (71 features, 50 live tests):** Identified sequential one-by-one HNSW hydration (`engine/crates/xerj-engine/src/index.rs:21077`), 1.22 MB full-`body` semantic leg transfer (`engine/crates/xerj-mcp/src/hybrid.rs:556`), duplicate `literal-walk` and `_xerj_vectors` calls in `xerj prefetch`, 4 live AST bugs (`symbol_passage` offset on `code@<start>`, compact `xerj_def` attribute line-shift, MCP `lang: "rs"`, `xerj def --brief` flags + JSONL scan), `pathcite@1` bare-filename hub poisoning (`473` false edges on `AGENTS.md`), `/_graph/{brain}/overview` misreporting `"embedder": "lexical-feature-hash"` on neural nodes, missing `recency_weight` and `(1+cos)/2`-calibrated score floors in `/_memory/_recall` + `xerj prefetch --memory`, and 3 public-tree Query-1 CLI ergonomics bugs.
2. **Fair Head-to-Head Evaluation on Antigravity / Gemini 4 Neon (10 paired tasks, 20 isolated runs, blind-graded):**
   - **Tokens & turns already win at 10/10 equal blind accuracy:** Coding **-38.0%** total input tokens (`-24.4%` turns), Corp/Second Brain **-17.5%** (`-10.3%` turns), Agentic Memory **-61.9%** (`-64.3%` turns, `17 → 0` tool calls) — **-35.5% pooled**.
   - **Wall-clock time lost in every pillar (`+13.4%` pooled: `+8.2%` Coding, `+27.3%` Brain, `+11.4%` Memory)**, and `B2_second_brain` lost on both tokens (`+14.2%`) and wall time (`+49.2%`) because of opaque hex IDs, file-card vs section-doc `ego` mismatch, `xerj rg`'s silent 4–20/file truncation cap (hit in 6/7 Coding/Brain tasks), noise-sponge files (`raw.jsonl`, `dissections.json`, `english_words.txt`, `*.log`), and cold HNSW/payload latency.
3. **`v1.0.0-rc.76 → rc106-candidate3` Git Forensics:** Confirmed zero evidence of intentional sabotage (retrieval MRR rose monotonically from `rc.76` to `rc.106`), while isolating exact commits behind MCP schema bloat (11 → 25 tools, 26.2 KB → 84.3 KB), unsolicited feedback egress (rolled back in `52b430867`), benchmark leakage into product code (`hook.cjs:442-445` `QUESTION:|TASK:` regex and `memory_prefetch.rs:78-142` benchmark stopwords), and hurried local-optimization complexity (`floor.rs` 0 → 2,225 LOC in one day).
4. **Query-Driven Progressive Autoindex & Smart `xerj rg` Reranker Research:** Mapped ~70% existing primitives (`tinygrep`, `floor`, deterministic `{prefix}-docs`, `VectorBackfill`, `watch.rs`) and isolated 8 systems traps (partial-index IDF inversion, partial-vector RRF degradation, Markdown vault `path_class` penalty, Stage-0 binary PDF blindness, frozen `catalog_mapping` identity hash, anti-filter-bubble bounds, and zero-raw-prompt privacy).

---

## 2. Fairness & Measurement Rules (Non-Negotiable Across All Iterations)

Every iteration is validated with `python3 scripts/bench/neon-suite/run.py --bin <xerj-bin> --label <iter>` and compared against `iter0-baseline` via `compare.py`:

1. **Cold execution only:** Every throwaway benchmark node starts with `XERJ_DISABLE_QUERY_CACHE=1`, `XERJ_DISABLE_FEEDBACK=true`, and `XERJ_NO_AUTOSTART=1`. Each run checks `/v1/metrics` and asserts `xerj_query_cache_hits == 0` on timed nodes.
2. **Zero benchmark leakage in product code:** Category 4 enforces a static fairness check confirming zero benchmark wrapper regexes (`QUESTION:|TASK:`) or benchmark-prompt stopwords in product hooks or Rust crates.
3. **Zero sealed-set contamination:** The suite runs strictly on deterministic committed/generated synthetic fixtures plus optional read-only non-sealed queries on a live node. Sealed evaluation sets are never read or tuned against.
4. **Hard engine gates:** Every iteration modifying Rust engine/API/MCP code must pass scoped release builds (`cd engine && cargo build --release -j 32 -p <crate>`), `cargo test -p <crate>`, `scripts/mcp-schema-check.sh` (when MCP changes), and the ES-YAML conformance suite at **0 failed** before final sign-off.
5. **Honest regression visibility:** `compare.py` reports **all 8 categories** side by side — wins, ties, AND any regressions — never hiding a lost metric.

---

## 3. The 8 Validation Categories (`scripts/bench/neon-suite/`)

| # | Category | What It Validates Cold | Primary Iteration Owners |
|---|---|---|---|
| **C1** | `cold_latency` | Throwaway HNSW `k=5/20/60` hydration scaling (`_cat/ann` verified HNSW-served), live-node cold `ax`/`corp`/`ref` latency (`p50`/`p95`), `XERJ_TRACE_STAGES=1` duplicate `literal-walk` & `_xerj_vectors` counts, semantic leg payload bytes. | Iter 1 |
| **C2** | `rg_rerank` | `xerj rg` smart default reranking vs raw `grep`: top-1, MRR, truth-line-shown, byte savings, latency, no silent 4–20/file truncation when `--budget` is raised, `-g '!subdir/**'` glob correctness, log/dictionary/comment demotion, Markdown vault `path_class` adaptation. | Iter 2 |
| **C3** | `coding_ast` | All 4 live AST bugs (`symbol_passage` on `code@<start>`, compact `xerj_def` attribute line-shift, MCP `lang: "rs"`, `xerj def --brief --kind` + JSONL noise), `xerj def` sibling dump, `xerj refs` `def` precision, long-file prod+test `deepen` + file-extent cues, filename boost & noise-sponge suppression. | Iter 2 |
| **C4** | `multiturn_abstention` | 10 conversational/action follow-ups vs 6 real search queries across `hook.cjs`, Rust `xerj init hook`, `xerj prefetch`, and `xerj prefetch --memory` (abstention rate, recall rate, ms, bytes, session dedup) + static fairness leak guard. | Iter 1, Iter 2, Iter 4 |
| **C5** | `corp_brain` | Superseding/freshness ranking (synthetic `policy-v1` vs `policy-v2` + live `corp` July 1 vs July 8 canonical doc), Markdown table/decision block preservation, absent-policy abstention without Reddit/competitor JSONL noise. | Iter 2, Iter 3 |
| **C6** | `second_brain` | `pathcite@1` precision (`0` false edges from `../README.md` or external `AGENTS.md`), `/overview` accurate neural `embedder` + file paths, `ego?path=` section-doc aggregation, `supersedes` edge detector, bounded Turn-1 1-hop brain link expansion inside `xerj_search` & `xerj prefetch`. | Iter 3 |
| **C7** | `memory_mcp` | Ephemeral neural node: 15-note contradiction ranking (`v2 > v1` via `recency_weight`), unrelated-prompt `0 B` abstention calibrated for `(1+cos)/2`, cross-note recall accuracy, delete/retract sync, Rust `xerj init --hooks --mode prefetch,memory` + subdir `cwd`, `xerj memory` CLI (`recall`/`list`/`forget`), MCP `tools/list` bytes (default vs `--profile core`). | Iter 4 |
| **C8** | `progressive_autoindex` | Brand-new unindexed repo & vault: Query 1 time-to-first-useful-answer (`0 s` upfront setup), Q1 → Q2 → Q5 → Q10 → Q15 convergence curve (ms, top-1, truth-line), partial-index non-regression vs Q1 disk scan, topic-shift anti-filter-bubble check at Q6, zero raw-prompt leakage in state files. | Iter 5 |

---

## 4. Iteration Roadmap & Per-Iteration Exit Gates

### Iteration 0 — Baseline Lock & Benchmark Framework (Current Step)
- **Deliverables:** This roadmap + `scripts/bench/neon-suite/` (`run.py`, `fixtures.py`, `cats/cat1..cat8.py`, `compare.py`, `README.md`).
- **Exit Gate:** Run `iter0-baseline` cleanly on `rc106-cand3` binary, confirming zero crashes, `xerj_query_cache_hits == 0`, and that all known baseline failures/bottlenecks reproduce cleanly and deterministically.

### Iteration 1 — Cold Engine Latency, Payload Cut & Fairness Cleanup
- **Changes:**
  1. Batch candidate hydration in `run_knn_hnsw`, `run_knn_sq8_codes_scan`, and binary16 rescore using `get_documents_uncounted` (`engine/crates/xerj-engine/src/index.rs`).
  2. Emit 1-based `start_line` directly in engine `_passage` output and drop `source_with_field` full-`body` fetching from `engine/crates/xerj-mcp/src/hybrid.rs`.
  3. Deduplicate double `literal-walk` and double `GET /_xerj_vectors` in `xerj prefetch` / `mode: auto`.
  4. Skip retaining HNSW graphs on fields forced to `passage_chunks_require_exact`; fix invalid `index.xerj_embedding_backend` returning HTTP 400 (not 500).
  5. Remove fairness leaks (`hook.cjs:443` `QUESTION:|TASK:` regex and `memory_prefetch.rs:78-142` benchmark stopwords).
- **Exit Gate (`C1`, `C4` fairness):**
  - Throwaway HNSW `k=60` hydration speedup **>= 3×** (and live `ax` HNSW `k=60` `< 250 ms` vs `3,327 ms` baseline).
  - Semantic leg HTTP payload cut **>= 80%** (`1.22 MB → < 200 KB`).
  - `literal-walk` count `== 1`, `_xerj_vectors` count `== 1` per prefetch.
  - Static fairness check **PASS**; `cargo test -p xerj-engine -p xerj-mcp` green.

### Iteration 2 — Smart Default `xerj rg` Reranker, AST Bugs, Long-File Deepening & Noise/Multi-Turn Hygiene
- **Changes:**
  1. **`xerj rg` smart default reranker (`tinygrep.rs`):** Scale per-file cap cleanly with `--budget` (no silent 4–20/file cap or misleading `--budget` hint), fix `-g '!subdir/**'` glob semantics, demote comments/strings/logs/word-lists below definitions/headings, rank by multi-term window proximity + IDF rarity, adapt `path_class` for code vs Markdown vaults, plus optional on-the-fly neural/judge candidate rerank flag (`--rerank`).
  2. **Fix all 4 live AST bugs:** `symbol_passage` section offset subtraction (`xccode/passage.rs`), compact `xerj_def` attribute/decorator line origin (`compact.rs`), MCP `xerj_def` `lang_filter_value` normalization (`def.rs`), `xerj def --brief` flag parsing + code-only disk scan (`tiny.rs`). Suppress noisy sibling file-outline duplicate in `xerj def` and tighten `xerj refs` `def` classifier.
  3. **Long-file multi-section deepening & edit safety (`deepen.rs`):** Fetch best production section AND best test section (when distinct) on chunked `code@<start>` files, and show explicit file-extent cues (`lines X-Y of N`).
  4. **Noise-sponge demotion & filename boost:** Boost exact filename/stem matches (`SCORECARD`, `MIXED_READ_UNDER_WRITE_FINDING`) and downweight raw `.log` / dictionary / third-party JSONL dumps unless explicitly queried.
  5. **Multi-turn intent & confidence gate (`hook.cjs`, `search_hints.rs`, `search_cli.rs`):** Abstain in `< 10 ms` (`0 B`) on conversational/action follow-ups and low-confidence queries + per-session deduplication of recently injected blocks.
- **Exit Gate (`C2`, `C3`, `C4`):**
  - `C2` (`rg_rerank`): beats raw `grep` on top-1 & bytes by >= 55%, 0 silent cap/glob bugs.
  - `C3` (`coding_ast`): **4/4 AST bugs PASS**, long-file prod+test both surfaced, filename query top-1 = 100%, noise sponges demoted.
  - `C4` (`multiturn_abstention`): **>= 90% abstention** on non-search follow-ups (`< 10 ms`, `0 B`), **100% recall** on real search prompts, `0 B` duplicate re-injection.

### Iteration 3 — Second Brain Precision & Turn-1 Integration + Corp Brain Freshness
- **Changes:**
  1. Fix `pathcite@1` (`pathcite.rs`) relative `../` resolution and stop bare root-filename prose matching (`0` false incoming hubs on `AGENTS.md` / `README.md`).
  2. Fix `GET /_graph/{brain}/overview` (and console API) `embedder_id` on `auto` neural nodes, and include human-readable `path`/`title` alongside node IDs.
  3. Add `ego?path=<relative_path>` support (aggregating all section docs of a file automatically so file-level outbound `mdlink`/`wikilink` queries work in 1 call!).
  4. Add built-in `supersedes` / `deprecated` edge & status detection for Markdown docs + preserve Markdown table headers & decision blocks in `deepen.rs`.
  5. Wire bounded **1-hop high-signal brain links** (`mdlink`, `wikilink`, `pathcite`, `supersedes`, active `valid_at` only; excluding `sequence`/`same_dir` noise) into `xerj_search` & `xerj prefetch` (`< 25 ms` overhead).
- **Exit Gate (`C5`, `C6`):**
  - `pathcite@1` false-edge rate **0%** on synthetic traps (`../README.md`, external `AGENTS.md`).
  - `/overview` reports `"embedder": "neural"` on auto-neural nodes and includes paths.
  - `ego?path=docs/SECOND_BRAIN.md` returns all outbound `mdlink` targets in 1 call (`< 30 ms`).
  - `xerj prefetch` surfaces linked canonical/superseding docs on Turn 1 (`policy-v2` over `policy-v1`, July 8 finding beside `README.md`).

### Iteration 4 — Agentic Memory Scale-Readiness, Native Rust Hooks, Lean MCP & Query-1 Hygiene
- **Changes:**
  1. Wire default `recency_weight` + `(1+cos)/2`-calibrated `min_score` + session dedup into `xerj prefetch --memory` and `/_memory/{ns}/_recall` (plus fix `POST /_memory/{ns}` upsert returning HTTP `200` / `created: false`).
  2. Port `--mode prefetch,memory` + subdirectory `cwd` matching + configurable memory paths (`.claude/`, `MEMORY.md`, `notes/`) + delete/retract sync into native Rust `xerj init --hooks` (`search_hints.rs`, zero Node dependency; expand host coverage where supported).
  3. Extend `xerj memory` CLI with `recall`, `list`, `forget`, and `--valid-to`.
  4. Add lean MCP tool profile (`xerj mcp --profile core`, `< 15 KB` `tools/list` vs `52 KB`) and regenerate schemas cleanly (`scripts/mcp-schema-check.sh --write`).
  5. Fix the 3 public-tree Query-1 CLI bugs (`FactsClient::preflight()` 400 handling, `xerj sources --types` availability status, warn on Postgres `--facts-namespace` no-op).
- **Exit Gate (`C7`, `C4` memory):**
  - 15-note contradiction test ranks newer `v2` `#1` over stale `v1`.
  - Unrelated neural memory queries (`"looks good, run cargo test"`, `"what is 17 * 23?"`) inject **`0 B`**.
  - Rust `xerj init --hooks --mode prefetch,memory` works with zero Node in subdirectories; MCP `--profile core` `< 15 KB`; `scripts/mcp-schema-check.sh` passes.

### Iteration 5 — Query-Driven Progressive Autoindex (Zero-Wait Turn 1 + Learning-As-You-Search)
- **Changes:**
  1. **Stage 0 (`0 ms` setup):** Remove catalog-required / blocking daemon wait on cold folders in `search_cli.rs`, `floor.rs`, `search_hints.rs`, and `hook.cjs` — answer Query 1 immediately in `20–60 ms` via smart-reranked `tinygrep` / `floor::reply` (+ binary filename surfacing for PDF/DOCX/XLSX).
  2. **Stage 1 (`< 200 ms` async hot-set micro-indexing):** Add prioritized file-list micro-batch ingest into canonical `{prefix}-docs` + priority queue in `VectorBackfill` so matched/read/edited files get AST + BM25 + neural vectors before Turn 2.
  3. **Stage 2–3 (Frontier + Low-Priority Background Drain + Live Freshness):** 1-hop import/mdlink/wikilink neighbors indexed next; remaining files drained at low priority (`nice` / foreground-query throttle); `PostToolUse` Write/Edit triggers instant single-file refresh.
  4. **Partial-Index Correctness & Safe Learning:** Exact hot-set membership (`H`) disjoint disk scan, combined global DF (preventing IDF inversion), `keep_ranked(coverage)` scaling, coverage-gated hybrid RRF (`>= 85%`) with on-the-fly candidate reranking below that, and strictly bounded (`<= +10%` of one RRF step), decaying, zero-raw-prompt (`0700`) structural heat/use-case profile learning.
- **Exit Gate (`C8`):**
  - Query 1 on a brand-new unindexed repo/vault answers usefully in `< 100 ms` (`0 s` upfront `autoindex` wait).
  - Monotonic convergence across `Q1 → Q2 → Q5 → Q15` with zero partial-index regression below Q1 baseline.
  - Topic shift at `Q6` suffers zero filter-bubble suppression; zero raw prompt text persisted on disk.

### Iteration 6 — Final End-to-End Verification, ES-YAML Gate & Blog Post
- **Deliverables:**
  1. Full cold run of `scripts/bench/neon-suite/run.py --label iter6-final` and `compare.py --baseline iter0-baseline --candidate iter6-final`.
  2. Hard CI gates: `cargo fmt --all --check`, scoped release builds, `cargo test` across touched crates, `scripts/mcp-schema-check.sh`, `python3 .github/scripts/workflow-timeout-guard.py`, and **ES-YAML conformance at 0 failed**.
  3. Re-run the exact 10-task blind-graded Antigravity / Gemini 4 Neon head-to-head suite (Coding + Corp/Second Brain + Memory) against the new binary — proving wins on **BOTH tokens AND wall-clock time** across all pillars.
  4. Publish the complete data-backed engineering blog post with reproducible commands, verified before/after tables, `rc.76 → rc.106` forensic lessons, and honest caveats.

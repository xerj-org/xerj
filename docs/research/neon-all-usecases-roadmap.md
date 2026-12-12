# rc.107 (Neon) iteration roadmap and validation contract

**Branch:** `rc107-neon` (developed on `rc106-candidate3` @ `4991f925a`); rc.107 ships this branch's code
**Goal:** make XERJ clearly worth using in every core agent and search job —
repositories small and large (questions, edits, reference coding, multi-turn
sessions), company knowledge, a second brain (`/_graph`) and agent memory
(`/_memory`) — with no upfront indexing barrier, cold benchmarks, and a
before/after check at every iteration.

This is the plan the branch was built against, kept as a record. Outcomes are
in [neon-rc107-benchmarks-and-blog.md](./neon-rc107-benchmarks-and-blog.md)
and are re-measured on the release build.

---

## 1. What the plan was based on

Four reviews of `rc106-candidate3`, before any code changed:

1. **A live feature review.** It found: vector candidates fetched one at a
   time after HNSW search (`engine/crates/xerj-engine/src/index.rs`); the
   semantic leg of `xerj_search` fetching whole `body` fields
   (`engine/crates/xerj-mcp/src/hybrid.rs`); a duplicate literal walk and a
   duplicate `GET /_xerj_vectors` per `xerj prefetch`; four AST bugs
   (`symbol_passage` offset on `code@<start>` chunks, attribute line numbers in
   compact `xerj_def`, MCP `lang: "rs"`, `xerj def --brief` flags); `pathcite@1`
   linking bare file names to root files such as `AGENTS.md`;
   `/_graph/{brain}/overview` reporting the lexical embedder on neural nodes;
   no recency weighting or calibrated score floor in `/_memory/_recall` and
   `xerj prefetch --memory`; and three XERJ Query-1 CLI ergonomics bugs.
2. **A paired agent-harness run** (10 tasks across coding, company knowledge
   and memory). Its transcripts were not committed, so no numbers from it are
   kept here. What it pointed at, all checkable in the code: opaque hex ids in
   second-brain answers, a file-card vs section-doc mismatch in `ego`,
   `xerj rg` stopping at 4-20 lines per file without saying so, noise files
   (`raw.jsonl`, `dissections.json`, `english_words.txt`, `*.log`) outranking
   source, and cold HNSW and payload latency.
3. **History from rc.76 to rc106-candidate3.** The MCP server grew from 11 to
   25 tools (on rc.106, `tools/list` shows 10 of them in 8,013 bytes by default
   and all 25 in 68,887 bytes with `--tools all`; the branch's development
   build lists all 25 in 52,128 bytes by default and 5 in 13,580 bytes with
   `--profile core`); field reports became
   consent-only (`c4bd39079`); two product paths carried benchmark-shaped
   heuristics: the `QUESTION:` / `TASK:` prompt parser in
   `packaging/npm/xerj/lib/hook.cjs` and benchmark-prompt words in the
   `memory_prefetch.rs` stop-word list; and `engine/crates/xerj-mcp/src/floor.rs`
   arrived as about 2,500 lines in one commit (`70b27b38e`).
4. **Query-driven progressive autoindex and a smarter `xerj rg`.** Most of the
   building blocks already existed (`tinygrep`, `floor`, the deterministic
   `{prefix}-docs` index, `VectorBackfill`, `watch.rs`). The traps it named:
   IDF inversion on a partial index, RRF degrading when only some documents
   have vectors, the Markdown-vault `path_class` penalty, binary PDFs being
   invisible to a disk scan, the frozen `catalog_mapping` identity hash,
   filter bubbles, and never writing raw prompt text to disk.

---

## 2. Measurement rules for every iteration

Every iteration runs `python3 scripts/bench/neon-suite/run.py --bin <xerj> --label <iter>`
and compares against `iter0-baseline` with `compare.py`:

1. **Cold only.** Every throwaway node starts with `XERJ_DISABLE_QUERY_CACHE=1`,
   `XERJ_DISABLE_FEEDBACK=true` and `XERJ_NO_AUTOSTART=1`; each run asserts
   `xerj_query_cache_hits == 0` on `/v1/metrics`.
2. **No benchmark shapes in product code.** Category 4 checks statically that
   the hook's prompt parser and the memory stop-word list carry no
   benchmark-prompt patterns.
3. **No sealed-set contamination.** The suite runs on committed or generated
   synthetic fixtures plus optional read-only queries against a live node.
   Sealed evaluation sets are never read or tuned against.
4. **Engine gates.** A change to engine, API or MCP code passes a scoped
   release build (`cargo build --release -p <crate>`), `cargo test -p <crate>`,
   `scripts/mcp-schema-check.sh` when MCP changes, and the ES-YAML conformance
   suite at **0 failed**.
5. **Regressions stay visible.** `compare.py` prints every category side by
   side: wins, ties and regressions.

---

## 3. The validation categories (`scripts/bench/neon-suite/`)

The first eight; seven more were added later (see the
[use-case matrix](./agent-harness-usecases-matrix-41.md)).

| # | Category | What it checks cold | Iteration |
|---|---|---|---|
| C1 | `cold_latency` | HNSW `k=5/20/60` hydration scaling on a throwaway node (`_cat/ann` confirms HNSW served it), live-node latency, duplicate literal walks and vector reads under `XERJ_TRACE_STAGES=1`, semantic-leg payload bytes | 1 |
| C2 | `rg_rerank` | `xerj rg` ranking against raw `grep`: top-1, MRR, the truth line shown, bytes, latency; no silent per-file cap when `--budget` is raised; `-g '!subdir/**'`; logs, dictionaries and comments demoted; Markdown vaults | 2 |
| C3 | `coding_ast` | the four AST bugs, `xerj def` sibling dump, `xerj refs` precision, production and test sections of long files with file-extent cues, filename boost, noise demotion | 2 |
| C4 | `multiturn_abstention` | 10 conversational follow-ups and 6 real questions through the npm hook, the Rust hook, `xerj prefetch` and `xerj prefetch --memory`: abstention, recall, ms, bytes, session de-duplication; the static fairness check | 1, 2, 4 |
| C5 | `corp_brain` | superseding policy ranks first, Markdown tables and decision blocks kept, absent policies abstain without third-party JSONL noise | 2, 3 |
| C6 | `second_brain` | `pathcite@1` precision, `/overview` embedder and paths, `ego?path=`, a `supersedes` detector, 1-hop links in `xerj_search` and `xerj prefetch` | 3 |
| C7 | `memory_mcp` | contradiction ranking with `recency_weight`, 0-byte abstention calibrated for `(1+cos)/2`, cross-note recall, delete sync, `xerj init --hooks --mode prefetch,memory` from subdirectories, `xerj memory recall/list/forget`, MCP `tools/list` bytes | 4 |
| C8 | `progressive_autoindex` | a brand-new unindexed repo or vault: time to the first useful answer with no upfront setup, convergence over Q1-Q15, no regression below the Q1 disk scan, no filter bubble on a topic shift, no raw prompt text on disk | 5 |

---

## 4. Iterations and their exit gates

The gates below were targets set before the work. Whether each one was met is
in the outcomes document, re-measured on the release build.

### Iteration 0: baseline and framework
- `scripts/bench/neon-suite/` (`run.py`, `fixtures.py`, `cats/`, `compare.py`, `README.md`).
- Exit: `iter0-baseline` runs cleanly on the `rc106-candidate3` binary, no crashes, `xerj_query_cache_hits == 0`, known failures reproduce deterministically.

### Iteration 1: cold latency, payload, fairness clean-up
- Batch candidate hydration in `run_knn_hnsw`, `run_knn_sq8_codes_scan` and the binary16 rescore (`get_documents_uncounted`).
- Emit a 1-based start line in the engine's `_passage` output and stop fetching whole `body` fields in `hybrid.rs`.
- One literal walk and one `GET /_xerj_vectors` per `xerj prefetch`.
- No HNSW graph kept for fields that require exact passage vectors; an invalid `index.xerj_embedding_backend` answers 400, not 500.
- Remove the benchmark-shaped prompt parser from `hook.cjs` and the benchmark words from the `memory_prefetch.rs` stop list.
- Exit (C1, C4 fairness): hydration at k=60 at least 3× faster on the throwaway node; semantic-leg payload cut by at least 80%; one literal walk and one vector read per prefetch; fairness check passes; `cargo test -p xerj-engine -p xerj-mcp` green.

### Iteration 2: `xerj rg` ranking, AST bugs, long files, noise and multi-turn
- `tinygrep.rs`: per-file cap scales with `--budget`, `-g '!subdir/**'` fixed, comments, strings, logs and word lists below definitions and headings, proximity and rarity ranking, `path_class` adapted to code vs Markdown.
- The four AST bugs (`xccode/passage.rs`, `compact.rs`, `def.rs`, `tiny.rs`); no noisy sibling outline in `xerj def`; a tighter `def` classifier in `xerj refs`.
- `deepen.rs`: the best production section and the best test section of a chunked file, with `lines X-Y of N`.
- Exact filename-stem boost; raw logs, dictionaries and third-party JSONL demoted unless named.
- Abstain on conversational and low-confidence prompts, de-duplicate per session (`hook.cjs`, `search_hints.rs`, `search_cli.rs`).
- Exit (C2, C3, C4): `xerj rg` beats raw `grep` on top-1 and bytes; 4/4 AST bugs pass; filename queries top-1; at least 90% abstention on follow-ups with 100% recall on real questions.

### Iteration 3: second brain and company-knowledge freshness
- `pathcite.rs`: resolve `../` relative paths; no bare root-filename matches.
- `/_graph/{brain}/overview` (and the console API) report the brain's real embedder and readable paths.
- `ego?path=<relative_path>` aggregates every section of a file.
- Built-in `supersedes` / `deprecated` detection for Markdown; table headers and decision blocks kept in `deepen.rs`.
- Bounded 1-hop links (`mdlink`, `wikilink`, `pathcite`, `supersedes`, active `valid_at` only) in `xerj_search` and `xerj prefetch`.
- Exit (C5, C6): 0 false `pathcite` edges on the traps; `/overview` names the neural embedder on auto-neural nodes; `ego?path=` returns a file's outbound links in one call; the superseding document surfaces on turn 1.

### Iteration 4: memory, Rust hooks, lean MCP, Query-1 CLI
- Default `recency_weight`, calibrated `min_score` and session de-duplication in `xerj prefetch --memory` and `/_memory/{ns}/_recall`; `POST /_memory/{ns}` upsert answers 200 with `created: false`.
- `--mode prefetch,memory`, subdirectory `cwd` matching and configurable memory paths in the Rust `xerj init --hooks`.
- `xerj memory recall | list | forget` and `--valid-to`.
- A lean MCP tool profile; regenerate the published schemas (`scripts/mcp-schema-check.sh --write`).
- The three Query-1 CLI bugs (`FactsClient::preflight()` 400 handling, `xerj sources --types` status, a warning on the Postgres `--facts-namespace` no-op).
- Exit (C7, C4 memory): the newer of two contradicting notes ranks first; unrelated prompts inject 0 bytes; hooks work from subdirectories; the schema check passes.

### Iteration 5: query-driven progressive autoindex
- Stage 0: no blocking wait on a cold folder; the first query is answered from a disk scan (`tinygrep` / `floor::reply`), with binary file names surfaced.
- Stages 1-3 (hot-set micro-indexing, frontier, background drain, live refresh on edits) and partial-index correctness (global document frequency, coverage-gated hybrid fusion, bounded and decaying learning, no raw prompt text on disk).
- Exit (C8): the first query on a brand-new folder answers usefully in under 100 ms; monotonic convergence with no regression below the Q1 scan; no filter bubble on a topic shift; no raw prompt text persisted.
- Shipped in rc.107: stage 0. Stages 1-3 are not in this release.

### Iteration 6: end-to-end verification, gates, release post
- A full cold run (`run.py --label iter6-final`) and `compare.py` against `iter0-baseline`.
- `cargo fmt --all --check`, scoped release builds, `cargo test` for touched crates, `scripts/mcp-schema-check.sh`, `python3 .github/scripts/workflow-timeout-guard.py`, ES-YAML at 0 failed.
- Re-run the paired agent-harness comparison against the new binary, with transcripts kept. This was not done on the branch; the release campaign's agent A/B runs cover it.
- A release post with reproducible commands and the losing rows left in: [rc107-neon-release-blog.md](./rc107-neon-release-blog.md).

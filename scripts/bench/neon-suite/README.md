# scripts/bench/neon-suite — Cold All-Use-Cases Iteration Validation Suite

Deterministic, zero-dependency Python harness validating every iteration of the
`neon-all-usecases` roadmap (`docs/research/neon-all-usecases-roadmap.md` on the `rc107-neon` branch) across
all 8 categories:

1. `cold_latency` — Throwaway 2,500-vector HNSW `k=5/20/60` hydration scaling (`/_cat/ann` verified) + optional live read-only `XERJ_TRACE_STAGES=1` payload & duplicate-work audit.
2. `rg_rerank` — `xerj rg --no-index` smart default reranking vs raw `grep -rn`, large-budget per-file truncation check, `-g '!sub/**'` glob check, log/word-list demotion, and Markdown vault ranking.
3. `coding_ast` — All 4 live-confirmed AST bugs (`symbol_passage` on `code@<start>`, compact `xerj_def` attribute line-shift, MCP `lang: "rs"`, `xerj def --brief --kind`), `xerj def` sibling outline noise, long-file prod+test `deepen` + extent cues, and noise-sponge demotion.
4. `multiturn_abstention` — 10 conversational follow-ups vs 6 real search queries + static fairness guard (zero benchmark regexes/stopwords in product code).
5. `corp_brain` — Superseding policy (`policy-v2` > `policy-v1`) + Markdown table preservation, exact filename/stem queries, canonical July 8 finding vs older July 1 mirage, and raw JSONL noise suppression.
6. `second_brain` — Auto-neural `/overview` `embedder` accuracy & readable hub paths, `pathcite@1` precision (`../README.md` + external bare `AGENTS.md`), file-level `ego?path=`, built-in `supersedes` edge detection, and Turn-1 1-hop link expansion in `xerj prefetch`.
7. `memory_mcp` — Ephemeral neural node: 15-note contradiction ranking (`v2 > v1`), unrelated neural-hybrid `0 B` abstention, cross-note recall, upsert HTTP 200/`created: false`, native Rust `xerj init --hooks --mode prefetch,memory`, `xerj memory recall`, MCP `--profile core` schema size, and public-tree Query-1 CLI ergonomics.
8. `progressive_autoindex` — Zero-upfront-indexing Query 1 latency (<150 ms) on a brand-new unindexed repo, Q1–Q8 convergence stream, topic shift at Q6 (no filter bubble), and zero raw-prompt persistence on disk.

## Fairness & Cold-Execution Invariants

- Every throwaway node binds a free private loopback port (`29710+`, or the `--ports LO-HI` range; never `:9200`), uses a temp data dir cleaned up on exit, and runs with `XERJ_DISABLE_QUERY_CACHE=1`, `XERJ_DISABLE_FEEDBACK=true`, and `XERJ_NO_AUTOSTART=1`.
- Each node verifies `xerj_query_cache_hits == 0` via `/v1/metrics`.
- Zero sealed evaluation sets are read or touched.

## Quick Commands

```bash
# Run every category against a binary (the binary path is the --bin argument):
python3 scripts/bench/neon-suite/run.py \
  --bin <path-to>/xerj \
  --label iter0-baseline

# On a host where no model may load, keep every node lexical and pin the ports:
python3 scripts/bench/neon-suite/run.py \
  --bin <path-to>/xerj --label laptop-lexical \
  --embed-mode lexical --ports 29810-29899

# Run a single category while iterating:
python3 scripts/bench/neon-suite/run.py \
  --bin engine/target/release/xerj \
  --label iter1-check \
  --cats cold_latency

# Compare two iterations (exits 1 if any previously passing check regressed):
python3 scripts/bench/neon-suite/compare.py \
  --baseline scripts/bench/neon-suite/results/iter0-baseline.json \
  --candidate scripts/bench/neon-suite/results/iter1-speed.json
```

# XERJ Release Scorecard — v1.0.0-rc.107

- **Release:** `v1.0.0-rc.107` (commit `985aa58db`)
- **Generated (UTC):** `2026-12-13T18:48:32Z`
- **Generator:** `scripts/release/gen_scorecard.py` (`release-scorecard-v1`)
- **Honesty contract:** Every measured value traces to a repository-visible artifact; any missing artifact or field is explicitly reported as unmeasured; losses are preserved verbatim.

## 1. Agent Retrieval: XERJ vs `grep`/`rg` (AgentQuery-Bench `#1787`)

Source: [`benchmarks/agentquery-bench/harness/xerj-rc108-run/results.json`](../benchmarks/agentquery-bench/harness/xerj-rc108-run/results.json)

| Metric | XERJ (Arm A) | grep/rg (Arm B) | Notes / Source |
|---|---:|---:|---|
| Hit accuracy | 17/18 (94.44%) | 18/18 (100.0%) | XERJ 0W / 17T / 1L |
| Total estimated tokens (`bytes / 4`) | 2403 | 21132 | +88.63% saved (13W / 1T / 4L) |
| Command calls / turns | 18 | 22 | baseline tool: `grep` |
| Wall latency p50 / p95 (ms) | 147.05 / 396.72 | 9.81 / 22.25 | XERJ 0W / 0T / 18L |

Preserved XERJ task-level losses on accuracy or tokens (4 task(s)):
- `def-resolved-prefix` (`definition`): acc_winner=`tie`, tok_winner=`grep` (XERJ 79 tok vs grep 73 tok)
- `search-qrels-empty-error` (`search`): acc_winner=`tie`, tok_winner=`grep` (XERJ 233 tok vs grep 19 tok)
- `search-already-indexed-msg` (`search`): acc_winner=`tie`, tok_winner=`grep` (XERJ 326 tok vs grep 42 tok)
- `neg-absent-config-key` (`negative`): acc_winner=`grep`, tok_winner=`grep` (XERJ 75 tok vs grep 0 tok)

## 2. End-to-End Coding Agent Study: XERJ vs Ripgrep (Citrus Code)

Source: [`benchmarks/agentquery-bench/citrus-code-2026-11-24/runs.jsonl`](../benchmarks/agentquery-bench/citrus-code-2026-11-24/runs.jsonl)

| Arm | Content accuracy | Median total tokens | Total turns | Median wall (s) |
|---|---:|---:|---:|---:|
| `baseline` | 54/54 (100.0%) | 10334 | 186 | 7.41 |
| `free_choice` | 54/54 (100.0%) | 9642 | 184 | 8.69 |
| `guided` | 53/54 (98.15%) | 6398 | 158 | 7.04 |

- Matched-pair token change vs ripgrep baseline: **guided -27.82%**, **free choice -15.93%**.

## 3. Full-Store LLM Baseline vs Retrieval

Source: [`benchmarks/query-1-2026-11/results/2026-11-06/latency.json`](../benchmarks/query-1-2026-11/results/2026-11-06/latency.json)

| Arm | Input tokens (p50) | Latency p50 (ms) | Notes |
|---|---:|---:|---|
| Full-store LLM baseline (Opus 5.5, 1 q/call) | 172870.0 | 3310.7 (API 2273.5) | whole store pasted per question |
| BM25 top-10 + Opus 5.5 RAG | 4424.0 | 2736.7 (API 1648.0) | 39.08× fewer input tokens vs full-store |
| XERJ BM25 `_search` retrieval only (5,000 records) | — | 0.81 (p95 0.993) | returns records, no LLM generation |

## 4. Retrieval Quality & Rerank Cost (BEIR)

| Dataset | Queries | BM25 nDCG@10 | Rerank nDCG@10 | W / T / L | Rerank cost (USD) | Wall p50 / p95 (s) | Raw ECE | Source |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| `scifact` | 300 | 0.6572 | 0.741 | 82/188/30 | $0.4027 | 1.49 / 1.6 | 0.1023 | [`benchmarks/beir-hybrid/results/2026-09-20-rerank-full/scifact-full-run.json`](../benchmarks/beir-hybrid/results/2026-09-20-rerank-full/scifact-full-run.json) |
| `nfcorpus` | 323 | 0.3016 | 0.3312 | 118/131/74 | $0.32 | 1.48 / 1.58 | 0.1332 | [`benchmarks/beir-hybrid/results/2026-09-20-rerank-full/nfcorpus-full-run.json`](../benchmarks/beir-hybrid/results/2026-09-20-rerank-full/nfcorpus-full-run.json) |
| `fiqa` | 648 | 0.2382 | 0.3638 | 249/342/57 | $0.6375 | 1.23 / 1.39 | 0.3109 | [`benchmarks/beir-hybrid/results/2026-09-20-rerank-full-fiqa/fiqa-full-run.json`](../benchmarks/beir-hybrid/results/2026-09-20-rerank-full-fiqa/fiqa-full-run.json) |

## 5. Decision Calibration Gate (FiQA Pair-Level)

Source: [`benchmarks/decisions-calibration/results/2026-09-30-pairlevel-fiqa/gate.json`](../benchmarks/decisions-calibration/results/2026-09-30-pairlevel-fiqa/gate.json)

| Metric | Value |
|---|---:|
| Total pairs | 19440 |
| Raw held-out ECE (query split) | 0.2872 |
| Isotonic held-out ECE (query split) | 0.0088 |
| Gate threshold | <= 0.1 |
| Meets gate | True |

## 6. Multi-Harness Compatibility & Wire Token Efficiency

Source: [`scripts/bench/harness-eval/results/release-16harness-10uc-matrix.json`](../scripts/bench/harness-eval/results/release-16harness-10uc-matrix.json)

| Metric | Value |
|---|---:|
| Harnesses tested | 16 |
| All passed | True |
| Raw JSON tokens (`o200k_base`) | 5785 |
| CLI prose tokens (`o200k_base`) | 1041 |
| LeanT (formerly LEANE) default tokens (`o200k_base`) | 686 |
| LeanT (formerly LEANE) savings vs raw JSON | 88.1% |
| LeanT (formerly LEANE) savings vs CLI prose | 34.1% |

## 7. Engine Speed & Footprint vs Elasticsearch 8.13.4

Source: [`demo/playbooks/SCORECARD.md`](../demo/playbooks/SCORECARD.md)

| Metric | XERJ | Elasticsearch 8.13.4 |
|---|---:|---:|
| Scorecard summary (W / T / L / N/A) | 55W / 26T / 4L / 3 N/A | — |
| Ingest 100k × c1 (docs/s) | 191,286 | 111,073 |
| kNN k=10 (p50 ms) | 1.76 | 2.08 |
| kNN recall@10 | 100.0% | 100.0% |
| Index on-disk size | 176.2 MB | 283.0 MB |

Documented engine losses (4 cell(s), preserved verbatim):
- `mixed match_all (p99 ms, under write) [iso-load open-loop 40,000/s: XERJ ach 39,626/s, ES ach 39,688/s]`: XERJ `13.57` vs ES `3.45` (`0.25×`, `LOSE`)
- `mixed bool (p99 ms, under write) [iso-load open-loop 40,000/s: XERJ ach 39,626/s, ES ach 39,688/s]`: XERJ `13.45` vs ES `6.76` (`0.50×`, `LOSE`)
- `mixed range (p99 ms, under write) [iso-load open-loop 40,000/s: XERJ ach 39,626/s, ES ach 39,688/s]`: XERJ `10.27` vs ES `3.68` (`0.36×`, `LOSE`)
- `mixed terms (p99 ms, under write) [iso-load open-loop 40,000/s: XERJ ach 39,626/s, ES ach 39,688/s]`: XERJ `10.74` vs ES `3.57` (`0.33×`, `LOSE`)

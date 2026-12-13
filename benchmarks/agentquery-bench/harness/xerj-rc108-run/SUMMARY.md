# AgentQuery-Bench Summary

- **Binary:** `xerj v1.0.0-rc.107`
- **Repo:** `/tmp/wt-w1-bench-card-sign/engine/crates/xerj-autoindex`
- **Prefix:** `aq108` (autoindexed: true, index wall: 39596.62 ms)
- **Task source:** `file:benchmarks/agentquery-bench/harness/tasks.json` (18 tasks, k=5)
- **Token estimator:** `bytes / 4`
- **Baseline tool:** `grep`
- **Generated (UTC):** `2026-12-13T18:47:58Z`

## Arm comparison

| Metric | Arm A (XERJ) | Arm B (grep/rg) | Delta / Notes |
|---|---:|---:|---|
| Hit accuracy | 17/18 (94.4%) | 18/18 (100.0%) | XERJ 0W / 17T / 1L |
| Payload bytes (total) | 9630 | 84558 | mean 535.0 vs 4697.7 |
| Estimated tokens (`bytes / 4`) | 2403 | 21132 | +88.6% saved (XERJ 13W / 1T / 4L) |
| Command calls / turns | 18 (mean 1.00) | 22 (mean 1.22) | — |
| Wall latency p50 / p95 (ms) | 147.05 / 396.72 | 9.81 / 22.25 | XERJ 0W / 0T / 18L |

## Breakdown by task kind

| Kind | Tasks | XERJ acc | grep/rg acc | XERJ tokens | grep/rg tokens | XERJ p50 ms | grep/rg p50 ms |
|---|---:|---:|---:|---:|---:|---:|---:|
| `definition` | 6 | 6/6 | 6/6 | 550 | 3716 | 121.55 | 8.44 |
| `reference` | 4 | 4/4 | 4/4 | 233 | 3715 | 229.60 | 9.81 |
| `search` | 6 | 6/6 | 6/6 | 1545 | 13701 | 143.39 | 13.45 |
| `negative` | 2 | 1/2 | 2/2 | 75 | 0 | 131.04 | 6.33 |

## Per-task results (losses preserved)

| Task | Kind | XERJ acc | grep acc | XERJ tok | grep tok | XERJ ms | grep ms | Calls (X/G) | Winner (acc / tok / ms) |
|---|---|:-:|:-:|---:|---:|---:|---:|:-:|---|
| `def-bulk-admission` | `definition` | PASS | PASS | 46 | 326 | 396.72 | 13.37 | 1/1 | tie / xerj / grep |
| `def-vectors-mode` | `definition` | PASS | PASS | 100 | 110 | 206.68 | 8.44 | 1/1 | tie / xerj / grep |
| `def-query-metrics` | `definition` | PASS | PASS | 79 | 113 | 117.26 | 8.14 | 1/1 | tie / xerj / grep |
| `def-resolved-prefix` | `definition` | PASS | PASS | 79 | 73 | 113.27 | 9.77 | 1/1 | tie / grep / grep |
| `def-staleness-hint` | `definition` | PASS | PASS | 112 | 454 | 121.55 | 12.12 | 1/1 | tie / xerj / grep |
| `def-ignore-options` | `definition` | PASS | PASS | 134 | 2640 | 147.05 | 8.27 | 1/1 | tie / xerj / grep |
| `ref-staleness-hint` | `reference` | PASS | PASS | 44 | 454 | 229.60 | 11.99 | 1/1 | tie / xerj / grep |
| `ref-ignore-options` | `reference` | PASS | PASS | 56 | 2640 | 288.56 | 8.24 | 1/1 | tie / xerj / grep |
| `ref-vectors-mode` | `reference` | PASS | PASS | 61 | 110 | 215.42 | 12.51 | 1/1 | tie / xerj / grep |
| `ref-resolve-prefix` | `reference` | PASS | PASS | 72 | 511 | 241.14 | 9.81 | 1/1 | tie / xerj / grep |
| `search-qrels-empty-error` | `search` | PASS | PASS | 233 | 19 | 322.48 | 7.16 | 1/1 | tie / grep / grep |
| `search-already-indexed-msg` | `search` | PASS | PASS | 326 | 42 | 223.53 | 10.09 | 1/1 | tie / grep / grep |
| `search-flood-stage-check` | `search` | PASS | PASS | 326 | 1239 | 124.26 | 22.25 | 1/2 | tie / xerj / grep |
| `search-transient-refresh-finalize-gate` | `search` | PASS | PASS | 189 | 1189 | 166.97 | 15.03 | 1/2 | tie / xerj / grep |
| `search-declaration-preview-chars` | `search` | PASS | PASS | 185 | 9138 | 107.22 | 18.81 | 1/2 | tie / xerj / grep |
| `search-deterministic-pack-merge` | `search` | PASS | PASS | 286 | 2074 | 143.39 | 13.45 | 1/2 | tie / xerj / grep |
| `neg-absent-symbol` | `negative` | PASS | PASS | 0 | 0 | 131.04 | 6.33 | 1/1 | tie / tie / grep |
| `neg-absent-config-key` | `negative` | MISS | PASS | 75 | 0 | 132.37 | 9.36 | 1/1 | grep / grep / grep |

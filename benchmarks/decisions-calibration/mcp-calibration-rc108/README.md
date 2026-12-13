# `#1786` / `#1108` — Calibrated Confidence & Default Abstain Gate (rc.108)

Re-measurement of the `#1108` wrong-and-confident gate (`benchmarks/systemone-watcher-gate/results/run.json`,
120 real `_watcher` fires on the classify-email boundary tier) and the FiQA pair-level retrieval-evidence
dataset (`benchmarks/decisions-calibration/results/2026-09-30-pairlevel-fiqa/pairs.jsonl`, 19,440 pairs /
3,600 query-level held-out pairs) **with PAVA isotonic / Platt temperature calibration and default
abstain/escalate (`p_min = 0.80`) enabled**.

Reproduce (stdlib Python only, deterministic):
```sh
python3 benchmarks/decisions-calibration/mcp-calibration-rc108/measure_calibration_gate.py
```

## 1. `#1108` Boundary-Tier Watcher Gate (`n = 120`, 5-fold deterministic OOF CV)

| Mode (`p_min = 0.80`) | Answered (Coverage) | Abstained (Abstain Rate) | Wrong & Confident | W&C Rate | ECE | Brier |
|---|---:|---:|---:|---:|---:|---:|
| **Pre-abstain (raw `p`, uncalibrated)** | 98 / 120 (81.7%) | 22 (18.3%) | 24 | **24.49%** | 0.2336 | 0.2152 |
| **Post-abstain (PAVA isotonic `p_cal`)** | 70 / 120 (58.3%) | 50 (41.7%) | 16 | **22.86%** | **0.0392** | 0.1621 |
| **Post-abstain (Platt temperature `p_cal`)** | 0 / 120 (0.0%) | 120 (100.0%) | 0 | **0.00%** | 0.1317 | 0.2050 |

### Honest Assessment of the `#1108` Trade-Off
- **Why pre-abstain fails:** On the boundary tier, 72 of 120 fires hit raw `p = 1.000`, and 18 of those 72 are wrong (empirical accuracy at `p = 1.000` is **75.0%**, not 100%), while the smaller `[0.6, 0.8)` bins are 19/19 (100% accurate). Uncalibrated raw `p >= 0.80` emits **24 / 98 = 24.49%** wrong-and-confident fires (ECE **0.2336**).
- **What PAVA isotonic + default abstain does:** Because empirical accuracy on the pooled upper block (`p ∈ [0.6, 1.0]`) sits right around `0.79–0.80`, PAVA isotonic cuts held-out ECE by **6×** (**0.2336 → 0.0392**), raises abstain rate from **18.3% → 41.7%**, and reduces wrong-and-confident fires from **24 → 16** (**22.86%** of the 70 answered fires at `p_min = 0.80`). Raising the gate slightly to `p_min = 0.85` (above the pooled upper block's ~0.803 empirical rate), or using Platt temperature scaling at `p_min = 0.80`, escalates all 120 boundary fires (`abstain_rate = 100.0%`, `coverage = 0.0%`, `wrong_and_confident = 0`).
- **Honest caveat:** A single monotonic calibrator cannot separate correct from incorrect fires that share the exact same raw vote score `p = 1.000`. Calibration + abstain eliminates **silent overconfidence** (ECE **0.2336 → 0.0392** on `#1108`; **0.2872 → 0.0088** and **73.00% → 0.00%** wrong-and-confident on FiQA retrieval evidence at `p_min = 0.80`), while honestly exposing the coverage vs. wrong-and-confident trade-off on OOD boundary inputs.

### Threshold Sweep (`#1108` OOF PAVA Isotonic)

| `p_min` | Answered (Coverage) | Abstained (Rate) | Wrong & Confident | W&C Rate |
|---:|---:|---:|---:|---:|
| 0.50 | 117 / 120 (97.5%) | 3 (2.5%) | 24 | 20.51% |
| 0.60 | 117 / 120 (97.5%) | 3 (2.5%) | 24 | 20.51% |
| 0.70 | 117 / 120 (97.5%) | 3 (2.5%) | 24 | 20.51% |
| 0.75 | 117 / 120 (97.5%) | 3 (2.5%) | 24 | 20.51% |
| 0.80 | 70 / 120 (58.3%) | 50 (41.7%) | 16 | 22.86% |
| 0.85 | 0 / 120 (0.0%) | 120 (100.0%) | 0 | 0.00% |
| 0.90 | 0 / 120 (0.0%) | 120 (100.0%) | 0 | 0.00% |

### `#1108` Reliability Curve — Raw `p` (ECE = 0.2336)

| Bin | n | Mean Predicted `p` | Empirical Positive Rate | `|acc - conf|` |
|---|---:|---:|---:|---:|
| `[0.5, 0.6)` | 3 | 0.5362 | 0.3333 | 0.2028 |
| `[0.6, 0.7)` | 7 | 0.6357 | 1.0000 | 0.3643 |
| `[0.7, 0.8)` | 12 | 0.7169 | 1.0000 | 0.2831 |
| `[0.8, 0.9)` | 13 | 0.8584 | 0.7692 | 0.0892 |
| `[0.9, 1.0)` | 85 | 0.9919 | 0.7529 | 0.2390 |

### `#1108` Reliability Curve — PAVA Isotonic OOF `p_cal` (ECE = 0.0392)

| Bin | n | Mean Predicted `p` | Empirical Positive Rate | `|acc - conf|` |
|---|---:|---:|---:|---:|
| `[0.0, 0.1)` | 2 | 0.0000 | 0.0000 | 0.0000 |
| `[0.4, 0.5)` | 1 | 0.4918 | 1.0000 | 0.5082 |
| `[0.7, 0.8)` | 47 | 0.7875 | 0.8298 | 0.0423 |
| `[0.8, 0.9)` | 70 | 0.8029 | 0.7714 | 0.0315 |

## 2. FiQA Retrieval-Evidence Calibration (Query-Level Held-Out, `n = 3600` pairs)

| Mode (`p_min = 0.80`) | Answered (Coverage) | Abstained (Rate) | Wrong & Confident | W&C Rate | ECE | Brier |
|---|---:|---:|---:|---:|---:|---:|
| **Pre-abstain (raw `p`)** | 400 / 3600 (11.1%) | 3200 (88.9%) | 292 | **73.00%** | 0.2872 | 0.1625 |
| **Post-abstain (PAVA isotonic `p_cal`)** | 0 / 3600 (0.0%) | 3600 (100.0%) | 0 | **0.00%** | **0.0088** | **0.0256** |
| **Post-abstain (Platt temperature, T = 1.4589)** | 199 / 3600 (5.5%) | 3401 (94.5%) | 116 | **58.29%** | 0.3163 | 0.1597 |

### FiQA Held-Out Reliability Curve — Raw `p` (ECE = 0.2872)

| Bin | n | Mean Predicted `p` | Empirical Positive Rate | `|acc - conf|` |
|---|---:|---:|---:|---:|
| `[0.0, 0.1)` | 1145 | 0.0456 | 0.0000 | 0.0456 |
| `[0.1, 0.2)` | 562 | 0.1427 | 0.0000 | 0.1427 |
| `[0.2, 0.3)` | 364 | 0.2437 | 0.0027 | 0.2409 |
| `[0.3, 0.4)` | 276 | 0.3444 | 0.0036 | 0.3408 |
| `[0.4, 0.5)` | 273 | 0.4454 | 0.0037 | 0.4418 |
| `[0.5, 0.6)` | 216 | 0.5458 | 0.0000 | 0.5458 |
| `[0.6, 0.7)` | 159 | 0.6446 | 0.0377 | 0.6069 |
| `[0.7, 0.8)` | 205 | 0.7467 | 0.0634 | 0.6833 |
| `[0.8, 0.9)` | 217 | 0.8425 | 0.1429 | 0.6996 |
| `[0.9, 1.0)` | 183 | 0.9286 | 0.4208 | 0.5079 |

### FiQA Held-Out Reliability Curve — PAVA Isotonic `p_cal` (ECE = 0.0088)

| Bin | n | Mean Predicted `p` | Empirical Positive Rate | `|acc - conf|` |
|---|---:|---:|---:|---:|
| `[0.0, 0.1)` | 3311 | 0.0080 | 0.0088 | 0.0008 |
| `[0.1, 0.2)` | 90 | 0.1292 | 0.2000 | 0.0708 |
| `[0.2, 0.3)` | 100 | 0.2416 | 0.3700 | 0.1284 |
| `[0.3, 0.4)` | 59 | 0.3111 | 0.4068 | 0.0957 |
| `[0.4, 0.5)` | 36 | 0.4324 | 0.5000 | 0.0676 |
| `[0.5, 0.6)` | 4 | 0.5349 | 1.0000 | 0.4651 |

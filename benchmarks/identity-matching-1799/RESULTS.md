# Cross-Source Fuzzy Identity Matching Evaluation (`#1799`)

Reproducible harness: [`eval.py`](./eval.py) over [`dataset.jsonl`](./dataset.jsonl) and [`labels.json`](./labels.json).

## Command

```bash
python3 benchmarks/identity-matching-1799/eval.py engine/target/debug/xerj
```

- **Dataset:** `48` multi-platform profiles (GitHub, YouTube, Reddit, X/Twitter), `22` positive cross-platform pairs, `16` explicit hard-negative lookalike pairs.

## Threshold Sweep Results

| Threshold | Edge Precision | Edge Recall | Edge F1 | Cluster Precision | Cluster Recall | Cluster F1 | Hard-Neg FP | False-Merge Rate | Blocked Merges |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 0.50 | 0.8750 | 0.9545 | 0.9130 | 0.8800 | 1.0000 | 0.9362 | 3 | 0.002712 | 0 |
| 0.60 | 1.0000 | 0.9545 | 0.9767 | 1.0000 | 1.0000 | 1.0000 | 0 | 0.000000 | 0 |
| 0.65 | 1.0000 | 0.9545 | 0.9767 | 1.0000 | 1.0000 | 1.0000 | 0 | 0.000000 | 0 |
| **0.70 (default)** | **1.0000** | **0.9545** | **0.9767** | **1.0000** | **1.0000** | **1.0000** | **0** | **0.000000** | **0** |
| 0.75 | 1.0000 | 0.8636 | 0.9268 | 1.0000 | 0.9091 | 0.9524 | 0 | 0.000000 | 0 |
| 0.80 | 1.0000 | 0.5909 | 0.7429 | 1.0000 | 0.6364 | 0.7778 | 0 | 0.000000 | 0 |
| 0.85 | 1.0000 | 0.5455 | 0.7059 | 1.0000 | 0.5909 | 0.7429 | 0 | 0.000000 | 0 |

At default threshold `0.70`:
- **Missed cluster pairs:** `[]` (0)
- **False cluster pairs:** `[]` (0)

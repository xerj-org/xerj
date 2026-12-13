# `#1800` — Zero-Setup `xerj ask <source> "<question>"` Time-to-First-Answer (TTFA)

Real end-to-end TTFA measurements taken against a local `--insecure` XERJ node (`XERJ_AUTO_NEURAL=0`)
using the built `xerj` binary on throwaway data and state directories.

Reproduce:
```sh
python3 benchmarks/ask-ttfa-1800/measure_ttfa.py --bin /path/to/xerj
```

## Measured TTFA Across Source Types

| Source | Detected `source_kind` | Cold TTFA (index + search) | Warm TTFA (cached index) | Notes |
|---|---|---:|---:|---|
| Local directory (25 files) | `local-directory` | 0.58s | 0.17s | 3 hit(s) |
| Large local directory (210 files, --fast-first) | `local-directory` | 2.47s | 0.16s | partial TTFA 0.78s (`partial: true`) |
| Single .jsonl (100 GitHub issues) | `github-issues-jsonl` | 0.43s | 0.17s | 1 hit(s) |
| Single .csv (200 rows) | `single-csv` | 0.52s | 0.18s | 0 hit(s) |
| Git repo URL (shallow --depth 1 clone) | `git-repo` | 0.46s | 0.18s | `pin_sha` verified (`b575cb2b3cc3`), 3 hit(s) |

## Default Abstention on Missing Evidence

- Query: `xerj ask <folder> "nonexistent_quantum_flux_token_xyz" --json`
- Observed: `exit = 0`, `hits = 0`, `abstain = True`, `escalate = True`, `abstain_reason = "no matching evidence found in indexed source"`, wall `0.17s`.

Raw machine-readable timings: [`results.json`](./results.json).

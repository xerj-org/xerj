# Autoindex Release Performance Gate — Smoke Tier Baseline (`#2433`, `#2427`)

Reproducible command:

```bash
XERJ_AUTO_NEURAL=0 bash scripts/perf/autoindex_release_gate.sh \
  --bin engine/target/release/xerj \
  --tier smoke \
  --port 19400
```

- **Binary:** release `xerj v1.0.0-rc.107` (branch `rc108-w2-memcap-perf-2427`, `XERJ_AUTO_NEURAL=0`, Linux `aarch64`)
- **Corpus:** `200 MB` deterministic synthetic corpus (`seed=2421`, `8,772` files, `209,720,901` bytes across code, csv, deep_paths, flight_json, html, jsonl, logs, markdown, multi_json, tiny)
- **Memory cap:** `XERJ_MAX_PROCESS_MEMORY_MB=2048`

## 1. `#2427` Multi-Index Hard Memory Cap Regression Results (`memcap_many_indices_2427`)

| Run | Indices | Docs | Configured Cap | Watermark | Peak RSS | Peak Memtable | Drops | 429 Retries | Breaker Tripped | Elapsed | Result |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---|---:|---|
| CI (`memcap_2427_ci`) | 420 | 8,400 | 384 MB | 364 MB | **223 MB** | 8 MB | 4 | 295 | `false` | 4.98 s | **PASS** |
| Full-scale (`--ignored`, `ulimit -n 65536`) | 420 | 105,000 | 1,024 MB | 972 MB | **900 MB** | 227 MB | 365 | 0 | `false` | 40.05 s | **PASS** |

## 2. `#2433` Live `autoindex_release_gate.sh --tier smoke` Output (Raw, Honest Baseline)

### autoindex release gate: FAIL (xerj v1.0.0-rc.107, tier smoke)

| check | value | budget | result | note |
|---|---|---|---|---|
| autoindex completes (no OOM/abort/EAGAIN/timeout) | NO | exit 0/3, node alive | **FAIL** | exit 1 (2,321 CSV records refused: total fields limit [500] exceeded at 521 fields on `tables/*.csv`) |
| autoindex throughput (MB/s) | 1.74 | >= 1.5 | **FAIL** | 195 of 200 MB indexed in 112.5 s (failed due to exit 1) |
| node peak RSS (MB), cap 2048 | 2356 | <= 2048 | **FAIL** | `XERJ_MAX_PROCESS_MEMORY_MB=2048`; anon peak 2242 MB, file peak 32 MB; over cap 12/1179 samples (anon 8) |
| client peak RSS (MB) | 619 | <= 768 | pass | peak threads 80 |
| state dir / source | 0.031 | <= 1.2 | pass | 6 MB state |
| index + state on disk (MB) | 621 | <= 250 | **FAIL** | 3.10x source |
| indices per prefix | 33 | <= 40 | pass | 824,122 docs |
| uncached search p95 (ms) | 100.2 | <= 1000 | pass | cli 82.8 / raw 107.2 / mcp 58.7 |
| uncached search max (ms) | 277.0 | <= 2000 | pass | n=60, errors=0 |
| queries with hits (%) | 100.0 | >= 90 | pass | |
| search errors | 0 | 0 | pass | |
| circuit-breaker trips | 7 | <= 0 | **FAIL** | |
| bulk retries / 429s | 13 | <= 20 | pass | |
| node restart (s) | 0.75 | <= 60 | pass | |

### Actionable Findings Caught by the Gate
1. **500-field mapping cap on `tables/*.csv`:** The synthetic CSV family routes multiple wide tables into a shared index reaching 521 fields, causing HTTP 400 refusals and exit `1`.
2. **Short transient RSS overshoot (12/1179 samples, +308 MB over 2048 MB):** Concurrent bulk + flush on large CSV/JSONL files caused 7 circuit-breaker trips and a brief spike to 2,356 MB.
3. **On-disk ratio (`3.10x` vs `1.25x` budget):** 614 MB index + 6 MB state for 200 MB synthetic input (824,122 docs across 33 indices).

Workflow template ready for activation (copy to `.github/workflows/perf-release-gate.yml` with `workflow`-scoped credentials): [`deploy/workflows/perf-release-gate.yml`](../../deploy/workflows/perf-release-gate.yml).

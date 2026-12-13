# Adaptive Columnar Time-Series Benchmark Results (`#3856`)

Reproducible harness: [`bench.rs`](./bench.rs) (`xerj-logs` example `columnar_logs_bench`).

## Environment & Command

```bash
CARGO_TARGET_DIR=/home/make/ai/xerj-wt-neon/engine/target \
  cargo run --release --manifest-path engine/Cargo.toml \
  -p xerj-logs --example columnar_logs_bench -- --records 250000
```

- **Workload:** 250,000 structured timestamped log records across 24 hourly partitions (`65.10 MiB` raw JSON), with 10% out-of-order / late-arriving timestamps shifted back by up to 3 hours, 8 normal services + 1 rare anomaly service (`fraud-alert-rare`, 50 hits) + 200 high-latency (`>= 2200 ms`) incident records.
- **Host:** Linux `aarch64` (release build).
- **Peak RSS (`VmHWM`):** `732.6 MiB` (across both profiles in a single process).

## Balanced Profile (Zstd)

- **Ingest + flush throughput:** `250,000 docs` in `0.62s` (**`403,546 docs/s`**)
- **Storage footprint:** `65.10 MiB` raw JSON → **`5.59 MiB`** on disk (**`11.64x`** compression ratio; 24 partitions, 24 segments, 72 blocks)

| Query | Hits | p50 | p95 | Blocks Scanned / Total | Pruned | Pruning Breakdown | Columns Decoded / Skipped |
|---|---:|---:|---:|---:|---:|---|---|
| 1. Narrow 5m window (projected) | 874 | 0.30 ms | 0.31 ms | 1 / 72 | 98.6% | time=71, minmax=0, bloom=0 | 4 / 7 |
| 2. Rare service (Bloom + proj) | 50 | 0.09 ms | 0.10 ms | 1 / 72 | 98.6% | time=0, minmax=0, bloom=71 | 3 / 8 |
| 3. Latency `>= 2200 ms` Avg (minmax) | 200 | 0.07 ms | 0.23 ms | 2 / 72 | 97.2% | time=0, minmax=70, bloom=0 | 2 / 20 |
| 4. Full-day `Terms(level)` | 250,000 | 1.49 ms | 2.07 ms | 72 / 72 | 0.0% | time=0, minmax=0, bloom=0 | 72 / 720 |
| 5. Full-day `DateHistogram(1h)` | 250,000 | 0.58 ms | 0.86 ms | 72 / 72 | 0.0% | time=0, minmax=0, bloom=0 | 72 / 720 |

## Fast Profile (LZ4)

- **Ingest + flush throughput:** `250,000 docs` in `0.87s` (**`286,361 docs/s`**)
- **Storage footprint:** `65.10 MiB` raw JSON → **`12.12 MiB`** on disk (**`5.37x`** compression ratio; 24 partitions, 24 segments, 72 blocks)

| Query | Hits | p50 | p95 | Blocks Scanned / Total | Pruned | Pruning Breakdown | Columns Decoded / Skipped |
|---|---:|---:|---:|---:|---:|---|---|
| 1. Narrow 5m window (projected) | 874 | 0.51 ms | 0.53 ms | 1 / 72 | 98.6% | time=71, minmax=0, bloom=0 | 4 / 7 |
| 2. Rare service (Bloom + proj) | 50 | 0.12 ms | 0.13 ms | 1 / 72 | 98.6% | time=0, minmax=0, bloom=71 | 3 / 8 |
| 3. Latency `>= 2200 ms` Avg (minmax) | 200 | 0.16 ms | 0.32 ms | 2 / 72 | 97.2% | time=0, minmax=70, bloom=0 | 2 / 20 |
| 4. Full-day `Terms(level)` | 250,000 | 1.51 ms | 1.87 ms | 72 / 72 | 0.0% | time=0, minmax=0, bloom=0 | 72 / 720 |
| 5. Full-day `DateHistogram(1h)` | 250,000 | 0.52 ms | 0.67 ms | 72 / 72 | 0.0% | time=0, minmax=0, bloom=0 | 72 / 720 |

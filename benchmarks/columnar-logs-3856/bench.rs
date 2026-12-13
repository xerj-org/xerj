//! Reproducible benchmark harness for `xerj-logs` adaptive columnar time-series
//! storage & query engine (Issue #3856).
//!
//! Run from repository root:
//! ```bash
//! CARGO_TARGET_DIR=/home/make/ai/xerj-wt-neon/engine/target \
//!   cargo run --release --manifest-path engine/Cargo.toml \
//!   -p xerj-logs --example columnar_logs_bench -- --records 250000
//! ```

use serde_json::Value;
use std::collections::HashMap;
use std::time::Instant;
use tempfile::TempDir;
use xerj_compress::codec::CompressionLevel;
use xerj_logs::{
    Aggregation, ColumnarLogStore, Filter, LogQuery, LogRecord, LogStoreConfig,
    PartitionGranularity, RetentionPolicy,
};

fn read_peak_rss_mib() -> Option<f64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmHWM:") {
            let kb: f64 = rest.split_whitespace().next()?.parse().ok()?;
            return Some(kb / 1024.0);
        }
    }
    None
}

fn percentile_ms(samples_us: &mut [u128], p: f64) -> f64 {
    if samples_us.is_empty() {
        return 0.0;
    }
    samples_us.sort_unstable();
    let idx = (((samples_us.len() - 1) as f64) * p).round() as usize;
    samples_us[idx] as f64 / 1000.0
}

fn generate_records(n: usize, base_secs: i64) -> Vec<LogRecord> {
    const SERVICES: [&str; 8] = [
        "api-gateway",
        "auth-svc",
        "search-router",
        "ingest-worker",
        "metrics-collector",
        "billing-core",
        "session-store",
        "edge-proxy",
    ];
    const REGIONS: [&str; 4] = ["us-east-1", "us-west-2", "eu-central-1", "ap-southeast-1"];
    const LEVELS: [&str; 10] = [
        "INFO", "INFO", "INFO", "INFO", "INFO", "INFO", "DEBUG", "DEBUG", "WARN", "ERROR",
    ];

    let mut records = Vec::with_capacity(n);
    // Spread across 24 hours (86,400 seconds)
    let span_secs = 86_400i64;
    let anomaly_start = (n * 7) / 10;
    let anomaly_end = anomaly_start + 200;

    for i in 0..n {
        // 10% out-of-order / late-arriving timestamps shifted back by up to 3 hours
        let mut ts_sec = base_secs + ((i as i64 * span_secs) / (n.max(1) as i64));
        if i % 10 == 3 {
            ts_sec -= ((i % 10_800) as i64).min(ts_sec - base_secs);
        }

        let is_rare_incident = i >= anomaly_start && i < anomaly_end;
        let service = if is_rare_incident && i % 4 == 0 {
            "fraud-alert-rare"
        } else {
            SERVICES[i % SERVICES.len()]
        };
        let level = if is_rare_incident {
            "ERROR"
        } else {
            LEVELS[i % LEVELS.len()]
        };
        let latency_ms = if is_rare_incident {
            2_200.0 + ((i % 300) as f64)
        } else {
            4.0 + ((i % 180) as f64) * 0.75
        };
        let status_code: i64 = if level == "ERROR" { 503 } else { 200 };
        let bytes_out: i64 = 512 + ((i % 8192) as i64);

        let mut fields = HashMap::with_capacity(7);
        fields.insert("service".into(), Value::String(service.into()));
        fields.insert(
            "region".into(),
            Value::String(REGIONS[i % REGIONS.len()].into()),
        );
        fields.insert("host".into(), Value::String(format!("node-{:02}", i % 32)));
        fields.insert(
            "trace_id".into(),
            Value::String(format!("tr-{:08x}", i * 2654435761 % 0xffff_ffff)),
        );
        fields.insert("status_code".into(), Value::from(status_code));
        fields.insert("latency_ms".into(), Value::from(latency_ms));
        fields.insert("bytes_out".into(), Value::from(bytes_out));

        records.push(LogRecord {
            timestamp: ts_sec * 1_000_000_000 + ((i % 1000) as i64) * 1_000_000,
            level: Some(level.into()),
            message: Some(format!(
                "handled request id={i} svc={service} status={status_code} latency={latency_ms:.1}ms"
            )),
            fields,
        });
    }
    records
}

fn run_query_bench(store: &ColumnarLogStore, name: &str, query: &LogQuery, iters: usize) {
    // Warmup
    let warm = store.query(query).expect("warmup query failed");
    let mut times_us = Vec::with_capacity(iters);
    for _ in 0..iters {
        let t0 = Instant::now();
        let res = store.query(query).expect("bench query failed");
        assert_eq!(res.total, warm.total);
        times_us.push(t0.elapsed().as_micros());
    }
    let p50 = percentile_ms(&mut times_us, 0.50);
    let p95 = percentile_ms(&mut times_us, 0.95);
    let total_blocks = warm.stats.blocks_scanned + warm.stats.blocks_skipped;
    let pruned_pct = if total_blocks > 0 {
        (warm.stats.blocks_skipped as f64 / total_blocks as f64) * 100.0
    } else {
        0.0
    };
    println!(
        "{name:<34} | hits={:<7} | p50={:>6.2}ms | p95={:>6.2}ms | blocks={:>3}/{:<3} (pruned {:>5.1}%: time={}, minmax={}, bloom={}) | cols_decoded={} skipped={}",
        warm.total,
        p50,
        p95,
        warm.stats.blocks_scanned,
        total_blocks,
        pruned_pct,
        warm.stats.blocks_skipped_time,
        warm.stats.blocks_skipped_minmax,
        warm.stats.blocks_skipped_bloom,
        warm.stats.columns_decoded,
        warm.stats.columns_skipped_projection,
    );
}

fn main() {
    let mut num_records = 250_000usize;
    let mut iters = 30usize;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--records" => {
                if let Some(v) = args.next() {
                    num_records = v.parse().expect("invalid --records");
                }
            }
            "--iters" => {
                if let Some(v) = args.next() {
                    iters = v.parse().expect("invalid --iters");
                }
            }
            _ => {}
        }
    }

    let base_secs = 1_765_584_000i64; // Clean UTC midnight boundary
    println!("Generating {num_records} structured timestamped log records across 24 hourly partitions...");
    let records = generate_records(num_records, base_secs);

    for (label, compression) in [
        ("Balanced (Zstd)", CompressionLevel::Balanced),
        ("Fast (LZ4)", CompressionLevel::Fast),
    ] {
        println!("\n=== Compression Profile: {label} ===");
        let dir = TempDir::new().unwrap();
        let cfg = LogStoreConfig {
            block_size_rows: 4_096,
            memtable_flush_rows: 16_384,
            compression,
            enable_bloom: true,
            bloom_bits_per_key: 10,
            partition_granularity: PartitionGranularity::Hour1,
            retention_policy: RetentionPolicy::retain_days(30),
        };
        let store = ColumnarLogStore::open(dir.path(), "bench-logs", cfg).unwrap();

        let ingest_start = Instant::now();
        for chunk in records.chunks(5_000) {
            store.ingest_batch(chunk.to_vec()).unwrap();
        }
        store.flush_all().unwrap();
        let ingest_elapsed = ingest_start.elapsed();
        let docs_per_sec = num_records as f64 / ingest_elapsed.as_secs_f64();

        // Compact partitions to measure steady-state consolidated segments
        let compact_start = Instant::now();
        let compact_report = store.compact_all(2).unwrap();
        let compact_elapsed = compact_start.elapsed();

        let stats = store.stats();
        let raw_mb = stats.raw_json_bytes as f64 / (1024.0 * 1024.0);
        let disk_mb = stats.disk_bytes as f64 / (1024.0 * 1024.0);

        println!(
            "Ingest + flush : {} docs in {:.2}s ({:.0} docs/s)",
            stats.flushed_rows,
            ingest_elapsed.as_secs_f64(),
            docs_per_sec
        );
        println!(
            "Compaction     : {} partitions ({} segments merged) in {:.2}s",
            compact_report.partitions_compacted,
            compact_report.segments_merged,
            compact_elapsed.as_secs_f64()
        );
        println!(
            "Storage        : raw_json={:.2} MiB, on_disk={:.2} MiB, compression_ratio={:.2}x, partitions={}, segments={}, blocks={}",
            raw_mb,
            disk_mb,
            stats.compression_ratio,
            stats.partition_count,
            stats.segment_count,
            stats.block_count
        );

        let full_from = base_secs * 1_000_000_000;
        let full_to = (base_secs + 86_400) * 1_000_000_000;

        // 1. Narrow 5-minute time range (300s out of 86,400s)
        let q_narrow = LogQuery::new(
            (base_secs + 12 * 3600) * 1_000_000_000,
            (base_secs + 12 * 3600 + 300) * 1_000_000_000,
        )
        .with_fields(vec!["level".into(), "service".into(), "latency_ms".into()])
        .with_limit(200);
        run_query_bench(&store, "1. Narrow 5m window (projected)", &q_narrow, iters);

        // 2. Rare service exact lookup (Bloom filter pruning + projection pushdown)
        let q_bloom = LogQuery::new(full_from, full_to)
            .with_filter(Filter::FieldEquals {
                field: "service".into(),
                value: Value::String("fraud-alert-rare".into()),
            })
            .with_fields(vec!["service".into(), "latency_ms".into()])
            .with_limit(200);
        run_query_bench(&store, "2. Rare service (Bloom + proj)", &q_bloom, iters);

        // 3. High-latency outlier range + Avg agg (numeric min/max pruning)
        let q_minmax = LogQuery::new(full_from, full_to)
            .with_filter(Filter::FieldRange {
                field: "latency_ms".into(),
                min: Some(2_200.0),
                max: None,
            })
            .with_aggregation(Aggregation::Avg {
                field: "latency_ms".into(),
            });
        run_query_bench(&store, "3. Latency >=2200ms Avg (minmax)", &q_minmax, iters);

        // 4. Full-day Terms aggregation on `level` (projection pushdown: 1 col/block)
        let q_terms = LogQuery::new(full_from, full_to).with_aggregation(Aggregation::Terms {
            field: "level".into(),
            size: 10,
        });
        run_query_bench(&store, "4. Full-day Terms(level)", &q_terms, iters);

        // 5. Full-day 1h DateHistogram (projection pushdown: timestamp only)
        let q_hist =
            LogQuery::new(full_from, full_to).with_aggregation(Aggregation::DateHistogram {
                interval_secs: 3600,
            });
        run_query_bench(&store, "5. Full-day DateHistogram(1h)", &q_hist, iters);
    }

    if let Some(rss_mib) = read_peak_rss_mib() {
        println!("\nPeak RSS (VmHWM): {:.1} MiB", rss_mib);
    }
}

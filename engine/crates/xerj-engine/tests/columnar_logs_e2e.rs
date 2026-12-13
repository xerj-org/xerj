//! End-to-end integration tests for the adaptive columnar time-series & log
//! storage engine (`xerj-logs` integrated into `xerj-engine`, issue #3856).

use chrono::Utc;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use tempfile::TempDir;
use xerj_common::config::Config;
use xerj_common::types::Schema;
use xerj_engine::xerj_logs::{Aggregation, Filter, LogQuery, LogRecord, RetentionPolicy};
use xerj_engine::Engine;

fn test_config(data_dir: &std::path::Path) -> Config {
    let mut cfg = Config::default();
    cfg.server.data_dir = data_dir.to_string_lossy().into_owned();
    cfg.logs.retention_days = 30;
    cfg.logs.time_partition = "1h".into();
    cfg
}

fn make_record(ts_secs: i64, level: &str, service: &str, latency_ms: f64, msg: &str) -> LogRecord {
    let mut fields = HashMap::new();
    fields.insert("service".into(), Value::String(service.into()));
    fields.insert("region".into(), Value::String("us-west-2".into()));
    fields.insert("host".into(), Value::String("worker-01".into()));
    fields.insert("latency_ms".into(), Value::from(latency_ms));
    fields.insert("status_code".into(), Value::from(200i64));
    LogRecord {
        timestamp: ts_secs * 1_000_000_000,
        level: Some(level.into()),
        message: Some(msg.into()),
        fields,
    }
}

#[tokio::test]
async fn lazy_init_has_zero_disk_footprint_when_unused() {
    let dir = TempDir::new().unwrap();
    let engine = Engine::new(test_config(dir.path())).unwrap();
    engine.create_index("plain-docs", Schema::empty()).unwrap();
    assert!(!engine.is_columnar_logs_index("plain-docs"));
    assert!(
        !dir.path().join("_logs").exists(),
        "_logs directory must not be created when columnar logs are unused"
    );
    assert!(engine.enforce_columnar_logs_retention().is_empty());
}

#[tokio::test]
async fn out_of_order_late_arrival_partitioning_and_restart_durability() {
    let dir = TempDir::new().unwrap();
    let now_secs = Utc::now().timestamp();
    // Anchor on a clean hour boundary 6 hours ago so nothing expires under 30d retention
    let base_hour = (now_secs / 3600 - 6) * 3600;

    {
        let engine = Engine::new(test_config(dir.path())).unwrap();
        let records = vec![
            make_record(base_hour + 3 * 3600 + 120, "INFO", "edge", 12.0, "h3-b"),
            make_record(base_hour + 30, "ERROR", "billing", 510.0, "h0-a"),
            make_record(base_hour + 2 * 3600 + 45, "WARN", "search", 88.0, "h2-a"),
            make_record(base_hour + 3600 + 15, "INFO", "auth", 14.0, "h1-a"),
            make_record(base_hour + 3 * 3600 + 10, "DEBUG", "edge", 4.0, "h3-a"),
        ];
        let summary = engine
            .ingest_columnar_logs("ts-events", records, true, false)
            .await
            .unwrap();
        assert_eq!(summary.ingested, 5);
        assert_eq!(summary.partitions_touched, 4);
        assert_eq!(summary.flushed_segments, 4);

        // Late-arriving record for earliest partition (hour 0)
        let late = vec![make_record(
            base_hour + 5,
            "ERROR",
            "billing",
            999.0,
            "late-h0",
        )];
        let late_summary = engine
            .ingest_columnar_logs("ts-events", late, true, false)
            .await
            .unwrap();
        assert_eq!(late_summary.partitions_touched, 1);
        assert_eq!(late_summary.flushed_segments, 1);

        let stats = engine.columnar_logs_stats("ts-events").unwrap();
        assert_eq!(stats.partition_count, 4);
        assert_eq!(stats.segment_count, 5);
        assert_eq!(stats.flushed_rows, 6);
    }

    // Reopen Engine from the same data_dir and verify durable reload + exact query results
    let engine = Engine::new(test_config(dir.path())).unwrap();
    assert!(engine.is_columnar_logs_index("ts-events"));
    let stats = engine.columnar_logs_stats("ts-events").unwrap();
    assert_eq!(stats.partition_count, 4);
    assert_eq!(stats.segment_count, 5);
    assert_eq!(stats.flushed_rows, 6);

    // Narrow query targeting only hour 0 skips the other 3 partitions
    let q_h0 = LogQuery::new(
        base_hour * 1_000_000_000,
        (base_hour + 3599) * 1_000_000_000,
    );
    let res = engine.query_columnar_logs("ts-events", &q_h0).unwrap();
    assert_eq!(res.total, 2);
    assert_eq!(res.stats.partitions_scanned, 1);
    assert_eq!(res.stats.partitions_skipped, 3);
    assert_eq!(res.records[0].message.as_deref(), Some("late-h0"));
    assert_eq!(res.records[1].message.as_deref(), Some("h0-a"));
}

#[tokio::test]
async fn block_skipping_minmax_bloom_and_projection_pushdown() {
    let dir = TempDir::new().unwrap();
    let engine = Engine::new(test_config(dir.path())).unwrap();

    // Configure small block size (64 rows) so 640 records produce 10 blocks in 1 partition
    engine
        .create_index_with_settings(
            "svc-telemetry",
            Schema::empty(),
            json!({
                "index": {
                    "columnar_logs": true,
                    "logs": {
                        "block_size_rows": 64
                    }
                }
            }),
        )
        .unwrap();
    assert!(engine.is_columnar_logs_index("svc-telemetry"));

    let base_secs = (Utc::now().timestamp() / 3600 - 2) * 3600;
    let mut records = Vec::with_capacity(640);
    for i in 0..640i64 {
        let block = i / 64;
        let service = if block == 6 && i % 16 == 0 {
            "fraud-detector"
        } else {
            "frontend-web"
        };
        let latency = if block == 8 {
            2500.0 + (i % 64) as f64
        } else {
            5.0 + (i % 64) as f64
        };
        let level = if block == 6 { "ERROR" } else { "INFO" };
        records.push(make_record(
            base_secs + i * 3,
            level,
            service,
            latency,
            &format!("event #{i} from {service}"),
        ));
    }

    engine
        .ingest_columnar_logs("svc-telemetry", records, true, false)
        .await
        .unwrap();

    let full_from = base_secs * 1_000_000_000;
    let full_to = (base_secs + 3599) * 1_000_000_000;

    // 1. Bloom filter pruning + projection pushdown
    let q_bloom = LogQuery::new(full_from, full_to)
        .with_filter(Filter::FieldEquals {
            field: "service".into(),
            value: Value::String("fraud-detector".into()),
        })
        .with_fields(vec!["service".into(), "latency_ms".into()]);
    let res_bloom = engine
        .query_columnar_logs("svc-telemetry", &q_bloom)
        .unwrap();
    assert_eq!(res_bloom.total, 4);
    assert!(
        res_bloom.stats.blocks_skipped > 0 && res_bloom.stats.blocks_skipped_bloom >= 8,
        "expected bloom filter to skip >=8 blocks, got {:?}",
        res_bloom.stats
    );
    assert_eq!(res_bloom.stats.blocks_scanned, 1);
    // Only timestamp + service + latency_ms decoded; message, level, region, host, status_code, _template skipped!
    assert_eq!(res_bloom.stats.columns_decoded, 3);
    assert!(
        res_bloom.stats.columns_skipped_projection >= 5,
        "expected projection pushdown to skip >=5 columns, got {:?}",
        res_bloom.stats
    );
    for r in &res_bloom.records {
        assert_eq!(
            r.fields.get("service").and_then(Value::as_str),
            Some("fraud-detector")
        );
        assert!(r.fields.contains_key("latency_ms"));
        assert!(!r.fields.contains_key("region"));
        assert!(r.message.is_none());
    }

    // 2. Min/Max numeric pruning
    let q_minmax = LogQuery::new(full_from, full_to)
        .with_filter(Filter::FieldRange {
            field: "latency_ms".into(),
            min: Some(2510.0),
            max: Some(2529.0),
        })
        .with_aggregation(Aggregation::Count);
    let res_minmax = engine
        .query_columnar_logs("svc-telemetry", &q_minmax)
        .unwrap();
    assert_eq!(res_minmax.total, 20);
    assert!(
        res_minmax.stats.blocks_skipped_minmax >= 9,
        "expected numeric min/max to skip 9 blocks, got {:?}",
        res_minmax.stats
    );

    // 3. Time-range block pruning
    let q_time = LogQuery::new(
        (base_secs + 128 * 3) * 1_000_000_000,
        (base_secs + 140 * 3) * 1_000_000_000,
    );
    let res_time = engine
        .query_columnar_logs("svc-telemetry", &q_time)
        .unwrap();
    assert_eq!(res_time.total, 13);
    assert!(res_time.stats.blocks_skipped_time >= 8);
}

#[tokio::test]
async fn compaction_and_retention_under_concurrent_queries_and_restart() {
    let dir = TempDir::new().unwrap();
    let now_secs = Utc::now().timestamp();
    let recent_hour = (now_secs / 3600 - 2) * 3600;
    let expired_hour = (now_secs / 3600 - 45 * 24) * 3600; // 45 days old

    {
        let engine = Arc::new(Engine::new(test_config(dir.path())).unwrap());

        // Write 4 separate immutable segments in the recent partition
        for seg in 0..4i64 {
            let recs: Vec<LogRecord> = (0..50i64)
                .map(|i| {
                    make_record(
                        recent_hour + seg * 100 + i,
                        if i % 10 == 0 { "ERROR" } else { "INFO" },
                        "orders",
                        25.0 + i as f64,
                        &format!("order batch {seg} item {i}"),
                    )
                })
                .collect();
            engine
                .ingest_columnar_logs("order-logs", recs, true, false)
                .await
                .unwrap();
        }

        // Write 2 expired partitions (45 days old)
        let old_recs = vec![
            make_record(expired_hour + 10, "WARN", "orders", 10.0, "old-1"),
            make_record(expired_hour + 3610, "WARN", "orders", 15.0, "old-2"),
        ];
        engine
            .ingest_columnar_logs("order-logs", old_recs, true, false)
            .await
            .unwrap();

        let pre_stats = engine.columnar_logs_stats("order-logs").unwrap();
        assert_eq!(pre_stats.partition_count, 3);
        assert_eq!(pre_stats.segment_count, 6);
        assert_eq!(pre_stats.flushed_rows, 202);

        // Concurrent query tasks running while compaction + retention execute
        let recent_from = (recent_hour - 10) * 1_000_000_000;
        let recent_to = (recent_hour + 3599) * 1_000_000_000;

        let mut reader_handles = Vec::new();
        for _ in 0..4 {
            let eng = Arc::clone(&engine);
            reader_handles.push(tokio::task::spawn_blocking(move || {
                for _ in 0..25 {
                    let q =
                        LogQuery::new(recent_from, recent_to).with_aggregation(Aggregation::Count);
                    let res = eng.query_columnar_logs("order-logs", &q).unwrap();
                    assert_eq!(res.total, 200);
                }
            }));
        }

        let eng_maint = Arc::clone(&engine);
        let maint_handle = tokio::task::spawn_blocking(move || {
            let compact_rep = eng_maint
                .compact_columnar_logs("order-logs", None, false)
                .unwrap();
            assert_eq!(compact_rep.partitions_compacted, 1);
            assert_eq!(compact_rep.segments_merged, 4);

            let ret_rep = eng_maint
                .set_columnar_logs_retention("order-logs", RetentionPolicy::retain_days(30), true)
                .unwrap();
            assert_eq!(ret_rep.expired_partitions.len(), 2);
            assert_eq!(ret_rep.removed_segments, 2);
            assert!(ret_rep.reclaimed_bytes > 0);
        });

        maint_handle.await.unwrap();
        for h in reader_handles {
            h.await.unwrap();
        }

        let post_stats = engine.columnar_logs_stats("order-logs").unwrap();
        assert_eq!(post_stats.partition_count, 1);
        assert_eq!(post_stats.segment_count, 1);
        assert_eq!(post_stats.flushed_rows, 200);
    }

    // Durable reload after Engine restart
    let reopened = Engine::new(test_config(dir.path())).unwrap();
    let stats = reopened.columnar_logs_stats("order-logs").unwrap();
    assert_eq!(stats.partition_count, 1);
    assert_eq!(stats.segment_count, 1);
    assert_eq!(stats.flushed_rows, 200);

    let q = LogQuery::new(
        (recent_hour - 10) * 1_000_000_000,
        (recent_hour + 3599) * 1_000_000_000,
    )
    .with_level("ERROR");
    let res = reopened.query_columnar_logs("order-logs", &q).unwrap();
    assert_eq!(res.total, 20);
}

#[tokio::test]
async fn time_series_mode_hybrid_full_text_and_cleanup_on_delete() {
    let dir = TempDir::new().unwrap();
    let engine = Engine::new(test_config(dir.path())).unwrap();

    // Create an ES-style time_series index
    engine
        .create_index_with_settings(
            "metrics-ts",
            Schema::empty(),
            json!({ "index": { "mode": "time_series" } }),
        )
        .unwrap();
    assert!(engine.is_columnar_logs_index("metrics-ts"));

    let base_secs = (Utc::now().timestamp() / 3600 - 1) * 3600;
    let records = vec![
        make_record(
            base_secs + 10,
            "ERROR",
            "checkout",
            412.5,
            "payment gateway timeout on shard 7",
        ),
        make_record(
            base_secs + 20,
            "INFO",
            "checkout",
            18.2,
            "order completed successfully",
        ),
    ];

    // Hybrid ingest populates BOTH columnar store AND full-text index
    let summary = engine
        .ingest_columnar_logs("metrics-ts", records, true, true)
        .await
        .unwrap();
    assert_eq!(summary.ingested, 2);
    assert_eq!(summary.hybrid_fts_indexed, 2);

    // 1. Columnar analytical query works
    let col_q = LogQuery::new(
        base_secs * 1_000_000_000,
        (base_secs + 3599) * 1_000_000_000,
    )
    .with_aggregation(Aggregation::Max {
        field: "latency_ms".into(),
    });
    let col_res = engine.query_columnar_logs("metrics-ts", &col_q).unwrap();
    assert_eq!(col_res.aggregations["result"].value, Some(412.5));

    // 2. Full-text search works over the same index
    let idx = engine.get_index("metrics-ts").unwrap();
    let fts_req = xerj_query::parse_request(&serde_json::json!({
        "query": { "match": { "message": "timeout" } },
        "size": 10
    }))
    .unwrap();
    let fts_hits = idx.search(&fts_req).await.unwrap();
    assert_eq!(fts_hits.hits.len(), 1);

    // 3. Deleting the index cleans up `<data_dir>/_logs/metrics-ts` as well
    assert!(dir.path().join("_logs").join("metrics-ts").exists());
    engine.delete_index("metrics-ts").await.unwrap();
    assert!(!dir.path().join("_logs").join("metrics-ts").exists());
}

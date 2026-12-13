//! Issue #2427 regression test: hard memory ceiling across 400+ small indices.
//!
//! Replays a high-index-count `_bulk` workload (420 distinct small indices with
//! mixed text, keyword, numeric, array, and nested-object fields) under an
//! explicit process memory cap. Verifies:
//!   1. Peak process RSS stays within the configured cap (or the parent memory
//!      circuit breaker engages strictly before the cap and never releases
//!      while `rss >= watermark`).
//!   2. Proactive soft-pressure flushes and breaker drains drain dirty
//!      memtables across all 420 indices without losing documents.
//!   3. All sampled indices remain queryable with exact document counts.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;
use tempfile::TempDir;
use xerj_common::config::Config;
use xerj_engine::bulk::process_bulk;
use xerj_engine::governor;
use xerj_engine::Engine;
use xerj_query::parse_request;

const MIB: u64 = 1024 * 1024;
const INDEX_COUNT: usize = 420;

fn build_mixed_bulk_ndjson(
    index_start: usize,
    index_end: usize,
    wave: usize,
    docs_per_index_in_wave: usize,
    body_repeats: usize,
) -> (String, usize) {
    let mut body = String::with_capacity((index_end - index_start) * docs_per_index_in_wave * 700);
    let mut actions = 0usize;
    let filler = "telemetry memtable governor pressure flush segment fst merge ";
    let prose = filler.repeat(body_repeats);
    for idx_i in index_start..index_end {
        let index_name = format!("memcap-small-{idx_i:03}");
        for d in 0..docs_per_index_in_wave {
            let doc_num = wave * docs_per_index_in_wave + d;
            let doc_id = format!("w{wave}-d{doc_num}");
            body.push_str(&format!(
                "{{\"index\":{{\"_index\":\"{index_name}\",\"_id\":\"{doc_id}\"}}}}\n"
            ));
            let doc = json!({
                "title": format!("Record {doc_num} for tenant {idx_i}"),
                "body": format!("{prose} shard_{idx_i} wave_{wave} doc_{doc_num}"),
                "env": if idx_i % 2 == 0 { "prod" } else { "staging" },
                "category": format!("cat_{}", idx_i % 32),
                "seq": doc_num as u64,
                "latency_ms": (idx_i as f64 * 1.25) + (doc_num as f64 * 0.5),
                "tags": [
                    format!("tenant_{idx_i}"),
                    format!("bucket_{}", doc_num % 16),
                    "mixed_bulk"
                ],
                "metrics": [doc_num as u64, (idx_i * 10 + d) as u64, 42],
                "meta": {
                    "host": format!("node-{:02}", idx_i % 12),
                    "region": if idx_i % 3 == 0 { "us-east" } else { "eu-west" },
                    "retries": doc_num % 5,
                    "active": (doc_num % 2) == 0
                }
            });
            body.push_str(&doc.to_string());
            body.push('\n');
            actions += 1;
        }
    }
    (body, actions)
}

async fn count_index_docs(engine: &Engine, name: &str) -> u64 {
    let idx = engine.get_index(name).expect("index must exist");
    let req = parse_request(&json!({ "query": { "match_all": {} }, "size": 0, "from": 0 }))
        .expect("parse_request");
    idx.search(&req).await.expect("search").total.value
}

struct ReplayStats {
    cap_bytes: u64,
    watermark_bytes: u64,
    peak_rss_bytes: u64,
    peak_memtable_bytes: u64,
    pre_final_drain_memtable_bytes: u64,
    memtable_drop_events: usize,
    accepted_docs: usize,
    retries_429: usize,
    breaker_engaged_ever: bool,
    breaker_released_above_watermark: bool,
    elapsed: Duration,
}

async fn run_many_indices_workload(
    cap_mb: u64,
    max_total_memtable_mb: u64,
    waves: usize,
    docs_per_index_per_wave: usize,
    body_repeats: usize,
) -> (Arc<Engine>, TempDir, ReplayStats) {
    let dir = TempDir::new().expect("tempdir");
    let mut config = Config::default();
    config.server.data_dir = dir.path().to_str().unwrap().to_string();
    config.limits.max_process_memory_mb = cap_mb;
    config.limits.max_total_memtable_mb = max_total_memtable_mb;
    config.limits.memory_watermark_percent = 95;
    // Keep per-index flush thresholds high (default 512 MiB) so NO individual
    // small index hits its own flush threshold — global pressure MUST drive
    // flushing across the 420 small indices.
    config.storage.flush_size_mb = 512;
    // Use 4 ingest shards per index (like typical small-index configs) to keep
    // 420 indices brisk while still exercising multi-shard coalescing & builds.
    config.engine.ingest_shards = 4;

    let engine = Arc::new(Engine::new(config).expect("Engine::new"));
    engine.spawn_resource_sampler();

    let gov = governor::global().expect("governor installed by Engine::new");
    let cap_bytes = gov.process_memory_limit_bytes();
    let watermark_bytes = gov.memory_watermark_bytes();

    // Background monitor watching live process RSS, global memtable bytes,
    // proactive flush drops, and the hard invariant that the breaker never
    // releases while rss >= watermark.
    let stop = Arc::new(AtomicBool::new(false));
    let peak_rss = Arc::new(AtomicU64::new(0));
    let peak_memtable = Arc::new(AtomicU64::new(0));
    let memtable_drops = Arc::new(AtomicU64::new(0));
    let breaker_engaged_ever = Arc::new(AtomicBool::new(false));
    let released_above_wm = Arc::new(AtomicBool::new(false));

    let mon_stop = Arc::clone(&stop);
    let mon_peak_rss = Arc::clone(&peak_rss);
    let mon_peak_mem = Arc::clone(&peak_memtable);
    let mon_drops = Arc::clone(&memtable_drops);
    let mon_engaged = Arc::clone(&breaker_engaged_ever);
    let mon_released_above = Arc::clone(&released_above_wm);
    let mon_engine = Arc::clone(&engine);
    let mon_gov = Arc::clone(&gov);
    let monitor = tokio::spawn(async move {
        let mut was_engaged = false;
        let mut prev_mem = 0u64;
        while !mon_stop.load(Ordering::Relaxed) {
            let live_rss = governor::current_process_memory_bytes();
            mon_peak_rss.fetch_max(live_rss, Ordering::Relaxed);
            let mem = mon_engine.total_memtable_bytes();
            mon_peak_mem.fetch_max(mem, Ordering::Relaxed);
            if mem + 256 * 1024 < prev_mem {
                mon_drops.fetch_add(1, Ordering::Relaxed);
            }
            prev_mem = mem;

            let engaged = mon_gov.memory_breaker_engaged();
            if engaged {
                mon_engaged.store(true, Ordering::Relaxed);
            }
            let sampled_rss = mon_gov.snapshot().rss_bytes;
            let wm = mon_gov.memory_watermark_bytes();
            if was_engaged && !engaged && wm > 0 && sampled_rss >= wm {
                mon_released_above.store(true, Ordering::Relaxed);
            }
            was_engaged = engaged;
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    });

    let started = Instant::now();
    let mut accepted_docs = 0usize;
    let mut retries_429 = 0usize;
    let chunk_indices = 35usize; // 420 / 35 = 12 bulk requests per wave

    for wave in 0..waves {
        for chunk_start in (0..INDEX_COUNT).step_by(chunk_indices) {
            let chunk_end = (chunk_start + chunk_indices).min(INDEX_COUNT);
            let (ndjson, expected_actions) = build_mixed_bulk_ndjson(
                chunk_start,
                chunk_end,
                wave,
                docs_per_index_per_wave,
                body_repeats,
            );
            let mut pending_body = ndjson;
            let mut attempt = 0usize;
            loop {
                let res = process_bulk(&engine, None, &pending_body).await;
                let mut retry_lines = String::new();
                let mut ok_count = 0usize;
                let mut retry_count = 0usize;

                let raw_lines: Vec<&str> = pending_body.lines().collect();
                for (i, item) in res.items.iter().enumerate() {
                    if item.status == 200 || item.status == 201 {
                        ok_count += 1;
                    } else if item.status == 429 {
                        retry_count += 1;
                        retries_429 += 1;
                        if i * 2 + 1 < raw_lines.len() {
                            retry_lines.push_str(raw_lines[i * 2]);
                            retry_lines.push('\n');
                            retry_lines.push_str(raw_lines[i * 2 + 1]);
                            retry_lines.push('\n');
                        }
                    } else {
                        panic!(
                            "unexpected bulk item status {} for index {} id {}: {:?}",
                            item.status, item.index, item.id, item.error
                        );
                    }
                }
                accepted_docs += ok_count;
                if retry_count == 0 {
                    if attempt == 0 {
                        assert_eq!(ok_count, expected_actions);
                    }
                    break;
                }
                attempt += 1;
                assert!(
                    attempt <= 40,
                    "bulk retry did not recover after {attempt} attempts (remaining={retry_count}, rss={}MB, memtable={}MB)",
                    governor::current_process_memory_bytes() / MIB,
                    engine.total_memtable_bytes() / MIB
                );
                pending_body = retry_lines;
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
        }
    }

    let pre_final_drain_memtable_bytes = engine.total_memtable_bytes();

    // Full pressure drain flushes every remaining dirty memtable and releases
    // rebuildable caches cleanly.
    let drained = engine.pressure_drain(true).await;
    assert_eq!(
        drained, INDEX_COUNT,
        "pressure_drain must visit all {INDEX_COUNT} open indices"
    );

    stop.store(true, Ordering::Relaxed);
    let _ = monitor.await;

    let stats = ReplayStats {
        cap_bytes,
        watermark_bytes,
        peak_rss_bytes: peak_rss.load(Ordering::Relaxed),
        peak_memtable_bytes: peak_memtable.load(Ordering::Relaxed),
        pre_final_drain_memtable_bytes,
        memtable_drop_events: memtable_drops.load(Ordering::Relaxed) as usize,
        accepted_docs,
        retries_429,
        breaker_engaged_ever: breaker_engaged_ever.load(Ordering::Relaxed),
        breaker_released_above_watermark: released_above_wm.load(Ordering::Relaxed),
        elapsed: started.elapsed(),
    };
    (engine, dir, stats)
}

/// Fast CI regression test for #2427:
/// 420 distinct small indices replayed through `_bulk` with mixed types under a
/// tight explicit 384 MiB process cap and 8 MiB global memtable budget
/// (6 MiB soft proactive-flush threshold) so proactive flushing across the
/// 420 small indices fires live during `_bulk` ingest.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bulk_across_420_small_indices_respects_memory_cap_and_drains_2427() {
    let cap_mb = 384u64;
    let max_total_memtable_mb = 8u64;
    let waves = 4usize;
    let docs_per_index_per_wave = 5usize; // 420 * 20 = 8,400 docs across 420 indices
    let body_repeats = 6usize;

    let (engine, _dir, stats) = run_many_indices_workload(
        cap_mb,
        max_total_memtable_mb,
        waves,
        docs_per_index_per_wave,
        body_repeats,
    )
    .await;

    let expected_docs_per_index = (waves * docs_per_index_per_wave) as u64;
    let expected_total_docs = INDEX_COUNT * waves * docs_per_index_per_wave;

    eprintln!(
        "[memcap_2427_ci] indices={INDEX_COUNT} docs={} cap={}MB wm={}MB peak_rss={}MB peak_memtable={}MB pre_drain_memtable={}MB drops={} retries_429={} breaker_ever={} elapsed={:.2}s",
        stats.accepted_docs,
        stats.cap_bytes / MIB,
        stats.watermark_bytes / MIB,
        stats.peak_rss_bytes / MIB,
        stats.peak_memtable_bytes / MIB,
        stats.pre_final_drain_memtable_bytes / MIB,
        stats.memtable_drop_events,
        stats.retries_429,
        stats.breaker_engaged_ever,
        stats.elapsed.as_secs_f64(),
    );

    assert_eq!(stats.accepted_docs, expected_total_docs);
    assert!(
        stats.memtable_drop_events > 0,
        "#2427: proactive/pressure flushing must actively drain memtables during 420-index _bulk ingest"
    );
    assert!(
        !stats.breaker_released_above_watermark,
        "#2427: parent RSS breaker must never release while rss >= watermark"
    );
    assert!(
        stats.peak_rss_bytes <= stats.cap_bytes,
        "#2427: peak RSS {}MB exceeded configured cap {}MB across {INDEX_COUNT} small indices",
        stats.peak_rss_bytes / MIB,
        stats.cap_bytes / MIB,
    );
    assert_eq!(
        engine.total_memtable_bytes(),
        0,
        "#2427: pressure flush must drain every dirty memtable to 0 bytes"
    );

    // Spot-check indices across the full 0..420 range for lossless searchability.
    for idx_i in [0usize, 1, 42, 137, 250, 399, 419] {
        let name = format!("memcap-small-{idx_i:03}");
        assert_eq!(
            count_index_docs(&engine, &name).await,
            expected_docs_per_index,
            "index {name} must retain every bulk-ingested document after pressure flush"
        );
    }
}

/// Full-scale manual test for #2427 (`-- --ignored --nocapture`):
/// Replays 420 distinct small indices with ~105,000 mixed-type docs under an
/// explicit 1 GiB cap (override with `XERJ_MEMCAP_2427_CAP_MB`, e.g. 1024 or 3072).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "full-scale 420-index memory cap stress test; run manually with --ignored --nocapture"]
async fn bulk_across_420_small_indices_full_scale_cap_2427() {
    let cap_mb: u64 = std::env::var("XERJ_MEMCAP_2427_CAP_MB")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1024);
    let waves: usize = std::env::var("XERJ_MEMCAP_2427_WAVES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(10);
    let docs_per_index_per_wave = 25usize; // 420 * 250 = 105,000 docs across 420 indices
    let body_repeats = 14usize;

    let (engine, _dir, stats) = run_many_indices_workload(
        cap_mb,
        0, // auto-derived from cap_mb (25% soft proactive flush threshold)
        waves,
        docs_per_index_per_wave,
        body_repeats,
    )
    .await;

    let expected_docs_per_index = (waves * docs_per_index_per_wave) as u64;
    let expected_total_docs = INDEX_COUNT * waves * docs_per_index_per_wave;

    eprintln!(
        "[memcap_2427_full] indices={INDEX_COUNT} docs={} cap={}MB wm={}MB peak_rss={}MB peak_memtable={}MB pre_drain_memtable={}MB drops={} retries_429={} breaker_ever={} elapsed={:.2}s",
        stats.accepted_docs,
        stats.cap_bytes / MIB,
        stats.watermark_bytes / MIB,
        stats.peak_rss_bytes / MIB,
        stats.peak_memtable_bytes / MIB,
        stats.pre_final_drain_memtable_bytes / MIB,
        stats.memtable_drop_events,
        stats.retries_429,
        stats.breaker_engaged_ever,
        stats.elapsed.as_secs_f64(),
    );

    assert_eq!(stats.accepted_docs, expected_total_docs);
    assert!(
        !stats.breaker_released_above_watermark,
        "#2427: parent RSS breaker must never release while rss >= watermark"
    );
    assert!(
        stats.peak_rss_bytes <= stats.cap_bytes,
        "#2427: peak RSS {}MB exceeded configured cap {}MB across {INDEX_COUNT} small indices",
        stats.peak_rss_bytes / MIB,
        stats.cap_bytes / MIB,
    );
    assert_eq!(
        engine.total_memtable_bytes(),
        0,
        "#2427: pressure flush must drain every dirty memtable to 0 bytes"
    );

    for idx_i in [0usize, 100, 200, 300, 419] {
        let name = format!("memcap-small-{idx_i:03}");
        assert_eq!(
            count_index_docs(&engine, &name).await,
            expected_docs_per_index,
            "index {name} must retain every document"
        );
    }
}

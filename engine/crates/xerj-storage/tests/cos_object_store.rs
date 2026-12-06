//! Real Tencent Cloud COS integration test suite (environment-gated).
//!
//! Runs against a live Tencent Cloud COS bucket ONLY when the following
//! environment variables are all set:
//!
//! ```bash
//! export XERJ_COS_TEST_BUCKET="xerj-ci-1250000000"
//! export XERJ_COS_TEST_REGION="ap-guangzhou"
//! export COS_SECRET_ID="..."
//! export COS_SECRET_KEY="..."
//!
//! cd engine
//! cargo test -p xerj-storage --test cos_object_store -- --nocapture
//! ```
//!
//! When unset, every test prints a clear skip reason and returns immediately
//! with zero network I/O.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use xerj_storage::backend::{ConditionalWrite, StorageBackend, WriteCondition};
use xerj_storage::cos::{CosBackend, CosConfig, MIN_PART_SIZE_BYTES};
use xerj_storage::{IndexStore, IndexStoreConfig, StorageMode};

fn live_cos_config(test_slug: &str) -> Option<CosConfig> {
    let bucket = std::env::var("XERJ_COS_TEST_BUCKET")
        .ok()
        .filter(|s| !s.trim().is_empty())?;
    let region = std::env::var("XERJ_COS_TEST_REGION")
        .ok()
        .filter(|s| !s.trim().is_empty())?;
    if xerj_storage::cos::credentials_from_env().is_err() {
        eprintln!("skipping cos_object_store::{test_slug}: COS_SECRET_ID / COS_SECRET_KEY not set");
        return None;
    }
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let mut cfg =
        CosConfig::new(bucket, region).with_prefix(format!("xerj-it/{test_slug}-{nonce}/"));
    if let Ok(ep) = std::env::var("XERJ_COS_TEST_ENDPOINT") {
        if !ep.trim().is_empty() {
            cfg.endpoint_override = Some(ep);
        }
    }
    Some(cfg)
}

#[tokio::test]
async fn cos_small_object_range_head_and_crc64() {
    let Some(cfg) = live_cos_config("small-obj") else {
        eprintln!("skipping cos_small_object_range_head_and_crc64: XERJ_COS_TEST_BUCKET / XERJ_COS_TEST_REGION not set");
        return;
    };
    let backend = CosBackend::connect(cfg).expect("connect COS");
    let key = "small/hello.bin";
    let payload = b"hello tencent cloud cos crc64 range test";

    backend.write(key, payload).await.expect("write");
    assert!(backend.exists(key).await.expect("exists"));

    let meta = backend.metadata(key).await.expect("metadata");
    assert_eq!(meta.size, payload.len() as u64);
    assert_eq!(
        meta.crc64ecma,
        Some(xerj_storage::cos::crc64::crc64_xz(payload))
    );

    // 200 full read verifies CRC64.
    let full = backend
        .read_range(key, 0, u64::MAX)
        .await
        .expect("full read");
    assert_eq!(&full[..], payload);

    // 206 partial read must NOT trip on whole-object CRC64.
    let slice = backend.read_range(key, 6, 7).await.expect("range read");
    assert_eq!(&slice[..], b"tencent");

    backend.delete(key).await.expect("delete");
    assert!(!backend.exists(key).await.expect("exists after delete"));
}

#[tokio::test]
async fn cos_multipart_streaming_upload_and_download() {
    let Some(mut cfg) = live_cos_config("multipart") else {
        eprintln!("skipping cos_multipart_streaming_upload_and_download: env not set");
        return;
    };
    cfg.multipart_part_size_bytes = MIN_PART_SIZE_BYTES;
    cfg.multipart_threshold_bytes = MIN_PART_SIZE_BYTES;
    cfg.multipart_concurrency = 2;
    let backend = CosBackend::connect(cfg).expect("connect COS");

    // 11 MiB -> 3 parts (5 + 5 + 1 MiB).
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("upload.bin");
    let dst = dir.path().join("download.bin");
    let mut payload = vec![0u8; 11 * 1024 * 1024];
    for (i, b) in payload.iter_mut().enumerate() {
        *b = ((i.wrapping_mul(17) ^ (i >> 5)) & 0xFF) as u8;
    }
    std::fs::write(&src, &payload).unwrap();

    let key = "segments/multipart-test.bundle";
    backend
        .write_from_file(key, &src)
        .await
        .expect("multipart write_from_file");
    backend
        .read_to_file(key, &dst)
        .await
        .expect("streaming read_to_file");
    assert_eq!(std::fs::read(&dst).unwrap(), payload);

    backend.delete(key).await.expect("cleanup");
}

#[tokio::test]
async fn cos_forbid_overwrite_and_batch_delete() {
    let Some(cfg) = live_cos_config("forbid-batch") else {
        eprintln!("skipping cos_forbid_overwrite_and_batch_delete: env not set");
        return;
    };
    let backend = CosBackend::connect(cfg).expect("connect COS");
    let key = "catalogs/seq-00000000000000000001.json";

    let first = backend
        .write_conditional(key, b"{\"seq\":1}", WriteCondition::IfAbsent)
        .await
        .expect("first IfAbsent");
    assert!(matches!(first, ConditionalWrite::Written(_)));

    let second = backend
        .write_conditional(key, b"{\"seq\":1,\"dup\":true}", WriteCondition::IfAbsent)
        .await
        .expect("second IfAbsent");
    assert_eq!(second, ConditionalWrite::PreconditionFailed);

    let key2 = "segments/batch-del-test.bundle";
    backend.write(key2, b"x").await.expect("write key2");
    let errs = backend
        .delete_batch(&[key.to_owned(), key2.to_owned()])
        .await
        .expect("delete_batch");
    assert!(errs.is_empty(), "unexpected batch delete errors: {errs:?}");
    assert!(!backend.exists(key).await.unwrap());
    assert!(!backend.exists(key2).await.unwrap());

    // List incomplete uploads must succeed (empty under this fresh prefix).
    let uploads = backend
        .list_incomplete_uploads("segments/")
        .await
        .expect("list_incomplete_uploads");
    assert!(uploads.is_empty(), "{uploads:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cos_index_store_round_trip_and_cold_hydrate() {
    let Some(cfg) = live_cos_config("index-roundtrip") else {
        eprintln!("skipping cos_index_store_round_trip_and_cold_hydrate: env not set");
        return;
    };
    let backend: std::sync::Arc<dyn StorageBackend> =
        std::sync::Arc::new(CosBackend::connect(cfg).expect("connect COS"));

    let dir_a = tempfile::tempdir().unwrap();
    let store_a = IndexStore::open(
        dir_a.path(),
        IndexStoreConfig {
            storage_mode: StorageMode::ObjectStore {
                backend: std::sync::Arc::clone(&backend),
                cache_dir: tempfile::tempdir().unwrap().keep(),
            },
            ..Default::default()
        },
    )
    .expect("open store A");

    store_a
        .index("doc-1", serde_json::json!({"title": "cos round trip"}))
        .unwrap();
    store_a.flush().unwrap().expect("flush produced segment");
    drop(store_a);

    // Cold boot on empty directory hydrates from COS.
    let dir_b = tempfile::tempdir().unwrap();
    let store_b = IndexStore::open(
        dir_b.path(),
        IndexStoreConfig {
            storage_mode: StorageMode::ObjectStore {
                backend: std::sync::Arc::clone(&backend),
                cache_dir: tempfile::tempdir().unwrap().keep(),
            },
            ..Default::default()
        },
    )
    .expect("open store B (cold hydrate)");
    assert_eq!(store_b.snapshot().segments.len(), 1);
    drop(store_b);

    // Cleanup test objects.
    let all = backend.list("").await.unwrap_or_default();
    let _ = backend.delete_batch(&all).await;
    let _ = Duration::from_secs(0);
}

//! #965 — engine-level end-to-end for the object-storage backend.
//!
//! The storage crate's own tests pin the bundle/catalog mechanics
//! (`xerj-storage` object-store suite). What only the ENGINE can prove is the
//! composition: `storage_mode_from_config` turning `storage.backend = "s3"`
//! into a per-index object namespace, the flush path uploading through the
//! real Index wiring, the per-index meta objects (settings/schema/mapping)
//! riding the same bucket, and a FRESH node — an empty data directory whose
//! only local knowledge is which indices exist — booting from the bucket and
//! serving full-text search over hydrated families.
//!
//! The object store is the in-process filesystem simulation
//! (`XERJ_TEST_OBJECT_STORE_DIR`), never a network endpoint: local testing
//! only, no credentials, no cloud.
//!
//! ```bash
//! cargo test -p xerj-engine --test object_storage_e2e -- --nocapture
//! ```

use serde_json::json;
use std::path::{Path, PathBuf};
use tempfile::TempDir;
use xerj_common::config::{Config, StorageBackendType};
use xerj_common::types::Schema;
use xerj_engine::Engine;
use xerj_query::parse_request;

/// Point the object-store simulation at `root` for the lifetime of the guard.
///
/// `Drop` (not a trailing `remove_var`) clears it so a panicked assertion
/// cannot leak the override into anything that runs after this test in the
/// same process. The variable is read ONLY in the `backend = "s3"` arm of
/// `storage_mode_from_config`, so local-mode tests never see it either way.
///
/// The variable is process-global, so the guard also holds a lock: the tests
/// in this file run on parallel threads and must not point each other's
/// engines at the wrong bucket.
struct ObjectStoreDir(#[allow(dead_code)] std::sync::MutexGuard<'static, ()>);

static OBJECT_STORE_ENV: std::sync::Mutex<()> = std::sync::Mutex::new(());

impl ObjectStoreDir {
    fn set(root: &Path) -> Self {
        let guard = OBJECT_STORE_ENV
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        std::env::set_var("XERJ_TEST_OBJECT_STORE_DIR", root);
        Self(guard)
    }
}

impl Drop for ObjectStoreDir {
    fn drop(&mut self) {
        std::env::remove_var("XERJ_TEST_OBJECT_STORE_DIR");
    }
}

/// An engine in object-storage mode over `data_dir`, sharing whatever bucket
/// `XERJ_TEST_OBJECT_STORE_DIR` names. Local defaults otherwise.
fn object_engine(data_dir: &Path) -> Engine {
    let mut config = Config::default();
    config.server.data_dir = data_dir.to_str().unwrap().to_string();
    config.storage.backend = StorageBackendType::S3;
    config.storage.s3_bucket = "e2e-bucket".to_string();
    Engine::new(config).expect("engine::new in object-store mode")
}

/// Every file under `root`, recursively, as `/`-separated paths relative to it.
fn bucket_objects(root: &Path) -> Vec<String> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else {
                out.push(path);
            }
        }
    }
    let mut files = Vec::new();
    walk(root, &mut files);
    files
        .iter()
        .map(|p| {
            p.strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/")
        })
        .collect()
}

// Multi-threaded runtime: the object-store bridges use
// `tokio::task::block_in_place`, which panics on the current-thread flavour
// `#[tokio::test]` defaults to.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_s3_index_round_trips_to_a_fresh_node() {
    let bucket = TempDir::new().unwrap();
    let _object_store = ObjectStoreDir::set(bucket.path());

    // ── Node A: create the index, write, flush. ────────────────────────────
    // The flush is the moment the segment becomes a bucket object, so this
    // block owns the node until then; dropping the engine simulates the
    // process dying right after (no clean shutdown, no lingering tasks).
    let node_a = TempDir::new().unwrap();
    {
        let engine = object_engine(node_a.path());
        engine.create_index("objs", Schema::empty()).unwrap();
        let idx = engine.get_index("objs").unwrap();
        for i in 0..3u32 {
            idx.index_document(
                Some(format!("doc-{i}")),
                json!({
                    "seq": i,
                    "body": format!("zebrula payload number {i} of the object-storage round trip"),
                }),
            )
            .await
            .unwrap();
        }
        engine.flush_index("objs").await.unwrap();
    }

    // The bucket — and nothing but the bucket — now describes the index:
    // one immutable bundle per segment (two here: the very first document
    // triggers a dynamic-mapping flush before the rest accumulate — engine
    // behaviour in local mode too, not an object-store artefact), the
    // snapshot catalogue, and the per-index meta objects that make a fresh
    // node recreate the SAME index rather than a dynamically re-mapped
    // lookalike.
    let objects = bucket_objects(bucket.path());
    assert!(
        objects.iter().all(|o| o.starts_with("xerj/indices/objs/")),
        "the per-index namespace must be <s3_prefix>/indices/<name>/, got {objects:?}"
    );
    let catalog_path = objects
        .iter()
        .find(|o| o.ends_with("/snapshot.json"))
        .expect("the flush must publish the snapshot catalogue");
    let catalog: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(bucket.path().join(catalog_path)).unwrap())
            .unwrap();
    let segment_ids: Vec<&str> = catalog["segments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap())
        .collect();
    assert!(
        !segment_ids.is_empty(),
        "the catalogue must name the flushed segments: {catalog}"
    );
    for id in &segment_ids {
        assert!(
            objects
                .iter()
                .any(|o| o == &format!("xerj/indices/objs/segments/{id}.bundle")),
            "every catalogued segment must be exactly one bundle object ({id}), got {objects:?}"
        );
    }
    // settings.json is only persisted when the create carried settings, so
    // what this index must publish is the schema and the analysis binding.
    for expected in [
        "xerj/indices/objs/meta/schema.json",
        "xerj/indices/objs/meta/analysis-binding.json",
    ] {
        assert!(
            objects.iter().any(|o| o == expected),
            "bucket must hold {expected} after the flush, got {objects:?}"
        );
    }

    // ── Node B: a fresh process with an empty data directory. ──────────────
    // Index EXISTENCE stays local in v1 (engine boot scans data_dir for
    // directories with a WAL subdir — a deployment manifest, effectively);
    // everything else — settings, schema, mapping, every segment family —
    // comes from the bucket on open.
    let node_b = TempDir::new().unwrap();
    std::fs::create_dir_all(node_b.path().join("objs").join("wal")).unwrap();
    let engine_b = object_engine(node_b.path());
    let idx = engine_b.get_index("objs").unwrap();

    // Full-text search over a hydrated family: the bundle unpacked into the
    // local segments dir, postings and all.
    let hits = idx
        .search(
            &parse_request(&json!({
                "query": { "match": { "body": "zebrula" } }
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        hits.total.value, 3,
        "the fresh node must serve the flushed documents, got {}",
        hits.total.value
    );

    let hydrated = file_count(&node_b.path().join("objs").join("segments"));
    assert!(
        hydrated >= 2,
        "the family must have been hydrated locally (postings + stored at \
         minimum), found {hydrated} files"
    );

    // ── Node B becomes the writer: the catalog advances, coherently. ───────
    idx.index_document(
        Some("doc-3".into()),
        json!({"seq": 3, "body": "zebrula payload number 3 written by the fresh node"}),
    )
    .await
    .unwrap();
    engine_b.flush_index("objs").await.unwrap();

    let after = idx
        .search(
            &parse_request(&json!({
                "query": { "match": { "body": "zebrula" } },
                "size": 0
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(after.total.value, 4, "post-flush catalog must count 4 docs");

    let objects_after = bucket_objects(bucket.path());
    let bundles_after: Vec<&String> = objects_after
        .iter()
        .filter(|o| o.starts_with("xerj/indices/objs/segments/") && o.ends_with(".bundle"))
        .collect();
    assert_eq!(
        bundles_after.len(),
        segment_ids.len() + 1,
        "node B's flush must add exactly one bundle on top of the ones it \
         booted from, got {objects_after:?}"
    );
    assert!(
        objects_after
            .iter()
            .any(|o| o.ends_with("indices/objs/snapshot.json")),
        "the catalogue object must still be there after node B published"
    );
}

/// Two nodes writing one object-store index through the real engine: node B
/// boots from node A's catalogue, A publishes again, then B flushes. Before
/// the conditional catalogue PUT, B's flush silently replaced A's catalogue
/// and A's newest document vanished from what a fresh node serves. Now B's
/// `_flush` fails with the writer conflict, B refuses further writes, and a
/// fresh node serves exactly A's documents.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_engine_writing_one_s3_index_is_fenced() {
    let bucket = TempDir::new().unwrap();
    let _object_store = ObjectStoreDir::set(bucket.path());

    let count = |idx: std::sync::Arc<xerj_engine::Index>| async move {
        idx.search(
            &parse_request(&json!({"query": {"match": {"body": "quokka"}}, "size": 0})).unwrap(),
        )
        .await
        .unwrap()
        .total
        .value
    };

    let node_a = TempDir::new().unwrap();
    let engine_a = object_engine(node_a.path());
    engine_a.create_index("shared", Schema::empty()).unwrap();
    let idx_a = engine_a.get_index("shared").unwrap();
    idx_a
        .index_document(Some("a-1".into()), json!({"body": "quokka from a one"}))
        .await
        .unwrap();
    engine_a.flush_index("shared").await.unwrap();

    // Node B: fresh disk, same bucket, boots from A's catalogue.
    let node_b = TempDir::new().unwrap();
    std::fs::create_dir_all(node_b.path().join("shared").join("wal")).unwrap();
    let engine_b = object_engine(node_b.path());
    let idx_b = engine_b.get_index("shared").unwrap();
    assert_eq!(count(idx_b.clone()).await, 1);

    // A moves the catalogue on.
    idx_a
        .index_document(Some("a-2".into()), json!({"body": "quokka from a two"}))
        .await
        .unwrap();
    engine_a.flush_index("shared").await.unwrap();

    // B writes and flushes against the version it booted from.
    idx_b
        .index_document(Some("b-1".into()), json!({"body": "quokka from b"}))
        .await
        .unwrap();
    let err = engine_b
        .flush_index("shared")
        .await
        .expect_err("the second writer's flush must fail, not report success");
    assert!(
        err.to_string().contains("object-store writer conflict"),
        "unexpected flush error: {err}"
    );
    let err = idx_b
        .index_document(Some("b-2".into()), json!({"body": "quokka again"}))
        .await
        .expect_err("a fenced index must refuse writes");
    assert!(
        err.to_string().contains("object-store writer conflict"),
        "unexpected write error: {err}"
    );
    assert!(node_b
        .path()
        .join("shared")
        .join(xerj_storage::index_store::OBJECT_STORE_FENCE_FILE)
        .exists());

    // The winner keeps working.
    idx_a
        .index_document(Some("a-3".into()), json!({"body": "quokka from a three"}))
        .await
        .unwrap();
    engine_a.flush_index("shared").await.unwrap();
    drop(engine_a);

    // The documented recovery on node B: stop it, move the index directory
    // aside, leave an empty `wal/` so the node still knows the index exists,
    // restart. The index hydrates the winner's view: A's three documents,
    // none of B's.
    drop(idx_b);
    drop(engine_b);
    std::fs::rename(
        node_b.path().join("shared"),
        node_b.path().join("shared.fenced"),
    )
    .unwrap();
    std::fs::create_dir_all(node_b.path().join("shared").join("wal")).unwrap();
    let engine_b = object_engine(node_b.path());
    let idx_b = engine_b.get_index("shared").unwrap();
    assert_eq!(
        count(idx_b.clone()).await,
        3,
        "the recovered node must serve A's three documents and none of B's"
    );
    idx_b
        .index_document(Some("b-4".into()), json!({"body": "quokka after recovery"}))
        .await
        .expect("the recovered node is the writer now");
    engine_b.flush_index("shared").await.unwrap();
    assert_eq!(count(idx_b).await, 4);
}

/// COS engine config sharing the simulated bucket directory (`XERJ_TEST_OBJECT_STORE_DIR`).
fn cos_object_engine(data_dir: &Path) -> Engine {
    let mut config = Config::default();
    config.server.data_dir = data_dir.to_str().unwrap().to_string();
    config.storage.backend = StorageBackendType::Cos;
    config.storage.cos_bucket = "cos-e2e-1250000000".to_string();
    config.storage.cos_region = "ap-guangzhou".to_string();
    Engine::new(config).expect("engine::new in COS object-store mode")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cos_index_round_trips_to_a_fresh_node() {
    let bucket = TempDir::new().unwrap();
    let _object_store = ObjectStoreDir::set(bucket.path());

    // Node A: create index, write documents across two flushes, verify COS
    // sequential catalog + mirror + bundles land cleanly.
    let node_a = TempDir::new().unwrap();
    {
        let engine = cos_object_engine(node_a.path());
        engine.create_index("coslogs", Schema::empty()).unwrap();
        let idx = engine.get_index("coslogs").unwrap();
        for i in 0..4u32 {
            idx.index_document(
                Some(format!("cos-{i}")),
                json!({
                    "seq": i,
                    "group": if i % 2 == 0 { "even" } else { "odd" },
                    "body": format!("tencent cos persistence roundtrip document {i}"),
                }),
            )
            .await
            .unwrap();
        }
        engine.flush_index("coslogs").await.unwrap();
        for i in 4..6u32 {
            idx.index_document(
                Some(format!("cos-{i}")),
                json!({
                    "seq": i,
                    "group": if i % 2 == 0 { "even" } else { "odd" },
                    "body": format!("tencent cos persistence second flush {i}"),
                }),
            )
            .await
            .unwrap();
        }
        engine.flush_index("coslogs").await.unwrap();
    }

    let objects = bucket_objects(bucket.path());
    assert!(
        objects
            .iter()
            .all(|o| o.starts_with("xerj/indices/coslogs/")),
        "per-index COS namespace must be <cos_prefix>/indices/<name>/, got {objects:?}"
    );
    assert!(
        objects
            .iter()
            .any(|o| o.contains("/catalogs/seq-00000000000000000001.json")),
        "COS flush must write immutable sequential catalog objects: {objects:?}"
    );
    assert!(
        objects.iter().any(|o| o.ends_with("/snapshot.json")),
        "COS flush must write best-effort snapshot.json mirror: {objects:?}"
    );

    // Node B: fresh empty disk with only the empty wal/ directory boots and
    // hydrates from the COS sequential catalog, serving identical search and
    // terms aggregation results.
    let node_b = TempDir::new().unwrap();
    std::fs::create_dir_all(node_b.path().join("coslogs").join("wal")).unwrap();
    let engine_b = cos_object_engine(node_b.path());
    let idx_b = engine_b.get_index("coslogs").unwrap();

    let req = parse_request(&json!({
        "query": {"match": {"body": "persistence"}},
        "size": 10,
        "aggs": {"by_group": {"terms": {"field": "group.keyword"}}}
    }))
    .unwrap();
    let res = idx_b.search(&req).await.unwrap();
    assert_eq!(res.total.value, 6, "fresh COS node must serve all 6 docs");
    assert_eq!(
        file_count(
            &node_b
                .path()
                .join("coslogs")
                .join(xerj_storage::bundle::BUNDLE_TMP_DIR)
        ),
        0,
        ".bundle_tmp must be clean after hydration"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_engine_writing_one_cos_index_is_fenced() {
    let bucket = TempDir::new().unwrap();
    let _object_store = ObjectStoreDir::set(bucket.path());

    let count = |idx: std::sync::Arc<xerj_engine::Index>| async move {
        idx.search(
            &parse_request(&json!({"query": {"match": {"body": "pangolin"}}, "size": 0})).unwrap(),
        )
        .await
        .unwrap()
        .total
        .value
    };

    let node_a = TempDir::new().unwrap();
    let engine_a = cos_object_engine(node_a.path());
    engine_a.create_index("cosshared", Schema::empty()).unwrap();
    let idx_a = engine_a.get_index("cosshared").unwrap();
    idx_a
        .index_document(Some("a-1".into()), json!({"body": "pangolin from a one"}))
        .await
        .unwrap();
    engine_a.flush_index("cosshared").await.unwrap();

    // Node B boots from A's COS sequential catalog.
    let node_b = TempDir::new().unwrap();
    std::fs::create_dir_all(node_b.path().join("cosshared").join("wal")).unwrap();
    let engine_b = cos_object_engine(node_b.path());
    let idx_b = engine_b.get_index("cosshared").unwrap();
    assert_eq!(count(idx_b.clone()).await, 1);

    // A advances the sequential catalog.
    idx_a
        .index_document(Some("a-2".into()), json!({"body": "pangolin from a two"}))
        .await
        .unwrap();
    engine_a.flush_index("cosshared").await.unwrap();

    // B attempts to flush from its stale seq -> refused and fenced.
    idx_b
        .index_document(Some("b-1".into()), json!({"body": "pangolin from b"}))
        .await
        .unwrap();
    let err = engine_b
        .flush_index("cosshared")
        .await
        .expect_err("second COS writer must be fenced on flush");
    assert!(
        err.to_string().contains("object-store writer conflict"),
        "unexpected flush error: {err}"
    );
    assert!(node_b
        .path()
        .join("cosshared")
        .join(xerj_storage::index_store::OBJECT_STORE_FENCE_FILE)
        .exists());

    // Winner A continues cleanly and fresh recovery on B serves A's exact view.
    idx_a
        .index_document(Some("a-3".into()), json!({"body": "pangolin from a three"}))
        .await
        .unwrap();
    engine_a.flush_index("cosshared").await.unwrap();
    drop(engine_a);
    drop(idx_b);
    drop(engine_b);

    std::fs::rename(
        node_b.path().join("cosshared"),
        node_b.path().join("cosshared.fenced"),
    )
    .unwrap();
    std::fs::create_dir_all(node_b.path().join("cosshared").join("wal")).unwrap();
    let engine_b = cos_object_engine(node_b.path());
    let idx_b = engine_b.get_index("cosshared").unwrap();
    assert_eq!(count(idx_b).await, 3);
}

/// COS E2E: HNSW vector snapshot persistence (`vectors/hnsw-<seq>.bundle`),
/// completely empty-disk COS index auto-discovery (`cos_auto_discover_indices = true`),
/// and safe-ordered COS namespace purge on drop (`cos_delete_on_index_drop = true`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cos_auto_discover_vector_snapshot_and_purge() {
    let bucket = TempDir::new().unwrap();
    let _object_store = ObjectStoreDir::set(bucket.path());

    // Node A: create vector index, ingest docs with dense_vector, flush + save HNSW.
    let node_a = TempDir::new().unwrap();
    {
        use xerj_common::types::{FieldConfig, FieldType};
        let engine_a = cos_object_engine(node_a.path());
        let mut schema = Schema::empty();
        let mut vf = FieldConfig::new("emb", FieldType::Vector);
        vf.options.dimensions = Some(4);
        vf.options.similarity = Some("cosine".to_string());
        schema.fields.push(vf);
        engine_a.create_index("cosvec", schema).unwrap();
        let idx = engine_a.get_index("cosvec").unwrap();
        idx.index_document(
            Some("v1".into()),
            json!({"body": "alpha vector doc", "emb": [1.0, 0.0, 0.0, 0.0]}),
        )
        .await
        .unwrap();
        idx.index_document(
            Some("v2".into()),
            json!({"body": "beta vector doc", "emb": [0.0, 1.0, 0.0, 0.0]}),
        )
        .await
        .unwrap();
        engine_a.flush_index("cosvec").await.unwrap();
        idx.save_hnsw_to_disk().await.unwrap();
    }

    let objects = bucket_objects(bucket.path());
    assert!(
        objects
            .iter()
            .any(|o| o.contains("/vectors/hnsw-") && o.ends_with(".bundle")),
        "HNSW vector snapshot bundle must be uploaded to COS: {objects:?}"
    );

    // Node B: COMPLETELY EMPTY data_dir (no pre-created wal/ directory!) with
    // `cos_auto_discover_indices = true` discovers `cosvec`, hydrates segments
    // AND `hnsw/graph.bin` + `hnsw/ids.json`, and serves kNN + text queries.
    let node_b = TempDir::new().unwrap();
    let mut cfg_b = Config::default();
    cfg_b.server.data_dir = node_b.path().to_str().unwrap().to_string();
    cfg_b.storage.backend = StorageBackendType::Cos;
    cfg_b.storage.cos_bucket = "cos-e2e-1250000000".to_string();
    cfg_b.storage.cos_region = "ap-guangzhou".to_string();
    cfg_b.storage.cos_auto_discover_indices = true;
    cfg_b.storage.cos_delete_on_index_drop = true;

    let engine_b = Engine::new(cfg_b).expect("stateless empty-disk COS auto-discover boot");
    let idx_b = engine_b
        .get_index("cosvec")
        .expect("cosvec must be auto-discovered from COS");
    assert!(
        node_b
            .path()
            .join("cosvec")
            .join("hnsw")
            .join("graph.bin")
            .exists(),
        "HNSW graph.bin must be hydrated from COS vector bundle"
    );
    assert!(
        node_b
            .path()
            .join("cosvec")
            .join("hnsw")
            .join("ids.json")
            .exists(),
        "HNSW ids.json must be hydrated from COS vector bundle"
    );

    let knn_req = parse_request(&json!({
        "knn": {
            "field": "emb",
            "query_vector": [0.99, 0.01, 0.0, 0.0],
            "k": 2,
            "num_candidates": 4
        }
    }))
    .unwrap();
    let knn_res = idx_b.search(&knn_req).await.unwrap();
    assert_eq!(knn_res.hits.len(), 2);
    assert_eq!(knn_res.hits[0].id, "v1");

    // Dropping the index with `cos_delete_on_index_drop = true` purges COS namespace.
    drop(idx_b);
    engine_b.delete_index("cosvec").await.unwrap();
    let remaining: Vec<String> = bucket_objects(bucket.path())
        .into_iter()
        .filter(|o| o.starts_with("xerj/indices/cosvec/"))
        .collect();
    assert!(
        remaining.is_empty(),
        "cos_delete_on_index_drop must purge the entire COS namespace: {remaining:?}"
    );
}

/// Files in `dir` (0 when the dir does not exist yet).
fn file_count(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .map(|d| d.flatten().count())
        .unwrap_or(0)
}

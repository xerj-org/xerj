//! Issue #3745: snapshot create/restore must be something a recovery can
//! rely on.
//!
//! * Restore stages and verifies the snapshot before touching the live index:
//!   a flipped byte in a snapshot file is refused and the live index keeps
//!   every document (on main the live directory was deleted first).
//! * A restore whose reopen fails puts the previous directory and handle back.
//! * The manifest lists what was copied, not what was asked for, and says
//!   PARTIAL / FAILED when an index is missing.
//! * A snapshot taken under a concurrent writer and force-merge restores with
//!   no duplicated or lost acknowledged documents.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use xerj_common::config::Config;
use xerj_common::types::Schema;
use xerj_engine::Engine;
use xerj_query::parse_request;

fn make_engine(dir: &TempDir) -> Engine {
    let mut config = Config::default();
    config.server.data_dir = dir.path().to_str().unwrap().to_string();
    Engine::new(config).expect("engine::new")
}

async fn count(engine: &Engine, index: &str) -> u64 {
    let req = parse_request(&json!({
        "query": {"match_all": {}},
        "size": 0,
        "track_total_hits": true
    }))
    .unwrap();
    engine
        .get_index(index)
        .expect("index is open")
        .search(&req)
        .await
        .unwrap()
        .total
        .value
}

async fn index_docs(engine: &Engine, index: &str, from: usize, to: usize) {
    let idx = engine.get_index(index).unwrap();
    for i in from..to {
        idx.index_document(
            Some(format!("d{i}")),
            json!({"n": i, "body": "hello world"}),
        )
        .await
        .unwrap();
    }
}

fn read_manifest(snap: &std::path::Path) -> Value {
    serde_json::from_slice(&std::fs::read(snap.join("manifest.json")).unwrap()).unwrap()
}

fn write_manifest(snap: &std::path::Path, m: &Value) {
    std::fs::write(snap.join("manifest.json"), serde_json::to_vec(m).unwrap()).unwrap();
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn restore_dir_is_clean(dir: &TempDir) -> bool {
    let root = dir.path().join(xerj_engine::engine::SNAPSHOT_RESTORE_DIR);
    match std::fs::read_dir(&root) {
        Ok(mut rd) => rd.next().is_none(),
        Err(_) => true,
    }
}

/// The largest regular file under `dir/segments` (a `.seg`).
fn a_segment_file(dir: &std::path::Path) -> std::path::PathBuf {
    let mut best: Option<(u64, std::path::PathBuf)> = None;
    for e in std::fs::read_dir(dir.join("segments")).unwrap().flatten() {
        let p = e.path();
        if p.extension().and_then(|x| x.to_str()) != Some("seg") {
            continue;
        }
        let len = e.metadata().unwrap().len();
        if best.as_ref().is_none_or(|(l, _)| len > *l) {
            best = Some((len, p));
        }
    }
    best.expect("snapshot holds a .seg file").1
}

#[tokio::test]
async fn flipped_byte_in_snapshot_is_refused_and_live_index_keeps_every_doc() {
    let dir = TempDir::new().unwrap();
    let engine = make_engine(&dir);
    let repo = dir.path().join("repo");
    let repo_path = repo.to_str().unwrap();

    engine.create_index("logs", Schema::empty()).unwrap();
    index_docs(&engine, "logs", 0, 50).await;
    engine.flush_index("logs").await.unwrap();
    engine
        .create_snapshot(repo_path, "s1", Some(vec!["logs".into()]))
        .await
        .unwrap();

    // Ten more documents after the snapshot: the live index has 60.
    index_docs(&engine, "logs", 50, 60).await;
    assert_eq!(count(&engine, "logs").await, 60);

    // Bit rot in the repository.
    let seg = a_segment_file(&repo.join("s1").join("logs"));
    let mut bytes = std::fs::read(&seg).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0xff;
    std::fs::write(&seg, &bytes).unwrap();

    let err = engine
        .restore_snapshot(repo_path, "s1", Some(vec!["logs".into()]))
        .await
        .expect_err("a corrupt snapshot must not restore");
    let msg = format!("{err}");
    assert!(msg.contains("checksum"), "error names the cause: {msg}");
    assert!(
        msg.contains("sha256 mismatch"),
        "error names the file: {msg}"
    );

    // The live index was not touched: still open, still 60 documents.
    assert_eq!(
        count(&engine, "logs").await,
        60,
        "the live index must survive a refused restore"
    );
    assert!(restore_dir_is_clean(&dir), "staging copy cleaned up");

    // A restart sees the same 60 documents (nothing on disk was swapped).
    drop(engine);
    let engine = make_engine(&dir);
    assert_eq!(count(&engine, "logs").await, 60);
}

#[tokio::test]
async fn truncated_or_extra_snapshot_file_is_refused() {
    let dir = TempDir::new().unwrap();
    let engine = make_engine(&dir);
    let repo = dir.path().join("repo");
    let repo_path = repo.to_str().unwrap();

    engine.create_index("a", Schema::empty()).unwrap();
    index_docs(&engine, "a", 0, 20).await;
    engine.flush_index("a").await.unwrap();
    engine
        .create_snapshot(repo_path, "s1", Some(vec!["a".into()]))
        .await
        .unwrap();
    engine
        .create_snapshot(repo_path, "s2", Some(vec!["a".into()]))
        .await
        .unwrap();
    index_docs(&engine, "a", 20, 25).await;

    // s1: a truncated segment.
    let seg = a_segment_file(&repo.join("s1").join("a"));
    let bytes = std::fs::read(&seg).unwrap();
    std::fs::write(&seg, &bytes[..bytes.len() - 1]).unwrap();
    let msg = format!(
        "{}",
        engine
            .restore_snapshot(repo_path, "s1", None)
            .await
            .unwrap_err()
    );
    assert!(msg.contains("bytes, expected"), "{msg}");

    // s2: a file that is not in the manifest (a stray orphan segment would be
    // resurrected on open and duplicate documents).
    std::fs::write(repo.join("s2").join("a").join("stray"), b"x").unwrap();
    let msg = format!(
        "{}",
        engine
            .restore_snapshot(repo_path, "s2", None)
            .await
            .unwrap_err()
    );
    assert!(msg.contains("not in the manifest"), "{msg}");

    assert_eq!(count(&engine, "a").await, 25, "live index untouched");
    assert!(restore_dir_is_clean(&dir));
}

#[tokio::test]
async fn failed_reopen_after_verified_copy_puts_the_previous_index_back() {
    let dir = TempDir::new().unwrap();
    let engine = make_engine(&dir);
    let repo = dir.path().join("repo");
    let repo_path = repo.to_str().unwrap();

    engine.create_index("m", Schema::empty()).unwrap();
    index_docs(&engine, "m", 0, 30).await;
    engine
        .create_snapshot(repo_path, "s1", Some(vec!["m".into()]))
        .await
        .unwrap();
    index_docs(&engine, "m", 30, 40).await;

    // A snapshot whose checksums are consistent but whose mapping blob does
    // not parse: verification passes, the reopen fails (#202 refuses to serve
    // an index with a reduced mapping).
    let snap = repo.join("s1");
    let bad = b"{ not json";
    std::fs::write(snap.join("m").join("es_mapping.json"), bad).unwrap();
    let mut manifest = read_manifest(&snap);
    manifest["xerj_files"]["m"]["es_mapping.json"] =
        json!({"size": bad.len(), "sha256": sha256_hex(bad)});
    write_manifest(&snap, &manifest);

    let err = engine
        .restore_snapshot(repo_path, "s1", None)
        .await
        .expect_err("reopen fails");
    let msg = format!("{err}");
    assert!(msg.contains("kept its previous data"), "{msg}");

    // The previous handle is back in service with all 40 documents, and it
    // still accepts writes.
    assert_eq!(count(&engine, "m").await, 40);
    index_docs(&engine, "m", 40, 41).await;
    assert_eq!(count(&engine, "m").await, 41);
    assert!(restore_dir_is_clean(&dir));

    drop(engine);
    let engine = make_engine(&dir);
    assert_eq!(
        count(&engine, "m").await,
        41,
        "the previous copy is on disk"
    );
}

#[tokio::test]
async fn verified_restore_rolls_back_and_cleans_up() {
    let dir = TempDir::new().unwrap();
    let engine = make_engine(&dir);
    let repo = dir.path().join("repo");
    let repo_path = repo.to_str().unwrap();

    engine.create_index("r", Schema::empty()).unwrap();
    index_docs(&engine, "r", 0, 30).await;
    engine.flush_index("r").await.unwrap();
    index_docs(&engine, "r", 30, 35).await; // memtable + WAL only
    let resp = engine
        .create_snapshot(repo_path, "s1", Some(vec!["r".into()]))
        .await
        .unwrap();
    assert_eq!(resp["state"], "SUCCESS");
    assert!(
        resp.get("xerj_files").is_none(),
        "per-file digests stay out of the response"
    );
    let manifest = read_manifest(&repo.join("s1"));
    let files = manifest["xerj_files"]["r"].as_object().unwrap();
    assert!(
        files.keys().any(|k| k.starts_with("segments/")),
        "{files:?}"
    );
    assert!(files
        .values()
        .all(|f| f["sha256"].as_str().unwrap().len() == 64));

    index_docs(&engine, "r", 35, 50).await;
    assert_eq!(count(&engine, "r").await, 50);
    let restored = engine
        .restore_snapshot(repo_path, "s1", None)
        .await
        .unwrap();
    assert_eq!(restored, vec!["r".to_string()]);
    assert_eq!(count(&engine, "r").await, 35);
    assert!(restore_dir_is_clean(&dir));

    // Restoring an index that no longer exists creates it.
    engine.delete_index("r").await.unwrap();
    engine
        .restore_snapshot(repo_path, "s1", None)
        .await
        .unwrap();
    assert_eq!(count(&engine, "r").await, 35);
}

#[tokio::test]
async fn legacy_snapshot_without_checksums_still_restores() {
    let dir = TempDir::new().unwrap();
    let engine = make_engine(&dir);
    let repo = dir.path().join("repo");
    let repo_path = repo.to_str().unwrap();

    engine.create_index("old", Schema::empty()).unwrap();
    index_docs(&engine, "old", 0, 12).await;
    engine
        .create_snapshot(repo_path, "s1", Some(vec!["old".into()]))
        .await
        .unwrap();
    // What a pre-#3745 build (or a Corpus Hub pack built by one) wrote.
    let snap = repo.join("s1");
    let mut manifest = read_manifest(&snap);
    manifest.as_object_mut().unwrap().remove("xerj_files");
    write_manifest(&snap, &manifest);

    index_docs(&engine, "old", 12, 20).await;
    engine
        .restore_snapshot(repo_path, "s1", None)
        .await
        .unwrap();
    assert_eq!(count(&engine, "old").await, 12);
}

#[tokio::test]
async fn manifest_lists_what_was_copied_and_reports_partial() {
    let dir = TempDir::new().unwrap();
    let engine = make_engine(&dir);
    let repo = dir.path().join("repo");
    let repo_path = repo.to_str().unwrap();

    engine.create_index("a", Schema::empty()).unwrap();
    index_docs(&engine, "a", 0, 3).await;

    let partial = engine
        .create_snapshot(repo_path, "p", Some(vec!["a".into(), "ghost".into()]))
        .await
        .unwrap();
    assert_eq!(partial["state"], "PARTIAL", "{partial}");
    assert_eq!(partial["indices"], json!(["a"]), "only what was copied");
    assert_eq!(partial["failures"][0]["index"], "ghost");
    assert_eq!(partial["shards"]["total"], 2);
    assert_eq!(partial["shards"]["successful"], 1);
    assert_eq!(partial["shards"]["failed"], 1);
    assert_eq!(read_manifest(&repo.join("p"))["state"], "PARTIAL");

    let failed = engine
        .create_snapshot(repo_path, "f", Some(vec!["ghost".into()]))
        .await
        .unwrap();
    assert_eq!(failed["state"], "FAILED", "{failed}");
    assert_eq!(failed["indices"], json!([]));

    // The PARTIAL snapshot restores the index it does hold.
    engine.restore_snapshot(repo_path, "p", None).await.unwrap();
    assert_eq!(count(&engine, "a").await, 3);
}

/// A snapshot taken while a writer flushes small segments and a merger keeps
/// force-merging them. Every attempt either copies one coherent catalogue or
/// retries; the restored index must hold no duplicates (orphan merge output
/// would be resurrected next to its inputs) and no fewer documents than were
/// acknowledged before the snapshot started.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn snapshot_under_concurrent_writes_and_merges_restores_consistently() {
    let dir = TempDir::new().unwrap();
    let engine = make_engine(&dir);
    let repo = dir.path().join("repo");
    let repo_path = repo.to_str().unwrap().to_string();
    engine.create_index("busy", Schema::empty()).unwrap();
    index_docs(&engine, "busy", 0, 200).await;
    engine.flush_index("busy").await.unwrap();

    let acked = Arc::new(AtomicU64::new(200));
    let stop = Arc::new(AtomicBool::new(false));
    let writer = {
        let (engine, acked, stop) = (engine.clone(), acked.clone(), stop.clone());
        tokio::spawn(async move {
            let mut i = 200usize;
            while !stop.load(Ordering::Acquire) {
                index_docs(&engine, "busy", i, i + 25).await;
                i += 25;
                acked.store(i as u64, Ordering::Release);
                engine.flush_index("busy").await.unwrap();
            }
        })
    };
    let merger = {
        let (engine, stop) = (engine.clone(), stop.clone());
        tokio::spawn(async move {
            while !stop.load(Ordering::Acquire) {
                let _ = engine.get_index("busy").unwrap().force_merge(1).await;
                tokio::task::yield_now().await;
            }
        })
    };
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    let mut states = Vec::new();
    for round in 0..3 {
        let before = acked.load(Ordering::Acquire);
        let snap = engine
            .create_snapshot(&repo_path, &format!("s{round}"), Some(vec!["busy".into()]))
            .await
            .unwrap();
        let after = acked.load(Ordering::Acquire);
        states.push((before, after, snap["state"].as_str().unwrap().to_string()));
    }
    stop.store(true, Ordering::Release);
    writer.await.unwrap();
    merger.await.unwrap();

    for (round, (before, after, state)) in states.into_iter().enumerate() {
        if state != "SUCCESS" {
            // Allowed under extreme contention, but then it must say so and
            // list nothing it did not copy.
            let m = read_manifest(&repo.join(format!("s{round}")));
            assert_eq!(m["indices"], json!([]), "{m}");
            continue;
        }
        engine
            .restore_snapshot(&repo_path, &format!("s{round}"), None)
            .await
            .unwrap();
        let n = count(&engine, "busy").await;
        let live = engine.get_index("busy").unwrap().live_doc_count();
        assert!(
            n >= before && n <= after + 25,
            "round {round}: restored {n} docs, acked {before}..{after}"
        );
        assert_eq!(n, live, "round {round}: search total and live count agree");
    }
}

/// #3745 review finding 1: while a restore swap waits for in-flight holders
/// of the old handle, the name is missing from the index map. An auto-create
/// (what a bulk or index request does for an unknown name) used to open a
/// second store over the still-live directory in that window. The swap now
/// reserves the name the way a delete does, so the auto-create is refused
/// and the restore lands cleanly.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restore_swap_reserves_the_name_against_auto_create() {
    let dir = TempDir::new().unwrap();
    let engine = make_engine(&dir);
    let repo = dir.path().join("repo");
    let repo_path = repo.to_str().unwrap().to_string();

    engine.create_index("live", Schema::empty()).unwrap();
    index_docs(&engine, "live", 0, 20).await;
    engine
        .create_snapshot(&repo_path, "s1", Some(vec!["live".into()]))
        .await
        .unwrap();
    index_docs(&engine, "live", 20, 30).await;

    // An in-flight request: holding the handle makes the swap wait in its
    // quiesce window (up to 3 s) with the name out of the index map.
    let held = engine.get_index("live").unwrap();
    let restore = {
        let (engine, repo_path) = (engine.clone(), repo_path.clone());
        tokio::spawn(async move { engine.restore_snapshot(&repo_path, "s1", None).await })
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while engine.get_index("live").is_ok() {
        assert!(std::time::Instant::now() < deadline, "swap never started");
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    let raced = engine.get_or_create_index("live");
    assert!(
        raced.is_err(),
        "auto-create during the restore swap must be refused"
    );
    drop(raced);
    drop(held);

    let restored = restore.await.unwrap().expect("restore succeeds");
    assert_eq!(restored, vec!["live".to_string()]);
    assert_eq!(count(&engine, "live").await, 20);
    assert!(restore_dir_is_clean(&dir));
    // The reservation is released: the name is usable again afterwards.
    index_docs(&engine, "live", 100, 101).await;
    assert_eq!(count(&engine, "live").await, 21);
}

/// #3745 review round 2, finding A: the swap waits for in-flight holders of
/// the old handle after the handle has left the index map. That wait was the
/// first await point of the restore, and the HTTP handler awaited the restore
/// directly, so a client disconnect (which drops the request future) dropped
/// it there: the old handle was never put back, the name reservation was
/// released, and the index answered 404 while its directory stayed in place
/// for the next auto-create to overwrite. The restore now runs on its own
/// task, so dropping the caller's future does not stop it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restore_whose_caller_goes_away_mid_swap_still_finishes() {
    let dir = TempDir::new().unwrap();
    let engine = make_engine(&dir);
    let repo = dir.path().join("repo");
    let repo_path = repo.to_str().unwrap().to_string();

    engine.create_index("dropped", Schema::empty()).unwrap();
    index_docs(&engine, "dropped", 0, 20).await;
    engine
        .create_snapshot(&repo_path, "s1", Some(vec!["dropped".into()]))
        .await
        .unwrap();
    index_docs(&engine, "dropped", 20, 30).await;

    // An in-flight request holds the handle, so the swap waits in its
    // quiesce window. Staging is synchronous, so the first poll of the
    // restore always reaches that wait; the timeout then drops the future
    // there, the way a client disconnect does.
    let held = engine.get_index("dropped").unwrap();
    let cancelled = tokio::time::timeout(
        std::time::Duration::from_millis(100),
        engine.restore_snapshot(&repo_path, "s1", None),
    )
    .await;
    assert!(cancelled.is_err(), "the caller gave up mid-swap");
    drop(held);

    // The restore carries on without its caller and lands.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while engine.get_index("dropped").is_err() || !restore_dir_is_clean(&dir) {
        assert!(
            std::time::Instant::now() < deadline,
            "a restore whose caller went away left the index offline \
             (open: {}) or its staging copy behind (clean: {})",
            engine.get_index("dropped").is_ok(),
            restore_dir_is_clean(&dir)
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(
        count(&engine, "dropped").await,
        20,
        "the snapshot's documents"
    );
    // The name was released, and writes reach the restored index.
    index_docs(&engine, "dropped", 100, 101).await;
    assert_eq!(count(&engine, "dropped").await, 21);
}

/// #3745 review finding 3: taking a snapshot again under an existing name
/// used to clear the previous copy index by index before the new copy had
/// succeeded, and then wrote a FAILED manifest over the good one. Now an
/// attempt that is not SUCCESS leaves the previous snapshot as it was, and a
/// SUCCESS replaces it whole.
#[tokio::test]
async fn retaking_a_snapshot_name_keeps_the_previous_copy_until_the_new_one_succeeds() {
    let dir = TempDir::new().unwrap();
    let engine = make_engine(&dir);
    let repo = dir.path().join("repo");
    let repo_path = repo.to_str().unwrap();

    engine.create_index("n", Schema::empty()).unwrap();
    index_docs(&engine, "n", 0, 12).await;
    let first = engine
        .create_snapshot(repo_path, "nightly", Some(vec!["n".into()]))
        .await
        .unwrap();
    assert_eq!(first["state"], "SUCCESS");
    let first_manifest = std::fs::read(repo.join("nightly").join("manifest.json")).unwrap();

    // A failed attempt under the same name.
    let failed = engine
        .create_snapshot(repo_path, "nightly", Some(vec!["ghost".into()]))
        .await
        .unwrap();
    assert_eq!(failed["state"], "FAILED", "{failed}");
    assert_eq!(failed["previous_snapshot_kept"], true, "{failed}");
    assert_eq!(
        std::fs::read(repo.join("nightly").join("manifest.json")).unwrap(),
        first_manifest,
        "the previous manifest is untouched"
    );

    // The previous snapshot still restores, verified.
    index_docs(&engine, "n", 12, 20).await;
    engine
        .restore_snapshot(repo_path, "nightly", None)
        .await
        .expect("previous snapshot still restores");
    assert_eq!(count(&engine, "n").await, 12);

    // A successful retake replaces it whole, and leaves no build or
    // replaced directories in the repository.
    index_docs(&engine, "n", 12, 15).await;
    let again = engine
        .create_snapshot(repo_path, "nightly", Some(vec!["n".into()]))
        .await
        .unwrap();
    assert_eq!(again["state"], "SUCCESS");
    assert!(again.get("previous_snapshot_kept").is_none());
    let leftovers: Vec<String> = std::fs::read_dir(&repo)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n != "nightly")
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
    index_docs(&engine, "n", 15, 18).await;
    engine
        .restore_snapshot(repo_path, "nightly", None)
        .await
        .unwrap();
    assert_eq!(count(&engine, "n").await, 15);
}

/// #3745 review finding 4: the restore swap calls `abort_background_tasks`,
/// which also cancels the HNSW stale rebuild. Putting the handle back after a
/// rollback only resumed merges, so the ANN path stayed on brute force until
/// restart. `resume_background_tasks` (what the rollback now calls) restarts
/// the rebuild.
#[tokio::test]
async fn resume_after_abort_restarts_the_hnsw_stale_rebuild() {
    use xerj_common::types::{FieldConfig, FieldType};
    let dir = TempDir::new().unwrap();
    let mut schema = Schema::empty();
    let mut vf = FieldConfig::new("v", FieldType::Vector);
    vf.options.dimensions = Some(4);
    vf.options.similarity = Some("cosine".to_string());
    schema.fields.push(vf);
    {
        let engine = make_engine(&dir);
        engine.create_index("vecs", schema).unwrap();
        let idx = engine.get_index("vecs").unwrap();
        for i in 0..6 {
            idx.index_document(Some(format!("d{i}")), json!({ "v": [i, 1.0, 0.5, 0.25] }))
                .await
                .unwrap();
        }
        idx.flush().await.unwrap();
    }
    // Forge the unclean-shutdown stamp mismatch so the graph loads stale.
    let ids_path = dir.path().join("vecs").join("hnsw").join("ids.json");
    let mut ids: Value = serde_json::from_slice(&std::fs::read(&ids_path).unwrap()).unwrap();
    ids["seq_no"] = json!(999_999u64);
    std::fs::write(&ids_path, serde_json::to_vec(&ids).unwrap()).unwrap();

    // Current-thread runtime: the rebuild spawned at open has not run yet,
    // so this abort cancels it before it can clear `stale`.
    let engine = make_engine(&dir);
    let idx = engine.get_index("vecs").unwrap();
    idx.abort_background_tasks();
    assert_eq!(idx.hnsw_stats().await["stale"], json!(true));

    idx.resume_background_tasks();
    idx.await_hnsw_rebuild().await;
    let stats = idx.hnsw_stats().await;
    assert_eq!(stats["stale"], json!(false), "rebuild ran again: {stats}");
    assert_eq!(stats["rebuilding"], json!(false), "{stats}");
}

/// #3745 boot cleanup: orphaned `_restore/<uuid>/` staging directories (where
/// `old/` is absent or empty) are swept on `Engine::new`, while any `<uuid>/`
/// whose `old/` still holds a previous index copy from an interrupted rollback
/// is preserved intact.
#[tokio::test]
async fn boot_sweeps_orphaned_restore_staging_and_preserves_rollback_old_dir() {
    let dir = TempDir::new().unwrap();
    {
        let engine = make_engine(&dir);
        engine.create_index("live", Schema::empty()).unwrap();
        index_docs(&engine, "live", 0, 10).await;
        engine.flush_index("live").await.unwrap();
    }

    let restore_root = dir.path().join(xerj_engine::engine::SNAPSHOT_RESTORE_DIR);
    // Orphan 1: interrupted during staging (only `new/` exists).
    let orphan_new = restore_root.join("11111111111111111111111111111111");
    std::fs::create_dir_all(orphan_new.join("new/live")).unwrap();
    std::fs::write(orphan_new.join("new/live/staged.seg"), b"staged").unwrap();

    // Orphan 2: `old/` exists but is empty (old copy was already retired).
    let orphan_empty_old = restore_root.join("22222222222222222222222222222222");
    std::fs::create_dir_all(orphan_empty_old.join("old")).unwrap();
    std::fs::create_dir_all(orphan_empty_old.join("failed/live")).unwrap();
    std::fs::write(orphan_empty_old.join("failed/live/bad.seg"), b"bad").unwrap();

    // Preserved: non-empty `old/<index>` from an interrupted rollback.
    let kept_rollback = restore_root.join("33333333333333333333333333333333");
    std::fs::create_dir_all(kept_rollback.join("old/live/wal")).unwrap();
    std::fs::write(
        kept_rollback.join("old/live/wal/0001.wal"),
        b"previous-copy",
    )
    .unwrap();

    {
        let engine = make_engine(&dir);
        assert!(
            !orphan_new.exists(),
            "orphaned _restore/<uuid>/new/ staging dir must be removed on boot"
        );
        assert!(
            !orphan_empty_old.exists(),
            "orphaned _restore/<uuid>/ with empty old/ must be removed on boot"
        );
        assert!(
            kept_rollback.exists(),
            "_restore/<uuid>/ with non-empty old/ must be preserved on boot"
        );
        assert_eq!(
            std::fs::read(kept_rollback.join("old/live/wal/0001.wal")).unwrap(),
            b"previous-copy"
        );
        assert!(
            restore_root.exists(),
            "_restore root stays while rollback backup exists"
        );
        assert_eq!(count(&engine, "live").await, 10);
    }

    // Once the rollback backup is gone and only an orphan remains, boot
    // removes the orphan and removes `_restore/` itself.
    std::fs::remove_dir_all(&kept_rollback).unwrap();
    let orphan_again = restore_root.join("44444444444444444444444444444444");
    std::fs::create_dir_all(orphan_again.join("new/live")).unwrap();
    std::fs::write(orphan_again.join("new/live/staged.seg"), b"staged").unwrap();

    let engine = make_engine(&dir);
    assert!(
        !restore_root.exists(),
        "empty _restore root must be removed on boot once all staging dirs are swept"
    );
    assert_eq!(count(&engine, "live").await, 10);
}

#[tokio::test]
async fn verify_snapshot_checks_checksums_and_legacy_without_modifying_live_index() {
    let dir = TempDir::new().unwrap();
    let engine = make_engine(&dir);
    let repo = dir.path().join("repo");
    let repo_path = repo.to_str().unwrap();

    engine.create_index("v", Schema::empty()).unwrap();
    index_docs(&engine, "v", 0, 20).await;
    engine.flush_index("v").await.unwrap();
    engine
        .create_snapshot(repo_path, "s1", Some(vec!["v".into()]))
        .await
        .unwrap();
    index_docs(&engine, "v", 20, 30).await;
    assert_eq!(count(&engine, "v").await, 30);

    // Clean snapshot passes verification.
    let ok = engine.verify_snapshot(repo_path, "s1").unwrap();
    assert_eq!(ok["snapshot"], "s1");
    assert_eq!(ok["verified"], true);
    assert_eq!(ok["indices"], json!(["v"]));
    assert!(ok["files_checked"].as_u64().unwrap() > 0, "{ok}");
    assert_eq!(count(&engine, "v").await, 30, "live index untouched");

    // Flip a byte -> verification fails with sha256 mismatch, no host path echoed.
    let seg = a_segment_file(&repo.join("s1/v"));
    let orig = std::fs::read(&seg).unwrap();
    let mut flipped = orig.clone();
    flipped[orig.len() / 2] ^= 0xff;
    std::fs::write(&seg, &flipped).unwrap();
    let err = engine.verify_snapshot(repo_path, "s1").unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("sha256 mismatch"), "{msg}");
    assert!(!msg.contains(repo_path), "must not echo host path: {msg}");
    assert_eq!(count(&engine, "v").await, 30, "live index untouched");

    // Restore original bytes, add an extra stray file -> verification fails.
    std::fs::write(&seg, &orig).unwrap();
    let stray = repo.join("s1/v/stray.tmp");
    std::fs::write(&stray, b"extra").unwrap();
    let err = engine.verify_snapshot(repo_path, "s1").unwrap_err();
    assert!(err.to_string().contains("not in the manifest"), "{err}");
    std::fs::remove_file(&stray).unwrap();

    // Missing file -> verification fails.
    std::fs::remove_file(&seg).unwrap();
    let err = engine.verify_snapshot(repo_path, "s1").unwrap_err();
    assert!(err.to_string().contains("missing"), "{err}");
    std::fs::write(&seg, &orig).unwrap();

    // Legacy manifest without `xerj_files` reports verified: false honestly.
    let mut manifest = read_manifest(&repo.join("s1"));
    manifest.as_object_mut().unwrap().remove("xerj_files");
    write_manifest(&repo.join("s1"), &manifest);
    let legacy = engine.verify_snapshot(repo_path, "s1").unwrap();
    assert_eq!(legacy["snapshot"], "s1");
    assert_eq!(legacy["verified"], false);
    assert_eq!(legacy["reason"], "legacy manifest without checksums");
    assert_eq!(legacy["indices"], json!(["v"]));
    assert_eq!(legacy["files_checked"], 0);
    assert_eq!(count(&engine, "v").await, 30);
}

#[tokio::test]
async fn delete_snapshot_removes_snapshot_and_protects_non_snapshot_dirs() {
    let dir = TempDir::new().unwrap();
    let engine = make_engine(&dir);
    let repo = dir.path().join("repo");
    let repo_path = repo.to_str().unwrap();

    engine.create_index("d", Schema::empty()).unwrap();
    index_docs(&engine, "d", 0, 5).await;
    engine
        .create_snapshot(repo_path, "s1", Some(vec!["d".into()]))
        .await
        .unwrap();
    assert!(repo.join("s1").is_dir());

    engine.delete_snapshot(repo_path, "s1").unwrap();
    assert!(!repo.join("s1").exists());

    // Second delete returns missing (404) without echoing host paths.
    let err = engine.delete_snapshot(repo_path, "s1").unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("missing"), "{msg}");
    assert!(!msg.contains(repo_path), "must not echo host path: {msg}");

    // Path traversal / '.' are refused.
    assert!(engine.delete_snapshot(repo_path, ".").is_err());
    assert!(engine.delete_snapshot(repo_path, "..").is_err());
    assert!(engine.delete_snapshot(repo_path, "../d").is_err());

    // A repo pointing directly at data_dir must never delete a live index
    // directory (it has no manifest.json).
    let data_path = dir.path().to_str().unwrap();
    assert!(engine.delete_snapshot(data_path, "d").is_err());
    assert!(dir.path().join("d").is_dir());
    assert_eq!(count(&engine, "d").await, 5);
}

#[tokio::test]
async fn snapshot_repos_persist_and_unregister_across_restart() {
    let dir = TempDir::new().unwrap();
    let repos_file = dir.path().join(xerj_engine::engine::SNAPSHOT_REPOS_FILE);
    let repo_a_v1 = json!({
        "type": "fs",
        "settings": { "location": dir.path().join("backups-a") }
    });
    let repo_a_v2 = json!({
        "type": "fs",
        "settings": { "location": dir.path().join("backups-a-v2"), "compress": true }
    });
    let repo_b = json!({
        "type": "fs",
        "settings": { "location": dir.path().join("backups-b") }
    });

    {
        let engine = make_engine(&dir);
        assert!(!repos_file.exists());
        engine
            .register_snapshot_repo("repo_a".into(), repo_a_v1.clone())
            .unwrap();
        engine
            .register_snapshot_repo("repo_b".into(), repo_b.clone())
            .unwrap();
        // Updating an existing repository replaces its persisted config.
        engine
            .register_snapshot_repo("repo_a".into(), repo_a_v2.clone())
            .unwrap();
        assert!(repos_file.is_file());
    }

    // Reopen on the same data_dir: both repositories are restored automatically.
    {
        let engine = make_engine(&dir);
        assert_eq!(
            engine.snapshot_repos.get("repo_a").map(|r| r.clone()),
            Some(repo_a_v2.clone())
        );
        assert_eq!(
            engine.snapshot_repos.get("repo_b").map(|r| r.clone()),
            Some(repo_b.clone())
        );
        assert!(engine.unregister_snapshot_repo("repo_a").unwrap());
        assert!(!engine.unregister_snapshot_repo("repo_a").unwrap());
        assert!(engine.snapshot_repos.get("repo_a").is_none());
    }

    // Reopen again: unregistered repo stays gone while repo_b remains.
    {
        let engine = make_engine(&dir);
        assert!(engine.snapshot_repos.get("repo_a").is_none());
        assert_eq!(
            engine.snapshot_repos.get("repo_b").map(|r| r.clone()),
            Some(repo_b)
        );
    }
}

#[tokio::test]
async fn snapshot_repos_boot_survives_corrupt_file_and_failed_persist_keeps_memory_consistent() {
    let dir = TempDir::new().unwrap();
    let repos_file = dir.path().join(xerj_engine::engine::SNAPSHOT_REPOS_FILE);

    // Corrupt JSON on disk must not crash boot.
    std::fs::write(&repos_file, b"{truncated").unwrap();
    {
        let engine = make_engine(&dir);
        assert!(engine.snapshot_repos.is_empty());
    }

    // Valid JSON that is not an object must not crash boot either.
    std::fs::write(&repos_file, b"[1, 2, 3]").unwrap();
    {
        let engine = make_engine(&dir);
        assert!(engine.snapshot_repos.is_empty());

        let r1_cfg = json!({"type": "fs", "settings": {"location": dir.path().join("r1")}});
        let r1_new = json!({"type": "fs", "settings": {"location": dir.path().join("r1-new")}});
        let r2_cfg = json!({"type": "fs", "settings": {"location": dir.path().join("r2")}});
        engine
            .register_snapshot_repo("r1".into(), r1_cfg.clone())
            .unwrap();

        // Replace `_snapshot_repos.json` with a directory so atomic rename fails
        // with EISDIR on Linux, even under root.
        std::fs::remove_file(&repos_file).unwrap();
        std::fs::create_dir(&repos_file).unwrap();

        // Failed register/replace/unregister must all error AND keep in-memory state unchanged.
        assert!(engine.register_snapshot_repo("r2".into(), r2_cfg).is_err());
        assert!(engine.snapshot_repos.get("r2").is_none());

        assert!(engine.register_snapshot_repo("r1".into(), r1_new).is_err());
        assert_eq!(
            engine.snapshot_repos.get("r1").map(|r| r.clone()),
            Some(r1_cfg)
        );

        assert!(engine.unregister_snapshot_repo("r1").is_err());
        assert!(engine.snapshot_repos.get("r1").is_some());
    }

    // Booting while `_snapshot_repos.json` is an unreadable directory also succeeds.
    {
        let engine = make_engine(&dir);
        assert!(engine.snapshot_repos.is_empty());
    }
}

#[tokio::test]
async fn snapshot_repos_respects_cluster_state_fence() {
    let dir = TempDir::new().unwrap();
    let repos_file = dir.path().join(xerj_engine::engine::SNAPSHOT_REPOS_FILE);
    let existing = json!({"keep": {"type": "fs", "settings": {"location": dir.path().join("k")}}});
    let existing_bytes = serde_json::to_vec_pretty(&existing).unwrap();
    std::fs::write(&repos_file, &existing_bytes).unwrap();
    // Future-version cluster_state.json latches the boot-time storage fence.
    std::fs::write(dir.path().join("cluster_state.json"), b"{\"version\": 99}").unwrap();

    let engine = make_engine(&dir);
    assert!(
        engine.snapshot_repos.is_empty(),
        "fenced boot must not load storage sidecars"
    );
    assert!(engine
        .register_snapshot_repo("new_repo".into(), json!({"type": "fs"}))
        .is_err());
    assert!(engine.unregister_snapshot_repo("keep").is_err());
    assert!(engine.snapshot_repos.is_empty());
    assert_eq!(
        std::fs::read(&repos_file).unwrap(),
        existing_bytes,
        "fenced writes must not overwrite _snapshot_repos.json"
    );
}

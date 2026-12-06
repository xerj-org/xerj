//! Orphan-bundle, incomplete-upload, and historical-catalog garbage collection
//! for an object-store index (`storage.backend = "s3"` or `"cos"`).
//!
//! An object-store index keeps one immutable `segments/{id}.bundle` per segment
//! family and an authoritative catalogue (`snapshot.json` on S3, or the highest
//! `catalogs/seq-{S:020}.json` on COS in Sequential Catalog mode). The
//! durability order (bundle PUT before catalogue PUT; merged output catalogued
//! before inputs are deleted) means a crash can leave bundles or incomplete
//! multipart uploads that no catalogue names.
//!
//! [`collect_with_options`] lists `segments/*.bundle`, subtracts every id the
//! authoritative catalogue names, keeps anything younger than a grace period,
//! batch-deletes the rest (`POST /?delete` on COS), optionally aborts stale
//! incomplete multipart uploads, and (only when explicitly requested via
//! `prune_catalogs`) trims old sequential catalog files outside both the
//! generation retention window and the age retention window.
//!
//! ## Why the order and the grace period are what they are
//!
//! - **List first, then read the authoritative catalogue.** A writer publishes
//!   a bundle before the catalogue that names it. Listing first means every
//!   listed bundle that some writer has catalogued by the time the catalogue is
//!   read is protected by the catalogue.
//! - **The grace period covers the bundle a live writer has uploaded but not
//!   yet catalogued** (or an in-progress multipart upload). Anything younger
//!   than the grace period is never deleted or aborted.
//! - **No catalogue, no collection.** Without a catalogue there is nothing to
//!   judge "unreferenced" against, so the run refuses.

use std::collections::HashSet;
use std::time::{Duration, SystemTime};

use serde::Serialize;

use crate::backend::{BatchDeleteError, StorageBackend};
use crate::index_store::{
    fetch_authoritative_catalog, parse_sequential_catalog_seq, SEQUENTIAL_CATALOG_PREFIX,
};
use crate::{Result, StorageError};

/// The default grace period: 24 hours.
pub const DEFAULT_GC_GRACE: Duration = Duration::from_secs(24 * 60 * 60);

/// Default number of latest sequential catalog files retained when
/// `--prune-catalogs` is passed.
pub const DEFAULT_CATALOG_RETAIN_GENERATIONS: usize = 1000;

/// Default minimum age before a sequential catalog file may be pruned when
/// `--prune-catalogs` is passed: 30 days.
pub const DEFAULT_CATALOG_RETAIN_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// Configuration knobs for one GC pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GcOptions {
    /// Minimum age before an unreferenced bundle or incomplete upload is touched.
    pub grace: Duration,
    /// `false` = dry run (deletes/aborts nothing); `true` = apply.
    pub apply: bool,
    /// Also check and abort stale incomplete multipart uploads under `segments/`.
    pub include_incomplete_uploads: bool,
    /// Explicitly prune old `catalogs/seq-*` objects (disabled by default to
    /// eliminate any stale-slot reuse window).
    pub prune_catalogs: bool,
    /// Minimum number of latest sequential catalog entries to keep when
    /// `prune_catalogs == true` (hard floor 16).
    pub catalog_retain_generations: usize,
    /// Minimum age a sequential catalog entry must exceed before pruning when
    /// `prune_catalogs == true`.
    pub catalog_retain_age: Duration,
}

impl Default for GcOptions {
    fn default() -> Self {
        Self {
            grace: DEFAULT_GC_GRACE,
            apply: false,
            include_incomplete_uploads: true,
            prune_catalogs: false,
            catalog_retain_generations: DEFAULT_CATALOG_RETAIN_GENERATIONS,
            catalog_retain_age: DEFAULT_CATALOG_RETAIN_AGE,
        }
    }
}

/// One bundle the collector looked at and did not keep because it is named.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OrphanBundle {
    /// The object key, relative to the index's prefix (`segments/{id}.bundle`).
    pub key: String,
    /// Object size in bytes, from `HeadObject`.
    pub bytes: u64,
    /// Seconds since the object was last written.
    pub age_secs: u64,
}

/// One incomplete multipart upload examined by GC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AbortedUpload {
    pub key: String,
    pub upload_id: String,
    pub age_secs: u64,
}

/// What one collection run found and did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct GcReport {
    /// `false` = dry run: `deleted` / `aborted_uploads` / `pruned_catalogs`
    /// list what WOULD be removed.
    pub applied: bool,
    /// The grace period, in seconds.
    pub grace_secs: u64,
    /// Generation of the authoritative catalogue the run judged against.
    pub catalog_generation: u64,
    /// Sequential catalog number when the backend uses Sequential Catalog.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub catalog_seq: Option<u64>,
    /// Segments the catalogue names.
    pub referenced: usize,
    /// `.bundle` objects listed under `segments/`.
    pub bundles_listed: usize,
    /// Unreferenced bundles younger than the grace period, kept.
    pub kept_young: Vec<OrphanBundle>,
    /// Unreferenced bundles past the grace period: deleted (or, in a dry
    /// run, the ones that would be).
    pub deleted: Vec<OrphanBundle>,
    /// Total bytes in `deleted`.
    pub deleted_bytes: u64,
    /// Objects under `segments/` that are not `*.bundle` (left alone).
    pub ignored_keys: Vec<String>,
    /// Incomplete multipart uploads past the grace period that were aborted
    /// (or would be aborted in a dry run).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aborted_uploads: Vec<AbortedUpload>,
    /// Incomplete multipart uploads younger than the grace period, kept.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kept_young_uploads: Vec<AbortedUpload>,
    /// Historical `catalogs/seq-*` objects pruned (or that would be pruned in
    /// a dry run) when `prune_catalogs` is enabled.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pruned_catalogs: Vec<String>,
    /// Unreferenced `vectors/*.bundle` objects past the grace period deleted
    /// (or that would be deleted in a dry run).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deleted_vectors: Vec<OrphanBundle>,
    /// Per-key batch deletion errors reported by the backend, if any.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub batch_delete_errors: Vec<BatchDeleteError>,
}

/// Summary returned by [`purge_index_namespace`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PurgeReport {
    /// `false` = dry run (nothing deleted).
    pub applied: bool,
    /// Catalog objects (`catalogs/*` and `snapshot.json`) deleted FIRST.
    pub deleted_catalogs: Vec<String>,
    /// Data/metadata objects (`segments/*`, `vectors/*`, `meta/*`, etc.)
    /// deleted AFTER catalogs.
    pub deleted_objects: Vec<String>,
    /// Incomplete multipart uploads aborted under the index namespace.
    pub aborted_uploads: Vec<AbortedUpload>,
    /// Any per-key batch delete errors returned by the backend.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub batch_delete_errors: Vec<BatchDeleteError>,
}

/// Safely purge an entire index namespace in strict visibility-first order:
/// 1. Delete `catalogs/*` and `snapshot.json` FIRST so no new node can open a
///    partially deleted index.
/// 2. Batch-delete `segments/*`, `vectors/*`, `meta/*`, and any remaining keys.
/// 3. Abort all incomplete multipart uploads under the index namespace.
///
/// With `apply == false` (dry run), returns the exact deletion plan without
/// deleting or aborting anything.
pub async fn purge_index_namespace(
    backend: &dyn StorageBackend,
    apply: bool,
) -> Result<PurgeReport> {
    let mut all_keys = backend.list("").await?;
    all_keys.sort();
    let mut uploads = backend.list_incomplete_uploads("").await?;
    uploads.sort_by(|a, b| {
        a.path
            .cmp(&b.path)
            .then_with(|| a.upload_id.cmp(&b.upload_id))
    });

    let mut catalog_keys = Vec::new();
    let mut data_keys = Vec::new();
    for key in all_keys {
        if key == crate::bundle::CATALOG_KEY || key.starts_with("catalogs/") {
            catalog_keys.push(key);
        } else {
            data_keys.push(key);
        }
    }

    let mut report = PurgeReport {
        applied: apply,
        ..PurgeReport::default()
    };

    if apply {
        // Step 1: catalogs & snapshot.json FIRST.
        if !catalog_keys.is_empty() {
            let errs = backend.delete_batch(&catalog_keys).await?;
            let failed: HashSet<&str> = errs.iter().map(|e| e.path.as_str()).collect();
            for k in catalog_keys {
                if !failed.contains(k.as_str()) {
                    report.deleted_catalogs.push(k);
                }
            }
            report.batch_delete_errors.extend(errs);
        }
        // Step 2: segments, vectors, meta, and any remaining keys AFTER catalogs.
        if !data_keys.is_empty() {
            let errs = backend.delete_batch(&data_keys).await?;
            let failed: HashSet<&str> = errs.iter().map(|e| e.path.as_str()).collect();
            for k in data_keys {
                if !failed.contains(k.as_str()) {
                    report.deleted_objects.push(k);
                }
            }
            report.batch_delete_errors.extend(errs);
        }
        // Step 3: abort any in-flight multipart uploads.
        let now = SystemTime::now();
        for u in uploads {
            backend
                .abort_incomplete_upload(&u.path, &u.upload_id)
                .await?;
            let age = now.duration_since(u.initiated).unwrap_or(Duration::ZERO);
            report.aborted_uploads.push(AbortedUpload {
                key: u.path,
                upload_id: u.upload_id,
                age_secs: age.as_secs(),
            });
        }
    } else {
        report.deleted_catalogs = catalog_keys;
        report.deleted_objects = data_keys;
        let now = SystemTime::now();
        for u in uploads {
            let age = now.duration_since(u.initiated).unwrap_or(Duration::ZERO);
            report.aborted_uploads.push(AbortedUpload {
                key: u.path,
                upload_id: u.upload_id,
                age_secs: age.as_secs(),
            });
        }
    }

    Ok(report)
}

/// Collect the orphan bundles (and stale incomplete multipart uploads) of the
/// index `backend` is scoped to.
pub async fn collect_orphan_bundles(
    backend: &dyn StorageBackend,
    grace: Duration,
    apply: bool,
) -> Result<GcReport> {
    collect_with_options(
        backend,
        &GcOptions {
            grace,
            apply,
            ..GcOptions::default()
        },
    )
    .await
}

/// [`collect_orphan_bundles`] with an explicit "now", for tests.
pub async fn collect_orphan_bundles_at(
    backend: &dyn StorageBackend,
    grace: Duration,
    apply: bool,
    now: SystemTime,
) -> Result<GcReport> {
    collect_with_options_at(
        backend,
        &GcOptions {
            grace,
            apply,
            ..GcOptions::default()
        },
        now,
    )
    .await
}

/// Full-featured GC pass with explicit [`GcOptions`].
pub async fn collect_with_options(
    backend: &dyn StorageBackend,
    options: &GcOptions,
) -> Result<GcReport> {
    collect_with_options_at(backend, options, SystemTime::now()).await
}

/// [`collect_with_options`] with an explicit "now", for deterministic tests.
pub async fn collect_with_options_at(
    backend: &dyn StorageBackend,
    options: &GcOptions,
    now: SystemTime,
) -> Result<GcReport> {
    // List BEFORE reading the authoritative catalogue; see the module doc.
    let listed = backend.list("segments/").await?;
    let listed_vectors = backend.list("vectors/").await?;

    let auth_cat = match fetch_authoritative_catalog(backend).await? {
        Some(cat) => cat,
        None => {
            return Err(StorageError::Backend(format!(
                "no {} (or sequential catalog) in this index's namespace: there is no catalogue \
                 to judge orphans against, so nothing is deleted. Check the index name and \
                 storage prefix.",
                crate::bundle::CATALOG_KEY
            )));
        }
    };
    let catalog = auth_cat.snapshot;
    let referenced: HashSet<&str> = catalog.segments.iter().map(|m| m.id.as_str()).collect();
    let referenced_vector_key = catalog.vector_snapshot.as_ref().map(|v| v.key.as_str());

    let mut report = GcReport {
        applied: options.apply,
        grace_secs: options.grace.as_secs(),
        catalog_generation: catalog.generation,
        catalog_seq: auth_cat.catalog_seq,
        referenced: referenced.len(),
        ..GcReport::default()
    };

    let mut candidates: Vec<String> = Vec::new();
    for key in listed {
        let Some(id) = key
            .strip_prefix("segments/")
            .and_then(|rest| rest.strip_suffix(".bundle"))
        else {
            report.ignored_keys.push(key);
            continue;
        };
        report.bundles_listed += 1;
        if !referenced.contains(id) {
            candidates.push(key);
        }
    }
    candidates.sort();

    let mut eligible: Vec<OrphanBundle> = Vec::new();
    for key in candidates {
        let meta = match backend.metadata(&key).await {
            Ok(meta) => meta,
            // Gone since the listing (a concurrent retire): nothing to do.
            Err(StorageError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        // A modification time in the future (clock skew) counts as age zero: kept.
        let age = now.duration_since(meta.modified).unwrap_or(Duration::ZERO);
        let entry = OrphanBundle {
            key: key.clone(),
            bytes: meta.size,
            age_secs: age.as_secs(),
        };
        if age < options.grace {
            report.kept_young.push(entry);
            continue;
        }
        eligible.push(entry);
    }

    if options.apply && !eligible.is_empty() {
        let keys: Vec<String> = eligible.iter().map(|e| e.key.clone()).collect();
        let errors = backend.delete_batch(&keys).await?;
        let failed: HashSet<&str> = errors.iter().map(|e| e.path.as_str()).collect();
        for entry in eligible {
            if !failed.contains(entry.key.as_str()) {
                report.deleted_bytes += entry.bytes;
                report.deleted.push(entry);
            }
        }
        report.batch_delete_errors.extend(errors);
    } else {
        for entry in eligible {
            report.deleted_bytes += entry.bytes;
            report.deleted.push(entry);
        }
    }

    // Unreferenced `vectors/*.bundle` objects past the grace period.
    let mut vec_candidates: Vec<String> = listed_vectors
        .into_iter()
        .filter(|k| {
            k.starts_with("vectors/")
                && k.ends_with(".bundle")
                && referenced_vector_key != Some(k.as_str())
        })
        .collect();
    vec_candidates.sort();
    let mut eligible_vectors: Vec<OrphanBundle> = Vec::new();
    for key in vec_candidates {
        let meta = match backend.metadata(&key).await {
            Ok(meta) => meta,
            Err(StorageError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        let age = now.duration_since(meta.modified).unwrap_or(Duration::ZERO);
        let entry = OrphanBundle {
            key,
            bytes: meta.size,
            age_secs: age.as_secs(),
        };
        if age < options.grace {
            report.kept_young.push(entry);
            continue;
        }
        eligible_vectors.push(entry);
    }
    if options.apply && !eligible_vectors.is_empty() {
        let keys: Vec<String> = eligible_vectors.iter().map(|e| e.key.clone()).collect();
        let errors = backend.delete_batch(&keys).await?;
        let failed: HashSet<&str> = errors.iter().map(|e| e.path.as_str()).collect();
        for entry in eligible_vectors {
            if !failed.contains(entry.key.as_str()) {
                report.deleted_bytes += entry.bytes;
                report.deleted_vectors.push(entry);
            }
        }
        report.batch_delete_errors.extend(errors);
    } else {
        for entry in eligible_vectors {
            report.deleted_bytes += entry.bytes;
            report.deleted_vectors.push(entry);
        }
    }

    // Incomplete multipart uploads under `segments/` (reference: GooseFS cleanup()).
    if options.include_incomplete_uploads {
        let mut uploads = backend.list_incomplete_uploads("segments/").await?;
        uploads.sort_by(|a, b| {
            a.path
                .cmp(&b.path)
                .then_with(|| a.upload_id.cmp(&b.upload_id))
        });
        for upload in uploads {
            let age = now
                .duration_since(upload.initiated)
                .unwrap_or(Duration::ZERO);
            let rec = AbortedUpload {
                key: upload.path.clone(),
                upload_id: upload.upload_id.clone(),
                age_secs: age.as_secs(),
            };
            if age < options.grace {
                report.kept_young_uploads.push(rec);
                continue;
            }
            if options.apply {
                backend
                    .abort_incomplete_upload(&upload.path, &upload.upload_id)
                    .await?;
            }
            report.aborted_uploads.push(rec);
        }
    }

    // Optional historical Sequential Catalog pruning (double-gated by BOTH
    // retain count and age; off by default).
    if options.prune_catalogs && backend.uses_sequential_catalog() {
        let retain = options.catalog_retain_generations.max(16);
        let current_seq = auth_cat.catalog_seq.unwrap_or(0);
        let mut seq_entries: Vec<(u64, String)> = backend
            .list(SEQUENTIAL_CATALOG_PREFIX)
            .await?
            .into_iter()
            .filter_map(|k| parse_sequential_catalog_seq(&k).map(|s| (s, k)))
            .collect();
        seq_entries.sort_by_key(|(s, _)| *s);

        let prunable_count = seq_entries.len().saturating_sub(retain);
        let mut prune_keys: Vec<String> = Vec::new();
        for (seq, key) in seq_entries.into_iter().take(prunable_count) {
            if seq >= current_seq {
                continue;
            }
            let meta = match backend.metadata(&key).await {
                Ok(m) => m,
                Err(StorageError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            let age = now.duration_since(meta.modified).unwrap_or(Duration::ZERO);
            if age >= options.catalog_retain_age {
                prune_keys.push(key);
            }
        }

        if options.apply && !prune_keys.is_empty() {
            let errors = backend.delete_batch(&prune_keys).await?;
            let failed: HashSet<&str> = errors.iter().map(|e| e.path.as_str()).collect();
            for key in prune_keys {
                if !failed.contains(key.as_str()) {
                    report.pruned_catalogs.push(key);
                }
            }
            report.batch_delete_errors.extend(errors);
        } else {
            report.pruned_catalogs = prune_keys;
        }
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{IncompleteUpload, SimulatedObjectStore};
    use crate::index_store::{sequential_catalog_key, IndexSnapshot, SequentialCatalogEntry};

    fn catalog_naming(ids: &[&str]) -> Vec<u8> {
        let segments: Vec<serde_json::Value> = ids
            .iter()
            .map(|id| serde_json::json!({"id": id, "seg_path": format!("{id}.seg")}))
            .collect();
        let bytes = serde_json::to_vec(&serde_json::json!({
            "segments": segments,
            "generation": 7,
        }))
        .unwrap();
        // The fixture must be a catalogue the engine itself would parse.
        serde_json::from_slice::<IndexSnapshot>(&bytes).expect("fixture parses");
        bytes
    }

    #[tokio::test]
    async fn deletes_only_unreferenced_bundles_past_the_grace_period() {
        let dir = tempfile::tempdir().unwrap();
        let store = SimulatedObjectStore::new(dir.path(), "b", "xerj/indices/i/");
        store.write("segments/live.bundle", b"live").await.unwrap();
        store
            .write("segments/orphan.bundle", b"orphan!")
            .await
            .unwrap();
        store.write("segments/stray.tmp", b"x").await.unwrap();
        store
            .write(crate::bundle::CATALOG_KEY, &catalog_naming(&["live"]))
            .await
            .unwrap();

        // "Now" is two hours on: both bundles are an hour past a 1 h grace.
        let later = SystemTime::now() + Duration::from_secs(2 * 3600);
        let grace = Duration::from_secs(3600);

        // Dry run first: reports, deletes nothing.
        let dry = collect_orphan_bundles_at(&store, grace, false, later)
            .await
            .unwrap();
        assert!(!dry.applied);
        assert_eq!(dry.catalog_generation, 7);
        assert_eq!(dry.referenced, 1);
        assert_eq!(dry.bundles_listed, 2);
        assert_eq!(
            dry.deleted
                .iter()
                .map(|o| o.key.as_str())
                .collect::<Vec<_>>(),
            vec!["segments/orphan.bundle"]
        );
        assert_eq!(dry.deleted_bytes, 7);
        assert_eq!(dry.ignored_keys, vec!["segments/stray.tmp"]);
        assert!(store.exists("segments/orphan.bundle").await.unwrap());

        let applied = collect_orphan_bundles_at(&store, grace, true, later)
            .await
            .unwrap();
        assert!(applied.applied);
        assert_eq!(applied.deleted.len(), 1);
        assert!(!store.exists("segments/orphan.bundle").await.unwrap());
        assert!(store.exists("segments/live.bundle").await.unwrap());
        assert!(store.exists("segments/stray.tmp").await.unwrap());
        assert!(store.exists(crate::bundle::CATALOG_KEY).await.unwrap());
    }

    #[tokio::test]
    async fn keeps_an_unreferenced_bundle_younger_than_the_grace_period() {
        let dir = tempfile::tempdir().unwrap();
        let store = SimulatedObjectStore::new(dir.path(), "b", "");
        // The bundle a live writer has uploaded but not catalogued yet.
        store
            .write("segments/inflight.bundle", b"new")
            .await
            .unwrap();
        store
            .write(crate::bundle::CATALOG_KEY, &catalog_naming(&[]))
            .await
            .unwrap();

        let report = collect_orphan_bundles(&store, Duration::from_secs(3600), true)
            .await
            .unwrap();
        assert!(report.deleted.is_empty(), "{report:?}");
        assert_eq!(report.kept_young.len(), 1);
        assert_eq!(report.kept_young[0].key, "segments/inflight.bundle");
        assert!(store.exists("segments/inflight.bundle").await.unwrap());
    }

    #[tokio::test]
    async fn refuses_without_a_catalogue_and_deletes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let store = SimulatedObjectStore::new(dir.path(), "b", "");
        store.write("segments/a.bundle", b"a").await.unwrap();
        let later = SystemTime::now() + Duration::from_secs(365 * 24 * 3600);
        let err = collect_orphan_bundles_at(&store, Duration::ZERO, true, later)
            .await
            .expect_err("no catalogue must refuse");
        assert!(err.to_string().contains("no snapshot.json"), "{err}");
        assert!(store.exists("segments/a.bundle").await.unwrap());
    }

    #[tokio::test]
    async fn refuses_an_unparseable_catalogue_and_deletes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let store = SimulatedObjectStore::new(dir.path(), "b", "");
        store.write("segments/a.bundle", b"a").await.unwrap();
        store
            .write(crate::bundle::CATALOG_KEY, b"{not json")
            .await
            .unwrap();
        let later = SystemTime::now() + Duration::from_secs(365 * 24 * 3600);
        assert!(
            collect_orphan_bundles_at(&store, Duration::ZERO, true, later)
                .await
                .is_err()
        );
        assert!(store.exists("segments/a.bundle").await.unwrap());
    }

    #[tokio::test]
    async fn cos_gc_cleans_orphan_bundles_and_incomplete_uploads() {
        let dir = tempfile::tempdir().unwrap();
        let store = SimulatedObjectStore::new(dir.path(), "b-125", "xerj/indices/logs/")
            .with_sequential_catalog(true);

        // Stale snapshot.json mirror names ONLY "stale", while the authoritative
        // sequential catalog seq-20 names "live". GC must judge against seq-20!
        store
            .write(crate::bundle::CATALOG_KEY, &catalog_naming(&["stale"]))
            .await
            .unwrap();
        store.write("segments/live.bundle", b"live").await.unwrap();
        store
            .write("segments/stale.bundle", b"stale-orphan")
            .await
            .unwrap();

        let snap: IndexSnapshot = serde_json::from_slice(&catalog_naming(&["live"])).unwrap();
        for seq in 1..=20u64 {
            let entry = SequentialCatalogEntry {
                catalog_seq: seq,
                parent_seq: seq - 1,
                writer_id: "writer-a".into(),
                snapshot: snap.clone(),
            };
            store
                .write(
                    &sequential_catalog_key(seq),
                    &serde_json::to_vec(&entry).unwrap(),
                )
                .await
                .unwrap();
        }

        let now = SystemTime::now();
        let old_time = now - Duration::from_secs(48 * 3600);
        let young_time = now - Duration::from_secs(300);
        store.add_simulated_incomplete_upload(IncompleteUpload {
            path: "segments/stuck.bundle".into(),
            upload_id: "up-old".into(),
            initiated: old_time,
        });
        store.add_simulated_incomplete_upload(IncompleteUpload {
            path: "segments/active.bundle".into(),
            upload_id: "up-young".into(),
            initiated: young_time,
        });

        // Advance `eval_now` 40 days into the future so bundles & catalogs age
        // past grace/retain windows, while young upload stays within grace if
        // we place young_time relative to eval_now.
        let eval_now = now + Duration::from_secs(40 * 24 * 3600);
        // Add a genuinely young upload relative to eval_now.
        store.add_simulated_incomplete_upload(IncompleteUpload {
            path: "segments/brand-new.bundle".into(),
            upload_id: "up-fresh".into(),
            initiated: eval_now - Duration::from_secs(600),
        });

        let opts = GcOptions {
            grace: Duration::from_secs(24 * 3600),
            apply: true,
            include_incomplete_uploads: true,
            prune_catalogs: true,
            catalog_retain_generations: 16,
            catalog_retain_age: Duration::from_secs(30 * 24 * 3600),
        };
        let report = collect_with_options_at(&store, &opts, eval_now)
            .await
            .unwrap();
        assert_eq!(report.catalog_seq, Some(20));
        // "live.bundle" kept; "stale.bundle" deleted despite stale snapshot.json!
        assert!(store.exists("segments/live.bundle").await.unwrap());
        assert!(!store.exists("segments/stale.bundle").await.unwrap());
        assert_eq!(report.deleted.len(), 1);
        assert_eq!(report.deleted[0].key, "segments/stale.bundle");

        // Stale uploads aborted; fresh upload kept.
        assert_eq!(report.aborted_uploads.len(), 2);
        assert_eq!(report.kept_young_uploads.len(), 1);
        assert_eq!(report.kept_young_uploads[0].upload_id, "up-fresh");
        let remaining_uploads = store.list_incomplete_uploads("segments/").await.unwrap();
        assert_eq!(remaining_uploads.len(), 1);
        assert_eq!(remaining_uploads[0].upload_id, "up-fresh");

        // 20 sequential catalogs, retain=16 -> seq 1..=4 pruned, seq 5..=20 kept.
        assert_eq!(report.pruned_catalogs.len(), 4);
        assert!(!store.exists(&sequential_catalog_key(1)).await.unwrap());
        assert!(!store.exists(&sequential_catalog_key(4)).await.unwrap());
        assert!(store.exists(&sequential_catalog_key(5)).await.unwrap());
        assert!(store.exists(&sequential_catalog_key(20)).await.unwrap());
    }

    #[tokio::test]
    async fn purge_index_namespace_dry_run_and_apply() {
        let dir = tempfile::tempdir().unwrap();
        let store = SimulatedObjectStore::new(dir.path(), "b-125", "xerj/indices/dropme/")
            .with_sequential_catalog(true);
        store
            .write(&sequential_catalog_key(1), b"{}")
            .await
            .unwrap();
        store
            .write(crate::bundle::CATALOG_KEY, b"{}")
            .await
            .unwrap();
        store.write("segments/s1.bundle", b"seg").await.unwrap();
        store.write("vectors/hnsw-5.bundle", b"vec").await.unwrap();
        store.write("meta/schema.json", b"{}").await.unwrap();
        store.add_simulated_incomplete_upload(IncompleteUpload {
            path: "segments/in-flight.bundle".into(),
            upload_id: "u1".into(),
            initiated: SystemTime::now(),
        });

        let dry = purge_index_namespace(&store, false).await.unwrap();
        assert!(!dry.applied);
        assert_eq!(dry.deleted_catalogs.len(), 2);
        assert_eq!(dry.deleted_objects.len(), 3);
        assert_eq!(dry.aborted_uploads.len(), 1);
        assert!(store.exists("segments/s1.bundle").await.unwrap());

        let applied = purge_index_namespace(&store, true).await.unwrap();
        assert!(applied.applied);
        assert_eq!(applied.deleted_catalogs.len(), 2);
        assert_eq!(applied.deleted_objects.len(), 3);
        assert_eq!(applied.aborted_uploads.len(), 1);
        assert!(store.list("").await.unwrap().is_empty());
        assert!(store.list_incomplete_uploads("").await.unwrap().is_empty());
    }
}

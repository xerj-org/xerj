//! Orphan-bundle garbage collection for an object-store index.
//!
//! An object-store index (`storage.backend = "s3"`) keeps one immutable
//! `segments/{id}.bundle` per segment family and one mutable `snapshot.json`
//! catalogue naming the live ones. The durability order (bundle PUT before
//! catalogue PUT; merged output catalogued before inputs are deleted) means a
//! crash can leave bundles that no catalogue names. They are harmless, they
//! cost storage, and before this module the only way to remove them was the
//! provider's console.
//!
//! [`collect_orphan_bundles`] lists `segments/*.bundle`, subtracts every id
//! the catalogue names, keeps anything younger than a grace period, and
//! deletes the rest (or only reports them, in a dry run).
//!
//! ## Why the order and the grace period are what they are
//!
//! - **List first, then read the catalogue.** A writer publishes a bundle
//!   before the catalogue that names it. Listing first means every listed
//!   bundle that some writer has catalogued by the time the catalogue is read
//!   is protected by the catalogue. Reading the catalogue first would leave a
//!   bundle catalogued in between protected only by its age.
//! - **The grace period covers the bundle a live writer has uploaded but not
//!   yet catalogued** (the flush window between the two PUTs, or a catalogue
//!   publish deferred by a network failure and retried on the next flush).
//!   A bundle younger than the grace period is never deleted, named or not.
//!   The default is 24 hours; set it longer than the longest catalogue
//!   outage you expect a live writer to ride out.
//! - **No catalogue, no collection.** Without a catalogue there is nothing
//!   to judge "unreferenced" against (a fresh index mid-adoption looks
//!   exactly like that), so the run refuses.
//!
//! ## What it costs
//!
//! One `ListObjectsV2` page (Class A) per 1,000 objects under `segments/`,
//! one catalogue `GetObject` (Class B), one `HeadObject` (Class B) per
//! unreferenced bundle, and one `DeleteObject` (free on R2) per deletion.

use std::collections::HashSet;
use std::time::{Duration, SystemTime};

use serde::Serialize;

use crate::backend::StorageBackend;
use crate::index_store::IndexSnapshot;
use crate::{Result, StorageError};

/// The default grace period: 24 hours.
pub const DEFAULT_GC_GRACE: Duration = Duration::from_secs(24 * 60 * 60);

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

/// What one collection run found and did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct GcReport {
    /// `false` = dry run: `deleted` lists what WOULD be deleted.
    pub applied: bool,
    /// The grace period, in seconds.
    pub grace_secs: u64,
    /// Generation of the catalogue the run judged against.
    pub catalog_generation: u64,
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
}

/// Collect the orphan bundles of the index `backend` is scoped to.
///
/// `backend` must be the index's own namespace (the
/// `<s3_prefix>/indices/<name>/` prefix the engine derives), so
/// `snapshot.json` and `segments/` resolve to that index. With `apply ==
/// false` nothing is deleted.
pub async fn collect_orphan_bundles(
    backend: &dyn StorageBackend,
    grace: Duration,
    apply: bool,
) -> Result<GcReport> {
    collect_orphan_bundles_at(backend, grace, apply, SystemTime::now()).await
}

/// [`collect_orphan_bundles`] with an explicit "now", for tests.
pub async fn collect_orphan_bundles_at(
    backend: &dyn StorageBackend,
    grace: Duration,
    apply: bool,
    now: SystemTime,
) -> Result<GcReport> {
    // List BEFORE reading the catalogue; see the module doc.
    let listed = backend.list("segments/").await?;

    let catalog_bytes = match backend
        .read_range(crate::bundle::CATALOG_KEY, 0, u64::MAX)
        .await
    {
        Ok(bytes) => bytes,
        Err(StorageError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(StorageError::Backend(format!(
                "no {} in this index's namespace: there is no catalogue to judge \
                 orphans against, so nothing is deleted. Check the index name and \
                 storage.s3_prefix.",
                crate::bundle::CATALOG_KEY
            )));
        }
        Err(e) => return Err(e),
    };
    let catalog: IndexSnapshot = serde_json::from_slice(&catalog_bytes).map_err(|e| {
        StorageError::IncompatibleDataDir(format!(
            "{} is present but could not be parsed ({e}); refusing to collect, \
             because every bundle would look unreferenced",
            crate::bundle::CATALOG_KEY
        ))
    })?;
    let referenced: HashSet<&str> = catalog.segments.iter().map(|m| m.id.as_str()).collect();

    let mut report = GcReport {
        applied: apply,
        grace_secs: grace.as_secs(),
        catalog_generation: catalog.generation,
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

    for key in candidates {
        let meta = match backend.metadata(&key).await {
            Ok(meta) => meta,
            // Gone since the listing (a concurrent retire): nothing to do.
            Err(StorageError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        // A modification time in the future (clock skew between the store
        // and this host) counts as age zero: kept.
        let age = now.duration_since(meta.modified).unwrap_or(Duration::ZERO);
        let entry = OrphanBundle {
            key: key.clone(),
            bytes: meta.size,
            age_secs: age.as_secs(),
        };
        if age < grace {
            report.kept_young.push(entry);
            continue;
        }
        if apply {
            backend.delete(&key).await?;
        }
        report.deleted_bytes += entry.bytes;
        report.deleted.push(entry);
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::SimulatedObjectStore;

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
}

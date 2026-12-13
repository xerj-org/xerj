//! Index-level storage: WAL + segments + atomic snapshot swap.
//!
//! [`IndexStore`] is the entry point for all read and write operations on a
//! single index.  It owns:
//!
//! - A [`WalWriter`] (behind a `Mutex`) for durable mutation recording.
//! - An [`ArcSwap<IndexSnapshot>`] that holds the current set of active
//!   segments — swapped atomically on flush so readers never block writers.
//! - A [`VersionMap`] for lock-free optimistic concurrency.
//!
//! ## Flush lifecycle
//!
//! 1. The caller accumulates mutations in memory (a simple `Vec` here; a real
//!    implementation would use a sorted skip-list / BTreeMap memtable).
//! 2. [`IndexStore::flush`] is called (manually or by a background thread when
//!    the memtable exceeds a configurable threshold).
//! 3. Flush:
//!    a. Freezes the memtable — subsequent writes go to a new buffer.
//!    b. Writes a new `.seg` file via [`SegmentWriter`].
//!    c. Atomically swaps the snapshot (old list + new segment).
//!    d. Writes a WAL checkpoint covering all flushed seq_nos.
//!    e. Prunes WAL generations that are now covered.

use arc_swap::ArcSwap;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tracing::{debug, info, instrument, warn};
use uuid::Uuid;

use crate::backend::StorageBackend;
use crate::segment::{SectionType, SegmentId, SegmentMeta, SegmentReader, SegmentWriter};
use crate::version_map::{VersionMap, VersionRepointTransaction, IN_MEMORY_SEGMENT_ID};
use crate::wal::{SyncMode, WalEntry, WalWriter};
use crate::{Result, SeqNo, StorageError};

// ── Data-directory format marker (RC4 W3 #10) ─────────────────────────────────

/// Highest on-disk data-directory format this binary can read.
///
/// Version 2 reserves digest-derived FTS field filename components. Version 3
/// reserves digest components for field names whose Windows case-identity is
/// not the name itself (`page_Id` versus `page_id`, `ı` versus `i`, `ß`
/// versus `ss`). A v3 binary reads v1 raw side-cars and v2 encoded side-cars.
/// A v2 binary must refuse the directory once a v3 side-car can be created:
/// it would look `page_Id` up as a literal filename and silently skip it.
const DATA_DIR_FORMAT_VERSION: u32 = 3;

/// Baseline written for fresh and pre-marker directories.
///
/// Merely opening a directory with a newer binary must not make rollback
/// impossible. The marker advances to v2 only at the durable preflight for a
/// writer that will create an encoded FTS field filename.
const DATA_DIR_BASE_FORMAT_VERSION: u32 = 1;

/// First layout version that permits digest-derived FTS field components.
const DATA_DIR_FTS_ENCODED_FIELD_COMPONENT_VERSION: u32 = 2;

/// First layout version that digest-encodes field names which collide under
/// NTFS case folding but were portable literals in layout v2.
const DATA_DIR_FTS_CASE_DISTINGUISHED_FIELD_COMPONENT_VERSION: u32 = 3;

#[cfg(any(test, feature = "test-hooks"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataDirFormatWriteFailpoint {
    BeforeTempWrite = 1,
    BeforeRename = 2,
    BeforeParentFsync = 3,
}

/// Name of the format-marker file written at the data-dir root.
const DATA_DIR_META_FILE: &str = "xerj_meta.json";

/// Object-store mode: written into the index data directory when this node
/// lost a catalogue compare-and-swap to another writer. While it exists the
/// store refuses to open; see [`IndexStore::fence_writer`].
pub const OBJECT_STORE_FENCE_FILE: &str = "object_store_fenced.json";

/// Object-store mode: the entity tag and generation of the bucket catalogue
/// this data directory last read or published. Boot compares it with the
/// bucket to tell "my own publish was deferred" (safe to adopt the newer
/// local snapshot) from "someone else published since" (refuse).
const OBJECT_STORE_BASE_FILE: &str = "object_store_base.json";

/// Key prefix for immutable Sequential Catalog entries (COS default fencing).
pub const SEQUENTIAL_CATALOG_PREFIX: &str = "catalogs/seq-";

/// Format the immutable object key for sequential catalog number `seq`.
pub fn sequential_catalog_key(seq: u64) -> String {
    format!("{SEQUENTIAL_CATALOG_PREFIX}{seq:020}.json")
}

/// Parse the sequence number from a key formatted by [`sequential_catalog_key`].
pub fn parse_sequential_catalog_seq(key: &str) -> Option<u64> {
    let digits = key
        .strip_prefix(SEQUENTIAL_CATALOG_PREFIX)?
        .strip_suffix(".json")?;
    if digits.len() == 20 && digits.bytes().all(|b| b.is_ascii_digit()) {
        digits.parse::<u64>().ok()
    } else {
        None
    }
}

/// JSON payload stored in each immutable `catalogs/seq-{S:020}.json` object.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SequentialCatalogEntry {
    pub catalog_seq: u64,
    pub parent_seq: u64,
    pub writer_id: String,
    pub snapshot: IndexSnapshot,
}

/// The authoritative catalogue fetched from an object-store backend.
#[derive(Debug, Clone)]
pub struct AuthoritativeCatalog {
    pub snapshot: IndexSnapshot,
    pub etag: Option<String>,
    pub catalog_seq: Option<u64>,
    pub digest: String,
}

/// Fetch the authoritative catalogue from `backend`, shared by
/// [`IndexStore`] boot and [`crate::object_gc`].
///
/// - When `backend.uses_sequential_catalog()` is true, reads the highest
///   `catalogs/seq-{S:020}.json` object (never trusting the best-effort
///   `snapshot.json` mirror when sequential entries exist). If no sequential
///   entries exist yet, falls back to legacy `snapshot.json` as `seq = 0`.
/// - Otherwise reads `snapshot.json` (with ETag when conditional writes are
///   supported).
pub async fn fetch_authoritative_catalog(
    backend: &dyn StorageBackend,
) -> Result<Option<AuthoritativeCatalog>> {
    fetch_authoritative_catalog_hinted(backend, None).await
}

/// Like [`fetch_authoritative_catalog`], but when `hint_seq` is `Some(seq)`
/// (`seq > 0`), lists `catalogs/seq-*` starting after `seq - 1` first (1 page
/// on warm restarts even when thousands of historical catalogs are retained),
/// falling back to a full listing only if the hinted slice is empty.
pub async fn fetch_authoritative_catalog_hinted(
    backend: &dyn StorageBackend,
    hint_seq: Option<u64>,
) -> Result<Option<AuthoritativeCatalog>> {
    if backend.uses_sequential_catalog() {
        let mut listed = match hint_seq.filter(|&s| s > 0) {
            Some(s) => {
                let start_after = sequential_catalog_key(s - 1);
                backend
                    .list_after(SEQUENTIAL_CATALOG_PREFIX, &start_after, usize::MAX)
                    .await?
            }
            None => Vec::new(),
        };
        if listed.is_empty() {
            listed = backend.list(SEQUENTIAL_CATALOG_PREFIX).await?;
        }
        let highest = listed
            .into_iter()
            .filter_map(|k| parse_sequential_catalog_seq(&k).map(|seq| (seq, k)))
            .max_by_key(|(seq, _)| *seq);

        if let Some((max_seq, key)) = highest {
            let bytes = match backend.read_range(&key, 0, u64::MAX).await {
                Ok(b) => b,
                Err(e) => {
                    return Err(StorageError::Backend(format!(
                        "fetching sequential catalog {key} failed: {e}"
                    )));
                }
            };
            let entry: SequentialCatalogEntry = serde_json::from_slice(&bytes).map_err(|e| {
                StorageError::IncompatibleDataDir(format!(
                    "sequential catalog {key} is present but could not be parsed ({e}). \
                     Refusing to open: treating it as empty would make every bucket-resident \
                     segment invisible."
                ))
            })?;
            if entry.catalog_seq != max_seq {
                return Err(StorageError::IncompatibleDataDir(format!(
                    "sequential catalog {key} declares catalog_seq={} (expected {max_seq})",
                    entry.catalog_seq
                )));
            }
            return Ok(Some(AuthoritativeCatalog {
                snapshot: entry.snapshot,
                etag: None,
                catalog_seq: Some(max_seq),
                digest: catalog_digest(&bytes),
            }));
        }

        // Migration fallback: no `catalogs/seq-*` exists yet; check legacy `snapshot.json`.
        let bytes = match backend
            .read_range(crate::bundle::CATALOG_KEY, 0, u64::MAX)
            .await
        {
            Ok(b) => b,
            Err(StorageError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(e) => {
                return Err(StorageError::Backend(format!(
                    "fetching legacy bucket catalog {} failed: {e}",
                    crate::bundle::CATALOG_KEY
                )));
            }
        };
        let snapshot: IndexSnapshot = serde_json::from_slice(&bytes).map_err(|e| {
            StorageError::IncompatibleDataDir(format!(
                "bucket catalog {} is present but could not be parsed ({e}). Refusing to open.",
                crate::bundle::CATALOG_KEY
            ))
        })?;
        return Ok(Some(AuthoritativeCatalog {
            snapshot,
            etag: None,
            catalog_seq: Some(0),
            digest: catalog_digest(&bytes),
        }));
    }

    let conditional = backend.supports_conditional_write();
    let (bytes, etag) = match if conditional {
        backend.read_with_etag(crate::bundle::CATALOG_KEY).await
    } else {
        backend
            .read_range(crate::bundle::CATALOG_KEY, 0, u64::MAX)
            .await
            .map(|b| (b, None))
    } {
        Ok(read) => read,
        Err(StorageError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(StorageError::Backend(format!(
                "fetching the bucket catalog {} failed: {e}",
                crate::bundle::CATALOG_KEY
            )));
        }
    };
    let snapshot: IndexSnapshot = serde_json::from_slice(&bytes).map_err(|e| {
        StorageError::IncompatibleDataDir(format!(
            "bucket catalog {} is present but could not be parsed ({e}). Refusing \
             to open: treating it as empty would make every bucket-resident \
             segment invisible.",
            crate::bundle::CATALOG_KEY
        ))
    })?;
    Ok(Some(AuthoritativeCatalog {
        snapshot,
        etag,
        catalog_seq: None,
        digest: catalog_digest(&bytes),
    }))
}

/// RAII guard that removes a transient `.bundle_tmp/` file on drop.
struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Allocate a unique transient file path under `<data_dir>/.bundle_tmp/`.
fn bundle_tmp_file(data_dir: &Path, kind: &str, segment_id: &str) -> Result<TempFileGuard> {
    let dir = data_dir.join(crate::bundle::BUNDLE_TMP_DIR);
    std::fs::create_dir_all(&dir)?;
    Ok(TempFileGuard(dir.join(format!(
        "{kind}-{segment_id}-{}.tmp",
        Uuid::new_v4().simple()
    ))))
}

/// Remove crash leftovers in `<data_dir>/.bundle_tmp/` at open time.
fn clear_bundle_tmp_dir(data_dir: &Path) {
    let dir = data_dir.join(crate::bundle::BUNDLE_TMP_DIR);
    if !dir.exists() {
        return;
    }
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

/// Bounded concurrency for boot-time segment bundle hydration.
const BOOT_HYDRATE_CONCURRENCY: usize = 4;

/// What this store knows about the bucket catalogue's current version.
#[derive(Debug, Clone, PartialEq, Eq)]
enum CatalogVersion {
    /// The backend has no conditional PUT, so publication is a blind
    /// overwrite — the pre-existing v1 behaviour, kept for such backends.
    Unconditional,
    /// No catalogue existed when this store last looked.
    Absent,
    /// The catalogue this store last read or wrote carries this tag.
    ETag(String),
    /// Sequential Catalog mode: strictly monotonic `catalogs/seq-{S:020}.json`
    /// claimed with `IfAbsent` (`x-cos-forbid-overwrite: true`) and verified
    /// with a `list_after` high-water probe.
    Sequential { seq: u64, writer_id: String },
}

/// Contents of [`OBJECT_STORE_BASE_FILE`].
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ObjectStoreBase {
    #[serde(default)]
    etag: String,
    generation: u64,
    /// Last confirmed bucket-level sequential catalog number (0 when unused
    /// or before first sequential publish).
    #[serde(default)]
    catalog_seq: u64,
    /// Digests ([`catalog_digest`]) of catalogues this directory tried to
    /// publish after `etag` / `catalog_seq` whose outcome is unknown: the PUT
    /// returned an error, so it may or may not have landed. Boot accepts a
    /// bucket catalogue that matches one of them as this directory's own write.
    /// Absent in files from earlier builds, which means "none".
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pending: Vec<String>,
}

/// Content digest of serialized catalogue bytes, as stored in
/// [`ObjectStoreBase::pending`]. Catalogues name segments by random UUID,
/// so two writers do not produce byte-identical catalogues.
fn catalog_digest(bytes: &[u8]) -> String {
    format!("{:032x}", xxhash_rust::xxh3::xxh3_128(bytes))
}

/// At most this many unconfirmed catalogue attempts are remembered; older
/// ones are dropped (a later match against them would fence, fail-closed).
const MAX_UNCONFIRMED_CATALOGS: usize = 64;

/// Contents of `xerj_meta.json`.
///
/// `format_version` is REQUIRED — a marker file that lacks it is treated as
/// corrupt (deserialization fails → refuse to open). Provenance fields carry
/// `#[serde(default)]` so the marker tolerates field additions across
/// versions the same way the manifest does.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct DataDirMeta {
    /// Data-dir layout version this directory was last written with.
    format_version: u32,
    /// Best-effort provenance for operators; ignored by the version gate.
    #[serde(default)]
    xerj_version: String,
}

// ── IndexSnapshot ─────────────────────────────────────────────────────────────

/// Immutable snapshot of the active segments at a point in time.
///
/// Stored inside `ArcSwap<IndexSnapshot>`.  Readers load a copy of the `Arc`
/// (cheap, no lock) and can iterate the segment list without holding any mutex.
/// Writers create a new `IndexSnapshot` with the updated list and swap it in.
///
/// ## Upgrade hygiene (RC4 W3 #10)
///
/// `segments` is REQUIRED with no serde default: it is the core of the
/// manifest, so a `snapshot.json` that lacks it (e.g. a truncated `{}` or a
/// wrong-shaped file) fails to deserialize and is refused rather than
/// silently loaded as an empty snapshot — which would orphan (and then GC)
/// every segment on disk. The other fields carry `#[serde(default)]` so a
/// manifest written by a different xerj version, missing one of them, still
/// loads.
/// Pointer to the latest persisted HNSW vector snapshot bundle in object
/// storage (`vectors/hnsw-<seq_no>.bundle`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VectorSnapshotRef {
    /// Object key relative to the index namespace (`vectors/hnsw-<seq>.bundle`).
    pub key: String,
    /// Store sequence number captured when `graph.bin` + `ids.json` were saved.
    pub seq_no: SeqNo,
    /// Bundle size in bytes.
    #[serde(default)]
    pub bytes: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IndexSnapshot {
    /// Ordered list of active segments (oldest first).
    pub segments: Vec<SegmentMeta>,
    /// Snapshot generation — incremented on every flush/merge.
    #[serde(default)]
    pub generation: u64,
    /// The highest seq_no covered by segments in this snapshot.
    #[serde(default)]
    pub max_seq_no: SeqNo,
    /// Optional latest HNSW vector snapshot bundle in object storage.
    /// Absent in older manifests (`#[serde(default)]` preserves full backward
    /// compatibility).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vector_snapshot: Option<VectorSnapshotRef>,
}

impl IndexSnapshot {
    fn empty() -> Self {
        Self {
            segments: Vec::new(),
            generation: 0,
            max_seq_no: 0,
            vector_snapshot: None,
        }
    }

    fn with_new_segment(&self, meta: SegmentMeta) -> Self {
        let max_seq_no = self.max_seq_no.max(meta.max_seq_no);
        let mut segments = self.segments.clone();
        segments.push(meta);
        Self {
            segments,
            generation: self.generation + 1,
            max_seq_no,
            vector_snapshot: self.vector_snapshot.clone(),
        }
    }

    fn replace_segments(&self, remove_ids: &[SegmentId], add: SegmentMeta) -> Self {
        let remove_set: std::collections::HashSet<&str> =
            remove_ids.iter().map(String::as_str).collect();
        let mut segments: Vec<SegmentMeta> = self
            .segments
            .iter()
            .filter(|s| !remove_set.contains(s.id.as_str()))
            .cloned()
            .collect();
        segments.push(add);
        let max_seq_no = segments.iter().map(|s| s.max_seq_no).max().unwrap_or(0);
        Self {
            segments,
            generation: self.generation + 1,
            max_seq_no,
            vector_snapshot: self.vector_snapshot.clone(),
        }
    }
}

// ── Memtable entry ────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct MemEntry {
    pub seq_no: SeqNo,
    pub doc_id: String,
    /// `None` = tombstone (delete).
    pub source: Option<std::sync::Arc<serde_json::Value>>,
    /// Raw JSON bytes of the source document. When non-empty, the segment
    /// writer uses these directly instead of re-serializing the Value —
    /// saving ~500ns/doc on the flush hot path.
    pub source_bytes: std::sync::Arc<[u8]>,
    /// Heap bytes this entry charges to `memtable_bytes` (raw bytes length,
    /// or a structural estimate of the parsed `source`).  Carried ON the
    /// entry so `prune_published_memtable` can recompute the counter
    /// exactly, without re-serialising anything.
    pub charge: u64,
}

/// Fixed charge for a tombstone `MemEntry` (String doc_id + SeqNo + Arcs).
const TOMBSTONE_CHARGE: u64 = 64;

/// Structural heap estimate for a parsed source document.
///
/// `source.to_string().len()` (the pre-#948 accounting) serialises the whole
/// document on every write just to measure it — a full JSON render per doc on
/// the explicit-id bulk path.  Walking the tree costs no formatting and no
/// allocation and stays within ~10 % of the serialised length on
/// mailbox-shaped documents (many medium string fields).
pub fn estimate_value_bytes(v: &serde_json::Value) -> u64 {
    match v {
        serde_json::Value::Null => 8,
        serde_json::Value::Bool(_) => 1,
        serde_json::Value::Number(n) => n.to_string().len() as u64 + 8,
        serde_json::Value::String(s) => s.len() as u64 + 16, // header + heap buf
        serde_json::Value::Array(a) => 8 + a.iter().map(estimate_value_bytes).sum::<u64>(),
        serde_json::Value::Object(m) => {
            // IndexMap bucket: key String + value + bucket overhead.
            32 + m
                .iter()
                .map(|(k, v)| (k.len() as u64 + 16) + estimate_value_bytes(v))
                .sum::<u64>()
        }
    }
}

impl MemEntry {
    /// Charge for a live entry: raw bytes when present (the turbo-raw bulk
    /// path), else the structural estimate of the parsed source.
    fn charge_for(source: &serde_json::Value, source_bytes: &std::sync::Arc<[u8]>) -> u64 {
        if !source_bytes.is_empty() {
            source_bytes.len() as u64
        } else {
            estimate_value_bytes(source)
        }
    }
}

/// Opaque handle holding a drained memtable.
///
/// Returned by `IndexStore::take_memtable_for_flush` and consumed by
/// `IndexStore::finalize_flush_with_publisher`.  The engine layer uses this
/// two-step drain/finalise split to drop its FTS write lock before the
/// expensive segment + side-car I/O — unblocking ingest during the flush.
pub struct DrainedMemtable {
    pub entries: Vec<MemEntry>,
}

#[derive(Debug)]
pub enum FlushFinalizeOutcome {
    Empty,
    Published {
        meta: SegmentMeta,
        maintenance_deferred: bool,
    },
}

/// Pads and aligns a value to its own 64-byte cache line, so writes to
/// adjacent fields do not invalidate it (false sharing).
#[repr(align(64))]
struct CacheLine<T>(T);

impl<T> std::ops::Deref for CacheLine<T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &T {
        &self.0
    }
}

// ── Fsck report types ─────────────────────────────────────────────────────────
//
// ── SnapshotReadGuard ─────────────────────────────────────────────────────────

/// A loaded [`IndexSnapshot`] plus a **read lease** on its segment files.
///
/// Returned by [`IndexStore::snapshot`].  While any guard is alive, files
/// of segments retired by a concurrent merge are parked in a graveyard
/// instead of being unlinked (`IndexStore::retire_segment_files`), so a
/// scan iterating this snapshot's segment list can always open every
/// segment it references.  Dropping the last guard sweeps the graveyard.
///
/// Derefs to `Arc<IndexSnapshot>` exactly like the
/// `arc_swap::Guard<Arc<IndexSnapshot>>` it wraps, so call sites are
/// source-compatible with the pre-lease `snapshot()`.
pub struct SnapshotReadGuard<'a> {
    snap: arc_swap::Guard<Arc<IndexSnapshot>>,
    store: &'a IndexStore,
}

impl std::ops::Deref for SnapshotReadGuard<'_> {
    type Target = Arc<IndexSnapshot>;
    fn deref(&self) -> &Arc<IndexSnapshot> {
        &self.snap
    }
}

impl Drop for SnapshotReadGuard<'_> {
    fn drop(&mut self) {
        // Last lease out sweeps the graveyard.  `fetch_sub` returning 1
        // means this was the final outstanding lease; the flag check skips
        // the graveyard lock when nothing is parked (see
        // `retired_segments_non_empty` for why this cannot miss a retire).
        if self
            .store
            .read_leases
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst)
            == 1
            && self
                .store
                .retired_segments_non_empty
                .load(std::sync::atomic::Ordering::SeqCst)
        {
            self.store.sweep_retired_segments();
        }
    }
}

// Returned by `IndexStore::fsck_segments()`. Per-section CRC32C is
// computed at write time and validated on every section_checked()
// call. The fast `section()` read path skips revalidation for perf;
// fsck goes back over every section to prove the bytes haven't been
// corrupted at rest.

/// One section's fsck result inside a segment.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct FsckSectionReport {
    /// `Stored` / `FtsPostings` / `DocValues` / etc. (Debug-stringified
    /// to avoid leaking the SectionType repr to JSON consumers).
    pub kind: String,
    pub ok: bool,
    /// Reason on failure (`section_checked` Err).
    pub error: Option<String>,
}

/// One segment's fsck result.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct FsckSegmentReport {
    pub segment_id: String,
    pub sections: Vec<FsckSectionReport>,
    /// `Some` if the segment couldn't be opened at all (mmap fail,
    /// missing file, etc.). When present the `sections` vec is empty.
    pub open_error: Option<String>,
}

/// Aggregate fsck report — what `_admin/segments/fsck` returns.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct FsckReport {
    pub segments: Vec<FsckSegmentReport>,
    pub total_segments_checked: usize,
    pub total_sections_checked: usize,
    /// Count of sections where the recomputed CRC32C disagreed with
    /// the stored one — i.e. on-disk bit rot. A non-zero value here
    /// is an immediate operator-action signal.
    pub corrupt_sections: usize,
}

// ── StorageMode ───────────────────────────────────────────────────────────────

/// Controls where flushed segments are written.
///
/// - `Local`: segments are written to `data_dir/segments/` (current default).
/// - `ObjectStore`: one immutable bundle object per segment (issue #965's
///   ZBM1 format, `crate::bundle`) plus a `snapshot.json` catalogue. The
///   bundle is the durable copy; the FAMILY materializes into
///   `data_dir/segments` on this node — at flush time (it was just written
///   there) and on read/boot when absent (fetched and CRC-verified), so a
///   hydrated node looks exactly like a local-mode one and every existing
///   recovery path works unchanged.
pub enum StorageMode {
    /// All segment data lives in `data_dir` on the local filesystem.
    Local,
    /// Segment data is durably stored in the object-store backend.
    ObjectStore {
        backend: std::sync::Arc<dyn StorageBackend>,
        /// RESERVED, DORMANT (issue #965): families now materialize in
        /// `data_dir/segments`, not here. The field survives so existing
        /// constructors and `Debug` output keep compiling; the
        /// `SegmentCache` machinery that consumed it is unwired on the
        /// index path and awaits a bounded-cache design (see
        /// docs/OBJECT_STORAGE.md "What is not wired").
        cache_dir: PathBuf,
    },
}

impl std::fmt::Debug for StorageMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StorageMode::Local => write!(f, "StorageMode::Local"),
            StorageMode::ObjectStore { cache_dir, .. } => {
                write!(
                    f,
                    "StorageMode::ObjectStore {{ cache_dir: {:?} }}",
                    cache_dir
                )
            }
        }
    }
}

// ── IndexStoreConfig ─────────────────────────────────────────────────────────

#[derive(Debug)]
pub struct IndexStoreConfig {
    /// Flush the memtable when it exceeds this many bytes.
    pub memtable_max_bytes: usize,
    /// Maximum WAL file size before rotation.
    pub wal_max_size_bytes: u64,
    /// WAL sync mode.
    ///
    /// RC4 W1 #9 — this is now honored EVERYWHERE, including the bulk
    /// paths (`wal_append_batch` / `wal_append_batch_raw`), which
    /// previously forced Batched behaviour and only fsynced via the
    /// `XERJ_STRICT_SYNC` env var — silently ignoring an operator's
    /// explicit `wal_sync = "sync"` opt-in.
    ///
    /// - `Strict`  (`wal_sync = "sync"`): fsync before every ack.  On the
    ///   bulk paths this is one fsync per bulk request (group commit) —
    ///   the same granularity as ES's per-request translog fsync.
    /// - `Batched` (`wal_sync = "batched"`): writes reach the kernel page
    ///   cache before ack (process-crash durable); every dirty WAL shard
    ///   is fsynced within `wal_batch_ms` of the write that dirtied it
    ///   (power-loss window bounded to `wal_batch_ms`) by the shared
    ///   [`crate::wal_fsync`] scheduler.
    pub sync_mode: SyncMode,
    /// RC4 W1 #9 — batched-fsync deadline (milliseconds) applied to a WAL
    /// shard when a write dirties it, `sync_mode == Batched`.  `0` opts the
    /// store out of scheduled fsyncs entirely (used by `wal_sync = "async"`:
    /// never fsync, OS decides — and by unit tests that don't want them).
    pub wal_batch_ms: u64,
    /// Schema version for new segments.
    pub schema_version: u32,
    /// Storage destination for flushed segments.
    pub storage_mode: StorageMode,
    /// Number of independent WAL shards (default: 1 for backward compat).
    /// When > 1, each shard gets its own WAL file (`wal_s{N}/`) for
    /// parallel writes without cross-shard mutex contention.
    pub num_wal_shards: usize,
    /// Rotated WAL generations kept per shard even once every entry in them
    /// is durable in a segment (default: `0` — prune as soon as it is safe).
    ///
    /// This is the retention floor a WAL consumer needs: with the default,
    /// `prune_verified` deletes a rotated generation the moment a flush makes
    /// it redundant, so a #320 tap whose target is down for longer than one
    /// flush interval loses entries. Raising it buys the consumer that much
    /// slack at a cost bounded by `n * wal_max_size_bytes` per shard — a
    /// floor, never a lease, so a stalled consumer still cannot fill the disk.
    pub wal_min_retained_generations: u64,
}

/// A raw JSON batch that has been completely validated before publication.
///
/// Fields are private so callers cannot bypass validation and hand malformed
/// bytes to the WAL writer.  The parsed form is retained only when requested
/// by an engine path that will reuse it for schema/FTS work.
pub type RawJsonDoc = (String, std::sync::Arc<[u8]>);
pub type ParsedRawSources = Vec<std::sync::Arc<serde_json::Value>>;

#[derive(Debug)]
pub struct ValidatedRawBatch {
    docs: Vec<RawJsonDoc>,
    parsed: Option<ParsedRawSources>,
}

impl ValidatedRawBatch {
    pub fn docs(&self) -> &[RawJsonDoc] {
        &self.docs
    }

    pub fn parsed(&self) -> Option<&[std::sync::Arc<serde_json::Value>]> {
        self.parsed.as_deref()
    }

    pub fn into_parts(self) -> (Vec<RawJsonDoc>, Option<ParsedRawSources>) {
        (self.docs, self.parsed)
    }
}

const MAX_RAW_JSON_NESTING: usize = 128;

fn validate_raw_json_nesting(bytes: &[u8]) -> std::result::Result<(), String> {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for &byte in bytes {
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'{' | b'[' => {
                depth += 1;
                if depth > MAX_RAW_JSON_NESTING {
                    return Err(format!(
                        "JSON nesting exceeds the supported limit of {MAX_RAW_JSON_NESTING}"
                    ));
                }
            }
            b'}' | b']' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    Ok(())
}

impl Default for IndexStoreConfig {
    fn default() -> Self {
        Self {
            memtable_max_bytes: 32 * 1024 * 1024,  // 32 MiB
            wal_max_size_bytes: 128 * 1024 * 1024, // 128 MiB
            sync_mode: SyncMode::Batched,
            wal_batch_ms: 0,
            schema_version: 1,
            storage_mode: StorageMode::Local,
            num_wal_shards: 1,
            wal_min_retained_generations: 0,
        }
    }
}

/// RC4 W1 #9 — one-time loud warning when `XERJ_SKIP_WAL` disables the
/// write-ahead log entirely.  Pre-fix the env var was honored silently;
/// an operator (or stray benchmark script) could run a production node
/// with ZERO durability and nothing in the logs saying so.
fn warn_skip_wal_once() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        warn!(
            "XERJ_SKIP_WAL is set: the write-ahead log is DISABLED. \
             Acknowledged writes exist only in memory until a segment \
             flush — ANY crash loses them. Never use this outside \
             throwaway benchmarks."
        );
        eprintln!(
            "WARNING: XERJ_SKIP_WAL is set — WAL disabled, acked writes are \
             NOT crash-durable. Never use this outside throwaway benchmarks."
        );
    });
}

// ── IndexStore ────────────────────────────────────────────────────────────────

/// Per-index storage engine.
///
/// All public methods are safe to call from multiple threads.  WAL writes are
/// serialized through the internal `Mutex<WalWriter>`; snapshot reads are
/// completely lock-free via `ArcSwap`.
//
// Sharding note: the memtable shard count is not a compile-time constant. It
// lives in `IndexStore.num_shards`, derived at construction from
// `IndexStoreConfig.num_wal_shards.max(1).next_power_of_two()` (usually
// plumbed from `Config.engine.ingest_shards`). Each shard has its own
// `Mutex<Vec<MemEntry>>` — so concurrent bulk paths on different shards don't
// contend on one global lock — and must be a power of two so the shard index
// is `hash & (N-1)`. The previous `pub const MEMTABLE_SHARDS: usize = 16;`
// was a footgun: the static `shard_for_doc_id` helper used it as the modulus
// while the instance `shard_for(&self)` used `self.num_shards`, producing
// inconsistent routing on any deployment that didn't land on 16.
pub struct IndexStore {
    /// Root directory for this index's data files.
    pub data_dir: PathBuf,
    config: IndexStoreConfig,
    /// Serializes monotonic data-directory marker advancement. The durable
    /// writer itself is atomic, but without this latch concurrent future
    /// version transitions could let a lower version overwrite a higher one.
    data_dir_format_lock: Mutex<()>,
    /// Process-local proof that the v2 marker has crossed the platform's
    /// durable-publication boundary: parent-directory fsync on Unix, or
    /// same-directory Win32 write-through replacement on Windows. Merely
    /// observing v2 is insufficient: Unix may expose a rename before its
    /// parent fsync, and an older Windows build may have used the non-durable
    /// directory-sync shim. The format lock serializes the false -> true
    /// transition so concurrent flush/merge retries cannot bypass confirmation.
    fts_v2_marker_durability_confirmed: AtomicBool,
    /// Process-local proof that format version 3 has crossed the same
    /// durable-publication boundary as the v2 flag. A confirmed v2 marker is
    /// not proof of v3: the next case-distinguished field must still advance
    /// 2 → 3. Confirming v3 also latches the v2 flag so a later v2 preflight
    /// cannot rewrite the marker back down.
    fts_v3_marker_durability_confirmed: AtomicBool,
    #[cfg(any(test, feature = "test-hooks"))]
    data_dir_format_write_failpoint: std::sync::atomic::AtomicU8,
    #[cfg(any(test, feature = "test-hooks"))]
    fts_v2_marker_durability_confirmations: AtomicU64,
    #[cfg(any(test, feature = "test-hooks"))]
    fts_v3_marker_durability_confirmations: AtomicU64,
    /// Actual memtable shard count, derived at open time from
    /// `IndexStoreConfig.num_wal_shards.max(1).next_power_of_two()`.
    num_shards: usize,
    /// Current active segment snapshot.
    snapshot: ArcSwap<IndexSnapshot>,
    /// Sharded WAL writers — each shard has its own WAL file and mutex.
    /// Batches route to a shard by `xxh3(doc_id) & (num_shards - 1)`.
    /// When num_wal_shards=1, this is equivalent to the old single-WAL path.
    ///
    /// Issue #334 — each shard is behind its own `Arc` so the process-wide
    /// batched-fsync scheduler ([`crate::wal_fsync`]) can hold a `Weak` to
    /// exactly the shards that have un-fsynced bytes, instead of this store
    /// owning a thread that polls all of them.
    wal_shards: Vec<Arc<Mutex<WalWriter>>>,
    /// Per-document version map.
    pub version_map: Arc<VersionMap>,
    /// Monotonically increasing sequence number.
    seq_counter: Arc<AtomicU64>,
    /// Pending (un-flushed) memtable entries, sharded by doc_id hash.
    ///
    /// Each bulk ingest batch is routed to exactly ONE shard — all of a
    /// batch's documents live in the same shard so that a single shard
    /// lock protects both the WAL-seq ordering and the memtable push.
    /// Sharding lets N concurrent bulk clients hit N different shards
    /// without serialising on a single global mutex — measured ~3-4×
    /// ingest scaling on multi-client benchmarks.
    memtable_shards: Vec<Mutex<Vec<MemEntry>>>,
    /// Aggregate estimated byte size across all shards.
    memtable_bytes: AtomicU64,
    /// M5.20 — hold-open SegmentReader cache.
    ///
    /// Pre-M5.20 `open_segment` re-opened (File::open + mmap + full-file
    /// CRC validation) every segment on every query.  With 197 segments
    /// and 32 concurrent clients the concurrent QPS bench collapsed to
    /// ~1 QPS / 7.6 s p50 because of repeated mmap syscalls and
    /// gigabytes of redundant CRC work per second.
    ///
    /// Segments are immutable once flushed — we keep one `Arc<SegmentReader>`
    /// per segment_id in a DashMap.  The reader owns its mmap and does
    /// CRC validation exactly once at open time.  Querying threads
    /// only do an `Arc::clone`, no file I/O.
    seg_reader_cache: dashmap::DashMap<String, Arc<crate::segment::SegmentReader>>,
    /// Millis-since-epoch of the last WAL maintenance (checkpoint +
    /// rotate + prune) call.  `finalize_flush_with_publisher` used to
    /// run this loop for ALL 16 WAL shards on EVERY segment flush.
    /// With 16 concurrent shard flushes that's 16 × 16 = 256 lock
    /// acquires + 16 file writes per flush cycle — the dominant cost
    /// once the sync-path refactor eliminated async overhead.  Now we
    /// gate the work with a CAS + time window: at most one caller
    /// every `WAL_MAINTENANCE_INTERVAL_MS` runs it on behalf of all
    /// concurrent flushers.
    last_wal_maintenance_ms: AtomicU64,
    /// Merge-race fix (2026-07) — number of outstanding
    /// [`SnapshotReadGuard`]s (read leases).  Every reader that obtains a
    /// segment list via [`IndexStore::snapshot`] holds a lease for as long
    /// as it keeps the guard, and retired (merged-away) segment files are
    /// only unlinked once this count reaches zero.  See
    /// `retire_segment_files` for the full race description.
    ///
    /// Every query bumps this twice (lease taken, lease dropped), so it sits
    /// on its own cache line: otherwise it shares one with neighbouring
    /// fields such as `memtable_bytes`, which every indexed document bumps,
    /// and readers and writers keep invalidating each other's line (#1394).
    read_leases: CacheLine<std::sync::atomic::AtomicUsize>,
    /// True while `retired_segments` holds ids. Lets the last lease drop
    /// skip the graveyard lock when nothing is parked (the common case).
    /// It is stored under that lock whenever the graveyard changes, and read
    /// without it. Both sides use `SeqCst`: a retire stores `true` and then
    /// loads `read_leases`, while a lease drop decrements `read_leases` and
    /// then loads this flag. In the single total order, either the drop sees
    /// `true` and sweeps, or the retire sees zero leases and sweeps itself.
    retired_segments_non_empty: AtomicBool,
    /// Graveyard of segment ids retired by `apply_merge` whose on-disk
    /// files could not be deleted immediately because a read lease was
    /// outstanding.  Swept (files unlinked, reader-cache entries evicted)
    /// by the last lease drop; crash leftovers are handled by the on-open
    /// `cleanup_orphaned_segment_files` (their `.ids` resurrection marker
    /// is already unlinked at retire time, so `recover_orphaned_segments`
    /// can never resurrect them as duplicates).
    retired_segments: Mutex<Vec<SegmentId>>,
    /// #871 — fired after every `self.snapshot` swap that changes the
    /// segment set: flush publication, merge application, tombstone-only
    /// segment persistence, orphan recovery. These are the only events
    /// that can create a merge candidate, so the engine installs a hook
    /// here that debounce-schedules a merge-policy check — mirroring the
    /// #334 wal_fsync design (work is scheduled by the event that creates
    /// it; an idle index costs no timer and no wakeup). `None` (e.g.
    /// storage-crate unit tests) is a no-op. The hook is cloned out of the
    /// mutex before it runs, so it never executes under a store lock.
    segments_changed_hook: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// Delete-durability fix (2026-07): `doc_id → (delete seq_no, wal
    /// shard)` for every acknowledged delete whose ONLY durable record
    /// is still its `WalEntry::Delete` in the WAL.
    ///
    /// Background: a delete is expressed as (a) a WAL entry, (b) an
    /// in-RAM version-map tombstone, and (c) the FTS/storage memtables
    /// dropping the doc.  Segment flushes carry NO tombstones the
    /// reopen path can see (`rebuild_version_map_from_segments` loads
    /// every segment-resident doc as live), so until a background merge
    /// physically drops the doc from all segments, the WAL entry is the
    /// only thing standing between an acked delete and resurrection on
    /// restart.  Pre-fix, every flush's WAL maintenance (checkpoint +
    /// force-rotate + prune) destroyed those entries — `prune()` deletes
    /// any rotated generation that has a checkpoint file, regardless of
    /// the checkpoint's `max_seq_no` — so `DELETE → ack → _flush/_refresh
    /// /shutdown → restart` brought the docs back (batch-5 adversarial
    /// verifier, 2026-07-09).
    ///
    /// Invariant: WAL maintenance MUST NOT checkpoint/rotate/prune a WAL
    /// shard that appears in this map ("pinned").  Entries are recorded
    /// BEFORE the WAL append (so a maintenance pass that rechecks under
    /// the WAL shard mutex can never miss a racing delete) and removed
    /// by `sweep_pending_deletes` once the delete is subsumed — i.e. the
    /// doc was re-indexed with a newer seq_no AND that newer version has
    /// been flushed into a real segment.  Deletes that are never
    /// subsumed pin their WAL shard (bounded retention growth on
    /// delete-heavy workloads) — the accepted RC trade-off; the durable
    /// design is segment-level tombstones (see SectionType::Tombstones
    /// note in the flush path).
    pending_deletes: Mutex<std::collections::HashMap<String, (SeqNo, usize)>>,
    /// RC4 W1 #8 follow-up — per-generation verification verdict cache for
    /// the verified WAL prune, keyed by `(wal_shard, generation)`.
    ///
    /// Without it, every 1 s maintenance tick re-decoded EVERY retained
    /// rotated generation end-to-end (LZ4 + serde_json per entry) just to
    /// re-discover that some entries were still unflushed — O(retained WAL
    /// bytes) of parse work per tick, i.e. potentially many seconds' worth
    /// of ingest re-parsed every second on a busy shard between flushes.
    /// Verdicts are stable (durability proofs are monotone: seqs only
    /// grow, a doc's segment residency never reverts to `__memtable__`
    /// for the same-or-older seq), so a generation is decoded ONCE; later
    /// ticks re-check only its remaining unproven `(doc_id, seq)` pairs
    /// against the version map and prune once the list drains.
    wal_prune_cache: Mutex<std::collections::HashMap<(usize, u64), WalGenVerdict>>,
    /// #3324 — serializes WAL maintenance passes on this store. A pass
    /// holds each shard's WAL mutex only to rotate; this lock keeps two
    /// passes from working on the same frozen generations at once. Appends
    /// never take it.
    wal_maintenance_lock: Mutex<()>,
    /// #3351 Option 2 — serializes `save_snapshot()` across `snapshot.load()`
    /// → serialize → tmp write → `sync_all` → `rename` → `fsync_dir` so
    /// concurrent flush and merge snapshot saves are strictly monotonic and
    /// can never regress `snapshot.json` back to retired inputs.
    snapshot_save_lock: Mutex<()>,
    /// #3351 Option 2 — merged-away input segment ids whose post-bracket
    /// `save_snapshot()` failed. Retained on disk until a later merge
    /// snapshot save succeeds, then drained (version-map sweep + local
    /// retirement).
    deferred_merge_retirements: Mutex<Vec<(Vec<SegmentId>, bool)>>,
    /// Issue #965 — serializes object-store publication sequences
    /// (pack → bundle PUT → catalog PUT) so a catalog can never be written
    /// while a snapshot-referenced bundle is still in flight (the flush-tail
    /// vs merge-tail race; see `publish_catalog_to_backend`).
    object_publish_lock: Mutex<()>,
    /// Issue #965 — segment ids whose bundles are known durable in the
    /// bucket: populated at upload, rebuilt from a bucket list at open.
    /// Publish defers while any snapshot-referenced id is absent from it.
    durable_bundles: Mutex<std::collections::HashSet<SegmentId>>,
    /// Object-store mode: the catalogue version the next publish must
    /// match (`If-Match`), or `Absent` for `If-None-Match: *`. Guarded by
    /// `object_publish_lock` in practice; its own mutex keeps it `Sync`.
    catalog_version: Mutex<CatalogVersion>,
    /// Object-store mode: set once this store loses a catalogue CAS. Every
    /// write entry point checks it (one relaxed load) and refuses.
    writer_fenced: AtomicBool,
    /// Why `writer_fenced` was set, for the error every refused write returns.
    writer_fenced_reason: Mutex<Option<String>>,
    /// Object-store mode: digests of catalogue PUTs since the last
    /// confirmed version whose outcome is unknown (the call errored, so the
    /// write may have landed). A refused PUT that finds one of these in the
    /// bucket is this store's own earlier write, not another writer.
    unconfirmed_catalogs: Mutex<Vec<String>>,
    #[cfg(any(test, feature = "test-hooks"))]
    fail_next_snapshot_save: std::sync::atomic::AtomicBool,
    #[cfg(any(test, feature = "test-hooks"))]
    fail_snapshot_save_after: std::sync::atomic::AtomicUsize,
    #[cfg(any(test, feature = "test-hooks"))]
    snapshot_save_failures_remaining: std::sync::atomic::AtomicUsize,
    #[cfg(any(test, feature = "test-hooks"))]
    snapshot_save_hook: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    #[cfg(test)]
    fail_next_wal_maintenance: std::sync::atomic::AtomicBool,
    /// Parks a WAL maintenance pass after it froze a generation: the pass
    /// waits on this barrier twice, between the rotation and the fsync.
    #[cfg(test)]
    frozen_work_pause: Mutex<Option<Arc<std::sync::Barrier>>>,
    #[cfg(test)]
    publication_failpoint: std::sync::atomic::AtomicU8,
    #[cfg(test)]
    orphan_disarm_fail_after: std::sync::atomic::AtomicUsize,
}

/// Authoritative publication state returned by transactional merge apply.
#[derive(Debug)]
pub enum MergePublicationOutcome {
    Published { maintenance_deferred: bool },
}

/// Failure classification for transactional merge publication.
#[derive(Debug)]
pub enum MergePublicationError {
    NotPublished(StorageError),
    Indeterminate {
        publication: StorageError,
        rollback: StorageError,
    },
}

/// Merge inputs whose orphan recovery is already durably disarmed.
///
/// Returned by [`IndexStore::disarm_merge_inputs`] and consumed by
/// [`IndexStore::publish_merge_in_memory`] or
/// [`IndexStore::apply_merge_with_repoints`]. The disarm persists the
/// snapshot and fsyncs the segments directory; doing it first lets a caller
/// keep that disk work out of its reader-blocking publication bracket
/// (#3351). The inputs stay snapshot-listed and readable until the merge
/// publishes, so dropping this without publishing is the same handled state
/// as an aborted merge.
#[derive(Debug)]
#[must_use = "pass the disarmed inputs to publish_merge_in_memory or apply_merge_with_repoints"]
pub struct DisarmedMergeInputs {
    ids: Vec<SegmentId>,
}

impl DisarmedMergeInputs {
    pub fn segment_ids(&self) -> &[SegmentId] {
        &self.ids
    }
}

/// In-memory merge publication awaiting post-bracket manifest persistence
/// (#3351 Option 2).
///
/// Returned by [`IndexStore::publish_merge_in_memory`] inside the reader
/// publication bracket (zero fsyncs) and consumed by
/// [`IndexStore::persist_published_merge`] after the bracket drops.
#[derive(Debug)]
#[must_use = "pass PendingMergePersistence to persist_published_merge outside the reader bracket"]
pub struct PendingMergePersistence {
    merged_ids: Vec<SegmentId>,
    new_meta: SegmentMeta,
    merged_total: u64,
}

/// Cached verification state of one rotated WAL generation.
enum WalGenVerdict {
    /// Every entry proven durable-or-superseded — prunable now.
    Durable,
    /// Entries still unproven at last check: `(is_delete, doc_id, seq)`.
    /// Re-verified against the version map on each maintenance tick;
    /// drained-to-empty ⇒ Durable.
    Unproven(Vec<(bool, String, SeqNo)>),
    /// The file failed to decode end-to-end (torn tail from a crash) —
    /// never prunable this process lifetime; skipped without re-decoding.
    Undecodable,
}

// ── Object-store publication helpers (issue #965) ────────────────────────────

/// Key for a segment bundle in the backend (one immutable object per
/// segment — see [`crate::bundle`]).
fn segment_bundle_key(segment_id: &str) -> String {
    crate::bundle::bundle_key(segment_id)
}

/// Drive one backend future to completion from sync code.
///
/// Two calling contexts, both real in this codebase:
///
/// - ON a Tokio worker (`flush` from an async handler, `open` at boot): park
///   the worker with `block_in_place` and drive the future on it. This
///   requires a MULTI-THREAD runtime (a current-thread runtime panics); every
///   object-store test therefore runs under
///   `#[tokio::test(flavor = "multi_thread")]`, and Local mode never calls
///   this.
/// - OFF the runtime entirely: the engine runs flush finalizers on plain std
///   threads (`xerj-bg-*`), where `Handle::current()` has no answer. There
///   the future is driven on a process-global current-thread runtime, created
///   on first use and shared for the lifetime of the process. It spawns no
///   worker thread: a multi-thread runtime's worker is `std::thread::Builder`,
///   which panics in the child when the alternate signal stack cannot be
///   mapped and aborts the node (#1122). Callers take turns on a mutex.
///   Local mode never creates it. A build failure is an error from this
///   call, and the next call tries again.
///
/// The futures driven here are plain backend I/O and never re-enter
/// `block_on_backend`, so the dedicated runtime cannot nest `block_on`.
/// Drive a storage-backend future from synchronous callers (safe on both
/// Tokio worker threads via `block_in_place` and native threads via the
/// `#1122`-compliant `current_thread` `object_io_runtime`).
pub fn block_on_storage_future<T>(
    fut: impl std::future::Future<Output = crate::Result<T>>,
) -> crate::Result<T> {
    block_on_backend(fut)
}

fn block_on_backend<T>(
    fut: impl std::future::Future<Output = crate::Result<T>>,
) -> crate::Result<T> {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => tokio::task::block_in_place(|| handle.block_on(fut)),
        Err(_) => {
            let runtime = object_io_runtime()?;
            let guard = runtime
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.block_on(fut)
        }
    }
}

/// The off-runtime driver described on [`block_on_backend`].
/// `true` when opening `path` fails because it is not there.
///
/// Any other error (permission, I/O) leaves the snapshot entry in place
/// so a later open reports that error instead of dropping a segment whose
/// file may still exist.
fn segment_file_missing(path: &Path) -> bool {
    match std::fs::File::open(path) {
        Ok(_) => false,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

fn object_io_runtime() -> crate::Result<&'static std::sync::Mutex<tokio::runtime::Runtime>> {
    static RUNTIME: std::sync::OnceLock<std::sync::Mutex<tokio::runtime::Runtime>> =
        std::sync::OnceLock::new();
    if let Some(runtime) = RUNTIME.get() {
        return Ok(runtime);
    }
    // Current-thread: `block_on` drives the future on the caller. A
    // multi-thread build would spawn a worker with `std::thread::Builder`
    // and abort the process if that child's signal stack could not be
    // mapped (#1122). `.expect` did the same for a `build()` error.
    // Blocking threads, if a backend future asks for one, stop at 4 and
    // are not reaped after 10 seconds (that reap is a later spawn).
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(4)
        .thread_keep_alive(std::time::Duration::from_secs(24 * 60 * 60))
        .thread_name("xerj-obj-io")
        .build()
        .map_err(|error| {
            crate::StorageError::Backend(format!(
                "could not start the object-store I/O runtime ({error}); \
                 the index stays open and this object operation fails (#1122)"
            ))
        })?;
    Ok(RUNTIME.get_or_init(|| std::sync::Mutex::new(runtime)))
}

const WAL_MAINTENANCE_INTERVAL_MS: u64 = 1_000;

/// Refuse one raw document before `IgnoredAny` or `from_slice` builds a DOM
/// (#1122). Bulk filters the same ceiling per item so a mixed batch does not
/// reach here; this is the backstop for `index_batch_turbo_raw`.
fn reject_oversized_indexed_document(
    doc_id: &str,
    position: usize,
    source_bytes: &[u8],
) -> Result<()> {
    if xerj_common::document_limit::indexed_document_too_large(source_bytes.len()) {
        return Err(StorageError::RawBatchValidation {
            doc_id: doc_id.to_string(),
            position,
            reason: xerj_common::document_limit::indexed_document_refusal(source_bytes.len()),
        });
    }
    Ok(())
}

impl IndexStore {
    /// Open (or create) an index at `data_dir`.
    ///
    /// If WAL files exist, they are replayed to rebuild the in-memory state.
    pub fn open(data_dir: impl AsRef<Path>, config: IndexStoreConfig) -> Result<Arc<Self>> {
        let data_dir = data_dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&data_dir)?;

        // RC4 W3 #10 — gate on the data-dir format marker BEFORE any
        // destructive step (WAL open, snapshot load, orphan GC). A dir
        // written by a newer xerj, or one with a corrupt marker, is refused
        // here with all data still intact on disk.
        Self::check_data_dir_version(&data_dir)?;

        let wal_dir = data_dir.join("wal");
        let segments_dir = data_dir.join("segments");
        std::fs::create_dir_all(&wal_dir)?;
        std::fs::create_dir_all(&segments_dir)?;

        let seq_counter = Arc::new(AtomicU64::new(1));
        let num_wal_shards = config.num_wal_shards.max(1);
        let mut wal_shards = Vec::with_capacity(num_wal_shards);
        for shard_idx in 0..num_wal_shards {
            let shard_dir = if num_wal_shards == 1 {
                wal_dir.clone()
            } else {
                let d = wal_dir.join(format!("s{shard_idx}"));
                std::fs::create_dir_all(&d)?;
                d
            };
            let mut w = WalWriter::open(
                &shard_dir,
                config.wal_max_size_bytes,
                config.sync_mode,
                Arc::clone(&seq_counter),
            )?;
            // Retention floor for WAL consumers (#320). Zero by default, so
            // this is a no-op unless an operator has asked for slack.
            w.set_min_retained_generations(config.wal_min_retained_generations);
            let shard = Arc::new(Mutex::new(w));
            // Issue #334 — register with the shared, event-driven fsync
            // scheduler instead of spawning a thread per store.  Nothing is
            // scheduled and no thread starts until a write actually dirties
            // this shard.
            if config.sync_mode == SyncMode::Batched && config.wal_batch_ms > 0 {
                let handle = crate::wal_fsync::register(
                    &shard,
                    std::time::Duration::from_millis(config.wal_batch_ms),
                );
                shard.lock().unwrap().set_sync_handle(Some(handle));
            }
            wal_shards.push(shard);
        }

        // Load the persisted snapshot (segment registry). A PRESENT-but-
        // unparseable manifest is refused (Err propagates out of open) rather
        // than silently treated as empty — see `load_snapshot`. A genuinely
        // absent manifest (fresh index) yields an empty snapshot.
        //
        // Issue #965 — in object-store mode the bucket owns a second copy of
        // the catalogue. `object_store_boot` fetches it, selects the
        // higher-generation view, runs the one-time adoption backfill for a
        // local-only directory, and hydrates every catalogued family into
        // `data_dir/segments` BEFORE `rebuild_version_map_from_segments`
        // (which reads `.ids`) and before either GC pass below.
        let (snapshot, durable_bundles, catalog_version) = match &config.storage_mode {
            StorageMode::ObjectStore { backend, .. } => {
                Self::object_store_boot(&data_dir, backend)?
            }
            StorageMode::Local => (
                Self::load_snapshot(&data_dir)?.unwrap_or_else(IndexSnapshot::empty),
                std::collections::HashSet::new(),
                CatalogVersion::Unconditional,
            ),
        };

        let version_map = Arc::new(VersionMap::new());

        let num_shards = config.num_wal_shards.max(1).next_power_of_two();
        let memtable_shards: Vec<Mutex<Vec<MemEntry>>> =
            (0..num_shards).map(|_| Mutex::new(Vec::new())).collect();
        let store = Arc::new(Self {
            data_dir: data_dir.clone(),
            config,
            data_dir_format_lock: Mutex::new(()),
            fts_v2_marker_durability_confirmed: AtomicBool::new(false),
            fts_v3_marker_durability_confirmed: AtomicBool::new(false),
            #[cfg(any(test, feature = "test-hooks"))]
            data_dir_format_write_failpoint: std::sync::atomic::AtomicU8::new(0),
            #[cfg(any(test, feature = "test-hooks"))]
            fts_v2_marker_durability_confirmations: AtomicU64::new(0),
            #[cfg(any(test, feature = "test-hooks"))]
            fts_v3_marker_durability_confirmations: AtomicU64::new(0),
            num_shards,
            snapshot: ArcSwap::from_pointee(snapshot),
            wal_shards,
            version_map: Arc::clone(&version_map),
            seq_counter,
            memtable_shards,
            memtable_bytes: AtomicU64::new(0),
            // #873 — per-index map: capped shard array, see
            // `xerj_common::resource::per_index_map_shards`.
            seg_reader_cache: dashmap::DashMap::with_shard_amount(
                xerj_common::resource::per_index_map_shards(),
            ),
            last_wal_maintenance_ms: AtomicU64::new(0),
            read_leases: CacheLine(std::sync::atomic::AtomicUsize::new(0)),
            retired_segments_non_empty: AtomicBool::new(false),
            retired_segments: Mutex::new(Vec::new()),
            segments_changed_hook: Mutex::new(None),
            pending_deletes: Mutex::new(std::collections::HashMap::new()),
            wal_prune_cache: Mutex::new(std::collections::HashMap::new()),
            wal_maintenance_lock: Mutex::new(()),
            snapshot_save_lock: Mutex::new(()),
            deferred_merge_retirements: Mutex::new(Vec::new()),
            object_publish_lock: Mutex::new(()),
            durable_bundles: Mutex::new(durable_bundles),
            catalog_version: Mutex::new(catalog_version),
            writer_fenced: AtomicBool::new(false),
            writer_fenced_reason: Mutex::new(None),
            // Carry unconfirmed publishes across a restart, so a later
            // failed publish appends to them instead of overwriting the
            // record boot relies on. Digests match only this directory's
            // own catalogue bytes, so seeding cannot excuse another writer.
            unconfirmed_catalogs: Mutex::new(
                Self::load_object_store_base(&data_dir)
                    .map(|base| base.pending)
                    .unwrap_or_default(),
            ),
            #[cfg(any(test, feature = "test-hooks"))]
            fail_next_snapshot_save: std::sync::atomic::AtomicBool::new(false),
            #[cfg(any(test, feature = "test-hooks"))]
            fail_snapshot_save_after: std::sync::atomic::AtomicUsize::new(usize::MAX),
            #[cfg(any(test, feature = "test-hooks"))]
            snapshot_save_failures_remaining: std::sync::atomic::AtomicUsize::new(1),
            #[cfg(any(test, feature = "test-hooks"))]
            snapshot_save_hook: Mutex::new(None),
            #[cfg(test)]
            fail_next_wal_maintenance: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            frozen_work_pause: Mutex::new(None),
            #[cfg(test)]
            publication_failpoint: std::sync::atomic::AtomicU8::new(0),
            #[cfg(test)]
            orphan_disarm_fail_after: std::sync::atomic::AtomicUsize::new(usize::MAX),
        });

        // Rebuild version map from flushed segments first (so WAL replay can
        // correctly override segment entries for recently re-indexed docs).
        //
        // Do this only after a missing local segment file has been taken
        // out of the snapshot. A surviving `.ids` sidecar is enough for the
        // rebuild to point live docs at that id, and the next `_search`
        // then fails the whole query with `Segment … not found`.
        store.drop_local_segments_missing_files()?;
        store.rebuild_version_map_from_segments()?;

        // V4 M4.5 — snapshot GC on open.  Any file in the segments directory
        // whose UUID is not present in the snapshot is an orphan — either
        // from an incomplete merge (we wrote the output seg and its
        // side-cars but crashed before apply_merge) or from a pre-GC
        // version of xerj.  On the 20 M nginx battle these accumulated
        // to 2.70 GB of zero-value files.
        //
        // 2026-04-25 durability fix: orphans were also being created by
        // a race between `finalize_flush_with_publisher` writing the
        // segment file (step 1) and persisting the snapshot to disk
        // (step 5).  If the process exited between those two steps —
        // which happens on every CLI ingest because background flush
        // tasks aren't joined at exit — the segment file existed but
        // wasn't in the on-disk snapshot, and the next open's cleanup
        // deleted it.  On a 60.9 M-doc CLI ingest we lost 1.76 M docs
        // (2 894 segments × 116 MB) this way — 3 % data loss with no
        // error reported.  Now: BEFORE cleanup, try to recover orphans
        // by reading their `.ids` sidecar (which has doc_count + seq
        // range) and adding them back to the snapshot.  Only files that
        // can't be recovered (truly corrupt or partial) get cleaned.
        let recovered = match store.recover_orphaned_segments() {
            Ok(n) => n,
            Err(e) => {
                tracing::warn!("orphan recovery failed: {e}");
                0
            }
        };
        if recovered > 0 {
            // Refresh the version map so recovered segments are queryable.
            store.rebuild_version_map_from_segments()?;
        }
        if let Err(e) = store.cleanup_orphaned_segment_files() {
            tracing::warn!("segment-dir GC failed: {e}");
        }

        // Issue #965 — object mode: orphan recovery above can add snapshot
        // segments whose bundles never reached the bucket (this node crashed
        // between the local flush and the bundle PUT). Upload them now so
        // catalog publication is not deferred forever.
        if matches!(store.config.storage_mode, StorageMode::ObjectStore { .. }) {
            if let Err(error) = store.backfill_missing_bundles() {
                tracing::warn!(
                    %error,
                    "object-store backfill of local-only segments failed; catalog publication will retry on the next flush"
                );
            }
        }

        // SEQ-COUNTER SEEDING (2026-07, S3 root cause): the counter starts at
        // 1 and, pre-fix, was only ever raised from seqs found in surviving
        // WAL files (`WalWriter::open`) and replayed entries.  After a flush
        // + WAL maintenance (checkpoint + rotate + prune) every WAL shard is
        // an empty active generation, so a restart RESET the counter to ~1
        // while segments held seqs up to X — and the stale checkpoint on the
        // active generation (max_seq_no = X) then made the NEXT replay
        // discard every post-restart acked op (seqs 1..K <= X): 100% loss of
        // the post-restart tail.  Seed the counter from the durable segment
        // metadata (snapshot.max_seq_no plus every registered/recovered
        // segment's max_seq_no) so global seq monotonicity holds across
        // restarts — the invariant every checkpoint and version-map
        // comparison silently assumes.
        {
            let snap = store.snapshot.load();
            let durable_max = snap
                .segments
                .iter()
                .map(|s| s.max_seq_no)
                .max()
                .unwrap_or(0)
                .max(snap.max_seq_no);
            drop(snap);
            if durable_max > 0 {
                store
                    .seq_counter
                    .fetch_max(durable_max + 1, Ordering::AcqRel);
            }
        }

        // Replay WAL to rebuild in-memory state (these override segment entries).
        store.replay_wal(&wal_dir)?;

        // RC4 W1 #9 — the `wal_batch_ms` fsync loop.  The config has
        // documented `wal_sync = "batched"` as "fsync every wal_batch_ms"
        // since 0.x, but nothing implemented it: the only fsyncs happened
        // at flush/rotate boundaries, so the real power-loss window was
        // unbounded (up to `flush_interval_secs`).
        //
        // Issue #334 — that first implementation spawned a dedicated OS
        // thread PER STORE which slept `wal_batch_ms` and polled its shards
        // for dirt.  On a node holding many indices (which is what `xerj
        // autoindex` produces — one index per inferred dataset per repo)
        // that is one thread and `1000 / wal_batch_ms` wakeups per second
        // per index, forever, even with zero clients and zero writes: 9 382
        // indices measured at 9 709 threads, ~197 k context switches/s and
        // 718-760 % CPU while completely idle.
        //
        // The registration now happens per WAL shard at construction above,
        // and the fsync itself is driven by the process-wide, event-driven
        // scheduler in `wal_fsync`: a shard is queued when a write dirties
        // it and dequeued when it has been fsynced, so an index that is not
        // being written to costs no thread, no timer and no wakeup.  Strict
        // mode still fsyncs inline per request and Async mode still opts out
        // entirely (`store_config_from` forces `wal_batch_ms = 0` for both),
        // so neither registers a handle.

        // RC4 W3 #10 — the open fully succeeded; stamp the data-dir format
        // marker so this and future opens are versioned. Fresh dirs and
        // upgraded rc3-vintage dirs (no prior marker) get stamped; an
        // existing marker is left untouched. This runs only after every
        // recovery/GC step above succeeded, so a refused open never leaves a
        // misleading marker behind.
        Self::stamp_data_dir_version(&data_dir)?;

        info!(data_dir = ?data_dir, "IndexStore opened");
        Ok(store)
    }

    /// Remove snapshot entries whose segment file is already gone.
    ///
    /// Orphan recovery covers the opposite hole: a `.seg` that exists but
    /// was never named by `snapshot.json`. This is the hole a partial
    /// delete leaves behind. `snapshot.json` still names the segment, and
    /// often the `.ids` sidecar does too, but the `.seg` was unlinked.
    /// The live case is `xerj brain --fresh` after the data directory was
    /// wiped while the previous process was still creating files: `rm`
    /// removes `autoindex-catalog/<id>.seg` and then fails with "Directory
    /// not empty", the new process opens that directory, and the catalog
    /// read-back searches a snapshot that still lists the missing id.
    /// `open_segment_arc` maps the missing file to `SegmentNotFound`, and
    /// the search path treats that as a query error so it does not
    /// undercount. Retries cannot help — the id stays in the snapshot.
    ///
    /// The bytes are already gone. Keeping the id makes every search fail,
    /// including one whose new rows sit in a segment that is present.
    /// Drop the id before the version map is rebuilt, and persist the
    /// repaired snapshot so the next open does not rediscover it. Local
    /// mode only: object-store boot hydrates a missing family from the
    /// bucket, and a catalogue whose bundle is gone refuses to open
    /// rather than shrinking the view.
    ///
    /// `max_seq_no` is not lowered. Sequence numbers from the missing
    /// segment stay reserved so a later write does not reuse them.
    fn drop_local_segments_missing_files(&self) -> Result<usize> {
        if self.is_object_store_mode() {
            return Ok(0);
        }
        let snap = self.snapshot.load();
        if snap.segments.is_empty() {
            return Ok(0);
        }
        let segments_dir = self.data_dir.join("segments");
        let missing: Vec<String> = snap
            .segments
            .iter()
            .filter(|meta| segment_file_missing(&segments_dir.join(&meta.seg_path)))
            .map(|meta| meta.id.clone())
            .collect();
        if missing.is_empty() {
            return Ok(0);
        }
        let missing_set: std::collections::HashSet<&str> =
            missing.iter().map(String::as_str).collect();
        let segments: Vec<SegmentMeta> = snap
            .segments
            .iter()
            .filter(|meta| !missing_set.contains(meta.id.as_str()))
            .cloned()
            .collect();
        // Keep the previous high-water mark. The missing segment's seqs
        // must not be handed out again.
        let max_seq_no = segments
            .iter()
            .map(|meta| meta.max_seq_no)
            .max()
            .unwrap_or(0)
            .max(snap.max_seq_no);
        let removed = missing.len();
        let generation = snap.generation.saturating_add(1);
        let vector_snapshot = snap.vector_snapshot.clone();
        drop(snap);
        self.snapshot.store(Arc::new(IndexSnapshot {
            segments,
            generation,
            max_seq_no,
            vector_snapshot,
        }));
        if let Err(error) = self.save_snapshot() {
            // The in-memory view is already repaired. Failing open would
            // refuse the index, which is the 500 this pass exists to
            // avoid. The on-disk manifest is unchanged, so the next open
            // runs the same pass again.
            warn!(
                error = %error,
                removed,
                segments = ?missing,
                "dropped snapshot segments whose files are gone, but could not persist the repaired snapshot"
            );
            return Ok(removed);
        }
        warn!(
            removed,
            segments = ?missing,
            "dropped snapshot segments whose files are gone; searches no longer fail closed on them"
        );
        Ok(removed)
    }

    /// Try to add orphan segment files back to the snapshot before
    /// `cleanup_orphaned_segment_files` deletes them.
    ///
    /// An orphan is a segment file (e.g. `<uuid>.seg`) whose UUID isn't
    /// in the current snapshot.  Pre-this-fix the cleanup deleted them
    /// unconditionally, which on CLI ingest workloads (where background
    /// flush tokio tasks aren't joined at process exit) lost segments
    /// that had been written to disk but hadn't yet reached the
    /// `save_snapshot()` step at line ~838 of `finalize_flush_with_publisher`.
    ///
    /// Recovery strategy: legacy `ZID1`/`ZID2` flushes use their `.ids`
    /// sidecar plus strict segment/header validation. New `ZID3` flushes
    /// additionally require a valid `.complete` manifest that binds the
    /// entire artifact family. If the applicable evidence is missing or
    /// corrupt, cleanup removes the orphan instead of publishing it.
    ///
    /// Returns the number of segments recovered.
    fn recover_orphaned_segments(&self) -> Result<usize> {
        let segments_dir = self.data_dir.join("segments");
        if !segments_dir.exists() {
            return Ok(0);
        }

        let snap = self.snapshot.load();
        let live_ids: std::collections::HashSet<String> =
            snap.segments.iter().map(|s| s.id.to_string()).collect();
        drop(snap);

        let mut recovered: Vec<SegmentMeta> = Vec::new();
        let mut seen_ids: std::collections::HashSet<String> = std::collections::HashSet::new();

        for entry in std::fs::read_dir(&segments_dir)? {
            let entry = match entry {
                Ok(e) => e,
                Err(_) => continue,
            };
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            // Only process the primary `.seg` file once per UUID.
            if !name_str.ends_with(".seg") {
                continue;
            }
            if name_str.len() < 40 {
                continue;
            } // 36 UUID + ".seg"
            let prefix = &name_str[..36];
            if prefix.as_bytes().get(8) != Some(&b'-') {
                continue;
            }
            if live_ids.contains(prefix) {
                continue;
            }
            if !seen_ids.insert(prefix.to_string()) {
                continue;
            }

            let seg_filename = format!("{prefix}.seg");
            let seg_path = segments_dir.join(&seg_filename);
            let ids_path = segments_dir.join(format!("{prefix}.ids"));

            // RC4 W2 #14 — TOMBSTONE-ONLY orphan (doc_count 0, ZTB2
            // section, no `.ids` — written by `persist_pending_tombstones`
            // whose crash-window is prune-before-snapshot-save).  The
            // `.seg` file itself is the durability marker: `finish()`
            // fsyncs file + dir before anything can reference it, and
            // `SegmentReader::open` re-validates the whole-file CRC here.
            // Without resurrection the on-open cleanup would delete it —
            // and with the delete's WAL entry already pruned, the doc
            // would come back from the dead.
            if let Ok(reader) = SegmentReader::open(&seg_path) {
                let hdr = reader.header();
                if hdr.doc_count == 0 && (hdr.flags & 0x0001) != 0 {
                    let seg_meta = match std::fs::metadata(&seg_path) {
                        Ok(m) => m,
                        Err(_) => continue,
                    };
                    recovered.push(SegmentMeta {
                        id: prefix.to_string(),
                        doc_count: 0,
                        size_bytes: seg_meta.len(),
                        min_seq_no: hdr.min_seq_no,
                        max_seq_no: hdr.max_seq_no,
                        created_at_ms: hdr.created_at_ms,
                        has_tombstones: true,
                        seg_path: seg_filename,
                        sidx_path: format!("{prefix}.sidx"),
                    });
                    continue;
                }
            }

            // Every generation needs a valid ids payload. For legacy ZID1/2
            // it is recovery evidence only when the segment header agrees;
            // ZID3 additionally requires its completion manifest below.
            let ids_bytes = match std::fs::read(&ids_path) {
                Ok(b) => b,
                Err(_) => continue,
            };
            if ids_bytes.len() < 8 {
                continue;
            }
            let magic = &ids_bytes[..4];
            if magic != b"ZID1" && magic != b"ZID2" && magic != b"ZID3" {
                continue;
            }
            if magic == b"ZID3" && !segments_dir.join(format!("{prefix}.complete")).exists() {
                continue;
            }
            let num_docs =
                u32::from_le_bytes([ids_bytes[4], ids_bytes[5], ids_bytes[6], ids_bytes[7]]) as u64;
            if num_docs == 0 {
                continue;
            }
            let body: Vec<u8> = if magic == b"ZID2" || magic == b"ZID3" {
                match lz4_flex::decompress_size_prepended(&ids_bytes[8..]) {
                    Ok(v) => v,
                    Err(_) => continue,
                }
            } else {
                ids_bytes[8..].to_vec()
            };
            let mut min_seq = u64::MAX;
            let mut max_seq = 0u64;
            let mut pos = 0usize;
            let mut parsed = 0u64;
            for _ in 0..num_docs {
                if pos + 10 > body.len() {
                    break;
                }
                let seq = u64::from_le_bytes(body[pos..pos + 8].try_into().unwrap());
                pos += 8;
                let id_len = u16::from_le_bytes(body[pos..pos + 2].try_into().unwrap()) as usize;
                pos += 2;
                if pos + id_len > body.len() {
                    break;
                }
                if std::str::from_utf8(&body[pos..pos + id_len]).is_err() {
                    break;
                }
                pos += id_len;
                min_seq = min_seq.min(seq);
                max_seq = max_seq.max(seq);
                parsed += 1;
            }
            if parsed != num_docs || pos != body.len() || min_seq == u64::MAX {
                continue;
            }

            // Sanity-check the segment file itself opens, and preserve
            // its tombstone flag (RC4 W2 #14 — a resurrected
            // delete-carrying segment must keep `has_tombstones` so the
            // rebuild applies its ZTB2 pairs and the deletes_present
            // gates stay on).
            let has_tombstones = match SegmentReader::open(&seg_path) {
                Ok(r)
                    if r.header().doc_count == num_docs
                        && r.header().min_seq_no == min_seq
                        && r.header().max_seq_no == max_seq =>
                {
                    let complete_path = segments_dir.join(format!("{prefix}.complete"));
                    if complete_path.exists()
                        && !self
                            .validate_flush_completion_manifest(prefix, num_docs, min_seq, max_seq)
                    {
                        continue;
                    }
                    (r.header().flags & 0x0001) != 0
                }
                Err(_) => continue,
                Ok(_) => continue,
            };

            let seg_meta = match std::fs::metadata(&seg_path) {
                Ok(m) => m,
                Err(_) => continue,
            };
            let created_at_ms = SegmentReader::open(&seg_path)
                .map(|reader| reader.header().created_at_ms)
                .unwrap_or(0);

            recovered.push(SegmentMeta {
                id: prefix.to_string(),
                doc_count: num_docs,
                size_bytes: seg_meta.len(),
                min_seq_no: min_seq,
                max_seq_no: max_seq,
                created_at_ms,
                has_tombstones,
                seg_path: seg_filename,
                sidx_path: format!("{prefix}.sidx"),
            });
        }

        if recovered.is_empty() {
            return Ok(0);
        }

        // Build a new snapshot with all recovered segments and persist it.
        let mut new_snap: IndexSnapshot = (*self.snapshot.load()).as_ref().clone();
        let total_docs: u64 = recovered.iter().map(|m| m.doc_count).sum();
        let total_bytes: u64 = recovered.iter().map(|m| m.size_bytes).sum();
        for meta in &recovered {
            new_snap = new_snap.with_new_segment(meta.clone());
        }
        self.snapshot.store(Arc::new(new_snap));
        self.notify_segments_changed();
        // Persist immediately so a second restart doesn't need to re-recover.
        self.save_snapshot()?;

        info!(
            recovered_segments = recovered.len(),
            recovered_docs = total_docs,
            recovered_mb = total_bytes / 1_000_000,
            "orphaned segments recovered into snapshot (durability fix)"
        );
        Ok(recovered.len())
    }

    /// Delete every file in `segments/` whose UUID prefix isn't referenced
    /// by the current snapshot.  Called on `open()` after the snapshot has
    /// been loaded.
    fn cleanup_orphaned_segment_files(&self) -> Result<()> {
        let segments_dir = self.data_dir.join("segments");
        if !segments_dir.exists() {
            return Ok(());
        }

        // Build the set of live segment UUIDs from the current snapshot.
        let snap = self.snapshot.load();
        let live_ids: std::collections::HashSet<String> =
            snap.segments.iter().map(|s| s.id.to_string()).collect();
        drop(snap);

        let mut removed_files = 0usize;
        let mut removed_bytes = 0u64;
        for entry in std::fs::read_dir(&segments_dir)? {
            let entry = match entry {
                Ok(e) => e,
                Err(_) => continue,
            };
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            // Segment filenames look like "<36-char UUID>.<suffix>".
            // Skip anything that doesn't start with a UUID-shaped prefix.
            if name_str.len() < 37 {
                continue;
            }
            let prefix = &name_str[..36];
            if prefix.as_bytes().get(8) != Some(&b'-') {
                continue;
            }
            if live_ids.contains(prefix) {
                continue;
            }
            let path = entry.path();
            let sz = entry.metadata().map(|m| m.len()).unwrap_or(0);
            if std::fs::remove_file(&path).is_ok() {
                removed_files += 1;
                removed_bytes += sz;
            }
        }
        if removed_files > 0 {
            info!(
                removed_files,
                removed_mb = removed_bytes / 1_000_000,
                "orphaned segment files cleaned up on open"
            );
        }
        Ok(())
    }

    /// Write the `<segment_id>.ids` side-car from `(seq_no, doc_id)` pairs
    /// (ZID2 format — see the format comment at the flush-time call in
    /// `finalize_flush_with_publisher`).  Shared by the flush path and the
    /// engine merge task: pre-2026-07 only flush wrote the side-car, so
    /// merge-output segments always fell back to the slow decode-stored
    /// path in `rebuild_version_map_from_segments` on reopen (the very
    /// path the side-car exists to avoid — ~302 s vs ~5 s cold restart on
    /// the 66.5 M-doc workload).
    pub fn write_ids_sidecar(
        &self,
        segment_id: &str,
        pairs: &[(u64, &str)],
    ) -> std::io::Result<()> {
        self.write_ids_sidecar_with_magic(segment_id, pairs, b"ZID2")
    }

    fn write_ids_sidecar_v3(&self, segment_id: &str, pairs: &[(u64, &str)]) -> std::io::Result<()> {
        self.write_ids_sidecar_with_magic(segment_id, pairs, b"ZID3")
    }

    fn write_ids_sidecar_with_magic(
        &self,
        segment_id: &str,
        pairs: &[(u64, &str)],
        magic: &[u8; 4],
    ) -> std::io::Result<()> {
        let mut body: Vec<u8> =
            Vec::with_capacity(pairs.iter().map(|(_, id)| 8 + 2 + id.len()).sum::<usize>());
        for (seq_no, id) in pairs {
            body.extend_from_slice(&seq_no.to_le_bytes());
            body.extend_from_slice(&(id.len() as u16).to_le_bytes());
            body.extend_from_slice(id.as_bytes());
        }
        let compressed = lz4_flex::compress_prepend_size(&body);
        let mut buf: Vec<u8> = Vec::with_capacity(8 + compressed.len());
        buf.extend_from_slice(magic);
        buf.extend_from_slice(&(pairs.len() as u32).to_le_bytes());
        buf.extend_from_slice(&compressed);
        let ids_path = self
            .data_dir
            .join("segments")
            .join(format!("{segment_id}.ids"));
        // RC4 W1 #10 — durable write (tmp + fsync + rename + dir fsync).
        // The `.ids` side-car carries the durable id/sequence payload used by
        // recovery. ZID3 is not considered complete until the separately
        // durable `.complete` manifest validates the full artifact family.
        xerj_common::fsio::write_file_durable(&ids_path, &buf)
    }

    /// Persist the flush completion manifest after every required artifact.
    /// The manifest is an integrity envelope (IEEE CRC-32, not a cryptographic
    /// identity): it binds the segment header coordinates and the exact set
    /// of artifact names, sizes, and per-file CRCs visible at publication.
    ///
    /// #965 — `pub(crate)`: the merge path's bundle upload
    /// (`finalize_merge_output`) synthesizes the same manifest for a merged
    /// family (which historically got none), so a hydrated merged segment is
    /// indistinguishable from a post-flush one. The encoder itself now lives
    /// in `crate::bundle` (`complete_manifest_bytes`), shared with the
    /// bundle packer so the two can never diverge.
    pub(crate) fn write_flush_completion_manifest(
        &self,
        meta: &SegmentMeta,
    ) -> std::io::Result<()> {
        let segments_dir = self.data_dir.join("segments");
        let prefix = format!("{}.", meta.id);
        let mut artifacts = Vec::new();
        for entry in std::fs::read_dir(&segments_dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with(&prefix) || name.ends_with(".complete") {
                continue;
            }
            let metadata = entry.metadata()?;
            let crc = Self::stream_file_crc32(&entry.path())?;
            artifacts.push((name, metadata.len(), crc));
        }
        artifacts.sort_unstable_by(|left, right| left.0.cmp(&right.0));
        if !crate::bundle::valid_flush_artifact_set(&meta.id, &artifacts) {
            return Err(std::io::Error::other(
                "flush artifact set is incomplete or contains an unknown role",
            ));
        }
        xerj_common::fsio::write_file_durable(
            &segments_dir.join(format!("{}.complete", meta.id)),
            &crate::bundle::complete_manifest_bytes(meta, &artifacts),
        )
    }

    fn stream_file_crc32(path: &Path) -> std::io::Result<u32> {
        Self::stream_crc32_from_reader(std::fs::File::open(path)?)
    }

    fn stream_crc32_from_reader(mut reader: impl std::io::Read) -> std::io::Result<u32> {
        let mut hasher = crc32fast::Hasher::new();
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let read = reader.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        Ok(hasher.finalize())
    }

    fn validate_flush_completion_manifest(
        &self,
        segment_id: &str,
        doc_count: u64,
        min_seq_no: u64,
        max_seq_no: u64,
    ) -> bool {
        let dir = self.data_dir.join("segments");
        const MAX_COMPLETION_MANIFEST_BYTES: u64 = 4 * 1024 * 1024;
        let path = dir.join(format!("{segment_id}.complete"));
        let Ok(metadata) = std::fs::metadata(&path) else {
            return false;
        };
        if metadata.len() > MAX_COMPLETION_MANIFEST_BYTES {
            return false;
        }
        let Ok(bytes) = std::fs::read(path) else {
            return false;
        };
        if bytes.len() < 4 + 2 + 8 * 3 + 4 + 4 || &bytes[..4] != b"ZCM1" {
            return false;
        }
        let payload_len = bytes.len() - 4;
        let expected_crc = u32::from_le_bytes(bytes[payload_len..].try_into().unwrap());
        if crc32fast::hash(&bytes[..payload_len]) != expected_crc {
            return false;
        }
        let mut pos = 4usize;
        let take_u16 = |bytes: &[u8], pos: &mut usize| -> Option<u16> {
            let value = u16::from_le_bytes(bytes.get(*pos..*pos + 2)?.try_into().ok()?);
            *pos += 2;
            Some(value)
        };
        let take_u32 = |bytes: &[u8], pos: &mut usize| -> Option<u32> {
            let value = u32::from_le_bytes(bytes.get(*pos..*pos + 4)?.try_into().ok()?);
            *pos += 4;
            Some(value)
        };
        let take_u64 = |bytes: &[u8], pos: &mut usize| -> Option<u64> {
            let value = u64::from_le_bytes(bytes.get(*pos..*pos + 8)?.try_into().ok()?);
            *pos += 8;
            Some(value)
        };
        let Some(id_len) = take_u16(&bytes, &mut pos).map(usize::from) else {
            return false;
        };
        let Some(id_bytes) = bytes.get(pos..pos + id_len) else {
            return false;
        };
        pos += id_len;
        if id_bytes != segment_id.as_bytes()
            || take_u64(&bytes, &mut pos) != Some(doc_count)
            || take_u64(&bytes, &mut pos) != Some(min_seq_no)
            || take_u64(&bytes, &mut pos) != Some(max_seq_no)
        {
            return false;
        }
        let Some(count) = take_u32(&bytes, &mut pos) else {
            return false;
        };
        const MAX_MANIFEST_ARTIFACTS: u32 = 4096;
        if count > MAX_MANIFEST_ARTIFACTS || count as usize > payload_len.saturating_sub(pos) / 14 {
            return false;
        }
        let mut declared = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let Some(name_len) = take_u16(&bytes, &mut pos).map(usize::from) else {
                return false;
            };
            if name_len == 0 || name_len > 512 {
                return false;
            }
            let Some(name_end) = pos.checked_add(name_len) else {
                return false;
            };
            let Some(name) = bytes.get(pos..name_end) else {
                return false;
            };
            pos = name_end;
            let Ok(name) = std::str::from_utf8(name) else {
                return false;
            };
            let Some(size) = take_u64(&bytes, &mut pos) else {
                return false;
            };
            let Some(crc) = take_u32(&bytes, &mut pos) else {
                return false;
            };
            declared.push((name.to_owned(), size, crc));
        }
        if pos != payload_len {
            return false;
        }
        let prefix = format!("{segment_id}.");
        let mut actual = Vec::new();
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return false;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with(&prefix) || name.ends_with(".complete") {
                continue;
            }
            let Ok(metadata) = entry.metadata() else {
                return false;
            };
            let Ok(crc) = Self::stream_file_crc32(&entry.path()) else {
                return false;
            };
            actual.push((name, metadata.len(), crc));
        }
        actual.sort_unstable_by(|left, right| left.0.cmp(&right.0));
        crate::bundle::valid_flush_artifact_set(segment_id, &declared) && declared == actual
    }

    /// Bytes on disk of every local file belonging to `segment_ids`: the
    /// segment file and all its side-cars (FTS, doc-values, ids, ...), matched
    /// by the same `<36-char id>.<suffix>` rule [`Self::delete_segment_files`]
    /// uses. Read-only. `0` when the directory cannot be listed (#2427: merge
    /// admission reserves against this footprint).
    pub fn segment_files_bytes(&self, segment_ids: &[SegmentId]) -> u64 {
        let ids: std::collections::HashSet<&str> = segment_ids.iter().map(|s| s.as_str()).collect();
        if ids.is_empty() {
            return 0;
        }
        let Ok(entries) = std::fs::read_dir(self.data_dir.join("segments")) else {
            return 0;
        };
        let mut bytes = 0u64;
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.len() < 37 || !name_str.is_char_boundary(36) {
                continue;
            }
            if !ids.contains(&name_str[..36]) {
                continue;
            }
            bytes = bytes.saturating_add(entry.metadata().map(|m| m.len()).unwrap_or(0));
        }
        bytes
    }

    /// Unlink every on-disk file belonging to the given segment ids — the
    /// primary `.seg` plus all side-cars (`.sidx`, `.ids`, `.dv`,
    /// `.<field>.post` / `.fst` / `.meta` / `.norms`) and the optional
    /// `.fts-layout-v2` / `.fts-layout-v3` discriminator.
    ///
    /// Disk-space fix (2026-07): called by the engine merge task right
    /// after `apply_merge` commits, so merged-away input segments are
    /// reclaimed immediately instead of lingering until the next process
    /// restart (`cleanup_orphaned_segment_files` only runs on `open()`;
    /// on the 1 M-doc benchmark that left ~137 MB of dead segment files
    /// on disk).  Deleting them at commit time also prevents
    /// `recover_orphaned_segments` from resurrecting stale pre-merge
    /// segments (they still carry a valid `.ids` side-car) on restart.
    ///
    /// Unlinking under a live mmap is safe on Linux: snapshot readers
    /// that already opened the segment keep their mappings; the blocks
    /// are freed once the last reader drops.  Errors are best-effort —
    /// anything left behind is picked up by the on-open cleanup.
    ///
    /// Returns `(files_removed, bytes_removed)` for logging.
    pub fn delete_segment_files(&self, segment_ids: &[SegmentId]) -> (usize, u64) {
        let segments_dir = self.data_dir.join("segments");
        let ids: std::collections::HashSet<&str> = segment_ids.iter().map(|s| s.as_str()).collect();
        if ids.is_empty() {
            return (0, 0);
        }

        // #965 — object-store mode: retire the bucket object too. The
        // caller (engine merge task) only reaches here after the
        // replacement snapshot committed AND its catalog published, which
        // is the durability order the design requires: parents are deleted
        // strictly after their replacement is durable. Best-effort and
        // exact-key — a leftover bundle is an orphan a future GC sweep can
        // reclaim, never a correctness issue (nothing references it), while
        // refusing to delete local files because the bucket is unreachable
        // would wedge merges on a network blip. Both backends treat
        // delete-of-missing as success.
        //
        // `try_current` (not `current`): this can run from a
        // `SnapshotReadGuard` drop context where no async runtime handle
        // exists; without a handle there is nothing to block on, so the
        // bucket object simply outlives this call and the next retire (or
        // the eventual GC command) retries it.
        if let Some(backend) = self.backend() {
            // A fenced store's view has diverged from the bucket's: the other
            // writer's catalogue may still name these segments, so their
            // bundles stay. GC reclaims what nothing names.
            if tokio::runtime::Handle::try_current().is_ok() && !self.is_writer_fenced() {
                let keys: Vec<String> = ids.iter().map(|id| segment_bundle_key(id)).collect();
                match block_on_backend(backend.delete_batch(&keys)) {
                    Ok(errors) => {
                        for err in errors {
                            warn!(
                                key = %err.path,
                                code = %err.code,
                                message = %err.message,
                                "bucket bundle batch delete reported per-key failure; \
                                 orphaned object remains (GC will reclaim)"
                            );
                        }
                    }
                    Err(error) => warn!(
                        error = %error,
                        count = keys.len(),
                        "bucket bundle batch delete failed; orphaned objects remain (GC will reclaim)"
                    ),
                }
            }
            self.durable_bundles
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|durable| !ids.contains(durable.as_str()));
        }

        let entries = match std::fs::read_dir(&segments_dir) {
            Ok(e) => e,
            Err(_) => return (0, 0),
        };
        let mut removed_files = 0usize;
        let mut removed_bytes = 0u64;
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            // Segment filenames look like "<36-char UUID>.<suffix>".
            if name_str.len() < 37 {
                continue;
            }
            let prefix = &name_str[..36];
            if !ids.contains(prefix) {
                continue;
            }
            let sz = entry.metadata().map(|m| m.len()).unwrap_or(0);
            if std::fs::remove_file(entry.path()).is_ok() {
                removed_files += 1;
                removed_bytes += sz;
            }
        }
        (removed_files, removed_bytes)
    }

    /// Durably disarm ZID3 orphan recovery for snapshot-listed merge inputs
    /// before the replacement snapshot is committed.
    ///
    /// Completion markers are removed before ids payloads. Removing ids is
    /// required for legacy ZID1/ZID2 inputs, where ids alone are recovery
    /// evidence. Snapshot-listed readers and restart rebuilds retain their
    /// exact stored-section fallback when ids are absent.
    pub fn disarm_orphan_recovery_for_segments(&self, segment_ids: &[SegmentId]) -> Result<()> {
        // The hot flush path may debounce snapshot persistence. Persist the
        // currently authoritative input set before removing its recovery
        // markers; otherwise an aborted merge could make a recently flushed
        // input neither snapshot-listed nor recoverable after restart.
        self.save_snapshot()?;
        self.unlink_recovery_markers(segment_ids, true)
    }

    /// Disarm a merge's inputs ahead of publication (#3351).
    ///
    /// This is the first step of [`Self::apply_merge`], split out so the
    /// engine can run its snapshot save and directory fsync before it opens
    /// the collection publication bracket. Nothing here is reader-visible.
    pub fn disarm_merge_inputs(&self, merged_ids: &[SegmentId]) -> Result<DisarmedMergeInputs> {
        self.disarm_orphan_recovery_for_segments(merged_ids)?;
        Ok(DisarmedMergeInputs {
            ids: merged_ids.to_vec(),
        })
    }

    /// Durably disarm every orphan-recovery generation for unpublished output.
    ///
    /// Completion markers are always attempted before ids. All requested
    /// removals are attempted even after an error, and the directory is
    /// fsynced before returning.
    fn disarm_unpublished_segments(&self, segment_ids: &[SegmentId]) -> Result<()> {
        self.unlink_recovery_markers(segment_ids, true)
    }

    fn rollback_unpublished_segment(&self, segment_id: &SegmentId) -> Result<()> {
        let disarm = self.disarm_unpublished_segments(std::slice::from_ref(segment_id));
        // Marker removal is the durability boundary. Remaining segment and
        // sidecar files are unreachable cleanup and can be removed afterward.
        self.delete_segment_files(std::slice::from_ref(segment_id));
        disarm
    }

    fn abandon_unpublished_segment(
        &self,
        segment_id: &SegmentId,
        publication_error: StorageError,
    ) -> StorageError {
        match self.rollback_unpublished_segment(segment_id) {
            Ok(()) => publication_error,
            Err(cleanup_error) => StorageError::Io(std::io::Error::other(format!(
                "publication failed ({publication_error}); orphan-recovery disarm also failed ({cleanup_error})"
            ))),
        }
    }

    fn unlink_recovery_markers(
        &self,
        segment_ids: &[SegmentId],
        remove_legacy_ids: bool,
    ) -> Result<()> {
        if segment_ids.is_empty() {
            return Ok(());
        }
        let segments_dir = self.data_dir.join("segments");
        let mut first_error: Option<std::io::Error> = None;
        let mut operation = 0usize;
        let suffixes: &[&str] = if remove_legacy_ids {
            &["complete", "ids"]
        } else {
            &["complete"]
        };
        for suffix in suffixes {
            for id in segment_ids {
                let path = segments_dir.join(format!("{}.{suffix}", id.as_str()));
                if let Err(error) = std::fs::remove_file(&path) {
                    if error.kind() != std::io::ErrorKind::NotFound && first_error.is_none() {
                        first_error = Some(error);
                    }
                }
                #[cfg(test)]
                if self.orphan_disarm_fail_after.load(Ordering::Acquire) == operation
                    && first_error.is_none()
                {
                    first_error = Some(std::io::Error::other(format!(
                        "injected orphan-recovery disarm failure after {}",
                        path.display()
                    )));
                }
                operation = operation.saturating_add(1);
            }
        }
        if let Err(error) = xerj_common::fsio::fsync_dir(&segments_dir) {
            if first_error.is_none() {
                first_error = Some(error);
            }
        }
        match first_error {
            Some(error) => Err(StorageError::Io(std::io::Error::other(format!(
                "orphan-recovery disarm incomplete: {error}"
            )))),
            None => Ok(()),
        }
    }

    /// Retire merged-away segments: delete their files **as soon as it is
    /// safe**, i.e. once no in-flight reader can still be holding a
    /// pre-merge segment list that references them.
    ///
    /// Merge-race fix (2026-07): `run_merge_once` used to call
    /// [`delete_segment_files`](Self::delete_segment_files) directly after
    /// `apply_merge`.  A search that had already loaded the pre-merge
    /// snapshot would then hit `open_segment_arc` for a segment whose
    /// files had just been unlinked, get an error, and SILENTLY SKIP the
    /// segment — returning an undercounted `hits.total` (observed live:
    /// 798,281 instead of 932,037).  Now every reader holds a
    /// [`SnapshotReadGuard`] lease; if any lease is outstanding the ids
    /// are parked in `retired_segments` and swept by the last lease drop.
    ///
    /// Recovery evidence is unlinked IMMEDIATELY regardless of leases:
    /// `.complete` first, then `.ids`. The segments directory is fsynced
    /// before the ids enter the in-memory graveyard, so a crash while data
    /// deletion is deferred cannot resurrect merged-away inputs. Any other
    /// leftover files are removed by on-open orphan cleanup.
    ///
    /// Returns `(files_removed, bytes_removed)` — `(0, 0)` when deletion
    /// was deferred to the graveyard.
    pub fn retire_segment_files(&self, segment_ids: &[SegmentId]) -> Result<(usize, u64)> {
        if segment_ids.is_empty() {
            return Ok((0, 0));
        }
        // Merge publication already removed completion markers before
        // apply_merge. Remove ids as well before entering the graveyard.
        self.disarm_unpublished_segments(segment_ids)?;
        {
            let mut graveyard = self.retired_segments.lock().unwrap();
            graveyard.extend_from_slice(segment_ids);
            self.retired_segments_non_empty
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        // Opportunistic sweep: deletes right away when no reader is active
        // (the common case), otherwise the last lease drop sweeps.
        Ok(self.sweep_retired_segments())
    }

    /// Delete the files of every graveyard segment, provided no read
    /// lease is outstanding.  Called by [`retire_segment_files`] and by
    /// the last [`SnapshotReadGuard`] drop.
    ///
    /// The lease check happens while holding the graveyard lock, and
    /// `snapshot()` increments the lease count with a SeqCst RMW *before*
    /// loading the snapshot pointer (itself stored by `apply_merge`
    /// before retire).  So if this observes `read_leases == 0`, any
    /// reader that appears afterwards is guaranteed to load the
    /// post-merge snapshot and can never reference the ids being swept.
    fn sweep_retired_segments(&self) -> (usize, u64) {
        let ids: Vec<SegmentId> = {
            let mut graveyard = self.retired_segments.lock().unwrap();
            if graveyard.is_empty()
                || self.read_leases.load(std::sync::atomic::Ordering::SeqCst) != 0
            {
                return (0, 0);
            }
            let drained = graveyard.drain(..).collect();
            self.retired_segments_non_empty
                .store(false, std::sync::atomic::Ordering::SeqCst);
            drained
        };
        // Evict any reader-cache entries a leased scan may have re-opened
        // for these ids so their mmaps (and the unlinked blocks) get
        // released.
        for id in &ids {
            self.seg_reader_cache.remove(id.as_str());
        }
        let (files, bytes) = self.delete_segment_files(&ids);
        debug!(
            segments = ids.len(),
            removed_files = files,
            removed_bytes = bytes,
            "retired segment files swept"
        );
        (files, bytes)
    }

    // ── Shard routing ─────────────────────────────────────────────────────────

    /// Route a doc_id to its memtable shard using the *runtime* shard
    /// count (configured via `IndexStoreConfig.num_wal_shards`). All
    /// operations on a given doc_id (index, delete, replay) target the
    /// same shard so per-doc write ordering is preserved without a
    /// global lock.
    ///
    /// The previous `pub fn shard_for_doc_id(doc_id) -> usize` was a
    /// static helper that hardcoded `MEMTABLE_SHARDS - 1` (=15). On any
    /// machine where `num_wal_shards != 16` it disagreed with this
    /// instance method, leading to either silent shard misrouting or an
    /// out-of-bounds panic in `memtable_shards[shard_idx]` when
    /// `num_wal_shards < 16`. Removed.
    #[inline]
    pub fn shard_for(&self, doc_id: &str) -> usize {
        let h = xxhash_rust::xxh3::xxh3_64(doc_id.as_bytes());
        (h as usize) & (self.num_shards - 1)
    }

    /// Number of memtable shards this store was opened with.
    pub fn num_memtable_shards(&self) -> usize {
        self.num_shards
    }

    /// Route a doc_id to its WAL shard index.
    #[inline]
    fn wal_shard_for(&self, doc_id: &str) -> usize {
        if self.wal_shards.len() == 1 {
            return 0;
        }
        let h = xxhash_rust::xxh3::xxh3_64(doc_id.as_bytes());
        (h as usize) & (self.wal_shards.len() - 1)
    }

    /// Lock a specific WAL shard.
    #[inline]
    /// Test hook: hold every WAL shard lock, as a maintenance pass or an
    /// fsync would, so a caller can check what waits behind it (#3324).
    #[doc(hidden)]
    pub fn hold_wal_shards_for_test(&self) -> Vec<std::sync::MutexGuard<'_, WalWriter>> {
        self.wal_shards.iter().map(|s| s.lock().unwrap()).collect()
    }

    #[track_caller]
    fn wal_lock_shard(&self, shard: usize) -> std::sync::MutexGuard<'_, WalWriter> {
        let asked = std::time::Instant::now();
        let guard = self.wal_shards[shard].lock().unwrap();
        let waited = asked.elapsed();
        if crate::stall_trace::is_slow(waited) {
            warn!(
                shard,
                waited_ms = waited.as_millis() as u64,
                site = %std::panic::Location::caller(),
                "WAL append waited for the WAL shard lock"
            );
        }
        guard
    }

    // ── Write path ────────────────────────────────────────────────────────────

    /// Index a document.  Returns the assigned sequence number.
    pub fn index(&self, doc_id: impl Into<String>, source: serde_json::Value) -> Result<SeqNo> {
        self.index_shared(doc_id, std::sync::Arc::new(source))
    }

    /// Index a document whose parsed source the caller also keeps.
    ///
    /// The storage memtable holds `source` until the next flush. Taking an
    /// `Arc` lets a caller that also puts the document in the engine's FTS
    /// memtable share one parsed tree between the two, instead of each
    /// holding its own deep copy until the flush (#2427).
    pub fn index_shared(
        &self,
        doc_id: impl Into<String>,
        source: std::sync::Arc<serde_json::Value>,
    ) -> Result<SeqNo> {
        self.ensure_writer_not_fenced()?;
        let doc_id = doc_id.into();
        let entry = WalEntry::Index {
            doc_id: doc_id.clone(),
            source: (*source).clone(),
        };

        let seq_no = {
            let ws = self.wal_shard_for(&doc_id);
            let mut wal = self.wal_lock_shard(ws);
            wal.append(&entry)?
        };

        let source_bytes = std::sync::Arc::from(&[][..]);
        let charge = MemEntry::charge_for(&source, &source_bytes);
        self.version_map
            .set(&doc_id, seq_no, IN_MEMORY_SEGMENT_ID, false);

        let shard = self.shard_for(&doc_id);
        let mut mem = self.memtable_shards[shard].lock().unwrap();
        mem.push(MemEntry {
            seq_no,
            doc_id,
            source: Some(source),
            source_bytes,
            charge,
        });
        self.memtable_bytes.fetch_add(charge, Ordering::Relaxed);

        debug!(seq_no, "document indexed");
        Ok(seq_no)
    }

    /// Batch-index multiple documents in a single WAL lock acquisition.
    /// Much faster than calling `index()` in a loop because:
    /// 1. One mutex lock for the entire batch (not N locks)
    /// 2. WAL entries written sequentially without releasing the lock
    /// 3. One memtable lock for the entire batch
    pub fn index_batch(&self, docs: &[(String, serde_json::Value)]) -> Result<Vec<SeqNo>> {
        if docs.is_empty() {
            return Ok(Vec::new());
        }
        self.ensure_writer_not_fenced()?;

        let mut seq_nos = Vec::with_capacity(docs.len());

        // Route batch to WAL shard of first doc (matches memtable shard routing)
        {
            let ws = if docs.is_empty() {
                0
            } else {
                self.wal_shard_for(&docs[0].0)
            };
            let mut wal = self.wal_lock_shard(ws);
            for (doc_id, source) in docs {
                let entry = WalEntry::Index {
                    doc_id: doc_id.clone(),
                    source: source.clone(),
                };
                let seq_no = wal.append(&entry)?;
                seq_nos.push(seq_no);
            }
        }

        // Version map + memtable updates — each doc routed to its
        // own shard.  We acquire each shard lock lazily so that most
        // pushes (small batches) only touch 1-2 shards.
        for (i, (doc_id, source)) in docs.iter().enumerate() {
            let seq_no = seq_nos[i];
            self.version_map
                .set(doc_id, seq_no, IN_MEMORY_SEGMENT_ID, false);
            let source_bytes = std::sync::Arc::from(&[][..]);
            let charge = MemEntry::charge_for(source, &source_bytes);
            let shard = self.shard_for(doc_id);
            let mut mem = self.memtable_shards[shard].lock().unwrap();
            mem.push(MemEntry {
                seq_no,
                doc_id: doc_id.clone(),
                source: Some(std::sync::Arc::new(source.clone())),
                source_bytes,
                charge,
            });
            drop(mem);
            self.memtable_bytes.fetch_add(charge, Ordering::Relaxed);
        }

        Ok(seq_nos)
    }

    /// Delete a document.  Returns the assigned sequence number, or `None` if
    /// the document did not exist.
    pub fn delete(&self, doc_id: impl AsRef<str>) -> Result<Option<SeqNo>> {
        self.ensure_writer_not_fenced()?;
        let doc_id = doc_id.as_ref();
        if self.version_map.get(doc_id).is_none() {
            return Ok(None);
        }

        let entry = WalEntry::Delete {
            doc_id: doc_id.to_owned(),
        };
        let ws = self.wal_shard_for(doc_id);
        // Delete-durability: pin this WAL shard BEFORE appending the
        // Delete entry.  WAL maintenance rechecks `pending_deletes`
        // under the WAL shard mutex, so ordering the map insert before
        // the append guarantees maintenance can never checkpoint+rotate+
        // prune a generation containing this Delete: if maintenance
        // acquired the shard mutex after our append, our insert is
        // already visible to its recheck.  The placeholder seq_no is
        // fixed up right after the append assigns the real one.
        self.pending_deletes
            .lock()
            .unwrap()
            .insert(doc_id.to_owned(), (SeqNo::MAX, ws));
        let seq_no = {
            let mut wal = self.wal_lock_shard(ws);
            match wal.append(&entry) {
                Ok(s) => s,
                Err(e) => {
                    // Nothing reached the WAL — unpin so the shard's
                    // maintenance isn't blocked forever by a failed op.
                    self.pending_deletes.lock().unwrap().remove(doc_id);
                    return Err(e);
                }
            }
        };
        if let Some(slot) = self.pending_deletes.lock().unwrap().get_mut(doc_id) {
            // Keep the larger seq if a concurrent re-delete raced us.
            if slot.0 == SeqNo::MAX || slot.0 < seq_no {
                slot.0 = seq_no;
            }
        }

        self.version_map
            .delete(doc_id, seq_no, IN_MEMORY_SEGMENT_ID)?;

        let shard = self.shard_for(doc_id);
        let mut mem = self.memtable_shards[shard].lock().unwrap();
        mem.push(MemEntry {
            seq_no,
            doc_id: doc_id.to_owned(),
            source: None,
            source_bytes: std::sync::Arc::from(&[][..]),
            charge: TOMBSTONE_CHARGE,
        });
        self.memtable_bytes
            .fetch_add(TOMBSTONE_CHARGE, Ordering::Relaxed);

        Ok(Some(seq_no))
    }

    // ── Flush ─────────────────────────────────────────────────────────────────

    /// Flush the memtable to a new segment and swap the snapshot.
    ///
    /// This is the only place where a new `IndexSnapshot` is created.  It is
    /// safe to call from multiple threads — the mutex on `memtable` ensures
    /// only one flush runs at a time.
    #[instrument(skip(self), name = "index_store::flush")]
    pub fn flush(&self) -> Result<Option<SegmentMeta>> {
        self.flush_with_publisher(|_| Ok(()))
    }

    /// Atomically take ownership of the current storage memtable entries,
    /// resetting the memtable to empty.  Returns `None` if the memtable is
    /// empty.
    ///
    /// This is the "drain only" half of `flush_with_publisher` so that the
    /// engine-level flush can release its FTS write lock before doing
    /// expensive segment + FTS side-car I/O.  Pair with
    /// [`finalize_flush_with_publisher`].
    pub fn take_memtable_for_flush(&self) -> Option<DrainedMemtable> {
        // Drain every shard under its own lock, then stitch the
        // per-shard vectors into one `Vec<MemEntry>` ordered by
        // global WAL seq_no.  Because WAL seq_no generation is
        // serialized by `wal.lock()`, two shards can never have
        // overlapping seq_no ranges — so a simple `sort_by_key`
        // yields the globally canonical insertion order.
        let mut entries: Vec<MemEntry> = Vec::new();
        for shard in &self.memtable_shards {
            let mut mem = shard.lock().unwrap();
            entries.append(&mut *mem);
        }
        if entries.is_empty() {
            return None;
        }
        entries.sort_by_key(|e| e.seq_no);
        self.memtable_bytes.store(0, Ordering::Relaxed);
        Some(DrainedMemtable { entries })
    }

    fn restore_internal_drain(&self, drained: &DrainedMemtable) {
        let mut restored_bytes = 0u64;
        for entry in &drained.entries {
            let Some(current) = self.version_map.get(&entry.doc_id) else {
                continue;
            };
            if current.seq_no != entry.seq_no || current.segment_id.as_ref() != IN_MEMORY_SEGMENT_ID
            {
                continue;
            }
            let shard = self.shard_for(&entry.doc_id);
            let mut mem = self.memtable_shards[shard].lock().unwrap();
            if mem.iter().any(|candidate| {
                candidate.doc_id == entry.doc_id && candidate.seq_no == entry.seq_no
            }) {
                continue;
            }
            restored_bytes = restored_bytes.saturating_add(entry.charge);
            mem.push(entry.clone());
        }
        self.memtable_bytes
            .fetch_add(restored_bytes, Ordering::Relaxed);
    }

    /// Flush the memtable, but call `post_finish` with the fresh `SegmentMeta`
    /// BEFORE the in-memory snapshot is swapped.  This lets the caller write
    /// side-car files (e.g. the FTS index) that must be present *before*
    /// readers can see the segment.  If `post_finish` returns an error, the
    /// segment is abandoned (the .seg file may remain on disk but is never
    /// referenced from the snapshot, so readers will not observe a
    /// half-written segment).
    pub fn flush_with_publisher<F>(&self, post_finish: F) -> Result<Option<SegmentMeta>>
    where
        F: FnOnce(&SegmentMeta) -> Result<()>,
    {
        // Drain the memtable and finalise in one shot (legacy path).
        let drained = match self.take_memtable_for_flush() {
            Some(e) => e,
            None => return Ok(None),
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.finalize_flush_with_publisher(&drained, post_finish)
        }));
        if !matches!(result, Ok(Ok(FlushFinalizeOutcome::Published { .. }))) {
            self.restore_internal_drain(&drained);
        }
        match result {
            Ok(result) => result.map(|outcome| match outcome {
                FlushFinalizeOutcome::Empty => None,
                FlushFinalizeOutcome::Published { meta, .. } => Some(meta),
            }),
            Err(payload) => std::panic::resume_unwind(payload),
        }
    }

    /// Finalise a flush using caller-supplied pre-drained memtable entries.
    /// See [`take_memtable_for_flush`] for the drain half.
    ///
    /// All segment I/O, FTS side-car writes, snapshot publication, and WAL
    /// checkpointing happen here — but no memtable locks are touched, so
    /// callers can release higher-level locks before calling this method.
    /// Monolithic finalize (build + publish + maintenance in one call), kept
    /// for the legacy single-shot callers (`flush_with_publisher`, tests).
    /// The engine flush path (#1015) calls the three phases separately so the
    /// collection-publication bracket can wrap ONLY the publish phase.
    pub fn finalize_flush_with_publisher<F>(
        &self,
        drained: &DrainedMemtable,
        post_finish: F,
    ) -> Result<FlushFinalizeOutcome>
    where
        F: FnOnce(&SegmentMeta) -> Result<()>,
    {
        let entries = &drained.entries;
        if entries.is_empty() {
            let pruned = self.prune_published_memtable();
            if pruned > 0 {
                debug!(
                    pruned,
                    "pruned published storage memtable entries (empty flush)"
                );
            }
            return Ok(FlushFinalizeOutcome::Empty);
        }

        let meta = self.build_flush_segment(drained, post_finish)?;
        let outcome = self.publish_flush_segment(drained, &meta)?;
        // A degraded `Published` (panic caught after the snapshot rcu)
        // already reports maintenance as deferred — the legacy monolithic
        // finalize returned before reaching maintenance, so the retry
        // contract here is SKIP, not run-and-overwrite.
        let maintenance_deferred = match &outcome {
            FlushFinalizeOutcome::Published {
                maintenance_deferred: true,
                ..
            } => true,
            _ => self.after_flush_publish(drained, &meta).is_err(),
        };
        Ok(match outcome {
            FlushFinalizeOutcome::Published { meta, .. } => FlushFinalizeOutcome::Published {
                meta,
                maintenance_deferred,
            },
            other => other,
        })
    }

    /// #1015 — BUILD half of the flush finalize: serialization, the segment
    /// writer, the caller's side-cars (`post_finish`), the ZID3 doc-id
    /// sidecar, the ZCM1 completion manifest, and (object-store mode) the
    /// ZBM1 bundle upload.
    ///
    /// This phase mutates NO reader-visible state — neither the version map
    /// nor the snapshot — so the engine runs it with NO collection-publication
    /// guard: searches race freely with the build, and the drained docs stay
    /// fully visible through the memtable's frozen generations the whole
    /// time. Every failure path rolls the family back
    /// (`abandon_unpublished_segment`); nothing was published, so nothing
    /// needs un-publishing.
    pub fn build_flush_segment<F>(
        &self,
        drained: &DrainedMemtable,
        post_finish: F,
    ) -> Result<SegmentMeta>
    where
        F: FnOnce(&SegmentMeta) -> Result<()>,
    {
        let entries = &drained.entries;
        if entries.is_empty() {
            return Err(StorageError::Io(std::io::Error::other(
                "build_flush_segment called with an empty drain set",
            )));
        }

        // THROWAWAY prof (XERJ_PROF): finalize phase breakdown.
        let prof = std::env::var_os("XERJ_PROF").is_some();
        let t_fin_start = std::time::Instant::now();
        let mut prof_ser_us: u128 = 0;
        let mut prof_encode_us: u128 = 0;

        let doc_count = entries.iter().filter(|e| e.source.is_some()).count() as u64;
        let min_seq = entries.iter().map(|e| e.seq_no).min().unwrap_or(0);
        let max_seq = entries.iter().map(|e| e.seq_no).max().unwrap_or(0);

        let segments_dir = self.data_dir.join("segments");
        let mut writer = SegmentWriter::new(&segments_dir, self.config.schema_version, 0, 0)?;

        // Build stored-fields bytes directly, streaming each source value
        // into the output buffer via `serde_json::to_writer`.  The previous
        // version built an intermediate `Vec<serde_json::Value>` with a
        // `json!` macro that deep-cloned every `_source` (the dominant
        // flush cost on log workloads).  Writing bytes once avoids the
        // clone entirely — `e.source` is `Arc<Value>` and `to_writer` only
        // walks it for serialisation.
        let live_entries: Vec<&MemEntry> = entries.iter().filter(|e| e.source.is_some()).collect();
        let has_stored = !live_entries.is_empty();
        if has_stored {
            // P2.2 — when every live entry carries a parsed `source`
            // (the HTTP `_bulk` turbo path: engine memtable drained
            // parsed Values, `source_bytes` empty), feed the encoder the
            // Values directly instead of letting it re-parse a JSON
            // array (~10s background CPU per 1M docs).
            let all_parsed = live_entries
                .iter()
                .all(|e| e.source_bytes.is_empty() && e.source.is_some());
            let parity = std::env::var("XERJ_FLUSH_PARITY")
                .map(|v| v == "1")
                .unwrap_or(false);
            // Flush fast path: on large all-parsed segments skip the
            // canonical JSON-array serialisation entirely (it existed
            // only to feed the v1-LZ4 "never make things worse" size
            // net, which columnar V2 wins on every real segment this
            // size — ~90 ms serialise + ~25 ms LZ4 per 31k-doc flush,
            // ~3 s of background CPU per 1M ingested docs).  Small or
            // mixed segments keep the exact legacy behaviour.
            const SKIP_JSON_MIN_DOCS: usize = 128;
            let skip_json = all_parsed && live_entries.len() >= SKIP_JSON_MIN_DOCS && !parity;

            let t_ser = std::time::Instant::now();
            let stored_bytes: Vec<u8> = if skip_json {
                Vec::new()
            } else {
                let mut stored_bytes: Vec<u8> = Vec::with_capacity(live_entries.len() * 512);
                stored_bytes.push(b'[');
                let mut first = true;
                for e in &live_entries {
                    if !first {
                        stored_bytes.push(b',');
                    }
                    first = false;
                    stored_bytes.extend_from_slice(br#"{"_id":"#);
                    serde_json::to_writer(&mut stored_bytes, &e.doc_id)?;
                    stored_bytes.extend_from_slice(br#","_seq_no":"#);
                    use std::io::Write;
                    write!(stored_bytes, "{}", e.seq_no)?;
                    stored_bytes.extend_from_slice(br#","_source":"#);
                    if !e.source_bytes.is_empty() {
                        // Raw bytes available — write directly, skip serde round-trip
                        stored_bytes.extend_from_slice(&e.source_bytes);
                    } else if let Some(src) = &e.source {
                        serde_json::to_writer(&mut stored_bytes, src.as_ref())?;
                    } else {
                        stored_bytes.extend_from_slice(b"null");
                    }
                    stored_bytes.push(b'}');
                }
                stored_bytes.push(b']');
                stored_bytes
            };
            // V4 M4.6 — columnar V2 codec: per-column dict+bitpack,
            // cross-column determinism (URL→status/bytes collapses to a
            // mode table + exception bitmap), fallback to LZ4 on small
            // segments.  Byte-identical output by contract between the
            // from-values and legacy encoders — see
            // `encode_stored_v2_from_values`; assert it live with
            // `XERJ_FLUSH_PARITY=1`.
            prof_ser_us = t_ser.elapsed().as_micros();
            let t_enc = std::time::Instant::now();
            let encoded = if all_parsed {
                let doc_refs: Vec<(&str, u64, &serde_json::Value)> = live_entries
                    .iter()
                    .map(|e| {
                        (
                            e.doc_id.as_str(),
                            e.seq_no,
                            e.source
                                .as_deref()
                                .expect("all_parsed checked source.is_some()"),
                        )
                    })
                    .collect();
                let enc = if skip_json {
                    crate::stored_codec::encode_stored_v2_from_values_nojson(&doc_refs)
                } else {
                    crate::stored_codec::encode_stored_v2_from_values(&stored_bytes, &doc_refs)
                };
                if parity {
                    let legacy = crate::stored_codec::encode_stored_v2(&stored_bytes);
                    assert_eq!(
                        legacy,
                        enc,
                        "XERJ_FLUSH_PARITY: encode_stored_v2_from_values diverged from \
                         encode_stored_v2 ({} live docs)",
                        doc_refs.len()
                    );
                    tracing::info!(
                        docs = doc_refs.len(),
                        bytes = enc.len(),
                        "XERJ_FLUSH_PARITY: stored-section bytes identical"
                    );
                }
                enc
            } else {
                crate::stored_codec::encode_stored_v2(&stored_bytes)
            };
            prof_encode_us = t_enc.elapsed().as_micros();
            writer.add_section(SectionType::Stored, &encoded)?;
        }

        // Build the SEQ-AWARE tombstone section (ZTB2) for any drained
        // deletes (RC4 W2 #14).  Reopen now APPLIES these pairs
        // (`rebuild_version_map_from_segments`, max-seq-wins), which makes
        // the delete segment-durable and lets `sweep_pending_deletes`
        // unpin the WAL shard once this segment lands — pre-fix the
        // pinning was FOREVER for a plain never-re-indexed delete (live
        // repro: one DELETE → WAL grew 866 KB → 3 MB across 6 flushed
        // rounds and was never pruned again).  The engine flush path
        // drains its own memtable (no delete entries here); its deletes
        // are persisted by `persist_pending_tombstones` on the
        // maintenance tick instead.  The pre-fix payload (JSON id array,
        // write-only, no seqs) is dropped; ZTB2 is self-describing and
        // old sections are ignored by the decoder.
        let tombstone_pairs: Vec<(u64, &str)> = entries
            .iter()
            .filter(|e| e.source.is_none())
            .map(|e| (e.seq_no, e.doc_id.as_str()))
            .collect();
        if !tombstone_pairs.is_empty() {
            let ts_bytes = crate::segment::encode_tombstones_v2(&tombstone_pairs);
            writer.add_section(SectionType::Tombstones, &ts_bytes)?;
        }

        let t_wfin = std::time::Instant::now();
        let meta = writer.finish(doc_count, min_seq, max_seq)?;
        let prof_wfin_us = t_wfin.elapsed().as_micros();
        let segment_id = meta.id.clone();

        // Run the caller-supplied "build side-car files" step.  This must
        // succeed BEFORE we publish the segment to the snapshot — otherwise
        // a racing query could open the segment and find the side-cars
        // (e.g. FTS index) missing, returning wrong results.
        let t_pf = std::time::Instant::now();
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| post_finish(&meta))) {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                return Err(self.abandon_unpublished_segment(&segment_id, error));
            }
            Err(payload) => {
                if let Err(cleanup_error) = self.rollback_unpublished_segment(&segment_id) {
                    return Err(StorageError::Io(std::io::Error::other(format!(
                        "publisher panicked; orphan-recovery disarm also failed ({cleanup_error})"
                    ))));
                }
                std::panic::resume_unwind(payload);
            }
        }
        let prof_pf_us = t_pf.elapsed().as_micros();

        // Write the ZID3 document-ID sidecar only after every required caller
        // sidecar succeeded. ZID3 itself is not evidence of completion:
        // orphan recovery requires the completion manifest written
        // immediately afterward. Keeping it after FTS/DV also avoids a
        // misleading near-complete family when sidecar construction fails.
        {
            let pairs: Vec<(u64, &str)> = entries
                .iter()
                .filter(|e| e.source.is_some())
                .map(|e| (e.seq_no, e.doc_id.as_str()))
                .collect();
            if let Err(error) = self.write_ids_sidecar_v3(meta.id.as_str(), &pairs) {
                return Err(self.abandon_unpublished_segment(&segment_id, error.into()));
            }
        }
        if let Err(error) = self.write_flush_completion_manifest(&meta) {
            return Err(self.abandon_unpublished_segment(&segment_id, error.into()));
        }

        // Issue #965 — object-store mode: the family is now complete and
        // ZCM1-validated, so pack it into ONE bundle object and PUT it BEFORE
        // the segment is published to the snapshot (durability order: bundle
        // before any catalog that references it). Uploading after the ZCM1
        // validation minimizes the `abandon_unpublished_segment` orphan
        // window: an upload failure rides the existing error path below, the
        // local files are rolled back, and the drained memtable is restored
        // by `flush_with_publisher` — the data stays in WAL+memtable, no
        // loss, and a later flush retries.
        if self.is_object_store_mode() {
            if let Err(error) = self.upload_segment_bundle(&meta) {
                return Err(self.abandon_unpublished_segment(&segment_id, error));
            }
        }

        if prof {
            eprintln!(
                "XERJ_PROF build docs={} ser_us={} encode_us={} writer_finish_us={} post_finish_us={} total_us={}",
                doc_count,
                prof_ser_us,
                prof_encode_us,
                prof_wfin_us,
                prof_pf_us,
                t_fin_start.elapsed().as_micros()
            );
        }
        Ok(meta)
    }

    /// #1015 — PUBLISH half of the flush finalize: version-map repoint, the
    /// snapshot `rcu`, and the segment-change notification. Millisecond
    /// scale by construction (map updates + one ArcSwap).
    ///
    /// The caller MUST run this inside its collection-publication bracket:
    /// this is the instant at which the docs move from "memtable-resident"
    /// to "segment-resident" for readers, and the bracket is what makes the
    /// swap atomic against capture-boundary validation (#1014). Every
    /// failure path (failpoints 1-6 included) rolls the version map back and
    /// abandons the unpublished segment; a panic AFTER the `rcu` is
    /// detected and reported as a (maintenance-deferred) success instead of
    /// a rollback, exactly as in the monolithic finalize.
    pub fn publish_flush_segment(
        &self,
        drained: &DrainedMemtable,
        meta: &SegmentMeta,
    ) -> Result<FlushFinalizeOutcome> {
        let entries = &drained.entries;
        let segment_id = meta.id.clone();
        let doc_count = entries.iter().filter(|e| e.source.is_some()).count() as u64;
        let prof = std::env::var_os("XERJ_PROF").is_some();
        let t_pub_start = std::time::Instant::now();

        // Update version map: point live docs at the new segment.
        //
        // `repoint` (not `set`): the drained entries include superseded
        // duplicates (a doc overwritten within the same memtable
        // generation drains once per write), and a doc can be updated or
        // deleted concurrently after the drain.  The old unconditional
        // `set` transiently clobbered the newer entry with the stale
        // copy's seq_no (and, with per-doc `_version` tracking, would
        // spuriously bump the version once per duplicate).  `repoint`
        // only swaps the segment id when the entry still carries exactly
        // this seq_no — same-generation duplicates and post-drain
        // updates/deletes are left untouched.
        let segment_id_arc: std::sync::Arc<str> = std::sync::Arc::from(segment_id.as_str());
        let rollback_journal: Vec<(String, u64, Option<crate::version_map::VersionEntry>)> =
            entries
                .iter()
                .map(|entry| {
                    (
                        entry.doc_id.clone(),
                        entry.seq_no,
                        self.version_map.get(&entry.doc_id),
                    )
                })
                .collect();
        let publication = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            #[cfg(test)]
            if self.publication_failpoint.load(Ordering::Acquire) == 1 {
                panic!("injected failure before version-map publication");
            }
            for entry in entries {
                if entry.source.is_some() {
                    self.version_map.repoint(
                        &entry.doc_id,
                        entry.seq_no,
                        std::sync::Arc::clone(&segment_id_arc),
                    );
                } else {
                    // RC4 W2 #14 — repoint the delete's tombstone off
                    // `__memtable__` onto the segment that now durably
                    // carries it (the ZTB2 section written above; the
                    // segment + section were fsynced by `writer.finish`).
                    // Guarded (`set_if_latest`): a doc re-indexed while this
                    // flush ran has a strictly newer live entry that must
                    // not be clobbered back to deleted.  Once
                    // segment-resident, `sweep_pending_deletes` unpins the
                    // WAL shard and `wal_pair_durable` lets the Delete
                    // entry prune.
                    self.version_map.set_if_latest(
                        &entry.doc_id,
                        entry.seq_no,
                        std::sync::Arc::clone(&segment_id_arc),
                        true,
                    );
                }
                #[cfg(test)]
                if self.publication_failpoint.load(Ordering::Acquire) == 2 {
                    panic!("injected failure during version-map publication");
                }
                #[cfg(test)]
                if self.publication_failpoint.load(Ordering::Acquire) == 5 {
                    self.version_map.set(
                        &entry.doc_id,
                        entry.seq_no + 1,
                        crate::version_map::IN_MEMORY_SEGMENT_ID,
                        false,
                    );
                    panic!("injected newer PUT during publication rollback");
                }
                #[cfg(test)]
                if self.publication_failpoint.load(Ordering::Acquire) == 6 {
                    self.version_map
                        .delete(
                            &entry.doc_id,
                            entry.seq_no + 1,
                            crate::version_map::IN_MEMORY_SEGMENT_ID,
                        )
                        .unwrap();
                    panic!("injected newer DELETE during publication rollback");
                }
            }
            #[cfg(test)]
            if self.publication_failpoint.load(Ordering::Acquire) == 3 {
                panic!("injected failure immediately before snapshot publication");
            }
            self.snapshot
                .rcu(|old| Arc::new(old.with_new_segment(meta.clone())));
            #[cfg(test)]
            if self.publication_failpoint.load(Ordering::Acquire) == 4 {
                panic!("injected failure immediately after snapshot publication");
            }
        }));
        if publication.is_err() {
            let published = self
                .snapshot
                .load()
                .segments
                .iter()
                .any(|candidate| candidate.id == segment_id);
            if published {
                warn!(
                    segment_id,
                    "post-publication panic caught; maintenance deferred"
                );
                // #871 — the segment IS in the snapshot; merge scheduling
                // must hear about it even on this degraded path.
                self.notify_segments_changed();
                return Ok(FlushFinalizeOutcome::Published {
                    meta: meta.clone(),
                    maintenance_deferred: true,
                });
            }
            for (doc_id, seq_no, prior) in rollback_journal.into_iter().rev() {
                self.version_map
                    .rollback_repoint(&doc_id, seq_no, &segment_id, prior);
            }
            let publication_error = StorageError::Io(std::io::Error::other(
                "segment publication failed before snapshot commit",
            ));
            return Err(self.abandon_unpublished_segment(&segment_id, publication_error));
        }
        // #871 — the rcu above published a new segment: fire the segment-set
        // change hook so the engine debounce-schedules a merge check. This is
        // the flush-side analogue of Lucene's maybeMerge-on-flush
        // (IndexWriter.java:706, MergeTrigger.FULL_FLUSH).
        self.notify_segments_changed();
        if prof {
            eprintln!(
                "XERJ_PROF publish docs={} total_us={}",
                doc_count,
                t_pub_start.elapsed().as_micros()
            );
        }
        Ok(FlushFinalizeOutcome::Published {
            meta: meta.clone(),
            maintenance_deferred: false,
        })
    }

    /// #1015 — POST-publish maintenance: the bucket catalog PUT (#965), the
    /// 1 s-gated WAL checkpoint/rotate/prune, and the storage-memtable prune.
    ///
    /// Runs OUTSIDE the collection-publication bracket (the catalog PUT is
    /// network I/O; the WAL loop takes locks) — after the caller has already
    /// committed the publish. Every failure here defers maintenance without
    /// un-publishing the segment, so the result is reported as `Err` for the
    /// caller to WARN on, never as a flush failure.
    pub fn after_flush_publish(&self, drained: &DrainedMemtable, meta: &SegmentMeta) -> Result<()> {
        let entries = &drained.entries;
        let doc_count = entries.iter().filter(|e| e.source.is_some()).count() as u64;
        let min_seq = entries.iter().map(|e| e.seq_no).min().unwrap_or(0);
        let max_seq = entries.iter().map(|e| e.seq_no).max().unwrap_or(0);
        self.after_flush_publish_inner(meta.id.as_str(), doc_count, min_seq, max_seq)
    }

    /// Variant of [`after_flush_publish`] that takes only [`SegmentMeta`] so
    /// callers can drop the drained memtable before running asynchronous
    /// post-publish maintenance (preserving `#2427` bounded RSS).
    pub fn after_flush_publish_meta(&self, meta: &SegmentMeta) -> Result<()> {
        self.after_flush_publish_inner(
            meta.id.as_str(),
            meta.doc_count,
            meta.min_seq_no,
            meta.max_seq_no,
        )
    }

    fn after_flush_publish_inner(
        &self,
        segment_id: &str,
        doc_count: u64,
        min_seq: u64,
        max_seq: u64,
    ) -> Result<()> {
        // Issue #965 — object-store mode: publish the bucket catalog NOW, on
        // every flush (not only on WAL-maintenance ticks), so that a flush
        // that returned successfully is bucket-durable — the property the
        // flipped pinning test asserts (flush -> node dies -> a fresh node
        // sees the segments). A failure defers exactly like a failed local
        // snapshot save: the segment stays local-durable, the WAL is never
        // pruned past it, and the next publish retries.
        if self.is_object_store_mode() {
            if let Err(error) = self.publish_catalog_to_backend() {
                warn!(
                    error = %error,
                    segment_id,
                    "bucket catalog publication deferred; the segment stays local-durable \
                     and the next publish retries"
                );
                return Err(error);
            }
        }

        // Publish the new segment via ArcSwap::rcu so concurrent shard
        // flushes (one per shard, run in parallel by `Index::flush`)
        // don't drop each other's segments. The previous load → modify
        // → store sequence wasn't atomic — two flushes finishing close
        // together would each load the same baseline snapshot, append
        // their own segment, and the second store would overwrite the
        // first, evicting the first segment from the snapshot. The
        // first segment's `version_map` entries still pointed at the
        // (now-unreachable) segment id, so the docs disappeared from
        // search even though their files were on disk. Reproduced as
        // ~30 % of `_refresh` calls losing 1-2 docs after 6-doc
        // sequential PUTs in the YAML suite (110_field_collapsing
        // setup, et al.).
        // V4 M4 — checkpoint + rotate + prune, NOW time-gated.
        //
        // Pre-gate: this loop ran for ALL 16 WAL shards on EVERY
        // segment flush.  With 16 concurrent shard flushes that's
        // 256 lock acquires + 16 checkpoint writes + 16 prune dirent
        // scans per flush tick — measurably the #1 cost once sync-path
        // refactor eliminated async overhead.
        //
        // Post-gate: at most one caller per
        // `WAL_MAINTENANCE_INTERVAL_MS` (1 s) wins the CAS and runs
        // the loop on behalf of all concurrent flushers.  Losers skip
        // the whole block.  On-disk WAL footprint is still bounded —
        // we just do the work less frequently.  `Index::flush()`
        // (final CLI drain / user flush) calls `force_wal_maintenance()`
        // to guarantee the last segment is checkpointed regardless of
        // timing window.
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let last = self.last_wal_maintenance_ms.load(Ordering::Acquire);
        if now_ms.saturating_sub(last) >= WAL_MAINTENANCE_INTERVAL_MS
            && self
                .last_wal_maintenance_ms
                .compare_exchange(last, now_ms, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        {
            // P2.3 — persist the snapshot HERE, coupled to the same 1 s
            // gate as WAL prune, and BEFORE pruning.  Pre-P2.3 this ran
            // `save_snapshot()` unconditionally on EVERY finalize: with
            // ~16 concurrent shard flushes per cycle that is 16 full
            // `serde_json` re-serialisations of the ENTIRE segment list
            // (O(total segments)) per flush tick — the mechanism behind
            // the ingest-throughput decay with corpus size.  We now do
            // it once per maintenance tick.
            //
            // Durability invariant preserved: the snapshot is persisted
            // immediately before the WAL is pruned, so every doc whose
            // WAL entry is dropped is already recorded in an on-disk
            // segment listed in the persisted snapshot.  Segments that
            // are published to the in-memory snapshot between ticks but
            // not yet persisted are recoverable on restart exactly like
            // today: a crash between the `rcu` publish above and this
            // save already left an "orphan" segment, and
            // `recover_orphaned_segments()` + WAL replay (deduped by the
            // version_map) reconstruct the live set.  Debouncing only
            // widens that already-handled window; it adds no new failure
            // mode.  Clean shutdown / explicit `_flush` persists via
            // `force_wal_maintenance()`.
            // RC4 W2 #14 — persist still-memtable-resident acked deletes
            // as a tombstone-only segment BEFORE the snapshot save, so
            // the save registers it and the prune below can release the
            // deletes' WAL pins.  Best-effort: on failure the deletes
            // simply stay WAL-pinned (retention, not loss).
            let maintenance_started = std::time::Instant::now();
            if let Err(e) = self.persist_pending_tombstones() {
                if self.is_object_store_mode() {
                    // #965 — the bucket catalog does not carry the
                    // tombstone segment yet. Pruning the WAL now would let
                    // a fresh node (stale catalog + pruned WAL) resurrect
                    // every deleted doc, so this tick keeps the entries;
                    // the next publish retries.
                    warn!(error = %e, segment_id,
                        "tombstone bucket publication failed — WAL maintenance deferred");
                    return Err(e);
                }
                warn!(error = %e, "tombstone persistence failed — deletes stay WAL-pinned");
            }
            if let Err(error) = self.save_snapshot() {
                warn!(error = %error, segment_id, "snapshot persistence deferred after in-memory publication; WAL remains authoritative");
                info!(
                    segment_id,
                    doc_count, min_seq, max_seq, "segment published with deferred maintenance"
                );
                let pruned = self.prune_published_memtable();
                if pruned > 0 {
                    debug!(pruned, "pruned published storage memtable entries");
                }
                return Err(error);
            }
            // RC4 W1 #8 — verified maintenance (see
            // `wal_maintain_all_verified`).  The pre-fix loop here
            // checkpointed EVERY shard with THIS segment's `max_seq` and
            // the shard's full file offset, then force-rotated and pruned
            // — destroying acked-but-unflushed entries on sibling shards
            // (their memtable docs can carry seqs below a fresh segment's
            // max) and on THIS shard (docs appended between the drain and
            // this maintenance tick).  Live-verified as the 50/50 kill-9
            // acked-loss repro.  The durable watermark passed for the
            // compat checkpoint is the max seq registered in the snapshot
            // we just persisted — never a live counter.
            //
            // Disk-space behaviour is preserved: fully-durable generations
            // still rotate + prune on the same 1 s cadence; generations
            // holding unproven entries are retained (that retention IS the
            // fix) and reclaimed on a later tick once their docs flush.
            let snapshot_saved = std::time::Instant::now();
            let durable_max = self.snapshot.load().max_seq_no;
            if let Err(error) = self.wal_maintain_all_verified(durable_max) {
                warn!(error = %error, segment_id, "WAL maintenance deferred after segment publication");
            }
            let total = maintenance_started.elapsed();
            if crate::stall_trace::is_slow(total) {
                warn!(
                    segment_id,
                    total_ms = total.as_millis() as u64,
                    tombstones_and_snapshot_ms = snapshot_saved
                        .duration_since(maintenance_started)
                        .as_millis() as u64,
                    wal_ms = snapshot_saved.elapsed().as_millis() as u64,
                    "post-flush maintenance slow"
                );
            }
        }

        info!(segment_id, doc_count, min_seq, max_seq, "segment flushed");
        // #948 — the segment is durable and the version map repointed:
        // drop the storage-memtable `Arc<Value>` copies these docs held.
        let pruned = self.prune_published_memtable();
        if pruned > 0 {
            debug!(pruned, "pruned published storage memtable entries");
        }
        Ok(())
    }

    /// Flush if the memtable is over the configured threshold.
    pub fn maybe_flush(&self) -> Result<Option<SegmentMeta>> {
        if self.memtable_bytes.load(Ordering::Relaxed) >= self.config.memtable_max_bytes as u64 {
            self.flush()
        } else {
            Ok(None)
        }
    }

    /// Drop memtable entries whose durable copy no longer needs the in-memory
    /// one, returning the number of entries removed.  Issue #948.
    ///
    /// An entry is retained only while the version map still resolves its
    /// `doc_id` to THIS entry — i.e. `segment_id == __memtable__` at exactly
    /// this `seq_no`.  Once a flush repoints the doc at a real segment (or a
    /// newer write/delete supersedes this seq_no), the entry's
    /// `Arc<serde_json::Value>` — the full parsed document tree — is dead
    /// weight, but nothing used to remove it: the engine flush path drains
    /// the FTS memtable and builds its `DrainedMemtable` from THAT, so
    /// `memtable_shards` was never drained and one `Arc<Value>` per
    /// explicit-id write was retained for the life of the process (freed
    /// only by a DELETE of the doc).  Measured: ~2.4-3.1x source bytes of
    /// un-attributed at-rest RSS on mailbox-shaped bulk loads.
    ///
    /// Called at the end of every successful
    /// [`finalize_flush_with_publisher`], which covers the engine flush
    /// path, the legacy `flush_with_publisher`, and crash-recovery replay
    /// flushes.  Convergence, not exactness: entries flushed by a CONCURRENT
    /// finalize that has not yet repointed the version map simply survive
    /// until the next prune.
    pub fn prune_published_memtable(&self) -> usize {
        let mut removed = 0usize;
        let mut removed_charge = 0u64;
        for shard in &self.memtable_shards {
            let mut mem = shard.lock().unwrap();
            let before = mem.len();
            mem.retain(|entry| {
                let live = self.version_map.get(&entry.doc_id).is_some_and(|current| {
                    current.seq_no == entry.seq_no
                        && current.segment_id.as_ref() == IN_MEMORY_SEGMENT_ID
                });
                if !live {
                    removed_charge = removed_charge.saturating_add(entry.charge);
                }
                live
            });
            removed += before - mem.len();
        }
        if removed > 0 {
            self.memtable_bytes_sub_clamped(removed_charge);
        }
        removed
    }

    /// Test/diagnostic accessor: number of entries currently resident in the
    /// storage memtable shards.
    pub fn resident_memtable_entries(&self) -> usize {
        self.memtable_shards
            .iter()
            .map(|shard| shard.lock().unwrap().len())
            .sum()
    }

    /// `memtable_bytes.fetch_sub` that clamps at zero instead of wrapping.
    ///
    /// Entries pushed by WAL replay before #948 never incremented the
    /// counter, so a prune can in principle subtract more than was added;
    /// the counter only feeds `maybe_flush`, where a wrapped (huge) value
    /// would flap the threshold forever.
    fn memtable_bytes_sub_clamped(&self, delta: u64) {
        let mut current = self.memtable_bytes.load(Ordering::Relaxed);
        loop {
            let next = current.saturating_sub(delta);
            match self.memtable_bytes.compare_exchange_weak(
                current,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return,
                Err(actual) => current = actual,
            }
        }
    }

    // ── Read path ─────────────────────────────────────────────────────────────

    /// Load the current snapshot.  Lock-free.
    ///
    /// Merge-race fix (2026-07): the returned guard is also a **read
    /// lease** — for as long as it is alive, the on-disk files of every
    /// segment it references are guaranteed to exist, even if a
    /// concurrent merge commits and retires some of them
    /// (`retire_segment_files` defers the unlink until the last lease
    /// drops).  Pre-fix, `run_merge_once` unlinked merged-away segment
    /// files immediately after `apply_merge`; a search that had already
    /// snapshotted the old segment list would then fail to open those
    /// segments mid-scan and silently skip them (observed live: 798,281
    /// hits returned instead of 932,037 during a background merge).
    ///
    /// IMPORTANT ordering: the lease count is incremented *before* the
    /// snapshot pointer is loaded (`fetch_add` is a full RMW barrier), so
    /// a retire that observes `read_leases == 0` can only race with a
    /// reader that will observe the *post-merge* snapshot — never one
    /// still holding the merged-away segment list.
    pub fn snapshot(&self) -> SnapshotReadGuard<'_> {
        self.read_leases
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        SnapshotReadGuard {
            snap: self.snapshot.load(),
            store: self,
        }
    }

    /// #871 — install (or clear) the segment-set change hook. See the
    /// `segments_changed_hook` field docs; the engine wires this to its
    /// debounced merge-check scheduler right after constructing an index.
    pub fn set_segments_changed_hook(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        *self
            .segments_changed_hook
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = hook;
    }

    /// Fire the #871 segment-set change hook, if installed. Called on every
    /// path that swaps `self.snapshot` with a different segment list. The
    /// hook is cloned out first so it never runs under this store's locks
    /// (it may spawn a tokio task).
    fn notify_segments_changed(&self) {
        let hook = self
            .segments_changed_hook
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(hook) = hook {
            hook();
        }
    }

    /// Return the current WAL sequence number (the next value that
    /// `wal_append_batch` would assign).  Used by `Index::flush` to
    /// write a global checkpoint covering ALL shards after a
    /// multi-shard parallel flush.
    pub fn current_seq_no(&self) -> u64 {
        self.seq_counter.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Delete-durability: drop `pending_deletes` entries whose delete has
    /// been SUBSUMED by a newer, segment-durable version of the same doc —
    /// the version map shows the doc live with a seq_no newer than the
    /// delete AND pointing at a real segment (the flush repointed it off
    /// `__memtable__`).  Once that newer copy is in a segment, reopen
    /// rebuilds the doc from it (max-seq-wins) and the old `WalEntry::
    /// Delete` is no longer load-bearing, so its WAL shard can resume
    /// checkpoint/rotate/prune.
    ///
    /// Deliberately conservative: tombstoned docs stay pinned even after
    /// a background merge physically drops them from the merged segments,
    /// because an older copy of the doc may still live in a segment that
    /// was NOT part of the merge — clearing on "merge purged it" alone
    /// would resurrect from that older segment.  Cost: WAL retention on
    /// delete-heavy indices (bounded by delete volume, zero on append-only
    /// workloads).  Runs only on the 1s-gated / explicit maintenance
    /// paths — never on the ingest hot path.
    fn sweep_pending_deletes(&self) {
        let mut pending = self.pending_deletes.lock().unwrap();
        if pending.is_empty() {
            return;
        }
        pending.retain(|doc_id, &mut (del_seq, _)| {
            match self.version_map.get(doc_id) {
                // Subsumed: live, strictly newer, and already flushed
                // into a real segment → safe to unpin.
                Some(e) if !e.deleted && e.seq_no > del_seq => {
                    &*e.segment_id == IN_MEMORY_SEGMENT_ID
                }
                // RC4 W2 #14 — tombstone persisted: the delete (or an
                // equal-or-newer one) is recorded in a segment's ZTB2
                // tombstone section (the repoint off `__memtable__`
                // happens only after the segment is durably on disk),
                // so reopen reconstructs it without the WAL entry →
                // unpin.  Pre-fix, a plain never-re-indexed delete
                // matched the `_ => true` arm FOREVER and its WAL shard
                // never checkpointed/rotated/pruned again.
                Some(e) if e.deleted && e.seq_no >= del_seq => {
                    &*e.segment_id == IN_MEMORY_SEGMENT_ID
                }
                // Missing / older live seq: the WAL Delete entry is
                // still the only durable record.
                _ => true,
            }
        });
    }

    /// RC4 W2 #14 — make every still-memtable-resident acked delete
    /// segment-durable by writing a dedicated TOMBSTONE-ONLY segment
    /// (doc_count = 0, single ZTB2 `Tombstones` section).
    ///
    /// The engine flush path drains its own memtable, so plain deletes
    /// (which live only in `pending_deletes` + the version map) never
    /// reach `finalize_flush_with_publisher`'s tombstone section.  This
    /// runs on the WAL-maintenance paths (1 s gated tick + explicit
    /// `force_wal_maintenance`) right before the snapshot is persisted:
    /// collect → write segment (fsynced by `SegmentWriter::finish`) →
    /// repoint the version-map tombstones onto it → publish to the
    /// snapshot.  The subsequent `save_snapshot()` + verified prune then
    /// see a segment-resident tombstone and release the WAL pin.
    ///
    /// Crash-window: a crash after the prune but before `save_snapshot`
    /// is covered by `recover_orphaned_segments`, which resurrects
    /// orphan tombstone-only segments from their (CRC-validated) header.
    fn persist_pending_tombstones(&self) -> Result<()> {
        // Collect deletes whose tombstone is still memtable-resident.
        let pairs: Vec<(u64, String)> = {
            let pending = self.pending_deletes.lock().unwrap();
            if pending.is_empty() {
                return Ok(());
            }
            pending
                .keys()
                .filter_map(|doc_id| match self.version_map.get(doc_id) {
                    Some(e) if e.deleted && &*e.segment_id == IN_MEMORY_SEGMENT_ID => {
                        Some((e.seq_no, doc_id.clone()))
                    }
                    _ => None,
                })
                .collect()
        };
        if pairs.is_empty() {
            return Ok(());
        }

        let min_seq = pairs.iter().map(|(s, _)| *s).min().unwrap_or(0);
        let max_seq = pairs.iter().map(|(s, _)| *s).max().unwrap_or(0);
        let pair_refs: Vec<(u64, &str)> = pairs.iter().map(|(s, id)| (*s, id.as_str())).collect();

        let segments_dir = self.data_dir.join("segments");
        let mut writer = SegmentWriter::new(&segments_dir, self.config.schema_version, 0, 0)?;
        writer.add_section(
            SectionType::Tombstones,
            crate::segment::encode_tombstones_v2(&pair_refs),
        )?;
        // doc_count 0: tombstone-only.  finish() fsyncs file + dir.
        let meta = writer.finish(0, min_seq, max_seq)?;

        // #965 — object-store mode: a tombstone-only segment is written by
        // THIS path, not by `finalize_flush_with_publisher`, so its bundle
        // upload happens here too. Everything runs BEFORE any state change
        // (repoint / rcu): on failure the deletes stay memtable-resident and
        // WAL-pinned — exactly the pre-existing failure mode of this
        // function. The `.ids` side-car is EMPTY (the flush path writes only
        // live docs into it; the tombstones live in the .seg ZTB2 section),
        // and the ZCM1 manifest is required for the family to be complete
        // enough to pack.
        if self.is_object_store_mode() {
            if let Err(error) = self.write_ids_sidecar_v3(meta.id.as_str(), &[]) {
                return Err(error.into());
            }
            if let Err(error) = self.write_flush_completion_manifest(&meta) {
                return Err(error.into());
            }
            self.upload_segment_bundle(&meta)?;
        }

        // Segment is durable — repoint the tombstones onto it (guarded:
        // a doc re-indexed since collection keeps its newer live entry).
        let seg_arc: std::sync::Arc<str> = std::sync::Arc::from(meta.id.as_str());
        for (seq, doc_id) in &pairs {
            self.version_map.set_if_latest(
                doc_id.as_str(),
                *seq,
                std::sync::Arc::clone(&seg_arc),
                true,
            );
        }

        // Publish so the caller's save_snapshot() registers it on disk.
        self.snapshot
            .rcu(|old| Arc::new(old.with_new_segment(meta.clone())));
        // #871 — a tombstone-only segment is a segment-set change (and a
        // merge candidate: merges are what fold tombstones away).
        self.notify_segments_changed();

        // #965 — the bucket catalog must name the tombstone segment before
        // the caller's WAL maintenance prunes the Delete entries it carries.
        // On failure we return Err AFTER the local rcu: the local snapshot
        // is ahead of the bucket, which `object_store_boot` resolves in
        // favour of the local generation (and backfills the bundle), but a
        // WAL prune now would let a fresh node — stale catalog + pruned WAL
        // — resurrect every deleted doc. The caller defers maintenance on
        // this error; retention, not loss.
        if self.is_object_store_mode() {
            self.publish_catalog_to_backend()?;
        }

        info!(
            segment_id = meta.id.as_str(),
            tombstones = pairs.len(),
            "tombstone-only segment persisted (acked deletes now segment-durable)"
        );
        Ok(())
    }

    /// Delete-durability: true if WAL shard `shard_idx` still holds an
    /// unpersisted acked delete and therefore MUST NOT be checkpointed,
    /// rotated, or pruned.  Callers hold the shard's WAL mutex when
    /// they consult this, which combined with the insert-before-append
    /// ordering in [`IndexStore::delete`] makes the check race-free.
    fn wal_shard_pinned_by_pending_delete(&self, shard_idx: usize) -> bool {
        let pending = self.pending_deletes.lock().unwrap();
        pending.values().any(|&(_, ws)| ws == shard_idx)
    }

    /// RC4 W1 #8 — the per-entry durability proof used by WAL maintenance.
    ///
    /// Returns true iff destroying this WAL entry cannot lose data:
    ///
    /// - `Index`: the doc is tombstoned at an equal-or-newer seq (the
    ///   tombstoning delete is itself WAL-pinned until subsumed, so replay
    ///   reconstructs the deletion); OR a strictly newer version of the doc
    ///   exists (whose own WAL entry is retained until IT is durable — the
    ///   proof chains); OR this exact version has been flushed into a real
    ///   segment (version map repointed off `__memtable__`, which happens
    ///   only after the segment + its side-cars are durably on disk — see
    ///   the blocker-#10 fsync barrier in `finalize_flush_with_publisher`).
    /// - `Delete`: subsumed — the doc was re-indexed strictly newer AND
    ///   that version is segment-resident (mirrors
    ///   `sweep_pending_deletes`).  A load-bearing tombstone is never
    ///   prunable.
    /// - `UpdateMapping`: always — `schema.json` is written atomically at
    ///   update time and replaying the entry is a no-op.
    ///
    /// `None` from the version map is conservatively NOT durable: it can
    /// mean "version map not yet updated for a just-appended doc" (the
    /// batch paths append to the WAL before the version-map set).
    fn wal_entry_durable(&self, entry: &WalEntry, seq: SeqNo) -> bool {
        match entry {
            WalEntry::Index { doc_id, .. } => self.wal_pair_durable(false, doc_id, seq),
            WalEntry::Delete { doc_id } => self.wal_pair_durable(true, doc_id, seq),
            WalEntry::UpdateMapping { .. } => true,
        }
    }

    /// Core of [`wal_entry_durable`](Self::wal_entry_durable), operating on
    /// the `(is_delete, doc_id, seq)` shape the prune cache stores.
    fn wal_pair_durable(&self, is_delete: bool, doc_id: &str, seq: SeqNo) -> bool {
        if is_delete {
            match self.version_map.get(doc_id) {
                Some(e) if !e.deleted => e.seq_no > seq && &*e.segment_id != IN_MEMORY_SEGMENT_ID,
                // RC4 W2 #14 — the tombstone itself (this delete or a
                // newer one) is segment-resident: reopen rebuilds the
                // deletion from the ZTB2 section, the WAL entry is no
                // longer load-bearing.
                Some(e) if e.deleted => e.seq_no >= seq && &*e.segment_id != IN_MEMORY_SEGMENT_ID,
                _ => false,
            }
        } else {
            match self.version_map.get(doc_id) {
                Some(e) if e.deleted => e.seq_no >= seq,
                Some(e) => {
                    e.seq_no > seq || (e.seq_no == seq && &*e.segment_id != IN_MEMORY_SEGMENT_ID)
                }
                None => false,
            }
        }
    }

    /// RC4 W1 #8 — verified WAL maintenance across all shards.
    ///
    /// Replaces the pre-fix `checkpoint(global_max_seq) + force_rotate +
    /// prune` loop, which destroyed acked-but-unflushed entries two ways:
    ///
    /// 1. The checkpoint was written with a GLOBAL max_seq
    ///    (`current_seq_no()-1` from `Index::flush`, or a sibling shard's
    ///    segment max) and the shard's FULL current offset — covering
    ///    entries whose docs still lived only in a memtable.  Replay then
    ///    skipped them (loss channel closed by making replay ignore
    ///    checkpoints), and
    /// 2. `prune()` deleted any rotated generation that had a checkpoint
    ///    file, destroying those same entries outright (loss channel
    ///    closed by per-entry verified pruning).
    ///
    /// New per-shard flow (under the shard's WAL mutex):
    /// - skip entirely if the shard is pinned by an unpersisted delete;
    /// - decode the ACTIVE generation once and check every entry against
    ///   [`wal_entry_durable`](Self::wal_entry_durable);
    /// - if fully durable: write a checkpoint (safe values — kept for
    ///   data-dir compatibility with older binaries) and force-rotate so
    ///   the generation becomes prunable;
    /// - if it holds any unproven entry: force-rotate WITHOUT a
    ///   checkpoint (freezes the generation; per-pair re-verification
    ///   reclaims it on a later tick once everything in it flushed);
    /// - the rotated generation's verdict (durable / unproven pairs /
    ///   undecodable) is recorded in `wal_prune_cache` so no frozen file
    ///   is ever decoded twice — later ticks only re-check the cached
    ///   unproven pairs against the version map (see the cache's doc
    ///   comment for the O(retained WAL bytes)/tick problem this solves);
    /// - prune every rotated generation whose verdict has drained to
    ///   Durable.
    ///
    /// The caller must persist the snapshot (`save_snapshot`) BEFORE this
    /// runs so every segment the proofs point at is registered on disk.
    fn wal_maintain_all_verified(&self, durable_max_seq: SeqNo) -> Result<()> {
        #[cfg(test)]
        if self.fail_next_wal_maintenance.swap(false, Ordering::AcqRel) {
            return Err(StorageError::Io(std::io::Error::other(
                "injected post-publication WAL maintenance failure",
            )));
        }
        // Passes on one store run one at a time: the frozen-generation work
        // below runs without the shard mutex, and two passes must not
        // decode, checkpoint or delete the same generation concurrently.
        let _pass = self
            .wal_maintenance_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.sweep_pending_deletes();
        for (ws_idx, ws) in self.wal_shards.iter().enumerate() {
            let mut phases = WalMaintenancePhases::new(ws_idx);
            // Create the next generation's file before taking the mutex: its
            // header fsync is a journal-commit wait like any other.
            let (dir, active, has_frames) = {
                let wal = ws.lock().unwrap();
                (
                    wal.dir().to_path_buf(),
                    wal.active_generation(),
                    wal.has_frames(),
                )
            };
            let mut prepared = if has_frames {
                Some(crate::wal::PreparedGeneration::create(&dir, active + 1)?)
            } else {
                None
            };
            phases.mark("prepare");
            let mut attempts = 0u32;
            let (frozen, active_after, keep_floor) = loop {
                let locked = std::time::Instant::now();
                let mut wal = ws.lock().unwrap();
                phases.lock_wait(locked);
                if self.wal_shard_pinned_by_pending_delete(ws_idx) {
                    debug!(
                        shard = ws_idx,
                        "WAL maintenance skipped: shard pinned by unpersisted delete"
                    );
                    break (None, None, 0);
                }
                let rotation = match prepared.take() {
                    Some(next) => wal.rotate_detached(next)?,
                    None if wal.has_frames() => crate::wal::DetachedRotation::Stale,
                    None => crate::wal::DetachedRotation::Empty,
                };
                let floor = wal.min_retained_generations();
                match rotation {
                    crate::wal::DetachedRotation::Rotated(frozen) => {
                        let active = wal.active_generation();
                        drop(wal);
                        phases.held(locked);
                        break (Some(frozen), Some(active), floor);
                    }
                    crate::wal::DetachedRotation::Empty => {
                        let active = wal.active_generation();
                        drop(wal);
                        phases.held(locked);
                        break (None, Some(active), floor);
                    }
                    crate::wal::DetachedRotation::Stale => {
                        // An append rotated this shard by size (or wrote its
                        // first frame) after the file was prepared. Prepare
                        // for the generation that is active now.
                        let active = wal.active_generation();
                        drop(wal);
                        phases.held(locked);
                        attempts += 1;
                        if attempts > 3 {
                            debug!(
                                shard = ws_idx,
                                "WAL rotation deferred to the next maintenance pass"
                            );
                            break (None, Some(active), floor);
                        }
                        prepared = Some(crate::wal::PreparedGeneration::create(&dir, active + 1)?);
                    }
                }
            };
            let Some(active_after) = active_after else {
                continue;
            };
            phases.mark("rotate");
            if let Some(frozen) = frozen {
                #[cfg(test)]
                {
                    // Bound first: an `if let` scrutinee would keep the
                    // mutex guard alive across the waits.
                    let pause = self.frozen_work_pause.lock().unwrap().clone();
                    if let Some(pause) = pause {
                        pause.wait();
                        pause.wait();
                    }
                }
                // Durable before its checkpoint says anything about it.
                frozen.sync()?;
                phases.mark("fsync");
                let (entries, clean) =
                    crate::wal::read_generation_entries_in(&dir, frozen.generation);
                let unproven = self.collect_unproven(&entries);
                phases.mark("decode");
                if clean && unproven.is_empty() && !entries.is_empty() {
                    crate::wal::write_frozen_checkpoint(
                        &dir,
                        frozen.generation,
                        frozen.offset,
                        durable_max_seq,
                    )?;
                }
                phases.mark("checkpoint");
                let verdict = if !clean {
                    WalGenVerdict::Undecodable
                } else if unproven.is_empty() {
                    WalGenVerdict::Durable
                } else {
                    WalGenVerdict::Unproven(unproven)
                };
                self.wal_prune_cache
                    .lock()
                    .unwrap()
                    .insert((ws_idx, frozen.generation), verdict);
            }
            // Every generation below `active_after` is frozen: appends only
            // ever go to the active generation, and it only moves forward.
            let rotated = crate::wal::generations_before(&dir, active_after)?;
            self.prune_frozen_generations(ws_idx, &dir, rotated, keep_floor)?;
            phases.mark("prune");
            phases.report();
        }
        Ok(())
    }

    /// Prune pass over a shard's frozen generations, cache-first.
    ///
    /// #320 — the WAL-consumer retention floor is applied HERE, not only in
    /// `WalWriter::prune_verified`, which has no production caller: this
    /// loop is the prune the engine actually runs. `rotated` is sorted
    /// ascending, so the newest are the tail and the prunable prefix is
    /// `len - keep` — the same "enforce it inside the deletion pass" shape
    /// as Lucene's `KeepLastNCommitsDeletionPolicy.onCommit`
    /// (lucene/core/src/java/org/apache/lucene/index/KeepLastNCommitsDeletionPolicy.java:51-58,
    /// Apache-2.0). Adapted, not copied. At the default floor of 0 nothing
    /// is held back.
    fn prune_frozen_generations(
        &self,
        ws_idx: usize,
        dir: &std::path::Path,
        rotated: Vec<u64>,
        min_retained: u64,
    ) -> Result<()> {
        let keep = (min_retained as usize).min(rotated.len());
        let prunable_prefix = rotated.len() - keep;
        for (pos, gen) in rotated.into_iter().enumerate() {
            if pos >= prunable_prefix {
                debug!(
                    gen,
                    shard = ws_idx,
                    keep,
                    "WAL generation retained: consumer retention floor"
                );
                continue;
            }
            let mut cache = self.wal_prune_cache.lock().unwrap();
            let verdict = cache.entry((ws_idx, gen)).or_insert_with(|| {
                // Cache miss: a generation rotated by the size-based append
                // path, or retained across a restart.  Decode it once.
                let (gen_entries, gen_clean) = crate::wal::read_generation_entries_in(dir, gen);
                if !gen_clean {
                    WalGenVerdict::Undecodable
                } else {
                    let pairs = self.collect_unproven(&gen_entries);
                    if pairs.is_empty() {
                        WalGenVerdict::Durable
                    } else {
                        WalGenVerdict::Unproven(pairs)
                    }
                }
            });
            let prunable = match verdict {
                WalGenVerdict::Durable => true,
                WalGenVerdict::Undecodable => {
                    debug!(gen, shard = ws_idx, "WAL generation retained: undecodable");
                    false
                }
                WalGenVerdict::Unproven(pairs) => {
                    pairs.retain(|(is_delete, doc_id, seq)| {
                        !self.wal_pair_durable(*is_delete, doc_id, *seq)
                    });
                    if pairs.is_empty() {
                        *verdict = WalGenVerdict::Durable;
                        true
                    } else {
                        debug!(
                            gen,
                            shard = ws_idx,
                            unproven = pairs.len(),
                            "WAL generation retained: acked-but-unflushed entries"
                        );
                        false
                    }
                }
            };
            if prunable {
                crate::wal::delete_generation_in(dir, gen)?;
                cache.remove(&(ws_idx, gen));
            }
        }
        Ok(())
    }
}

/// Per-shard timing of one WAL maintenance pass (#3324). Appends to the
/// shard wait only while the pass holds the shard's WAL mutex (`held_ms`);
/// the other phases run without it.
struct WalMaintenancePhases {
    shard: usize,
    started: std::time::Instant,
    last: std::time::Instant,
    lock_wait: std::time::Duration,
    held: std::time::Duration,
    phases: Vec<(&'static str, u64)>,
}

impl WalMaintenancePhases {
    fn new(shard: usize) -> Self {
        let now = std::time::Instant::now();
        Self {
            shard,
            started: now,
            last: now,
            lock_wait: std::time::Duration::ZERO,
            held: std::time::Duration::ZERO,
            phases: Vec::new(),
        }
    }

    fn mark(&mut self, phase: &'static str) {
        let now = std::time::Instant::now();
        self.phases
            .push((phase, now.duration_since(self.last).as_millis() as u64));
        self.last = now;
    }

    /// The mutex was asked for at `asked` and is held from now.
    fn lock_wait(&mut self, asked: std::time::Instant) {
        self.lock_wait += asked.elapsed();
    }

    /// The mutex, asked for at `asked`, was released just now.
    fn held(&mut self, asked: std::time::Instant) {
        self.held += asked.elapsed();
    }

    fn report(&self) {
        let held = self.held.saturating_sub(self.lock_wait);
        let total = self.started.elapsed();
        if crate::stall_trace::is_slow(held) || crate::stall_trace::is_slow(total) {
            warn!(
                shard = self.shard,
                lock_wait_ms = self.lock_wait.as_millis() as u64,
                held_ms = held.as_millis() as u64,
                total_ms = total.as_millis() as u64,
                phases_ms = ?self.phases,
                "WAL maintenance slow; appends to this shard waited only for held_ms"
            );
        }
    }
}

impl IndexStore {
    /// Collect the `(is_delete, doc_id, seq)` pairs of every entry NOT yet
    /// provable durable (mapping updates are always durable and never
    /// collected).
    fn collect_unproven(&self, entries: &[crate::wal::ReplayEntry]) -> Vec<(bool, String, SeqNo)> {
        entries
            .iter()
            .filter(|e| !self.wal_entry_durable(&e.entry, e.seq_no))
            .filter_map(|e| match &e.entry {
                WalEntry::Index { doc_id, .. } => Some((false, doc_id.clone(), e.seq_no)),
                WalEntry::Delete { doc_id } => Some((true, doc_id.clone(), e.seq_no)),
                WalEntry::UpdateMapping { .. } => None,
            })
            .collect()
    }

    /// Change the WAL-consumer retention floor on every shard of this store,
    /// **live**.
    ///
    /// #320. `IndexStoreConfig.wal_min_retained_generations` is read once, at
    /// open, from the boot config file — and `Engine.config` is an
    /// `Arc<Config>` that is never mutated, so without this a floor set
    /// through `PUT /_xerj/wal_tap` reached no writer at all: not the ones
    /// already open, and not the ones opened after a restart either. The knob
    /// exists to stop a target outage turning into data loss, so "acknowledged
    /// but inert" is the one failure mode it must not have.
    ///
    /// Live reconfiguration of an already-open writer is Lucene's
    /// `LiveIndexWriterConfig`
    /// (lucene/core/src/java/org/apache/lucene/index/LiveIndexWriterConfig.java:39-126,
    /// Apache-2.0): "Holds all the configuration used by IndexWriter with few
    /// setters for settings that can be changed on an IndexWriter instance
    /// 'live'." Everything else there is explicitly documented as "Only takes
    /// effect when IndexWriter is first created"
    /// (`IndexWriterConfig.setCodec`, :297-305). A setting is one or the
    /// other, and says which; it is never claimed live and implemented at
    /// create.
    pub fn set_wal_min_retained_generations(&self, n: u64) {
        for shard in &self.wal_shards {
            shard.lock().unwrap().set_min_retained_generations(n);
        }
    }

    /// The retention floor in force on each WAL shard, in shard order.
    ///
    /// Instrumentation for the property that
    /// [`set_wal_min_retained_generations`](Self::set_wal_min_retained_generations)
    /// exists to provide: it must be assertable that a runtime change reached
    /// every writer, not just the first.
    pub fn wal_min_retained_generations(&self) -> Vec<u64> {
        self.wal_shards
            .iter()
            .map(|s| s.lock().unwrap().min_retained_generations())
            .collect()
    }

    /// Number of WAL shards this store opened — the routing modulus for both
    /// the WAL and the storage memtable.
    pub fn wal_shard_count(&self) -> usize {
        self.wal_shards.len()
    }

    /// How many of this store's WAL shards currently hold an open file
    /// descriptor and a `WAL_BUF_CAP` userspace write buffer (#873).
    ///
    /// Instrumentation for the property the laziness exists to provide, so it
    /// can be asserted rather than argued: a store that has not been written
    /// to since its last flush must report `0`, whatever its shard count.
    pub fn materialized_wal_shards(&self) -> usize {
        self.wal_shards
            .iter()
            .filter(|s| s.lock().unwrap().is_materialized())
            .count()
    }

    /// Unconditionally run verified WAL maintenance across all shards.
    /// Bypasses the `WAL_MAINTENANCE_INTERVAL_MS` gate that
    /// `finalize_flush_with_publisher` uses on the hot flush path.
    /// Called by `Index::flush()` (the final drain / user-triggered
    /// `_flush`) so disk cleanup happens immediately — matches ES's
    /// `_flush`-time translog rollover semantics.
    ///
    /// RC4 W1 #8 — signature change: the old `max_seq: SeqNo` parameter
    /// is gone.  `Index::flush` passed `current_seq_no() - 1`, which
    /// covered every acked-but-unflushed doc in existence and was the
    /// direct trigger of the 50/50 kill-9 loss repro.  The durable
    /// watermark is now computed internally from the persisted snapshot
    /// (max seq actually resident in flushed segments).
    pub fn force_wal_maintenance(&self) -> Result<()> {
        // RC4 W2 #14 — see the gated call site: segment-persist acked
        // deletes so their WAL pins can be released by the prune below.
        // #965 — object-store mode defers on publication failure for the
        // same reason the gated path does: a prune ahead of the bucket
        // catalog would resurrect the deletes on a fresh node.
        if let Err(e) = self.persist_pending_tombstones() {
            if self.is_object_store_mode() {
                warn!(error = %e,
                    "tombstone bucket publication failed — forced WAL maintenance aborted");
                return Err(e);
            }
            warn!(error = %e, "tombstone persistence failed — deletes stay WAL-pinned");
        }
        // P2.3 — persist the (possibly debounced) snapshot before pruning
        // so an explicit `_flush` / clean shutdown always leaves the
        // on-disk snapshot covering every segment whose WAL is about to
        // be dropped.  Mirrors the coupling in the gated flush path.
        self.save_snapshot()?;
        let durable_max = self.snapshot.load().max_seq_no;
        self.wal_maintain_all_verified(durable_max)?;
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        self.last_wal_maintenance_ms
            .store(now_ms, Ordering::Release);
        Ok(())
    }

    /// Acquire WAL shard 0 mutex for legacy single-WAL callers.
    pub fn wal_lock(&self) -> std::sync::MutexGuard<'_, WalWriter> {
        self.wal_shards[0].lock().unwrap()
    }

    /// Open a reader for a specific segment by ID.
    ///
    /// When [`StorageMode::ObjectStore`] is active the read-through cache is
    /// consulted first.  If the segment is not cached locally it is fetched from
    /// the backend and written to the cache before the reader is opened.
    pub fn open_segment(&self, segment_id: &str) -> Result<SegmentReader> {
        // Delegate to the cached Arc path then clone the inner reader.
        // `SegmentReader` doesn't impl Clone directly, so callers that
        // already use `open_segment_arc` avoid this clone path.
        let arc = self.open_segment_arc(segment_id)?;
        // Re-open from the same mmap that the cached reader holds —
        // zero disk I/O, only a few field copies.
        crate::segment::SegmentReader::from_mmap_arc(Arc::clone(arc.mmap_arc()))
    }

    /// Walk every segment in the current snapshot and re-validate
    /// every section's stored CRC32C. Returns a structured report
    /// with per-segment + per-section status. Use this from the
    /// `_admin/segments/fsck` endpoint or a scheduled job.
    ///
    /// Whole-file CRC is already validated at `from_mmap` (open
    /// time); per-section CRC is normally skipped on the read hot
    /// path for perf (see segment.rs::section docs). This method
    /// goes back over every section and proves the bytes haven't
    /// changed since the segment was written.
    pub fn fsck_segments(&self) -> FsckReport {
        let snap = self.snapshot.load();
        let mut segs = Vec::with_capacity(snap.segments.len());
        let mut total_sections = 0usize;
        let mut bad_sections = 0usize;
        for meta in snap.segments.iter() {
            let reader = match self.open_segment_arc(meta.id.as_str()) {
                Ok(r) => r,
                Err(e) => {
                    segs.push(FsckSegmentReport {
                        segment_id: meta.id.to_string(),
                        sections: Vec::new(),
                        open_error: Some(e.to_string()),
                    });
                    continue;
                }
            };
            let mut section_results = Vec::new();
            for kind in reader.section_types() {
                total_sections += 1;
                let result = reader.section_checked(kind);
                let ok = result.is_ok();
                if !ok {
                    bad_sections += 1;
                }
                section_results.push(FsckSectionReport {
                    kind: format!("{kind:?}"),
                    ok,
                    error: result.err().map(|e| e.to_string()),
                });
            }
            segs.push(FsckSegmentReport {
                segment_id: meta.id.to_string(),
                sections: section_results,
                open_error: None,
            });
        }
        FsckReport {
            segments: segs,
            total_segments_checked: snap.segments.len(),
            total_sections_checked: total_sections,
            corrupt_sections: bad_sections,
        }
    }

    /// M5.20 — cached-by-segment-id SegmentReader accessor.
    ///
    /// Callers that can use `Arc<SegmentReader>` directly (e.g. the
    /// query path) should prefer this over `open_segment` — a cache
    /// hit is a DashMap lookup + Arc::clone, no mmap syscall and
    /// no CRC work.
    pub fn open_segment_arc(&self, segment_id: &str) -> Result<Arc<crate::segment::SegmentReader>> {
        if let Some(entry) = self.seg_reader_cache.get(segment_id) {
            return Ok(Arc::clone(entry.value()));
        }
        let snap = self.snapshot.load();
        // Merge-race fix (2026-07): a miss against the CURRENT snapshot no
        // longer means "gone".  The caller may hold a `SnapshotReadGuard`
        // on an OLDER snapshot whose segment was merged away after the
        // caller loaded it — its files are then still on disk (retire
        // defers deletion until the last read lease drops), just no longer
        // registered.  Fall back to the id-derived filename (`{id}.seg` —
        // the invariant name set by SegmentWriter) so an in-flight scan
        // stays consistent with ITS snapshot instead of silently skipping
        // the segment (the merge-race undercount bug).  For a genuinely
        // unknown id the open below fails and the error propagates.
        // RC4 W2 #15 — no `exists()` pre-check on the fallback path.  The
        // old `exists()`-then-open was a TOCTOU: a retire sweep unlinking
        // the file between the two calls turned a benign "segment gone"
        // into a raw io::Error surfacing as a 500 (the mixed-RUW
        // `store_exception` file race), while an `exists() == false` for
        // a file mid-rename produced a spurious SegmentNotFound.  The
        // open itself is now the single authority: a NotFound from it is
        // mapped to `SegmentNotFound` below.
        let seg_path: String = match snap.segments.iter().find(|s| s.id == segment_id) {
            Some(m) => m.seg_path.clone(),
            None => format!("{segment_id}.seg"),
        };
        drop(snap);

        let local_path = self.data_dir.join("segments").join(&seg_path);

        // #965 — object-store mode: the bundle is the durable copy and the
        // family materializes into `data_dir/segments` (the same directory,
        // the same names, the same `.complete`-validated recovery evidence
        // as a post-flush family — byte-identical by construction, because
        // the packer synthesizes the manifest the flush path wrote). Local
        // family present → open it. Absent (a fresh node, or an evicted
        // one) → fetch the bundle, verify EVERY per-file CRC, unpack, then
        // open. The old path here fetched a lone `.seg` by an object key no
        // writer ever produced (pre-#965 flush uploaded only the `.seg`,
        // under this very key, with no `.sidx`/side-cars beside it) and
        // wrote it to `cache_dir` — a reader family that could not answer a
        // query. `cache_dir` is dormant/reserved (see `StorageMode`).
        let reader = if self.is_object_store_mode() {
            match crate::segment::SegmentReader::open(&local_path) {
                Ok(r) => r,
                Err(StorageError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                    self.fetch_and_hydrate_segment(segment_id)
                        .map_err(|error| {
                            match error {
                                // Preserve the typed contract (RC4 W2 #15): a
                                // genuinely retired/unknown segment is
                                // SegmentNotFound, not an internal error — the
                                // merge-race fallback path above relies on it.
                                StorageError::Backend(reason)
                                    if reason.starts_with("bundle object not found") =>
                                {
                                    StorageError::SegmentNotFound(segment_id.to_owned())
                                }
                                other => other,
                            }
                        })?;
                    crate::segment::SegmentReader::open(&local_path)?
                }
                Err(e) => return Err(e),
            }
        } else {
            match crate::segment::SegmentReader::open(local_path) {
                Ok(r) => r,
                // Typed not-found (RC4 W2 #15): the file was already
                // retired/unlinked — callers treat SegmentNotFound as
                // "skip / stale snapshot", not as an internal error.
                Err(StorageError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Err(StorageError::SegmentNotFound(segment_id.to_owned()));
                }
                Err(e) => return Err(e),
            }
        };
        let arc = Arc::new(reader);
        self.seg_reader_cache
            .insert(segment_id.to_string(), Arc::clone(&arc));
        Ok(arc)
    }

    /// Evict a cached SegmentReader (called by `apply_merge` so
    /// replaced segments are removed immediately and their mmap
    /// pages can be reclaimed).
    pub fn evict_segment_reader_cache(&self, segment_id: &str) {
        self.seg_reader_cache.remove(segment_id);
    }

    // ── Snapshot persistence ──────────────────────────────────────────────────

    fn snapshot_path(data_dir: &Path) -> PathBuf {
        data_dir.join("snapshot.json")
    }

    fn save_snapshot(&self) -> Result<()> {
        // #3351 Option 2 — serialize snapshot persistence across load → write →
        // sync → rename → fsync_dir so concurrent flush and merge saves are
        // strictly monotonic and can never regress `snapshot.json` back to
        // retired inputs.
        let _save_guard = self
            .snapshot_save_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        #[cfg(any(test, feature = "test-hooks"))]
        {
            let hook = self
                .snapshot_save_hook
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(hook) = hook {
                hook();
            }
        }
        #[cfg(any(test, feature = "test-hooks"))]
        if self.fail_next_snapshot_save.swap(false, Ordering::AcqRel) {
            return Err(StorageError::Io(std::io::Error::other(
                "injected post-publication snapshot save failure",
            )));
        }
        #[cfg(any(test, feature = "test-hooks"))]
        {
            let remaining = self.fail_snapshot_save_after.load(Ordering::Acquire);
            if remaining != usize::MAX {
                if remaining == 0 {
                    let failures = self
                        .snapshot_save_failures_remaining
                        .fetch_sub(1, Ordering::AcqRel);
                    if failures > 0 {
                        if failures == 1 {
                            self.fail_snapshot_save_after
                                .store(usize::MAX, Ordering::Release);
                            self.snapshot_save_failures_remaining
                                .store(1, Ordering::Release);
                        }
                        return Err(StorageError::Io(std::io::Error::other(
                            "injected delayed snapshot save failure",
                        )));
                    }
                }
                self.fail_snapshot_save_after
                    .store(remaining - 1, Ordering::Release);
            }
        }
        let snap = self.snapshot.load();
        // P2.3 — `to_vec` (compact) not `to_vec_pretty`: the snapshot is a
        // machine-read manifest (loaded via `from_slice`), never
        // human-edited, and pretty-printing an O(total-segments) list
        // wastes serialize CPU + disk bytes on the flush path.
        let bytes = serde_json::to_vec(&**snap)?;
        let path = Self::snapshot_path(&self.data_dir);
        // Unique tmp filename per caller.  Concurrent shard flushes both
        // call `save_snapshot` from `finalize_flush_with_publisher`; pre-
        // fix we used `snapshot.tmp` for everyone and two racing writers
        // would clobber each other's tmp, leaving one of the `rename`
        // calls to fail with ENOENT.  That aborted the whole shard flush
        // — the shard's docs stayed in memtable until the next tick.
        // Uuid v4 + thread id makes collision essentially impossible.
        let nonce = format!(
            "{}-{:?}",
            Uuid::new_v4().simple(),
            std::thread::current().id(),
        );
        let tmp = path.with_extension(format!("tmp.{nonce}"));
        // RC4 W1 #10 — the snapshot is the manifest that makes flushed
        // segments discoverable on restart, and WAL maintenance prunes the
        // covered entries immediately after this returns.  Both the file
        // bytes and the rename must therefore be durable BEFORE the prune
        // barrier: write + fsync the tmp, rename, fsync the directory.
        // Pre-fix (`fs::write` + `rename`, no fsync anywhere) a power loss
        // within the writeback window could leave an old/absent
        // snapshot.json next to an already-pruned WAL — flushed segments
        // then got GC'd as orphans on reopen (acked-data loss).
        {
            use std::io::Write as _;
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(&bytes)?;
            f.sync_all()?;
        }
        // Atomic rename onto the real path.  Last writer wins on the
        // final snapshot contents, but that's fine: each caller sees
        // the same `self.snapshot.load()` atomically-swapped payload
        // (arc_swap), so there is no content-level race — only the
        // filesystem tmp name was the contention source.
        std::fs::rename(&tmp, &path)?;
        xerj_common::fsio::fsync_dir(&self.data_dir)?;
        Ok(())
    }

    /// Load the persisted segment manifest (`snapshot.json`).
    ///
    /// Return contract (RC4 W3 #10):
    /// - `Ok(None)` — the manifest is genuinely ABSENT (a fresh index that
    ///   has never flushed). The caller starts from an empty snapshot; the
    ///   WAL replay that follows reconstructs any un-flushed docs.
    /// - `Ok(Some(snap))` — the manifest is present and parsed.
    /// - `Err(IncompatibleDataDir)` — the manifest is PRESENT but could not
    ///   be parsed. This is refused LOUDLY instead of being silently mapped
    ///   to an empty snapshot. Pre-fix, `open()` did
    ///   `load_snapshot(..).unwrap_or_else(|_| IndexSnapshot::empty())`, so a
    ///   single unreadable byte in `snapshot.json` made every `.seg` on disk
    ///   an orphan — which `cleanup_orphaned_segment_files` then DELETED:
    ///   total, silent data loss on one bad read. Refusing keeps the data on
    ///   disk for an operator to recover.
    fn load_snapshot(data_dir: &Path) -> Result<Option<IndexSnapshot>> {
        let path = Self::snapshot_path(data_dir);
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        match serde_json::from_slice::<IndexSnapshot>(&bytes) {
            Ok(snap) => Ok(Some(snap)),
            Err(e) => Err(StorageError::IncompatibleDataDir(format!(
                "index manifest {} is present but could not be parsed ({e}). \
                 Refusing to open: treating it as empty would orphan and then \
                 delete every segment on disk. Restore snapshot.json from a \
                 backup, or from an interrupted-write `.tmp.*` sibling in the \
                 same directory.",
                path.display()
            ))),
        }
    }

    // ── Object-store boot & publication (issue #965) ─────────────────────────

    /// Durable local write of `snapshot.json` outside a store instance.
    ///
    /// Same discipline as `save_snapshot` (unique tmp + fsync + rename +
    /// dir fsync); used by the boot path, where the store does not exist yet.
    fn persist_snapshot_file(data_dir: &Path, snap: &IndexSnapshot) -> Result<()> {
        let bytes = serde_json::to_vec(snap)?;
        let path = Self::snapshot_path(data_dir);
        let nonce = format!(
            "{}-{:?}",
            Uuid::new_v4().simple(),
            std::thread::current().id(),
        );
        let tmp = path.with_extension(format!("tmp.{nonce}"));
        {
            use std::io::Write as _;
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(&bytes)?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, &path)?;
        xerj_common::fsio::fsync_dir(data_dir)?;
        Ok(())
    }

    /// Object-store-mode boot: catalogue selection, one-time adoption
    /// backfill, and family hydration. Runs BEFORE `rebuild_version_map_from_segments`
    /// (it reads `.ids`) and before either local GC pass. Returns the
    /// selected snapshot and the set of segment ids known to have durable
    /// bundles in the bucket.
    ///
    /// Selection rules (single-writer contract):
    /// - bucket catalog present + local present → the higher GENERATION wins
    ///   (ties go to the bucket, the durable copy);
    /// - bucket absent + local snapshot has segments → ONE-TIME ADOPTION
    ///   BACKFILL: upload a bundle per snapshot-listed local family, then
    ///   publish the catalogue. Local files are NOT removed — the node keeps
    ///   operating from `data_dir/segments`; the bucket is now the durable
    ///   copy. Segments absent from the snapshot stay under today's local
    ///   orphan rules and are never uploaded;
    /// - both absent → empty (fresh index).
    ///
    /// A present-but-unparseable bucket catalogue refuses the open — the
    /// same rule `load_snapshot` applies locally, for the same reason.
    ///
    /// Writer fencing (conditional catalogue PUT):
    /// - a data directory that holds [`OBJECT_STORE_FENCE_FILE`] lost a
    ///   catalogue compare-and-swap earlier and refuses to open;
    /// - when the LOCAL snapshot would win but the bucket catalogue is not
    ///   the version this directory last read or published (its
    ///   [`OBJECT_STORE_BASE_FILE`]), another writer has published since,
    ///   and adopting the local view would overwrite that writer's
    ///   catalogue. The open is refused.
    fn object_store_boot(
        data_dir: &Path,
        backend: &std::sync::Arc<dyn StorageBackend>,
    ) -> Result<(
        IndexSnapshot,
        std::collections::HashSet<SegmentId>,
        CatalogVersion,
    )> {
        clear_bundle_tmp_dir(data_dir);
        let fence_path = data_dir.join(OBJECT_STORE_FENCE_FILE);
        if fence_path.exists() {
            let detail = std::fs::read_to_string(&fence_path).unwrap_or_default();
            return Err(StorageError::CatalogConflict(format!(
                "{} exists: this node lost a catalogue compare-and-swap to another \
                 writer of the same index ({}). Refusing to open, because adopting this \
                 directory's view would overwrite the other writer's catalogue. To \
                 serve the bucket's current view, stop the node, move the index \
                 directory {} aside, recreate it with only an empty wal/ directory \
                 inside, and restart: the index hydrates from the bucket (writes this \
                 node accepted after the conflict stay in the moved directory). Run \
                 one writer per index (docs/OBJECT_STORAGE.md).",
                fence_path.display(),
                detail.trim(),
                data_dir.display()
            )));
        }
        let sequential = backend.uses_sequential_catalog();
        let conditional = backend.supports_conditional_write();
        let local = Self::load_snapshot(data_dir)?;
        let hint_seq = Self::load_object_store_base(data_dir).map(|b| b.catalog_seq);
        let auth_cat = block_on_backend({
            let backend = std::sync::Arc::clone(backend);
            async move { fetch_authoritative_catalog_hinted(&*backend, hint_seq).await }
        })?;
        let (bucket, bucket_etag, bucket_seq, bucket_digest) = match auth_cat {
            Some(c) => (Some(c.snapshot), c.etag, c.catalog_seq, Some(c.digest)),
            None => (None, None, None, None),
        };
        let listed = block_on_backend({
            let backend = std::sync::Arc::clone(backend);
            async move { backend.list("segments/").await }
        })?;
        let mut durable: std::collections::HashSet<SegmentId> = listed
            .iter()
            .filter_map(|key| {
                key.strip_prefix("segments/")?
                    .strip_suffix(".bundle")
                    .map(str::to_owned)
            })
            .collect();

        let segments_dir = data_dir.join("segments");
        std::fs::create_dir_all(&segments_dir)?;

        let (selected, selected_from_local) = match (&local, &bucket) {
            (Some(local_snap), Some(bucket_snap)) => {
                if local_snap.generation > bucket_snap.generation {
                    (local_snap.clone(), true)
                } else {
                    (bucket_snap.clone(), false)
                }
            }
            (Some(local_snap), None) => (local_snap.clone(), true),
            (None, Some(bucket_snap)) => (bucket_snap.clone(), false),
            (None, None) => (IndexSnapshot::empty(), false),
        };
        // The local view wins only when the bucket is still at the version
        // this directory last saw: then the gap is this node's own deferred
        // publish. A different bucket version means another writer
        // published in between. A directory written by a binary that
        // predates the base file has nothing to compare and keeps the old
        // behaviour.
        if selected_from_local && sequential {
            if let (Some(bucket_snap), Some(b_seq)) = (&bucket, bucket_seq) {
                if let Some(base) = Self::load_object_store_base(data_dir) {
                    let own_unconfirmed = bucket_digest
                        .as_ref()
                        .is_some_and(|digest| base.pending.contains(digest));
                    if own_unconfirmed && base.catalog_seq != b_seq {
                        tracing::info!(
                            bucket_generation = bucket_snap.generation,
                            bucket_seq = b_seq,
                            "bucket sequential catalog is this directory's own earlier publish \
                             whose response was lost; adopting the newer local snapshot"
                        );
                        if let Err(error) = Self::persist_object_store_base_seq(
                            data_dir,
                            b_seq,
                            bucket_snap.generation,
                        ) {
                            warn!(
                                %error,
                                "could not record the accepted bucket sequential catalog in \
                                 the base file"
                            );
                        }
                    }
                    if base.catalog_seq != b_seq && !own_unconfirmed {
                        return Err(StorageError::CatalogConflict(format!(
                            "the local snapshot (generation {}) is ahead of the bucket \
                             catalogue (generation {}, seq {}), but the bucket catalogue is not \
                             the version this directory last published (last seen seq {}, \
                             generation {}): another writer has published this index since. \
                             Refusing to open, because adopting the local view would overwrite \
                             that writer's catalogue. To serve the bucket's current view, move \
                             the index directory {} aside, recreate it with only an empty wal/ \
                             directory inside, and restart; it hydrates from the bucket. Run \
                             one writer per index (docs/OBJECT_STORAGE.md).",
                            selected.generation,
                            bucket_snap.generation,
                            b_seq,
                            base.catalog_seq,
                            base.generation,
                            data_dir.display()
                        )));
                    }
                }
            }
        } else if selected_from_local && conditional {
            if let (Some(bucket_snap), Some(bucket_tag)) = (&bucket, &bucket_etag) {
                if let Some(base) = Self::load_object_store_base(data_dir) {
                    // The bucket holding one of this directory's own
                    // unconfirmed publishes (the PUT errored but landed) is
                    // still this node's view, not another writer's.
                    let own_unconfirmed = bucket_digest
                        .as_ref()
                        .is_some_and(|digest| base.pending.contains(digest));
                    if own_unconfirmed && &base.etag != bucket_tag {
                        tracing::info!(
                            bucket_generation = bucket_snap.generation,
                            "bucket catalogue is this directory's own earlier publish whose \
                             response was lost; adopting the newer local snapshot"
                        );
                        if let Err(error) = Self::persist_object_store_base(
                            data_dir,
                            bucket_tag,
                            bucket_snap.generation,
                        ) {
                            warn!(
                                %error,
                                "could not record the accepted bucket catalogue version in \
                                 the base file"
                            );
                        }
                    }
                    if &base.etag != bucket_tag && !own_unconfirmed {
                        return Err(StorageError::CatalogConflict(format!(
                            "the local snapshot (generation {}) is ahead of the bucket \
                             catalogue (generation {}), but the bucket catalogue is not the \
                             version this directory last published (last seen generation \
                             {}): another writer has published this index since. Refusing \
                             to open, because adopting the local view would overwrite that \
                             writer's catalogue. To serve the bucket's current view, move \
                             the index directory {} aside, recreate it with only an empty \
                             wal/ directory inside, and restart; it hydrates from the \
                             bucket. Run one writer per index (docs/OBJECT_STORAGE.md).",
                            selected.generation,
                            bucket_snap.generation,
                            base.generation,
                            data_dir.display()
                        )));
                    }
                }
            }
        }
        if selected_from_local && !selected.segments.is_empty() {
            tracing::info!(
                generation = selected.generation,
                segments = selected.segments.len(),
                "object-store boot selected the newer LOCAL snapshot; adopting it into the bucket"
            );
        }

        if bucket.is_some()
            && local.as_ref().map(|snap| snap.generation) != Some(selected.generation)
        {
            Self::persist_snapshot_file(data_dir, &selected)?;
        }

        // Fail-Closed check BEFORE downloading anything: every missing local
        // segment must have a durable bundle in the bucket.
        let mut to_hydrate: Vec<SegmentMeta> = Vec::new();
        for meta in &selected.segments {
            let seg_local = segments_dir.join(&meta.seg_path);
            if seg_local.exists() {
                continue;
            }
            let key = segment_bundle_key(&meta.id);
            if !durable.contains(&meta.id) {
                return Err(StorageError::Backend(format!(
                    "bucket catalog references segment {} but no bundle {} exists in the \
                     bucket; refusing to open a view that would silently lose it",
                    meta.id, key
                )));
            }
            to_hydrate.push(meta.clone());
        }

        // Hydrate missing segment families via streaming download + streaming
        // unpack (bounded concurrency, constant peak RSS).
        if !to_hydrate.is_empty() {
            let data_dir_buf = data_dir.to_path_buf();
            let segments_dir_buf = segments_dir.clone();
            block_on_backend({
                let backend = std::sync::Arc::clone(backend);
                async move {
                    let sem =
                        std::sync::Arc::new(tokio::sync::Semaphore::new(BOOT_HYDRATE_CONCURRENCY));
                    let mut join_set: tokio::task::JoinSet<Result<String>> =
                        tokio::task::JoinSet::new();
                    for meta in to_hydrate {
                        let permit = sem.clone().acquire_owned().await.map_err(|_| {
                            StorageError::Backend("boot hydration semaphore closed".into())
                        })?;
                        let backend = std::sync::Arc::clone(&backend);
                        let data_dir = data_dir_buf.clone();
                        let seg_dir = segments_dir_buf.clone();
                        join_set.spawn(async move {
                            let _permit = permit;
                            let key = segment_bundle_key(&meta.id);
                            let tmp = bundle_tmp_file(&data_dir, "hydrate", &meta.id)?;
                            backend.read_to_file(&key, &tmp.0).await?;
                            let unpack_path = tmp.0.clone();
                            let seg_id = meta.id.clone();
                            let key_err = key.clone();
                            tokio::task::spawn_blocking(move || {
                                crate::bundle::unpack_from_file(&unpack_path, &seg_dir).map_err(
                                    |error| {
                                        StorageError::Backend(format!(
                                            "bundle {key_err} failed validation while hydrating \
                                             segment {seg_id}: {error}"
                                        ))
                                    },
                                )
                            })
                            .await
                            .map_err(|e| {
                                StorageError::Backend(format!("boot hydrate unpack task: {e}"))
                            })??;
                            drop(tmp);
                            Ok(meta.id)
                        });
                    }
                    while let Some(res) = join_set.join_next().await {
                        match res {
                            Ok(Ok(seg_id)) => {
                                tracing::info!(
                                    segment_id = %seg_id,
                                    "segment family hydrated from object store"
                                );
                            }
                            Ok(Err(e)) => {
                                join_set.abort_all();
                                return Err(e);
                            }
                            Err(e) => {
                                join_set.abort_all();
                                return Err(StorageError::Backend(format!(
                                    "boot hydration task failed: {e}"
                                )));
                            }
                        }
                    }
                    Ok(())
                }
            })?;
        }

        // Adoption / self-heal: stream-pack and upload bundles for catalogued
        // segments that are local but not yet durable in the bucket.
        for meta in &selected.segments {
            if durable.contains(&meta.id) {
                continue;
            }
            let tmp = bundle_tmp_file(data_dir, "pack", &meta.id)?;
            crate::bundle::pack_to_file(&segments_dir, meta, &tmp.0)?;
            let key = segment_bundle_key(&meta.id);
            let tmp_path = tmp.0.clone();
            block_on_backend({
                let backend = std::sync::Arc::clone(backend);
                async move { backend.write_from_file(&key, &tmp_path).await }
            })?;
            drop(tmp);
            durable.insert(meta.id.clone());
            tracing::info!(segment_id = %meta.id, "segment bundle uploaded (adoption backfill)");
        }

        // Determine initial catalogue version tracking state.
        let mut version = if sequential {
            CatalogVersion::Sequential {
                seq: bucket_seq.unwrap_or(0),
                writer_id: Uuid::new_v4().to_string(),
            }
        } else if !conditional {
            CatalogVersion::Unconditional
        } else {
            match &bucket_etag {
                Some(tag) => CatalogVersion::ETag(tag.clone()),
                None if bucket.is_none() => CatalogVersion::Absent,
                None => {
                    warn!(
                        "bucket catalogue has no entity tag; publishing without a \
                         compare-and-swap"
                    );
                    CatalogVersion::Unconditional
                }
            }
        };
        if !selected_from_local {
            if sequential {
                if let (Some(snap), Some(seq)) = (&bucket, bucket_seq) {
                    Self::persist_object_store_base_seq(data_dir, seq, snap.generation)?;
                }
            } else if let (Some(snap), Some(tag)) = (&bucket, &bucket_etag) {
                Self::persist_object_store_base(data_dir, tag, snap.generation)?;
            }
        }

        if bucket.is_none()
            && !selected.segments.is_empty()
            && selected.segments.iter().all(|m| durable.contains(&m.id))
        {
            let snap_bytes = serde_json::to_vec(&selected)?;
            if sequential {
                let writer_id = match &version {
                    CatalogVersion::Sequential { writer_id, .. } => writer_id.clone(),
                    _ => Uuid::new_v4().to_string(),
                };
                let target_seq = 1u64;
                let claimed_key = sequential_catalog_key(target_seq);
                let entry = SequentialCatalogEntry {
                    catalog_seq: target_seq,
                    parent_seq: 0,
                    writer_id: writer_id.clone(),
                    snapshot: selected.clone(),
                };
                let entry_bytes = serde_json::to_vec(&entry)?;
                let outcome = block_on_backend({
                    let backend = std::sync::Arc::clone(backend);
                    let claimed_key = claimed_key.clone();
                    let entry_bytes = entry_bytes.clone();
                    async move {
                        backend
                            .write_conditional(
                                &claimed_key,
                                &entry_bytes,
                                crate::backend::WriteCondition::IfAbsent,
                            )
                            .await
                    }
                })?;
                match outcome {
                    crate::backend::ConditionalWrite::Written(_) => {
                        let higher = block_on_backend({
                            let backend = std::sync::Arc::clone(backend);
                            let claimed_key = claimed_key.clone();
                            async move {
                                backend
                                    .list_after(SEQUENTIAL_CATALOG_PREFIX, &claimed_key, 1)
                                    .await
                            }
                        })?;
                        if !higher.is_empty() {
                            let _ = block_on_backend({
                                let backend = std::sync::Arc::clone(backend);
                                async move { backend.delete(&claimed_key).await }
                            });
                            return Err(StorageError::CatalogConflict(format!(
                                "another writer already published higher sequential catalog {} \
                                 while this node was adopting its local segments into the bucket. \
                                 Refusing to open. Run one writer per index \
                                 (docs/OBJECT_STORAGE.md).",
                                higher[0]
                            )));
                        }
                        Self::persist_object_store_base_seq(
                            data_dir,
                            target_seq,
                            selected.generation,
                        )?;
                        version = CatalogVersion::Sequential {
                            seq: target_seq,
                            writer_id,
                        };
                        if let Err(err) = block_on_backend({
                            let backend = std::sync::Arc::clone(backend);
                            async move { backend.write(crate::bundle::CATALOG_KEY, &snap_bytes).await }
                        }) {
                            warn!(
                                %err,
                                "best-effort snapshot.json mirror update failed after sequential adoption"
                            );
                        }
                    }
                    crate::backend::ConditionalWrite::PreconditionFailed => {
                        return Err(StorageError::CatalogConflict(
                            "another writer created this index's bucket catalogue while \
                             this node was adopting its local segments into the bucket. \
                             Refusing to open. Run one writer per index \
                             (docs/OBJECT_STORAGE.md)."
                                .into(),
                        ));
                    }
                }
            } else if conditional {
                let outcome = block_on_backend({
                    let backend = std::sync::Arc::clone(backend);
                    let bytes = snap_bytes.clone();
                    async move {
                        backend
                            .write_conditional(
                                crate::bundle::CATALOG_KEY,
                                &bytes,
                                crate::backend::WriteCondition::IfAbsent,
                            )
                            .await
                    }
                })?;
                match outcome {
                    crate::backend::ConditionalWrite::Written(tag) => {
                        let tag = match tag {
                            Some(tag) => Some(tag),
                            None => Self::catalog_etag(backend)?,
                        };
                        version = match tag {
                            Some(tag) => {
                                Self::persist_object_store_base(
                                    data_dir,
                                    &tag,
                                    selected.generation,
                                )?;
                                CatalogVersion::ETag(tag)
                            }
                            None => CatalogVersion::Unconditional,
                        };
                    }
                    crate::backend::ConditionalWrite::PreconditionFailed => {
                        return Err(StorageError::CatalogConflict(
                            "another writer created this index's bucket catalogue while \
                             this node was adopting its local segments into the bucket. \
                             Refusing to open. Run one writer per index \
                             (docs/OBJECT_STORAGE.md)."
                                .into(),
                        ));
                    }
                }
            } else {
                block_on_backend({
                    let backend = std::sync::Arc::clone(backend);
                    async move { backend.write(crate::bundle::CATALOG_KEY, &snap_bytes).await }
                })?;
            }
            tracing::info!("bucket catalog published (adoption)");
        }

        Ok((selected, durable, version))
    }

    /// The catalogue's current entity tag, via `HeadObject`. `None` when the
    /// backend reports none.
    fn catalog_etag(backend: &std::sync::Arc<dyn StorageBackend>) -> Result<Option<String>> {
        block_on_backend({
            let backend = std::sync::Arc::clone(backend);
            async move { backend.metadata(crate::bundle::CATALOG_KEY).await }
        })
        .map(|meta| meta.etag)
    }

    fn load_object_store_base(data_dir: &Path) -> Option<ObjectStoreBase> {
        let bytes = std::fs::read(data_dir.join(OBJECT_STORE_BASE_FILE)).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    /// Durable local record of the catalogue version this directory last
    /// read or published (tmp file, fsync, rename, fsync dir).
    fn persist_object_store_base(data_dir: &Path, etag: &str, generation: u64) -> Result<()> {
        Self::write_object_store_base(
            data_dir,
            &ObjectStoreBase {
                etag: etag.to_owned(),
                generation,
                catalog_seq: 0,
                pending: Vec::new(),
            },
        )
    }

    fn persist_object_store_base_seq(
        data_dir: &Path,
        catalog_seq: u64,
        generation: u64,
    ) -> Result<()> {
        Self::write_object_store_base(
            data_dir,
            &ObjectStoreBase {
                etag: String::new(),
                generation,
                catalog_seq,
                pending: Vec::new(),
            },
        )
    }

    fn write_object_store_base(data_dir: &Path, base: &ObjectStoreBase) -> Result<()> {
        Self::write_file_durably(data_dir, OBJECT_STORE_BASE_FILE, &serde_json::to_vec(base)?)
    }

    /// Write `data_dir/name` so that after a crash it is either the old
    /// file or the complete new one: tmp file, fsync, rename, fsync dir.
    /// The tmp file is removed when any step fails.
    fn write_file_durably(data_dir: &Path, name: &str, bytes: &[u8]) -> Result<()> {
        let path = data_dir.join(name);
        let tmp = path.with_extension(format!("tmp.{}", Uuid::new_v4().simple()));
        let written = (|| -> Result<()> {
            use std::io::Write as _;
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(bytes)?;
            f.sync_all()?;
            std::fs::rename(&tmp, &path)?;
            Ok(())
        })();
        if let Err(error) = written {
            let _ = std::fs::remove_file(&tmp);
            return Err(error);
        }
        xerj_common::fsio::fsync_dir(data_dir)?;
        Ok(())
    }

    /// True when this store publishes to an object-storage backend.
    pub fn is_object_store_mode(&self) -> bool {
        matches!(self.config.storage_mode, StorageMode::ObjectStore { .. })
    }

    fn backend(&self) -> Option<std::sync::Arc<dyn StorageBackend>> {
        match &self.config.storage_mode {
            StorageMode::ObjectStore { backend, .. } => Some(std::sync::Arc::clone(backend)),
            StorageMode::Local => None,
        }
    }

    /// Pack one segment family via streaming `.bundle_tmp/` file and upload it
    /// via [`StorageBackend::write_from_file`], then record the id as durable.
    fn upload_segment_bundle(&self, meta: &SegmentMeta) -> Result<()> {
        let Some(backend) = self.backend() else {
            return Ok(());
        };
        let _guard = self.object_publish_lock.lock().unwrap();
        self.ensure_writer_not_fenced()?;
        let tmp = bundle_tmp_file(&self.data_dir, "pack", &meta.id)?;
        crate::bundle::pack_to_file(&self.data_dir.join("segments"), meta, &tmp.0)?;
        let key = segment_bundle_key(&meta.id);
        let tmp_path = tmp.0.clone();
        block_on_backend({
            let backend = std::sync::Arc::clone(&backend);
            let key = key.clone();
            async move { backend.write_from_file(&key, &tmp_path).await }
        })?;
        drop(tmp);
        self.durable_bundles.lock().unwrap().insert(meta.id.clone());
        info!(segment_id = %meta.id, key = %key, "segment bundle uploaded");
        Ok(())
    }

    /// Upload bundles for every snapshot-referenced segment that lacks one.
    ///
    /// Caller holds `object_publish_lock`.
    fn ensure_bundles_for_snapshot_locked(&self) -> Result<()> {
        let Some(backend) = self.backend() else {
            return Ok(());
        };
        self.ensure_writer_not_fenced()?;
        let metas: Vec<SegmentMeta> = self
            .snapshot
            .load()
            .segments
            .iter()
            .filter(|meta| !self.durable_bundles.lock().unwrap().contains(&meta.id))
            .cloned()
            .collect();
        for meta in &metas {
            let tmp = bundle_tmp_file(&self.data_dir, "pack", &meta.id)?;
            crate::bundle::pack_to_file(&self.data_dir.join("segments"), meta, &tmp.0)?;
            let key = segment_bundle_key(&meta.id);
            let tmp_path = tmp.0.clone();
            let backend = std::sync::Arc::clone(&backend);
            block_on_backend(async move { backend.write_from_file(&key, &tmp_path).await })?;
            drop(tmp);
            self.durable_bundles.lock().unwrap().insert(meta.id.clone());
        }
        Ok(())
    }

    /// Boot-time / post-recovery backfill of local-only snapshot segments.
    fn backfill_missing_bundles(&self) -> Result<()> {
        if self.backend().is_none() {
            return Ok(());
        }
        let _guard = self.object_publish_lock.lock().unwrap();
        self.ensure_bundles_for_snapshot_locked()
    }

    /// Publish the bucket catalogue: the serialized current `IndexSnapshot`.
    ///
    /// Durability order (issue #965): a segment bundle is durable in the
    /// bucket BEFORE any catalogue that references it. Under the v1
    /// single-writer contract the one mutable key is sufficient — the backend
    /// `write` is whole-object atomic and the generation guards staleness.
    /// The designated multi-writer evolution (immutable gen-N catalogues plus
    /// a CURRENT pointer) is recorded in docs/OBJECT_STORAGE.md, not shipped.
    fn publish_catalog_to_backend(&self) -> Result<()> {
        let Some(backend) = self.backend() else {
            return Ok(());
        };
        let _guard = self.object_publish_lock.lock().unwrap();
        // Never publish a catalogue that references a bundle we cannot prove
        // is in the bucket; heal what we can from local families first.
        self.ensure_bundles_for_snapshot_locked()?;
        {
            let snap = self.snapshot.load();
            let durable = self.durable_bundles.lock().unwrap();
            for meta in &snap.segments {
                if !durable.contains(&meta.id) {
                    return Err(StorageError::Backend(format!(
                        "segment {} is snapshot-referenced but has no durable bundle; \
                         deferring catalog publication",
                        meta.id
                    )));
                }
            }
        }
        let snap = self.snapshot.load_full();
        self.put_catalog_locked(&backend, &snap)?;
        debug!(generation = snap.generation, "bucket catalog published");
        Ok(())
    }

    /// The catalogue PUT itself, dispatching across Sequential Catalog,
    /// single-key `If-Match` CAS, or unconditional overwrite.
    /// Caller holds `object_publish_lock`.
    fn put_catalog_locked(
        &self,
        backend: &std::sync::Arc<dyn StorageBackend>,
        snap: &IndexSnapshot,
    ) -> Result<()> {
        self.ensure_writer_not_fenced()?;
        let is_seq = matches!(
            *self.catalog_version.lock().unwrap(),
            CatalogVersion::Sequential { .. }
        );
        if is_seq {
            let mut attempted_digest: Option<String> = None;
            let result = self.put_catalog_sequential(backend, snap, &mut attempted_digest);
            if result.is_err() && !self.is_writer_fenced() {
                if let Some(digest) = attempted_digest {
                    self.remember_unconfirmed_catalog(digest);
                }
            }
            return result;
        }
        let bytes = serde_json::to_vec(snap)?;
        let result = self.put_catalog_cas(backend, &bytes, snap.generation);
        if result.is_err() && !self.is_writer_fenced() {
            self.remember_unconfirmed_catalog(catalog_digest(&bytes));
        }
        result
    }

    /// Sequential Catalog publication (`catalogs/seq-{S+1}` + `IfAbsent` +
    /// high-water `list_after` confirmation + best-effort `snapshot.json` mirror).
    fn put_catalog_sequential(
        &self,
        backend: &std::sync::Arc<dyn StorageBackend>,
        snap: &IndexSnapshot,
        attempted_digest: &mut Option<String>,
    ) -> Result<()> {
        let mut adopted_own_earlier = false;
        let snap_bytes = serde_json::to_vec(snap)?;
        loop {
            let (last_seq, writer_id) = match self.catalog_version.lock().unwrap().clone() {
                CatalogVersion::Sequential { seq, writer_id } => (seq, writer_id),
                _ => {
                    return Err(StorageError::Backend(
                        "put_catalog_sequential called outside Sequential catalog mode".into(),
                    ));
                }
            };
            let target_seq = last_seq + 1;
            let claimed_key = sequential_catalog_key(target_seq);
            let entry = SequentialCatalogEntry {
                catalog_seq: target_seq,
                parent_seq: last_seq,
                writer_id: writer_id.clone(),
                snapshot: snap.clone(),
            };
            let entry_bytes = serde_json::to_vec(&entry)?;
            *attempted_digest = Some(catalog_digest(&entry_bytes));

            let outcome = block_on_backend({
                let backend = std::sync::Arc::clone(backend);
                let claimed_key = claimed_key.clone();
                let entry_bytes = entry_bytes.clone();
                async move {
                    backend
                        .write_conditional(
                            &claimed_key,
                            &entry_bytes,
                            crate::backend::WriteCondition::IfAbsent,
                        )
                        .await
                }
            })?;

            match outcome {
                crate::backend::ConditionalWrite::Written(_) => {
                    // Invariant 2: verify no higher sequential catalog already
                    // exists (closes stale-slot reuse after GC pruning).
                    let higher = block_on_backend({
                        let backend = std::sync::Arc::clone(backend);
                        let claimed_key = claimed_key.clone();
                        async move {
                            backend
                                .list_after(SEQUENTIAL_CATALOG_PREFIX, &claimed_key, 1)
                                .await
                        }
                    })?;
                    if !higher.is_empty() {
                        let _ = block_on_backend({
                            let backend = std::sync::Arc::clone(backend);
                            let claimed_key = claimed_key.clone();
                            async move { backend.delete(&claimed_key).await }
                        });
                        return Err(self.fence_writer(format!(
                            "stale sequential catalog slot reuse detected: claimed {} but \
                             higher catalog {} already exists",
                            claimed_key, higher[0]
                        )));
                    }
                    self.adopt_sequential_version(target_seq, writer_id, snap.generation)?;
                    // Best-effort mirror to `snapshot.json` for operator visibility.
                    if let Err(err) = block_on_backend({
                        let backend = std::sync::Arc::clone(backend);
                        let snap_bytes = snap_bytes.clone();
                        async move { backend.write(crate::bundle::CATALOG_KEY, &snap_bytes).await }
                    }) {
                        warn!(
                            %err,
                            catalog_seq = target_seq,
                            "best-effort snapshot.json mirror update failed after sequential publish"
                        );
                    }
                    return Ok(());
                }
                crate::backend::ConditionalWrite::PreconditionFailed => {
                    let current = block_on_backend({
                        let backend = std::sync::Arc::clone(backend);
                        let claimed_key = claimed_key.clone();
                        async move { backend.read_range(&claimed_key, 0, u64::MAX).await }
                    });
                    let detail = match &current {
                        Ok(current_bytes) if current_bytes[..] == entry_bytes[..] => {
                            // Earlier attempt of this exact call landed; verify high-water.
                            let higher = block_on_backend({
                                let backend = std::sync::Arc::clone(backend);
                                let claimed_key = claimed_key.clone();
                                async move {
                                    backend
                                        .list_after(SEQUENTIAL_CATALOG_PREFIX, &claimed_key, 1)
                                        .await
                                }
                            })?;
                            if !higher.is_empty() {
                                return Err(self.fence_writer(format!(
                                    "higher sequential catalog {} exists beyond own {}",
                                    higher[0], claimed_key
                                )));
                            }
                            self.adopt_sequential_version(target_seq, writer_id, snap.generation)?;
                            let _ = block_on_backend({
                                let backend = std::sync::Arc::clone(backend);
                                let snap_bytes = snap_bytes.clone();
                                async move {
                                    backend.write(crate::bundle::CATALOG_KEY, &snap_bytes).await
                                }
                            });
                            return Ok(());
                        }
                        Ok(current_bytes)
                            if !adopted_own_earlier
                                && self
                                    .unconfirmed_catalogs
                                    .lock()
                                    .unwrap()
                                    .contains(&catalog_digest(current_bytes)) =>
                        {
                            let landed_gen =
                                serde_json::from_slice::<SequentialCatalogEntry>(current_bytes)
                                    .map(|e| e.snapshot.generation)
                                    .unwrap_or(snap.generation);
                            let higher = block_on_backend({
                                let backend = std::sync::Arc::clone(backend);
                                let claimed_key = claimed_key.clone();
                                async move {
                                    backend
                                        .list_after(SEQUENTIAL_CATALOG_PREFIX, &claimed_key, 1)
                                        .await
                                }
                            })?;
                            if !higher.is_empty() {
                                return Err(self.fence_writer(format!(
                                    "higher sequential catalog {} exists beyond earlier \
                                     unconfirmed {}",
                                    higher[0], claimed_key
                                )));
                            }
                            tracing::info!(
                                catalog_seq = target_seq,
                                landed_generation = landed_gen,
                                "an earlier sequential catalogue publish reported as failed had \
                                 landed; adopting its seq and retrying"
                            );
                            self.adopt_sequential_version(target_seq, writer_id, landed_gen)?;
                            adopted_own_earlier = true;
                            continue;
                        }
                        Ok(current_bytes) => {
                            serde_json::from_slice::<SequentialCatalogEntry>(current_bytes)
                                .map(|e| {
                                    format!(
                                        "writer_id={}, generation={}",
                                        e.writer_id, e.snapshot.generation
                                    )
                                })
                                .unwrap_or_else(|_| "unreadable".into())
                        }
                        Err(StorageError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                            "deleted".into()
                        }
                        Err(e) => {
                            return Err(StorageError::Backend(format!(
                                "sequential catalog PUT for {claimed_key} was refused and \
                                 re-reading it failed ({e}); publication deferred"
                            )));
                        }
                    };
                    return Err(self.fence_writer(format!(
                        "sequential catalog slot {claimed_key} already claimed by another writer \
                         ({detail}); this store's generation {}",
                        snap.generation
                    )));
                }
            }
        }
    }

    fn adopt_sequential_version(&self, seq: u64, writer_id: String, generation: u64) -> Result<()> {
        let mut version = self.catalog_version.lock().unwrap();
        self.unconfirmed_catalogs.lock().unwrap().clear();
        *version = CatalogVersion::Sequential { seq, writer_id };
        drop(version);
        Self::persist_object_store_base_seq(&self.data_dir, seq, generation)?;
        Ok(())
    }

    fn put_catalog_cas(
        &self,
        backend: &std::sync::Arc<dyn StorageBackend>,
        bytes: &[u8],
        generation: u64,
    ) -> Result<()> {
        let mut adopted_own_earlier = false;
        loop {
            let version = self.catalog_version.lock().unwrap().clone();
            let condition = match version {
                CatalogVersion::Unconditional => {
                    let backend = std::sync::Arc::clone(backend);
                    let bytes = bytes.to_vec();
                    return block_on_backend(async move {
                        backend.write(crate::bundle::CATALOG_KEY, &bytes).await
                    });
                }
                CatalogVersion::Absent => crate::backend::WriteCondition::IfAbsent,
                CatalogVersion::ETag(tag) => crate::backend::WriteCondition::IfMatch(tag),
                CatalogVersion::Sequential { .. } => {
                    return Err(StorageError::Backend(
                        "put_catalog_cas called in Sequential catalog mode".into(),
                    ));
                }
            };
            let outcome = block_on_backend({
                let backend = std::sync::Arc::clone(backend);
                let bytes = bytes.to_vec();
                let condition = condition.clone();
                async move {
                    backend
                        .write_conditional(crate::bundle::CATALOG_KEY, &bytes, condition)
                        .await
                }
            })?;
            match outcome {
                crate::backend::ConditionalWrite::Written(tag) => {
                    let tag = match tag {
                        Some(tag) => Some(tag),
                        None => Self::catalog_etag(backend)?,
                    };
                    return self.adopt_catalog_version(tag, generation);
                }
                crate::backend::ConditionalWrite::PreconditionFailed => {
                    let current = block_on_backend({
                        let backend = std::sync::Arc::clone(backend);
                        async move { backend.read_with_etag(crate::bundle::CATALOG_KEY).await }
                    });
                    let bucket_generation = match &current {
                        Ok((current_bytes, tag)) if current_bytes[..] == bytes[..] => {
                            return self.adopt_catalog_version(tag.clone(), generation);
                        }
                        Ok((current_bytes, Some(tag)))
                            if !adopted_own_earlier
                                && self
                                    .unconfirmed_catalogs
                                    .lock()
                                    .unwrap()
                                    .contains(&catalog_digest(current_bytes)) =>
                        {
                            let landed_generation =
                                serde_json::from_slice::<IndexSnapshot>(current_bytes)
                                    .map(|snap| snap.generation)
                                    .unwrap_or(generation);
                            tracing::info!(
                                landed_generation,
                                "an earlier catalogue publish reported as failed had landed; \
                                 adopting its version and retrying"
                            );
                            self.adopt_catalog_version(Some(tag.clone()), landed_generation)?;
                            adopted_own_earlier = true;
                            continue;
                        }
                        Ok((current_bytes, _)) => {
                            serde_json::from_slice::<IndexSnapshot>(current_bytes)
                                .map(|snap| snap.generation.to_string())
                                .unwrap_or_else(|_| "unreadable".into())
                        }
                        Err(StorageError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                            "deleted".into()
                        }
                        // The refusal is real but the re-read failed, so
                        // whose catalogue it is stays unknown. Do not fence
                        // on that; the next publish re-checks.
                        Err(e) => {
                            return Err(StorageError::Backend(format!(
                                "the bucket catalogue PUT was refused ({condition:?}) and \
                                 re-reading the catalogue failed ({e}); publication \
                                 deferred, the next publish re-checks"
                            )));
                        }
                    };
                    return Err(self.fence_writer(format!(
                        "the bucket catalogue changed under this writer: expected \
                         {condition:?}, this store's generation {generation}, bucket \
                         catalogue generation {bucket_generation}"
                    )));
                }
            }
        }
    }

    /// Remember a catalogue publish whose outcome is unknown, in memory and
    /// (best effort) in the base file so a restart can recognise it too.
    fn remember_unconfirmed_catalog(&self, digest: String) {
        let pending = {
            let mut unconfirmed = self.unconfirmed_catalogs.lock().unwrap();
            if !unconfirmed.contains(&digest) {
                unconfirmed.push(digest);
                let excess = unconfirmed.len().saturating_sub(MAX_UNCONFIRMED_CATALOGS);
                unconfirmed.drain(..excess);
            }
            unconfirmed.clone()
        };
        // Only a directory that has a base record is judged against it at
        // boot; without one the old "higher generation wins" rule applies
        // and there is nothing to amend.
        if let Some(mut base) = Self::load_object_store_base(&self.data_dir) {
            base.pending = pending;
            if let Err(error) = Self::write_object_store_base(&self.data_dir, &base) {
                warn!(
                    %error,
                    "could not record an unconfirmed catalogue publish in the base file"
                );
            }
        }
    }

    /// Record the catalogue version this store just published (or found to
    /// be its own). The in-memory version moves first, so a failed local
    /// persist cannot leave the next publish matching a stale tag.
    fn adopt_catalog_version(&self, tag: Option<String>, generation: u64) -> Result<()> {
        let mut version = self.catalog_version.lock().unwrap();
        self.unconfirmed_catalogs.lock().unwrap().clear();
        match tag {
            Some(tag) => {
                *version = CatalogVersion::ETag(tag.clone());
                drop(version);
                Self::persist_object_store_base(&self.data_dir, &tag, generation)?;
            }
            None => {
                warn!(
                    "the object store returned no entity tag for the catalogue; later \
                     publishes run without a compare-and-swap"
                );
                *version = CatalogVersion::Unconditional;
            }
        }
        Ok(())
    }

    /// Stop this store writing: every write entry point, bundle upload,
    /// catalogue publish and bucket delete refuses from now on, and a
    /// marker file in the data directory makes the next open refuse too
    /// (so a restart cannot quietly adopt this node's divergent view over
    /// the other writer's catalogue). Returns the error to surface.
    fn fence_writer(&self, detail: String) -> StorageError {
        let message = format!(
            "{detail}. Another node is writing this index. This node now refuses writes \
             to it; reads keep working. Its local snapshot and WAL are kept. To serve the \
             bucket's current view, stop this node, move the index directory {} aside, \
             recreate it with only an empty wal/ directory inside, and restart: the index \
             hydrates from the bucket. Run one writer per index (docs/OBJECT_STORAGE.md).",
            self.data_dir.display()
        );
        tracing::error!(error = %message, "object-store writer fenced");
        let marker = serde_json::json!({
            "reason": detail,
            "fenced_at_unix_ms": std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
        });
        // Durable (tmp, fsync, rename, fsync dir): a marker lost to a power
        // cut would let the next boot adopt this node's view again. A
        // failure still fences this process; it is logged as an error
        // because the next open is then unguarded.
        if let Err(error) = Self::write_file_durably(
            &self.data_dir,
            OBJECT_STORE_FENCE_FILE,
            &serde_json::to_vec_pretty(&marker).unwrap_or_default(),
        ) {
            tracing::error!(
                %error,
                "could not write the object-store fence marker; the next open of this \
                 index is not blocked by it"
            );
        }
        *self.writer_fenced_reason.lock().unwrap() = Some(message.clone());
        self.writer_fenced.store(true, Ordering::Release);
        if let Some(m) = xerj_common::metrics::global_metrics() {
            let index_label = self
                .data_dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "unknown".into());
            m.record_object_store_writer_fenced(&index_label);
        }
        StorageError::CatalogConflict(message)
    }

    /// True once this store has lost a catalogue compare-and-swap.
    pub fn is_writer_fenced(&self) -> bool {
        self.writer_fenced.load(Ordering::Acquire)
    }

    /// `Err(CatalogConflict)` once this store has been fenced; `Ok` in
    /// local mode and for a store that never lost a compare-and-swap.
    pub fn ensure_writer_not_fenced(&self) -> Result<()> {
        if !self.writer_fenced.load(Ordering::Relaxed) {
            return Ok(());
        }
        let reason = self
            .writer_fenced_reason
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .unwrap_or_else(|| "this store lost a catalogue compare-and-swap".into());
        Err(StorageError::CatalogConflict(reason))
    }

    /// Publish one auxiliary index meta file (settings, schema) as an object.
    ///
    /// Best-effort by design: the meta objects are what make a fresh node a
    /// complete reader, but a failed PUT must not fail a write that has
    /// already committed locally — the next mutation re-publishes.
    pub fn publish_aux_object(&self, name: &str, local_path: &Path) -> Result<()> {
        let Some(backend) = self.backend() else {
            return Ok(());
        };
        let bytes = std::fs::read(local_path)?;
        let key = crate::bundle::aux_key(name);
        block_on_backend(async move { backend.write(&key, &bytes).await })
    }

    /// Fetch one auxiliary meta object into `local_path` when it is locally
    /// absent. `Ok(false)` = absent everywhere or nothing to do.
    pub fn fetch_aux_object_if_absent(&self, name: &str, local_path: &Path) -> Result<bool> {
        let Some(backend) = self.backend() else {
            return Ok(false);
        };
        Self::fetch_aux_object_from_backend(&backend, name, local_path)
    }

    /// Standalone form of [`Self::fetch_aux_object_if_absent`] for callers
    /// that hold the backend but no store yet (`Index::open` fetches
    /// settings/schema from the bucket BEFORE `IndexStore::open`, because
    /// the store config itself depends on the persisted settings).
    pub fn fetch_aux_object_from_backend(
        backend: &std::sync::Arc<dyn StorageBackend>,
        name: &str,
        local_path: &Path,
    ) -> Result<bool> {
        if local_path.exists() {
            return Ok(false);
        }
        let key = crate::bundle::aux_key(name);
        let bytes = match block_on_backend({
            let backend = std::sync::Arc::clone(backend);
            let key = key.clone();
            async move { backend.read_range(&key, 0, u64::MAX).await }
        }) {
            Ok(bytes) => bytes.to_vec(),
            Err(StorageError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(false)
            }
            Err(e) => {
                return Err(StorageError::Backend(format!(
                    "fetching aux object {key} failed: {e}"
                )))
            }
        };
        if let Some(parent) = local_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        xerj_common::fsio::write_file_durable(local_path, &bytes)?;
        Ok(true)
    }

    /// Pack `<hnsw_dir>/graph.bin` + `ids.json` into a streaming `ZVB1` bundle,
    /// upload to `vectors/hnsw-<seq_no>.bundle`, record the reference in
    /// [`IndexSnapshot::vector_snapshot`], publish the updated catalogue, and
    /// best-effort retire the previously referenced vector bundle.
    ///
    /// Returns `Ok(false)` in local mode or when the store already holds a
    /// vector snapshot for the exact same `seq_no`.
    pub fn publish_vector_snapshot(&self, hnsw_dir: &Path, seq_no: SeqNo) -> Result<bool> {
        let Some(backend) = self.backend() else {
            return Ok(false);
        };
        let _guard = self.object_publish_lock.lock().unwrap();
        self.ensure_writer_not_fenced()?;

        let prev_key = self
            .snapshot
            .load()
            .vector_snapshot
            .as_ref()
            .map(|v| (v.key.clone(), v.seq_no));
        if let Some((_, prev_seq)) = &prev_key {
            if *prev_seq == seq_no {
                return Ok(false);
            }
        }

        // Only publish a catalogue referencing bundles we know are durable.
        self.ensure_bundles_for_snapshot_locked()?;

        let key = crate::bundle::vector_bundle_key(seq_no);
        let tmp = bundle_tmp_file(&self.data_dir, "vec", &format!("hnsw-{seq_no}"))?;
        let bytes = crate::bundle::pack_vector_bundle_to_file(hnsw_dir, &tmp.0)?;
        let tmp_path = tmp.0.clone();
        block_on_backend({
            let backend = std::sync::Arc::clone(&backend);
            let key = key.clone();
            async move { backend.write_from_file(&key, &tmp_path).await }
        })?;
        drop(tmp);

        let new_ref = VectorSnapshotRef {
            key: key.clone(),
            seq_no,
            bytes,
        };
        let updated = self.snapshot.rcu(|current| {
            let mut next = (**current).clone();
            next.generation = next.generation.saturating_add(1);
            next.vector_snapshot = Some(new_ref.clone());
            Arc::new(next)
        });
        // Persist local snapshot.json under `snapshot_save_lock` (#3351) so a
        // concurrent flush or merge save can never race and regress
        // `snapshot.json`, and publish that exact same snapshot to the remote
        // catalogue.
        let current_snap = {
            let _save_guard = self
                .snapshot_save_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let snap = self.snapshot.load_full();
            Self::persist_snapshot_file(&self.data_dir, &snap)?;
            snap
        };
        let _ = updated;
        self.put_catalog_locked(&backend, &current_snap)?;

        // Best-effort retire superseded vector bundle strictly AFTER catalogue publish.
        if let Some((old_key, _)) = prev_key {
            if old_key != key && !self.is_writer_fenced() {
                if let Err(err) = block_on_backend({
                    let backend = std::sync::Arc::clone(&backend);
                    async move { backend.delete(&old_key).await }
                }) {
                    warn!(
                        %err,
                        "best-effort deletion of superseded vector bundle failed (GC will reclaim)"
                    );
                }
            }
        }
        info!(key = %key, seq_no, bytes, "HNSW vector snapshot published to object store");
        Ok(true)
    }

    /// On cold start (when `hnsw_dir/graph.bin` or `ids.json` is absent
    /// locally), stream-download and CRC-verify the vector snapshot referenced
    /// by `self.snapshot().vector_snapshot` into `hnsw_dir`.
    ///
    /// Returns `Ok(true)` if hydrated, `Ok(false)` if not needed or unavailable
    /// (missing/corrupt vector snapshots log a warning and allow `Index::open`
    /// to fall back cleanly to rebuilding HNSW from hydrated segments).
    pub fn hydrate_vector_snapshot_if_needed(&self, hnsw_dir: &Path) -> Result<bool> {
        let Some(backend) = self.backend() else {
            return Ok(false);
        };
        if hnsw_dir.join("graph.bin").exists() && hnsw_dir.join("ids.json").exists() {
            return Ok(false);
        }
        let Some(vs) = self.snapshot.load().vector_snapshot.clone() else {
            return Ok(false);
        };
        let tmp = bundle_tmp_file(
            &self.data_dir,
            "vec-hydrate",
            &format!("hnsw-{}", vs.seq_no),
        )?;
        let tmp_path = tmp.0.clone();
        if let Err(err) = block_on_backend({
            let backend = std::sync::Arc::clone(&backend);
            let key = vs.key.clone();
            async move { backend.read_to_file(&key, &tmp_path).await }
        }) {
            warn!(
                key = %vs.key,
                seq_no = vs.seq_no,
                %err,
                "could not download HNSW vector snapshot from object store; falling back to rebuild"
            );
            return Ok(false);
        }
        if let Err(err) = crate::bundle::unpack_vector_bundle_from_file(&tmp.0, hnsw_dir) {
            warn!(
                key = %vs.key,
                seq_no = vs.seq_no,
                %err,
                "HNSW vector snapshot failed verification; falling back to rebuild"
            );
            return Ok(false);
        }
        drop(tmp);
        info!(
            key = %vs.key,
            seq_no = vs.seq_no,
            "HNSW vector snapshot hydrated from object store"
        );
        Ok(true)
    }

    /// Fetch a segment bundle via streaming `.bundle_tmp/` file and materialize
    /// the family into `data_dir/segments` (every per-file CRC re-verified
    /// before any file lands).
    fn fetch_and_hydrate_segment(&self, segment_id: &str) -> Result<()> {
        let Some(backend) = self.backend() else {
            return Ok(());
        };
        let key = segment_bundle_key(segment_id);
        let tmp = bundle_tmp_file(&self.data_dir, "hydrate", segment_id)?;
        let tmp_path = tmp.0.clone();
        match block_on_backend({
            let backend = std::sync::Arc::clone(&backend);
            let key = key.clone();
            async move { backend.read_to_file(&key, &tmp_path).await }
        }) {
            Ok(()) => {}
            Err(StorageError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(StorageError::Backend(format!(
                    "bundle object not found: {key}"
                )));
            }
            Err(e) => {
                return Err(StorageError::Backend(format!(
                    "fetching bundle {key} for segment {segment_id} failed: {e}"
                )));
            }
        }
        let segments_dir = self.data_dir.join("segments");
        crate::bundle::unpack_from_file(&tmp.0, &segments_dir).map_err(|error| {
            StorageError::Backend(format!(
                "bundle {key} failed validation while hydrating segment {segment_id}: {error}"
            ))
        })?;
        drop(tmp);
        debug!(segment_id, "segment family hydrated from object store");
        Ok(())
    }

    /// Finalize a merged segment's durable artifacts (issue #965).
    ///
    /// - Local mode: exactly today's `.ids` side-car write — merged families
    ///   keep getting no `.complete` on local disk, zero behaviour delta.
    /// - ObjectStore mode: `.ids`, then a SYNTHESIZED ZCM1 manifest (merged
    ///   outputs get none from the flush path — `write_flush_completion_manifest`
    ///   is only production-called there), then the family packed into ONE
    ///   bundle object, then the catalogue. Bundle before catalogue, so a
    ///   crash between the two leaves a harmless bucket orphan, never a
    ///   catalog entry whose bytes are missing.
    ///
    /// Call AFTER the merge is published (`apply_merge_with_repoints`) and
    /// BEFORE retiring the inputs: the engine must skip input retirement
    /// when this fails in object mode, or the bucket could keep a catalog
    /// whose replacement bundle was never written.
    pub fn finalize_merge_output(
        &self,
        meta: &SegmentMeta,
        pairs: &[(u64, &str)],
    ) -> std::io::Result<()> {
        self.write_ids_sidecar(meta.id.as_str(), pairs)?;
        if self.backend().is_some() {
            self.write_flush_completion_manifest(meta)?;
            if let Err(error) = self.upload_segment_bundle(meta) {
                return Err(std::io::Error::other(format!(
                    "merged segment bundle upload failed: {error}"
                )));
            }
            if let Err(error) = self.publish_catalog_to_backend() {
                return Err(std::io::Error::other(format!(
                    "bucket catalog publication after merge failed: {error}"
                )));
            }
        }
        Ok(())
    }

    /// Path of the data-dir format marker.
    fn data_dir_meta_path(data_dir: &Path) -> PathBuf {
        data_dir.join(DATA_DIR_META_FILE)
    }

    /// Verify the data-dir format marker is compatible with this binary,
    /// BEFORE any potentially-destructive open step runs (snapshot load,
    /// orphan GC). Called first thing in `open()`.
    ///
    /// - Marker ABSENT → OK. Either a brand-new data dir or one written by a
    ///   pre-marker (rc3-vintage) xerj; both are safe to open, and `open()`
    ///   stamps a marker on success so subsequent opens are versioned.
    /// - Marker present, parses, `format_version <= DATA_DIR_FORMAT_VERSION`
    ///   → OK.
    /// - Marker present, parses, `format_version` GREATER than ours → REFUSE
    ///   (a newer xerj wrote this dir; we may not understand its layout).
    /// - Marker present but UNPARSEABLE → REFUSE (corrupt marker).
    fn check_data_dir_version(data_dir: &Path) -> Result<()> {
        Self::check_data_dir_version_with_max(data_dir, DATA_DIR_FORMAT_VERSION)
    }

    /// Version-parameterized form used by the compatibility regression to
    /// exercise exactly what a v1 binary does when it sees a v2 marker.
    fn check_data_dir_version_with_max(data_dir: &Path, max_supported: u32) -> Result<()> {
        let path = Self::data_dir_meta_path(data_dir);
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        let meta: DataDirMeta = serde_json::from_slice(&bytes).map_err(|e| {
            StorageError::IncompatibleDataDir(format!(
                "data-dir format marker {} is present but unparseable ({e}). \
                 Refusing to open so segments are not GC'd as orphans. Restore \
                 a backup or run the matching xerj version.",
                path.display()
            ))
        })?;
        if meta.format_version > max_supported {
            return Err(StorageError::IncompatibleDataDir(format!(
                "data dir {} was written by a newer xerj (data-dir format \
                 version {}); this binary supports up to {}. Refusing to open \
                 — upgrade xerj to a build that understands format {}.",
                data_dir.display(),
                meta.format_version,
                max_supported,
                meta.format_version
            )));
        }
        Ok(())
    }

    /// Stamp the current format marker at the data-dir root if none exists.
    /// Called at the END of a successful `open()`, so fresh dirs and upgraded
    /// rc3-vintage dirs (which had no marker) both become versioned. Never
    /// overwrites an existing (already-compatible) marker, and a failed open
    /// never reaches here — so a dir we refused to open is not left with a
    /// misleading marker.
    fn stamp_data_dir_version(data_dir: &Path) -> Result<()> {
        let path = Self::data_dir_meta_path(data_dir);
        if path.exists() {
            return Ok(());
        }
        let meta = DataDirMeta {
            format_version: DATA_DIR_BASE_FORMAT_VERSION,
            xerj_version: env!("CARGO_PKG_VERSION").to_string(),
        };
        let bytes = serde_json::to_vec(&meta)?;
        // Durable write — the marker gates future opens; a torn/absent marker
        // must not silently re-appear as "no marker" and skip the version gate.
        xerj_common::fsio::write_file_durable(&path, &bytes)?;
        Ok(())
    }

    /// Durably fence a writer before it creates digest-derived FTS side-cars.
    ///
    /// The marker reaches disk before the first v2 filename. A v1 process
    /// therefore either sees a v1-only directory or refuses the complete v2
    /// directory; it can never open v2 filenames as if they were v1. The
    /// transition is intentionally monotonic: if later segment publication
    /// fails, retaining v2 is the safe crash/retry outcome.
    ///
    /// Product-level cross-process exclusion is provided by Engine's
    /// `<server-data-dir>/node.lock`. The mutex here covers concurrent flush
    /// and merge callers inside that one supported writer process; opening
    /// multiple raw `IndexStore`s on the same directory remains unsupported.
    pub fn ensure_fts_encoded_field_component_format(&self) -> Result<()> {
        self.ensure_fts_filename_component_format(DATA_DIR_FTS_ENCODED_FIELD_COMPONENT_VERSION)
    }

    /// Durably fence a writer before it creates a case-distinguished FTS
    /// filename (`page_Id` and the other NTFS case-fold literals layout v2
    /// kept). Advances the marker to v3 and does not return early on a
    /// previously confirmed v2 marker — that confirmation must not skip the
    /// 2 → 3 upgrade. Confirming v3 latches the v2 flag as well, so a later
    /// v2 preflight cannot rewrite the marker downwards.
    pub fn ensure_fts_case_distinguished_field_component_format(&self) -> Result<()> {
        self.ensure_fts_filename_component_format(
            DATA_DIR_FTS_CASE_DISTINGUISHED_FIELD_COMPONENT_VERSION,
        )
    }

    fn ensure_fts_filename_component_format(&self, target: u32) -> Result<()> {
        let _format_guard = self.data_dir_format_lock.lock().unwrap();
        let already = if target >= DATA_DIR_FTS_CASE_DISTINGUISHED_FIELD_COMPONENT_VERSION {
            self.fts_v3_marker_durability_confirmed
                .load(Ordering::Acquire)
        } else {
            self.fts_v2_marker_durability_confirmed
                .load(Ordering::Acquire)
        };
        if already {
            return Ok(());
        }
        let path = Self::data_dir_meta_path(&self.data_dir);
        let mut document = match std::fs::read(&path) {
            Ok(bytes) => Some(serde_json::from_slice::<serde_json::Value>(&bytes).map_err(
                |error| {
                    StorageError::IncompatibleDataDir(format!(
                        "data-dir format marker {} is present but unparseable ({error}). Refusing to write encoded FTS side-cars.",
                        path.display()
                    ))
                },
            )?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };

        if let Some(value) = document.as_ref() {
            let meta: DataDirMeta = serde_json::from_value(value.clone()).map_err(|error| {
                StorageError::IncompatibleDataDir(format!(
                    "data-dir format marker {} has an incompatible shape ({error}). Refusing to write encoded FTS side-cars.",
                    path.display()
                ))
            })?;
            if meta.format_version > DATA_DIR_FORMAT_VERSION {
                return Err(StorageError::IncompatibleDataDir(format!(
                    "data dir {} records unsupported format version {}; this binary supports up to {}",
                    self.data_dir.display(),
                    meta.format_version,
                    DATA_DIR_FORMAT_VERSION
                )));
            }
            if meta.format_version >= target {
                // Do not trust visibility as proof of durability. A previous
                // attempt may have renamed the marker into place and then
                // failed its durability confirmation. Re-establish that proof
                // now, while still holding the transition lock, before
                // permitting any encoded FTS filename to be created. A higher
                // version than `target` is confirmed and left in place — v2
                // preflight must not downgrade a v3 marker.
                #[cfg(not(windows))]
                if let Some(parent) = path.parent() {
                    xerj_common::fsio::fsync_dir(parent)?;
                }
                // Windows has no parent-directory fsync contract. Rewrite the
                // exact visible marker through the Win32 write-through replace
                // path instead. Besides confirming current writes, this safely
                // upgrades a marker left visible by an older build whose
                // Windows directory-sync shim was a no-op.
                #[cfg(windows)]
                xerj_common::fsio::write_file_durable(&path, &std::fs::read(&path)?)?;
                self.note_fts_filename_format_confirmed(target);
                return Ok(());
            }
        }

        let document = document.get_or_insert_with(|| serde_json::json!({}));
        let object = document.as_object_mut().ok_or_else(|| {
            StorageError::IncompatibleDataDir(format!(
                "data-dir format marker {} must be a JSON object",
                path.display()
            ))
        })?;
        object.insert(
            "format_version".to_string(),
            serde_json::Value::from(target),
        );
        object.insert(
            "xerj_version".to_string(),
            serde_json::Value::from(env!("CARGO_PKG_VERSION")),
        );
        let bytes = serde_json::to_vec(document)?;
        #[cfg(any(test, feature = "test-hooks"))]
        {
            let failpoint = self
                .data_dir_format_write_failpoint
                .swap(0, Ordering::AcqRel);
            xerj_common::fsio::write_file_durable_with_hook(&path, &bytes, |stage| {
                use xerj_common::fsio::DurableWriteStage;
                let injected_stage = match failpoint {
                    x if x == DataDirFormatWriteFailpoint::BeforeTempWrite as u8 => {
                        Some(DurableWriteStage::BeforeTempWrite)
                    }
                    x if x == DataDirFormatWriteFailpoint::BeforeRename as u8 => {
                        Some(DurableWriteStage::BeforeRename)
                    }
                    x if x == DataDirFormatWriteFailpoint::BeforeParentFsync as u8 => {
                        Some(DurableWriteStage::BeforeParentFsync)
                    }
                    _ => None,
                };
                if injected_stage == Some(stage) {
                    Err(std::io::Error::other(
                        "injected data-directory marker persistence failure",
                    ))
                } else {
                    Ok(())
                }
            })?;
        }
        #[cfg(not(any(test, feature = "test-hooks")))]
        xerj_common::fsio::write_file_durable(&path, &bytes)?;
        self.note_fts_filename_format_confirmed(target);
        Ok(())
    }

    fn note_fts_filename_format_confirmed(&self, target: u32) {
        if target >= DATA_DIR_FTS_CASE_DISTINGUISHED_FIELD_COMPONENT_VERSION {
            #[cfg(any(test, feature = "test-hooks"))]
            self.fts_v3_marker_durability_confirmations
                .fetch_add(1, Ordering::AcqRel);
            self.fts_v3_marker_durability_confirmed
                .store(true, Ordering::Release);
            // Latch v2 without counting a v2 confirmation. The v2 counter is
            // the number of times the v2 preflight itself proved durability;
            // setting the flag stops that preflight from rewriting v3 as v2.
            self.fts_v2_marker_durability_confirmed
                .store(true, Ordering::Release);
            return;
        }
        self.note_fts_v2_marker_durability_confirmed();
    }

    fn note_fts_v2_marker_durability_confirmed(&self) {
        #[cfg(any(test, feature = "test-hooks"))]
        self.fts_v2_marker_durability_confirmations
            .fetch_add(1, Ordering::AcqRel);
        self.fts_v2_marker_durability_confirmed
            .store(true, Ordering::Release);
    }

    #[cfg(any(test, feature = "test-hooks"))]
    pub fn set_data_dir_format_write_failpoint_for_test(
        &self,
        failpoint: DataDirFormatWriteFailpoint,
    ) {
        self.data_dir_format_write_failpoint
            .store(failpoint as u8, Ordering::Release);
    }

    #[cfg(any(test, feature = "test-hooks"))]
    pub fn fts_v2_marker_durability_confirmations_for_test(&self) -> u64 {
        self.fts_v2_marker_durability_confirmations
            .load(Ordering::Acquire)
    }

    #[cfg(any(test, feature = "test-hooks"))]
    pub fn fts_v3_marker_durability_confirmations_for_test(&self) -> u64 {
        self.fts_v3_marker_durability_confirmations
            .load(Ordering::Acquire)
    }

    #[cfg(any(test, feature = "test-hooks"))]
    pub fn clear_fts_v2_marker_durability_confirmation_for_test(&self) {
        self.fts_v2_marker_durability_confirmed
            .store(false, Ordering::Release);
        self.fts_v2_marker_durability_confirmations
            .store(0, Ordering::Release);
    }

    /// Install a callback invoked inside `save_snapshot()` while
    /// `snapshot_save_lock` is held (#3351 Option 2 tests).
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn set_snapshot_save_hook_for_test(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        *self
            .snapshot_save_hook
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = hook;
    }

    /// Fail the `(skip_saves + 1)`-th subsequent `save_snapshot()` call
    /// (#3351 Option 2 fault-injection tests).
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn fail_snapshot_save_after_for_test(&self, skip_saves: usize) {
        self.snapshot_save_failures_remaining
            .store(1, Ordering::Release);
        self.fail_snapshot_save_after
            .store(skip_saves, Ordering::Release);
    }

    /// Fail the very next `save_snapshot()` call.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn fail_next_snapshot_save_for_test(&self) {
        self.fail_next_snapshot_save.store(true, Ordering::Release);
    }

    // ── Segment version map rebuild ───────────────────────────────────────────

    /// Rebuild the version map from all flushed segments on disk.
    ///
    /// Called once at startup, before WAL replay, so that docs that were
    /// flushed and whose WAL entries were subsequently pruned are still
    /// discoverable via `get_document`.
    fn rebuild_version_map_from_segments(&self) -> Result<()> {
        let snap = self.snapshot.load();
        let segments_dir = self.data_dir.join("segments");
        let mut total = 0usize;

        for meta in &snap.segments {
            // Hoist segment-id Arc once per segment — the per-doc loops
            // below would otherwise do `Arc::from(&meta.id)` per doc, which
            // allocates a fresh shared buffer every time.
            let seg_id_arc: std::sync::Arc<str> = std::sync::Arc::from(meta.id.as_str());
            // V4 M4.8 — fast path via `seg.ids` sidecar written at flush
            // time.  Reads (seq_no, doc_id) pairs directly without
            // touching the stored section.  Falls back to the stored-
            // decode path for legacy segments without the sidecar.
            let ids_path = segments_dir.join(format!("{}.ids", meta.id.as_str()));
            if let Ok(bytes) = std::fs::read(&ids_path) {
                if bytes.len() >= 8
                    && (&bytes[..4] == b"ZID1" || &bytes[..4] == b"ZID2" || &bytes[..4] == b"ZID3")
                {
                    let num = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
                    // V2 = LZ4-compressed body after the 8-byte header.
                    let body: Vec<u8> = if &bytes[..4] == b"ZID2" || &bytes[..4] == b"ZID3" {
                        match lz4_flex::decompress_size_prepended(&bytes[8..]) {
                            Ok(v) => v,
                            Err(e) => {
                                warn!(segment = %meta.id, error = %e, "ZID2 decompress failed, falling back");
                                continue;
                            }
                        }
                    } else {
                        bytes[8..].to_vec()
                    };
                    let mut pos = 0usize;
                    let mut loaded = 0usize;
                    for _ in 0..num {
                        if pos + 8 + 2 > body.len() {
                            break;
                        }
                        let seq_no = u64::from_le_bytes(body[pos..pos + 8].try_into().unwrap());
                        pos += 8;
                        let id_len =
                            u16::from_le_bytes(body[pos..pos + 2].try_into().unwrap()) as usize;
                        pos += 2;
                        if pos + id_len > body.len() {
                            break;
                        }
                        let id_bytes = &body[pos..pos + id_len];
                        pos += id_len;
                        if let Ok(id) = std::str::from_utf8(id_bytes) {
                            self.version_map.set(
                                id,
                                seq_no,
                                std::sync::Arc::clone(&seg_id_arc),
                                false,
                            );
                            loaded += 1;
                        }
                    }
                    total += loaded;
                    continue;
                }
            }

            // Legacy path: decode stored section to extract (id, seq_no).
            let seg_path = segments_dir.join(&meta.seg_path);
            let reader = match SegmentReader::open(&seg_path) {
                Ok(r) => r,
                Err(e) => {
                    warn!(segment = %meta.id, error = %e, "cannot open segment for version map rebuild");
                    continue;
                }
            };

            let stored_bytes_raw = match reader.section(SectionType::Stored) {
                Ok(Some(b)) => b,
                _ => continue,
            };
            // Only (id, seq_no) are read and nothing is re-encoded, so the
            // opt-out does not apply: skip rebuilding derived vectors.
            let stored_bytes =
                match crate::stored_codec::decode_stored_preserving_derived(stored_bytes_raw) {
                    Ok(b) => b,
                    Err(e) => {
                        warn!(segment = %meta.id, error = %e, "cannot decode stored section");
                        continue;
                    }
                };

            let docs: Vec<serde_json::Value> = match serde_json::from_slice(&stored_bytes) {
                Ok(d) => d,
                Err(e) => {
                    warn!(segment = %meta.id, error = %e, "cannot decode stored docs for version map rebuild");
                    continue;
                }
            };

            for (ordinal, doc) in docs.iter().enumerate() {
                let doc_id = match doc.get("_id").and_then(serde_json::Value::as_str) {
                    Some(id) => id,
                    None => continue,
                };
                let seq_no = (meta.max_seq_no.saturating_sub(docs.len() as u64))
                    .saturating_add(ordinal as u64);
                self.version_map
                    .set(doc_id, seq_no, std::sync::Arc::clone(&seg_id_arc), false);
                total += 1;
            }
        }

        // RC4 W2 #14 — apply SEGMENT-DURABLE tombstones (ZTB2 sections),
        // max-seq-wins against the doc entries loaded above.  This is
        // what lets an acked delete survive a restart WITHOUT its WAL
        // entry (whose retention used to pin the shard's prune forever).
        // Runs after ALL doc entries are loaded so ordering across
        // segments cannot matter: a tombstone only lands if no
        // strictly-newer live version exists anywhere
        // (`set_if_latest`, and delete-vs-doc seqs are never equal).
        // Legacy id-only JSON tombstone sections decode to `None` and
        // are skipped — those deletes are still WAL-pinned as before.
        let mut tombstones_applied = 0usize;
        for meta in &snap.segments {
            if !meta.has_tombstones {
                continue;
            }
            let seg_path = segments_dir.join(&meta.seg_path);
            let reader = match SegmentReader::open(&seg_path) {
                Ok(r) => r,
                Err(e) => {
                    warn!(segment = %meta.id, error = %e, "cannot open segment for tombstone rebuild");
                    continue;
                }
            };
            let ts_bytes = match reader.section(SectionType::Tombstones) {
                Ok(Some(b)) => b,
                _ => continue,
            };
            let Some(pairs) = crate::segment::decode_tombstones_v2(ts_bytes) else {
                continue; // legacy id-only payload — no seqs, skip
            };
            let seg_id_arc: std::sync::Arc<str> = std::sync::Arc::from(meta.id.as_str());
            for (seq, doc_id) in pairs {
                self.version_map.set_if_latest(
                    doc_id,
                    seq,
                    std::sync::Arc::clone(&seg_id_arc),
                    true,
                );
                tombstones_applied += 1;
            }
        }

        if total > 0 || tombstones_applied > 0 {
            info!(
                total,
                tombstones_applied, "version map rebuilt from segments"
            );
        }
        Ok(())
    }

    // ── WAL replay ────────────────────────────────────────────────────────────

    fn replay_wal(&self, wal_dir: &Path) -> Result<()> {
        // Discover legacy + sharded WAL streams and merge-sort by seq_no
        // (shared with the engine-level FTS memtable rebuild so the two
        // replay passes can never diverge on directory layout).
        let all_entries = crate::wal::replay_all_sorted(wal_dir);

        let mut count = 0usize;
        for replay_entry in all_entries {
            match replay_entry.entry {
                WalEntry::Index { doc_id, source } => {
                    let seq_no = replay_entry.seq_no;
                    // Replay idempotence (2026-07, S2): if the version map —
                    // rebuilt from segments BEFORE replay — already shows this
                    // doc live in a real segment at seq_no >= this op, the
                    // exact same op (equal seq: the shutdown flush persisted
                    // it) or a newer version is already segment-durable.
                    // Re-materialising it in the memtable created a SECOND
                    // copy of the same (id, seq_no): the strict `doc_seq <
                    // ver.seq_no` stale-copy predicates on the count paths
                    // don't skip an equal-seq segment copy, so counts were
                    // inflated after a SIGTERM restart whose WAL shard was
                    // pinned by an unpersisted delete (batch-6 pinning
                    // correctly preserved the shard, preserving the already-
                    // flushed overwrite entries with it).  Skip the memtable
                    // push and version_map set; the seq counter is still
                    // fetch_max'd below.
                    //
                    // Caveat: legacy segments without a `.ids` sidecar
                    // rebuild version-map seqs by approximation
                    // (`rebuild_version_map_from_segments`); with the seq
                    // counter now seeded from segment metadata on open, any
                    // post-flush update carries a seq strictly greater than
                    // its segment's max_seq_no, so the approximation cannot
                    // shadow a genuinely newer WAL-only version.
                    let already_persisted = match self.version_map.get(&doc_id) {
                        Some(e) => {
                            !e.deleted
                                && e.seq_no >= seq_no
                                && &*e.segment_id != IN_MEMORY_SEGMENT_ID
                        }
                        None => false,
                    };
                    if !already_persisted {
                        self.version_map
                            .set(&doc_id, seq_no, IN_MEMORY_SEGMENT_ID, false);
                        let source_bytes = std::sync::Arc::from(&[][..]);
                        let charge = MemEntry::charge_for(&source, &source_bytes);
                        let shard = self.shard_for(&doc_id);
                        let mut mem = self.memtable_shards[shard].lock().unwrap();
                        mem.push(MemEntry {
                            seq_no,
                            doc_id,
                            source: Some(std::sync::Arc::new(source)),
                            source_bytes,
                            charge,
                        });
                        drop(mem);
                        self.memtable_bytes.fetch_add(charge, Ordering::Relaxed);
                    }
                }
                WalEntry::Delete { doc_id } => {
                    let seq_no = replay_entry.seq_no;
                    // RC4 W2 #14 — seq-aware replay:
                    //
                    // (a) STALE delete (the map — rebuilt from segments,
                    //     including ZTB2 tombstones — already holds a
                    //     strictly newer state for the doc): skip.
                    //     `VersionMap::delete` is seq-blind; pre-fix a
                    //     retained old Delete entry could tombstone a
                    //     NEWER segment-resident version whose own WAL
                    //     entry had already been pruned.
                    // (b) Tombstone already SEGMENT-resident at >= seq
                    //     (rebuilt from a ZTB2 section): the deletion is
                    //     durable without this WAL entry — don't re-apply,
                    //     don't re-pin, don't re-materialise a memtable
                    //     tombstone (which would re-flush it forever).
                    let cur = self.version_map.get(&doc_id);
                    let stale = cur.as_ref().is_some_and(|e| e.seq_no > seq_no);
                    let already_durable = cur.as_ref().is_some_and(|e| {
                        e.deleted && e.seq_no >= seq_no && &*e.segment_id != IN_MEMORY_SEGMENT_ID
                    });
                    if stale || already_durable {
                        let _ = self
                            .seq_counter
                            .fetch_max(replay_entry.seq_no + 1, Ordering::AcqRel);
                        count += 1;
                        continue;
                    }
                    let applied = self
                        .version_map
                        .delete(&doc_id, seq_no, IN_MEMORY_SEGMENT_ID)
                        .unwrap_or(false);
                    // Delete-durability: re-pin the WAL shard whenever the
                    // tombstone applied to a doc that still exists (it may
                    // be live in a segment) — this Delete entry remains the
                    // only durable record of the delete, so maintenance
                    // after THIS restart must keep refusing to prune it;
                    // otherwise the delete survives one restart and the doc
                    // resurrects on the next.  A delete that applied to
                    // nothing (doc already merge-purged from every segment,
                    // or already tombstoned by an earlier pinned entry) is
                    // vacuous and must not pin the shard forever.
                    // Superseded pins (doc re-indexed later in the replay
                    // stream) are cleared by the next
                    // `sweep_pending_deletes` once the newer version is
                    // segment-resident (or once the tombstone itself is
                    // persisted by `persist_pending_tombstones`).
                    if applied {
                        self.pending_deletes
                            .lock()
                            .unwrap()
                            .insert(doc_id.clone(), (seq_no, self.wal_shard_for(&doc_id)));
                    }
                    let shard = self.shard_for(&doc_id);
                    let mut mem = self.memtable_shards[shard].lock().unwrap();
                    mem.push(MemEntry {
                        seq_no,
                        doc_id,
                        source: None,
                        source_bytes: std::sync::Arc::from(&[][..]),
                        charge: TOMBSTONE_CHARGE,
                    });
                    drop(mem);
                    self.memtable_bytes
                        .fetch_add(TOMBSTONE_CHARGE, Ordering::Relaxed);
                }
                WalEntry::UpdateMapping { .. } => {}
            }
            let _ = self
                .seq_counter
                .fetch_max(replay_entry.seq_no + 1, Ordering::AcqRel);
            count += 1;
        }

        if count > 0 {
            info!(count, "replayed WAL entries");
        }
        Ok(())
    }

    // ── Merge integration ─────────────────────────────────────────────────────

    /// Called by the merge executor (or the engine-level merge task) to
    /// atomically replace merged segments with the merged result and update
    /// the version map.
    pub fn apply_merge(&self, merged_ids: &[SegmentId], new_meta: SegmentMeta) -> Result<()> {
        self.disarm_orphan_recovery_for_segments(merged_ids)?;
        self.apply_merge_inner(merged_ids, new_meta, None, || {})
            .map(|_| ())
            .map_err(|error| match error {
                MergePublicationError::NotPublished(error) => error,
                MergePublicationError::Indeterminate {
                    publication,
                    rollback,
                } => StorageError::MergeAborted(format!(
                    "merge publication is indeterminate: publication failed ({publication}); rollback persistence failed ({rollback})"
                )),
            })
    }

    /// Phase 1 of split merge publication (#3351 Option 2): pure in-memory
    /// snapshot swap and version-map commit, with zero fsyncs.
    ///
    /// Call INSIDE the engine's `collection_publication` bracket after
    /// [`Self::disarm_merge_inputs`] has persisted the input snapshot and
    /// removed input recovery markers. Pass the returned
    /// [`PendingMergePersistence`] to [`Self::persist_published_merge`]
    /// immediately after dropping the reader bracket.
    pub fn publish_merge_in_memory(
        &self,
        inputs: DisarmedMergeInputs,
        new_meta: SegmentMeta,
        version_repoints: VersionRepointTransaction,
    ) -> PendingMergePersistence {
        let merged_ids = inputs.ids;
        let merged_total: u64 = {
            let snap = self.snapshot.load();
            snap.segments
                .iter()
                .filter(|s| merged_ids.contains(&s.id))
                .map(|meta| meta.doc_count)
                .sum()
        };
        // Atomic replace via rcu — preserves any concurrent flush append.
        self.snapshot
            .rcu(|old| Arc::new(old.replace_segments(&merged_ids, new_meta.clone())));
        // Commit provisional repoints immediately in the same synchronous
        // scope once the snapshot swap has made `new_meta` visible to readers.
        version_repoints.commit();
        // #871 — notify merge scheduler that the segment set changed.
        self.notify_segments_changed();
        PendingMergePersistence {
            merged_ids,
            new_meta,
            merged_total,
        }
    }

    /// Phase 2 of split merge publication (#3351 Option 2): persist the
    /// updated `snapshot.json` OUTSIDE the reader publication bracket.
    ///
    /// Serialized by `snapshot_save_lock` so concurrent flush and merge saves
    /// are strictly monotonic.
    /// - On `Ok(())`: sweeps stale tombstone entries from `version_map` when
    ///   the merge dropped documents, drains any previously deferred
    ///   retirements, and returns
    ///   `Ok(MergePublicationOutcome::Published { maintenance_deferred: false })`.
    /// - On `Err(e)`: logs a warning and does NOT roll back the in-memory
    ///   snapshot (readers may already observe `new_meta`). Returns
    ///   `Ok(MergePublicationOutcome::Published { maintenance_deferred: true })`
    ///   so the caller skips `finalize_merge_output` and MUST NOT call
    ///   `retire_segment_files` (leaving input `.seg` files intact on disk for
    ///   lossless crash recovery).
    pub fn persist_published_merge(
        &self,
        pending: PendingMergePersistence,
    ) -> Result<MergePublicationOutcome> {
        let PendingMergePersistence {
            merged_ids,
            new_meta,
            merged_total,
        } = pending;
        let needs_version_sweep = new_meta.doc_count < merged_total;
        if let Err(error) = self.save_snapshot() {
            warn!(
                merged_id = new_meta.id.as_str(),
                inputs = merged_ids.len(),
                %error,
                "merge snapshot persistence deferred after in-memory publication; \
                 input segment files remain on disk for crash recovery"
            );
            {
                let mut deferred = self
                    .deferred_merge_retirements
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                deferred.push((merged_ids, needs_version_sweep));
            }
            return Ok(MergePublicationOutcome::Published {
                maintenance_deferred: true,
            });
        }
        if needs_version_sweep {
            self.version_map.remove_segment(&merged_ids);
        }
        self.drain_deferred_merge_retirements();
        info!(merged = merged_ids.len(), "merge applied");
        Ok(MergePublicationOutcome::Published {
            maintenance_deferred: false,
        })
    }

    /// Drain inputs from any earlier merge whose post-bracket `save_snapshot()`
    /// failed. Called only immediately after a subsequent `save_snapshot()`
    /// succeeded, so `snapshot.json` on disk is guaranteed not to reference
    /// those replaced inputs.
    fn drain_deferred_merge_retirements(&self) {
        let drained: Vec<(Vec<SegmentId>, bool)> = {
            let mut deferred = self
                .deferred_merge_retirements
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if deferred.is_empty() {
                return;
            }
            std::mem::take(&mut *deferred)
        };
        let live_ids: std::collections::HashSet<SegmentId> = {
            let snap = self.snapshot.load();
            snap.segments.iter().map(|m| m.id.clone()).collect()
        };
        let mut to_retire = Vec::new();
        for (ids, needs_version_sweep) in drained {
            if needs_version_sweep {
                self.version_map.remove_segment(&ids);
            }
            if !self.is_object_store_mode() {
                for id in ids {
                    if !live_ids.contains(&id) {
                        to_retire.push(id);
                    }
                }
            }
        }
        if !to_retire.is_empty() {
            for id in &to_retire {
                self.evict_segment_reader_cache(id.as_str());
            }
            if let Err(error) = self.retire_segment_files(&to_retire) {
                warn!(
                    inputs = to_retire.len(),
                    %error,
                    "deferred merge input retirement failed; files remain for orphan cleanup"
                );
            }
        }
    }

    /// Publish a merge and take ownership of its provisional version-map
    /// repoints. The transaction commits at the exact durable manifest
    /// boundary, before any fallible or panic-capable post-publication work.
    ///
    /// The inputs must already be disarmed ([`Self::disarm_merge_inputs`]),
    /// so the work left here is the snapshot swap and one snapshot save.
    pub fn apply_merge_with_repoints(
        &self,
        inputs: DisarmedMergeInputs,
        new_meta: SegmentMeta,
        version_repoints: VersionRepointTransaction,
    ) -> std::result::Result<MergePublicationOutcome, MergePublicationError> {
        self.apply_merge_inner(&inputs.ids, new_meta, Some(version_repoints), || {})
    }

    /// Test seam for exercising cancellation/panic immediately after durable
    /// publication. Production callers use [`Self::apply_merge_with_repoints`].
    #[doc(hidden)]
    pub fn apply_merge_with_repoints_and_post_publish<F: FnOnce()>(
        &self,
        inputs: DisarmedMergeInputs,
        new_meta: SegmentMeta,
        version_repoints: VersionRepointTransaction,
        post_publish: F,
    ) -> std::result::Result<MergePublicationOutcome, MergePublicationError> {
        self.apply_merge_inner(&inputs.ids, new_meta, Some(version_repoints), post_publish)
    }

    fn apply_merge_inner<F: FnOnce()>(
        &self,
        merged_ids: &[SegmentId],
        new_meta: SegmentMeta,
        version_repoints: Option<VersionRepointTransaction>,
        post_publish: F,
    ) -> std::result::Result<MergePublicationOutcome, MergePublicationError> {
        // Callers have already durably removed the inputs' ZID3 completion
        // markers (`disarm_orphan_recovery_for_segments`, via `apply_merge`
        // or `disarm_merge_inputs`), so no crash after snapshot publication
        // can resurrect a partially retired input. The inputs are still in
        // the authoritative snapshot here.
        // Sum the doc counts of the segments we're about to replace, so we can
        // tell whether this merge actually dropped any documents.
        let (merged_total, previous_metas): (u64, Vec<SegmentMeta>) = {
            let snap = self.snapshot.load();
            let previous: Vec<_> = snap
                .segments
                .iter()
                .filter(|s| merged_ids.contains(&s.id))
                .cloned()
                .collect();
            (previous.iter().map(|meta| meta.doc_count).sum(), previous)
        };
        // Atomic replace via rcu — same race as `with_new_segment` in
        // `finalize_flush_with_publisher`: a concurrent flush appending
        // its segment between load and store would drop our merged
        // segment swap. rcu retries on contention.
        self.snapshot
            .rcu(|old| Arc::new(old.replace_segments(merged_ids, new_meta.clone())));
        // #871 — merge application changed the segment set: fire the hook so
        // a cascading follow-up merge schedules itself (Lucene's
        // MergeTrigger.MERGE_FINISHED, IndexWriter.java:2452). Fired before
        // the fallible persistence below because the in-memory set HAS
        // changed on every path from here — including the rollback, which
        // swaps it twice more; a spurious debounced policy check is cheap,
        // a missed one strands merge debt until the next event.
        self.notify_segments_changed();
        if let Err(error) = self.save_snapshot() {
            // Publication changed memory before manifest persistence. Restore
            // the exact inputs only while this output remains authoritative;
            // the RCU closure preserves any concurrent flush append.
            let output_id = new_meta.id.clone();
            self.snapshot.rcu(|current| {
                let output_is_current = current.segments.iter().any(|meta| meta.id == output_id)
                    && previous_metas.iter().all(|previous| {
                        !current.segments.iter().any(|meta| meta.id == previous.id)
                    });
                if !output_is_current {
                    return Arc::clone(current);
                }
                let mut segments: Vec<_> = current
                    .segments
                    .iter()
                    .filter(|meta| meta.id != output_id)
                    .cloned()
                    .collect();
                segments.extend(previous_metas.iter().cloned());
                let max_seq_no = segments
                    .iter()
                    .map(|meta| meta.max_seq_no)
                    .max()
                    .unwrap_or(0);
                Arc::new(IndexSnapshot {
                    segments,
                    generation: current.generation + 1,
                    max_seq_no,
                    vector_snapshot: current.vector_snapshot.clone(),
                })
            });
            // The initial error can occur after rename. Best-effort persist
            // the restored snapshot so memory and restart state converge.
            return match self.save_snapshot() {
                Ok(()) => Err(MergePublicationError::NotPublished(error)),
                Err(rollback) => Err(MergePublicationError::Indeterminate {
                    publication: error,
                    rollback,
                }),
            };
        }
        // The replacement is now durable. Commit provisional repoints here,
        // in the same synchronous ownership scope, so cancellation or panic
        // after publication cannot roll them back to retired inputs.
        if let Some(version_repoints) = version_repoints {
            version_repoints.commit();
        }
        post_publish();
        // `remove_segment` does a full O(N) `DashMap::retain` over the ENTIRE
        // version map, holding each shard's write lock — a >1s read-collapse
        // under merge pressure once the map holds millions of entries (reads
        // take the same shard locks via `version_map.get`).  It is only needed
        // to purge stale entries left by documents that were DELETED and
        // tombstone-dropped during the merge: every SURVIVING doc already had
        // its entry repointed to the merged segment (`set_if_latest` in
        // `merge_pass_locked`), so no live doc references the merged-away ids.
        // When the merge dropped nothing — append-only: the new segment's
        // doc_count equals the sum of its inputs — there are zero stale
        // entries, so we skip the sweep entirely and the merge-correlated read
        // stall disappears.  (Skipping can at worst leave a deleted-doc
        // tombstone entry pointing at a gone segment, which reads treat as
        // not-found — harmless; the sweep runs whenever doc_count shrank.)
        if new_meta.doc_count < merged_total {
            self.version_map.remove_segment(merged_ids);
        }
        info!(merged = merged_ids.len(), "merge applied");
        Ok(MergePublicationOutcome::Published {
            maintenance_deferred: false,
        })
    }

    /// Returns stats useful for triggering merges.
    pub fn segment_stats(&self) -> Vec<(SegmentId, u64, u64)> {
        let snap = self.snapshot.load();
        snap.segments
            .iter()
            .map(|s| (s.id.clone(), s.doc_count, s.size_bytes))
            .collect()
    }

    /// Returns the path to the WAL directory for this index store.
    ///
    /// Callers that need to replay WAL entries into their own in-memory
    /// structures (e.g. the FTS memtable in `xerj-engine`) can open a
    /// [`WalReader`] against this directory.
    pub fn wal_dir(&self) -> PathBuf {
        self.data_dir.join("wal")
    }

    /// Append a WAL entry for an indexed document.
    ///
    /// This is a thin wrapper that lets the engine layer write directly to the
    /// WAL without going through the full `IndexStore::index` path.  Useful
    /// when the engine has already applied the mutation to its own in-memory
    /// structures and just needs durability.
    pub fn wal_append_index(&self, doc_id: &str, source: &serde_json::Value) -> Result<SeqNo> {
        self.ensure_writer_not_fenced()?;
        let entry = WalEntry::Index {
            doc_id: doc_id.to_owned(),
            source: source.clone(),
        };
        let ws = self.wal_shard_for(doc_id);
        let mut wal = self.wal_lock_shard(ws);
        wal.append(&entry)
    }

    /// Append a WAL entry for a deleted document.
    pub fn wal_append_delete(&self, doc_id: &str) -> Result<SeqNo> {
        self.ensure_writer_not_fenced()?;
        let entry = WalEntry::Delete {
            doc_id: doc_id.to_owned(),
        };
        let ws = self.wal_shard_for(doc_id);
        let mut wal = self.wal_lock_shard(ws);
        wal.append(&entry)
    }

    /// Batch-append WAL entries for multiple documents in a single lock acquisition.
    ///
    /// Unlike `index_batch`, this method writes **only** to the WAL — it does
    /// not touch the store's internal memtable.  This is the correct path for
    /// the turbo ingest pipeline, where the engine maintains its own FTS
    /// memtable and does not need the store's storage-layer memtable.
    ///
    /// Returns the assigned sequence numbers in the same order as `docs`.
    /// Batch-append to WAL using `Arc<Value>` sources shared with the caller.
    ///
    /// The caller typically owns an `Arc<Value>` already (from the turbo
    /// ingest pipeline).  Passing an Arc instead of `&Value` means the
    /// memtable push at the end of this method is a pointer bump — not a
    /// deep clone of the JSON tree — and the WAL bytes are written from
    /// the same allocation.  Three per-doc deep clones become zero.
    ///
    /// Each tuple also carries `source_bytes: Arc<[u8]>` — the
    /// **already-serialized** JSON bytes that came in over the wire on
    /// the NDJSON bulk line.  When non-empty, the WAL writes those
    /// bytes verbatim and completely skips the per-doc
    /// `serde_json::to_writer` round-trip.  Empty `source_bytes`
    /// means the caller didn't have the raw payload handy; the WAL
    /// falls back to serializing from the `Value`.
    /// Fast-path WAL append that skips the `Arc<Value>` slot entirely.
    /// Intended for the CLI bulk-ingest `index_batch_sync_raw` path where
    /// we only ever carry raw bytes — the pre-refactor `wal_append_batch`
    /// required callers to synthesize `Arc<Value::Null>` per doc and
    /// allocate a full `Vec<(String, Arc<Value>, Arc<[u8]>)>` per batch,
    /// which at 400 batches/s × 5k docs = 2 M allocs/s of pure overhead.
    ///
    /// All on-disk framing is byte-identical to `wal_append_batch`; the
    /// two entries interleave freely in the WAL.
    /// Validate raw JSON without materializing a DOM.  The returned sealed
    /// value is the only input accepted by [`Self::wal_append_batch_raw`].
    pub fn validate_raw_batch(docs: Vec<RawJsonDoc>) -> Result<ValidatedRawBatch> {
        use rayon::prelude::*;
        docs.par_iter()
            .enumerate()
            .map(|(position, (doc_id, source_bytes))| {
                reject_oversized_indexed_document(doc_id, position + 1, source_bytes)?;
                validate_raw_json_nesting(source_bytes).map_err(|reason| {
                    StorageError::RawBatchValidation {
                        doc_id: doc_id.clone(),
                        position: position + 1,
                        reason,
                    }
                })?;
                serde_json::from_slice::<serde::de::IgnoredAny>(source_bytes)
                    .map(|_| ())
                    .map_err(|error| StorageError::RawBatchValidation {
                        doc_id: doc_id.clone(),
                        position: position + 1,
                        reason: error.to_string(),
                    })
            })
            .collect::<Result<()>>()?;
        Ok(ValidatedRawBatch { docs, parsed: None })
    }

    /// Validate and retain parsed values for callers that need both WAL bytes
    /// and a JSON DOM.  This keeps the async raw ingest path to one parse.
    pub fn parse_raw_batch(docs: Vec<RawJsonDoc>) -> Result<ValidatedRawBatch> {
        use rayon::prelude::*;
        let parsed = docs
            .par_iter()
            .enumerate()
            .map(|(position, (doc_id, source_bytes))| {
                reject_oversized_indexed_document(doc_id, position + 1, source_bytes)?;
                validate_raw_json_nesting(source_bytes).map_err(|reason| {
                    StorageError::RawBatchValidation {
                        doc_id: doc_id.clone(),
                        position: position + 1,
                        reason,
                    }
                })?;
                serde_json::from_slice(source_bytes)
                    .map(std::sync::Arc::new)
                    .map_err(|error| StorageError::RawBatchValidation {
                        doc_id: doc_id.clone(),
                        position: position + 1,
                        reason: error.to_string(),
                    })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(ValidatedRawBatch {
            docs,
            parsed: Some(parsed),
        })
    }

    /// Materialize parsed values from a batch whose complete JSON syntax was
    /// already validated. This consumes the sealed proof and retains the
    /// original immutable bytes alongside the DOM.
    pub fn parse_validated_raw_batch(batch: ValidatedRawBatch) -> Result<ValidatedRawBatch> {
        debug_assert!(batch.parsed.is_none());
        Self::parse_raw_batch(batch.docs)
    }

    /// Validate document size and JSON nesting depth for a batch whose JSON DOM
    /// was already parsed (e.g. during bulk parsing / type coercion), skipping
    /// redundant `serde_json::from_slice` passes over the same bytes.
    pub fn validate_preparsed_raw_batch(
        docs: Vec<(
            String,
            std::sync::Arc<[u8]>,
            std::sync::Arc<serde_json::Value>,
        )>,
    ) -> Result<ValidatedRawBatch> {
        use rayon::prelude::*;
        docs.par_iter()
            .enumerate()
            .map(|(position, (doc_id, source_bytes, _))| {
                reject_oversized_indexed_document(doc_id, position + 1, source_bytes)?;
                validate_raw_json_nesting(source_bytes).map_err(|reason| {
                    StorageError::RawBatchValidation {
                        doc_id: doc_id.clone(),
                        position: position + 1,
                        reason,
                    }
                })
            })
            .collect::<Result<()>>()?;
        let mut raw_docs = Vec::with_capacity(docs.len());
        let mut parsed = Vec::with_capacity(docs.len());
        for (doc_id, source_bytes, value) in docs {
            raw_docs.push((doc_id, source_bytes));
            parsed.push(value);
        }
        Ok(ValidatedRawBatch {
            docs: raw_docs,
            parsed: Some(parsed),
        })
    }

    /// Append a validated raw batch to the WAL and publish its documents in
    /// the version map as memtable-resident.
    pub fn wal_append_batch_raw(&self, batch: &ValidatedRawBatch) -> Result<Vec<SeqNo>> {
        let seq_nos = self.wal_write_batch_raw(batch)?;
        self.publish_batch_versions(batch.docs().iter().map(|(id, _)| id.as_str()), &seq_nos);
        Ok(seq_nos)
    }

    /// The WAL half of [`wal_append_batch_raw`](Self::wal_append_batch_raw):
    /// assigns the batch's sequence numbers and writes its frames, with no
    /// reader-visible side effect. Bulk ingest calls this BEFORE it opens the
    /// collection-publication bracket and publishes the version map inside
    /// it (#3324), so a search never waits on WAL I/O or the WAL shard lock.
    /// A document whose WAL entry is written but not yet in the version map
    /// is not provably durable (`wal_pair_durable` answers `false` for an
    /// unknown id), so WAL maintenance retains it.
    pub fn wal_write_batch_raw(&self, batch: &ValidatedRawBatch) -> Result<Vec<SeqNo>> {
        let docs = batch.docs();
        if docs.is_empty() {
            return Ok(Vec::new());
        }
        self.ensure_writer_not_fenced()?;

        if std::env::var("XERJ_SKIP_WAL").is_ok() {
            warn_skip_wal_once();
            let n = docs.len() as u64;
            let start_seq = self
                .seq_counter
                .fetch_add(n, std::sync::atomic::Ordering::AcqRel);
            let seq_nos: Vec<SeqNo> = (0..docs.len()).map(|i| start_seq + i as u64).collect();
            return Ok(seq_nos);
        }

        let n = docs.len() as u64;
        let start_seq = self
            .seq_counter
            .fetch_add(n, std::sync::atomic::Ordering::AcqRel);
        let seq_nos: Vec<SeqNo> = (0..docs.len()).map(|i| start_seq + i as u64).collect();

        let est_total: usize = docs.iter().map(|(id, sb)| id.len() + sb.len() + 100).sum();

        fn encode_wal_index_frames_chunk(docs: &[RawJsonDoc], chunk_start_seq: u64) -> Vec<u8> {
            use byteorder::{LittleEndian, WriteBytesExt};
            let est: usize = docs.iter().map(|(id, sb)| id.len() + sb.len() + 64).sum();
            let mut frames: Vec<u8> = Vec::with_capacity(est);
            for (i, (doc_id, source_bytes)) in docs.iter().enumerate() {
                let seq_no = chunk_start_seq + i as u64;
                let payload_start = frames.len();
                // Reserve space for entry_len (4) + seq_no (8) + op (1)
                frames.extend_from_slice(&[0u8; 13]);
                frames.extend_from_slice(br#"{"Index":{"doc_id":""#);
                let needs_escape = doc_id.bytes().any(|b| b == b'"' || b == b'\\' || b < 0x20);
                if needs_escape {
                    for &b in doc_id.as_bytes() {
                        match b {
                            b'"' => frames.extend_from_slice(br#"\""#),
                            b'\\' => frames.extend_from_slice(br#"\\"#),
                            b'\n' => frames.extend_from_slice(br"\n"),
                            b'\r' => frames.extend_from_slice(br"\r"),
                            b'\t' => frames.extend_from_slice(br"\t"),
                            0x00..=0x1f => {
                                frames.extend_from_slice(format!("\\u{:04x}", b).as_bytes());
                            }
                            _ => frames.push(b),
                        }
                    }
                } else {
                    frames.extend_from_slice(doc_id.as_bytes());
                }
                frames.extend_from_slice(br#"","source":"#);
                frames.extend_from_slice(source_bytes);
                frames.extend_from_slice(b"}}");
                let payload_end = frames.len();

                let payload_slice = &frames[payload_start + 13..payload_end];
                let payload_len = payload_slice.len() as u32;

                let mut hasher = crc32fast::Hasher::new();
                let mut seq_buf = [0u8; 8];
                (&mut seq_buf[..])
                    .write_u64::<LittleEndian>(seq_no)
                    .unwrap();
                hasher.update(&seq_buf);
                hasher.update(&[0x01]); // OP_INDEX
                hasher.update(payload_slice);
                let crc = hasher.finalize();

                frames[payload_start..payload_start + 4]
                    .copy_from_slice(&payload_len.to_le_bytes());
                frames[payload_start + 4..payload_start + 12].copy_from_slice(&seq_buf);
                frames[payload_start + 12] = 0x01; // OP_INDEX
                frames.extend_from_slice(&crc.to_le_bytes());
            }
            frames
        }

        // Parallelize WAL frame assembly and CRC32 computation across balanced
        // chunks on large batches so vector-bearing / multi-MB bulks do not
        // serialize CRC32 on one core.
        const PARALLEL_WAL_MIN_DOCS: usize = 64;
        const PARALLEL_WAL_MIN_BYTES: usize = 64 * 1024;
        let chunks: Option<Vec<Vec<u8>>> =
            if docs.len() >= PARALLEL_WAL_MIN_DOCS && est_total >= PARALLEL_WAL_MIN_BYTES {
                use rayon::prelude::*;
                let n_chunks = (docs.len() / 64).clamp(2, 8);
                let chunk_size = docs.len().div_ceil(n_chunks);
                Some(
                    docs.par_chunks(chunk_size)
                        .enumerate()
                        .map(|(chunk_idx, slice)| {
                            let chunk_start_seq = start_seq + (chunk_idx * chunk_size) as u64;
                            encode_wal_index_frames_chunk(slice, chunk_start_seq)
                        })
                        .collect(),
                )
            } else {
                None
            };

        let single_frames = if chunks.is_none() {
            encode_wal_index_frames_chunk(docs, start_seq)
        } else {
            Vec::new()
        };
        let total_written: u64 = match &chunks {
            Some(cs) => cs.iter().map(|c| c.len() as u64).sum(),
            None => single_frames.len() as u64,
        };

        {
            let ws = self.wal_shard_for(&docs[0].0);
            let mut wal = self.wal_lock_shard(ws);
            // Suppress the writer's per-append fsync while the pre-framed
            // batch is emitted, then issue at most ONE sync for the whole
            // batch below (group commit).
            let saved_mode = wal.sync_mode();
            wal.set_sync_mode(SyncMode::Batched);
            match &chunks {
                Some(cs) => wal.append_frame_chunks_locked(cs, total_written)?,
                None => wal.append_frames_locked(&single_frames, total_written)?,
            }
            // RC4 W1 #9 — honor the operator's configured durability.
            // Pre-fix this path fsynced ONLY when the undocumented
            // XERJ_STRICT_SYNC env var was set; `wal_sync = "sync"` in the
            // config was silently ignored on every bulk request.
            let strict = self.config.sync_mode == SyncMode::Strict
                || std::env::var("XERJ_STRICT_SYNC")
                    .map(|v| !v.is_empty() && v != "0")
                    .unwrap_or(false);
            let sync_result = if strict { wal.sync() } else { wal.soft_flush() };
            wal.set_sync_mode(saved_mode);
            sync_result?;
        }

        Ok(seq_nos)
    }

    /// The reader-visible half of a batch append: point each id at the
    /// memtable with its sequence number. Callers run it inside the
    /// collection-publication bracket, together with the memtable insert.
    pub fn publish_batch_versions<'a>(
        &self,
        ids: impl IntoIterator<Item = &'a str>,
        seq_nos: &[SeqNo],
    ) {
        // Hoist the segment-id Arc once per batch: per-doc cost in the loop
        // becomes one Arc::clone (single atomic increment) instead of the
        // previous String allocation that came from `IN_MEMORY_SEGMENT_ID`'s
        // implicit `Into<String>` conversion.
        let in_memory: std::sync::Arc<str> = std::sync::Arc::from(IN_MEMORY_SEGMENT_ID);
        for (doc_id, seq_no) in ids.into_iter().zip(seq_nos) {
            self.version_map
                .set(doc_id, *seq_no, std::sync::Arc::clone(&in_memory), false);
        }
    }

    /// Append parsed documents to the WAL.
    ///
    /// The parsed `Value` is the sole authority and is serialized here.
    /// Accepting a second caller-provided byte representation made it possible
    /// for live indexing and replay to observe different documents; verifying
    /// that representation required a second full DOM parse on the hot path.
    pub fn wal_append_batch(
        &self,
        docs: &[(String, std::sync::Arc<serde_json::Value>)],
    ) -> Result<Vec<SeqNo>> {
        let seq_nos = self.wal_write_batch(docs)?;
        // `XERJ_SKIP_WAL` never published versions on this path.
        if std::env::var("XERJ_SKIP_WAL").is_err() {
            self.publish_batch_versions(docs.iter().map(|(id, _)| id.as_str()), &seq_nos);
        }
        Ok(seq_nos)
    }

    /// The WAL half of [`wal_append_batch`](Self::wal_append_batch); see
    /// [`wal_write_batch_raw`](Self::wal_write_batch_raw) for why bulk ingest
    /// splits it from the version-map publication (#3324).
    pub fn wal_write_batch(
        &self,
        docs: &[(String, std::sync::Arc<serde_json::Value>)],
    ) -> Result<Vec<SeqNo>> {
        if docs.is_empty() {
            return Ok(Vec::new());
        }
        self.ensure_writer_not_fenced()?;

        // M5.5 — build envelopes OUTSIDE the WAL lock in parallel.
        //
        // Pre-M5.5 the per-doc `Vec::with_capacity + doc_id escape loop +
        // extend_from_slice(source_bytes) + 5×BufWriter::write` was all
        // executed while holding the global WAL mutex.  At 32 concurrent
        // workers and 5000 docs/batch that's ~10 ms of mutex hold per
        // batch — 80 batches/sec × 10 ms = 80% lock utilization, capping
        // effective concurrency to ~1.25×.  Pidstat confirmed only
        // ~8/32 worker threads were genuinely busy (30-48% CPU); the
        // remaining ~24 cores sat idle waiting on the mutex.
        //
        // The work of building each doc's JSON envelope is 100%
        // CPU-bound and independent across docs, so we do it with
        // rayon::par_iter outside the lock.  Inside the lock we then
        // only do CRC32 + a single `write_all` of the pre-framed
        // batch buffer.
        if std::env::var("XERJ_SKIP_WAL").is_ok() {
            warn_skip_wal_once();
            let n = docs.len() as u64;
            let start_seq = self
                .seq_counter
                .fetch_add(n, std::sync::atomic::Ordering::AcqRel);
            let seq_nos: Vec<SeqNo> = (0..docs.len()).map(|i| start_seq + i as u64).collect();
            return Ok(seq_nos);
        }

        // Single-pass frame assembly: build WAL envelope + CRC + framing
        // directly into one output buffer. Eliminates the intermediate
        // Vec<Vec<u8>> allocation that was 10k allocs per batch.
        let n = docs.len() as u64;
        let start_seq = self
            .seq_counter
            .fetch_add(n, std::sync::atomic::Ordering::AcqRel);
        let mut seq_nos: Vec<SeqNo> = Vec::with_capacity(docs.len());

        // Estimate total frame size: per-doc overhead ~80 bytes + source
        let est_total: usize = docs.iter().map(|(id, _source)| id.len() + 600).sum();
        let mut frames: Vec<u8> = Vec::with_capacity(est_total);

        for (i, (doc_id, source)) in docs.iter().enumerate() {
            let seq_no = start_seq + i as u64;
            seq_nos.push(seq_no);

            // Build JSON envelope directly
            let payload_start = frames.len();
            // Reserve space for entry_len (4 bytes) + seq_no (8) + op (1)
            frames.extend_from_slice(&[0u8; 13]);
            // Write the payload
            frames.extend_from_slice(br#"{"Index":{"doc_id":""#);
            // Fast path: most doc_ids are alphanumeric + underscore
            let needs_escape = doc_id.bytes().any(|b| b == b'"' || b == b'\\' || b < 0x20);
            if needs_escape {
                for &b in doc_id.as_bytes() {
                    match b {
                        b'"' => frames.extend_from_slice(br#"\""#),
                        b'\\' => frames.extend_from_slice(br#"\\"#),
                        b'\n' => frames.extend_from_slice(br"\n"),
                        b'\r' => frames.extend_from_slice(br"\r"),
                        b'\t' => frames.extend_from_slice(br"\t"),
                        0x00..=0x1f => {
                            frames.extend_from_slice(format!("\\u{:04x}", b).as_bytes());
                        }
                        _ => frames.push(b),
                    }
                }
            } else {
                frames.extend_from_slice(doc_id.as_bytes());
            }
            frames.extend_from_slice(br#"","source":"#);
            serde_json::to_writer(&mut frames, source.as_ref())?;
            frames.extend_from_slice(b"}}");
            let payload_end = frames.len();

            // Payload is everything after the 13-byte header
            let payload_slice = &frames[payload_start + 13..payload_end];
            let payload_len = payload_slice.len() as u32;

            // CRC over seq_no(8) + op(1) + payload
            let mut hasher = crc32fast::Hasher::new();
            let mut seq_buf = [0u8; 8];
            use byteorder::{LittleEndian, WriteBytesExt};
            (&mut seq_buf[..])
                .write_u64::<LittleEndian>(seq_no)
                .unwrap();
            hasher.update(&seq_buf);
            hasher.update(&[0x01]); // OP_INDEX
            hasher.update(payload_slice);
            let crc = hasher.finalize();

            // Fill in the header (entry_len + seq_no + op)
            frames[payload_start..payload_start + 4].copy_from_slice(&payload_len.to_le_bytes());
            frames[payload_start + 4..payload_start + 12].copy_from_slice(&seq_buf);
            frames[payload_start + 12] = 0x01; // OP_INDEX

            // Append CRC
            frames.extend_from_slice(&crc.to_le_bytes());
        }
        let total_written = frames.len() as u64;

        {
            let ws = if docs.is_empty() {
                0
            } else {
                self.wal_shard_for(&docs[0].0)
            };
            let mut wal = self.wal_lock_shard(ws);
            let saved_mode = wal.sync_mode();
            wal.set_sync_mode(SyncMode::Batched);
            wal.append_frames_locked(&frames, total_written)?;
            // M5.4 — skip the per-batch fsync on the DEFAULT (batched)
            // bulk hot path: each fsync(2) is ~1 ms on NVMe, ~8 % of
            // ingest wall time at 76 batches/s.  Without it the WAL
            // bytes are in the kernel page cache — a process crash
            // loses nothing; power loss is bounded by the `wal_batch_ms`
            // background fsync loop (RC4 W1 #9).
            //
            // RC4 W1 #9 — `wal_sync = "sync"` (SyncMode::Strict) is now
            // HONORED here: one fsync per bulk request before the ack
            // (group commit — the same granularity as ES's per-request
            // translog fsync).  Pre-fix the config was silently ignored
            // and only the undocumented XERJ_STRICT_SYNC env var (kept
            // as an override) forced the fsync.
            let strict = self.config.sync_mode == SyncMode::Strict
                || std::env::var("XERJ_STRICT_SYNC")
                    .map(|v| !v.is_empty() && v != "0")
                    .unwrap_or(false);
            let sync_result = if strict {
                wal.sync()
            } else {
                // Just flush the BufWriter to the kernel, skip
                // `fsync(2)`.  This costs ~100 ns vs ~1 ms.
                wal.soft_flush()
            };
            wal.set_sync_mode(saved_mode);
            sync_result?;
        }

        // Populate the storage memtable so `flush()` has data to drain —
        // otherwise the memtable would be empty at flush time and the segment
        // would contain no stored fields.  This is the critical link between
        // turbo ingest and durable storage.
        //
        // V4 M4.7 — dropped the per-doc `source.to_string().len()` call.
        // It was a full JSON re-serialisation **per document** whose only
        // purpose was computing the memtable byte accounting.  On the
        // 60 k-doc/s hot path that was burning ~40 % of per-doc CPU
        // allocating JSON strings and then throwing them away.  The
        // `memtable_bytes` counter only drives back-pressure, which
        // needs a ballpark — 500 bytes/doc is a fine approximation for
        // log data and keeps the back-pressure math within 2× of truth.
        // M5.2 — `wal_append_batch` is now WAL-ONLY.  The engine
        // memtable (sharded, authoritative) is populated by the
        // caller under its own shard lock; the storage memtable is
        // no longer pushed to on the live ingest path so the two
        // memtables can't desync at flush time.
        //
        // The version_map still needs to learn about the new docs so
        // lookups before flush resolve to `IN_MEMORY_SEGMENT_ID`; that is
        // `publish_batch_versions`, run by `wal_append_batch` or, on bulk
        // ingest, inside the caller's publication bracket (#3324).
        Ok(seq_nos)
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// Structural bound: idle WAL shards retain NO userspace buffer at all,
    /// and a written store retains one buffer per shard it actually wrote to
    /// (#873).
    ///
    /// The previous version of this test pinned the bound at
    /// `16 indices × 8 shards × 64 KiB` — 8 MiB of buffers held by 16 indices
    /// holding nothing, which is the cost the #873 field reports were paying
    /// (`(cpus/2).next_power_of_two()` shards per index × every open index).
    /// Buffers are now materialized by the first append to a shard and handed
    /// back by the flush-time `force_rotate`, so the idle total is zero and
    /// the old ceiling survives only as the *materialized* bound.  Asserts
    /// `buffer_capacity()` (deterministic) rather than process RSS.
    #[test]
    fn empty_multi_index_wal_buffers_have_a_bounded_total_capacity() {
        let root = tempfile::tempdir().unwrap();
        let mut stores = Vec::new();

        let total_capacity = |stores: &Vec<Arc<IndexStore>>| -> usize {
            stores
                .iter()
                .flat_map(|s| s.wal_shards.iter())
                .map(|writer| writer.lock().unwrap().buffer_capacity())
                .sum()
        };

        for index in 0..16 {
            let store = IndexStore::open(
                root.path().join(format!("index-{index}")),
                IndexStoreConfig {
                    sync_mode: SyncMode::Batched,
                    wal_batch_ms: 0,
                    num_wal_shards: 8,
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(store.wal_shards.len(), 8);
            assert_eq!(
                store.materialized_wal_shards(),
                0,
                "an index that has not been written to must hold no WAL \
                 descriptors"
            );
            stores.push(store);
        }

        assert_eq!(stores.len(), 16);
        assert_eq!(
            total_capacity(&stores),
            0,
            "128 idle WAL shards must retain no buffers at all"
        );

        // One batch per store. A batch routes to exactly ONE shard, so each
        // store materializes exactly one of its eight.
        for store in &stores {
            let validated = IndexStore::validate_raw_batch(vec![(
                "d1".to_owned(),
                Arc::<[u8]>::from(br#"{"m":"tiny"}"#.as_slice()),
            )])
            .unwrap();
            store.wal_append_batch_raw(&validated).unwrap();
            assert_eq!(
                store.materialized_wal_shards(),
                1,
                "a write must materialize the shard it routed to, and only it"
            );
        }
        assert_eq!(
            total_capacity(&stores),
            16 * 64 * 1024,
            "a written shard holds exactly one WAL_BUF_CAP buffer"
        );
        assert!(
            total_capacity(&stores) <= 8 * 1024 * 1024,
            "128 WAL shards retained {} bytes of buffers",
            total_capacity(&stores)
        );
    }

    fn open_test_store(dir: &Path) -> Arc<IndexStore> {
        IndexStore::open(
            dir,
            IndexStoreConfig {
                sync_mode: SyncMode::Batched, // faster for tests
                ..Default::default()
            },
        )
        .unwrap()
    }

    fn wal_bytes(store: &IndexStore) -> Vec<(PathBuf, Vec<u8>)> {
        let mut files: Vec<(PathBuf, Vec<u8>)> = Vec::new();
        for entry in std::fs::read_dir(store.wal_dir()).unwrap() {
            let path = entry.unwrap().path();
            if path.is_file() {
                files.push((
                    path.file_name().unwrap().into(),
                    std::fs::read(&path).unwrap(),
                ));
            }
        }
        files.sort_by(|a, b| a.0.cmp(&b.0));
        files
    }

    #[test]
    fn completion_manifest_rejects_corruption_and_noncanonical_artifacts() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_test_store(dir.path());
        let segment_id = "12345678-1234-1234-1234-123456789abc";
        let segments = dir.path().join("segments");
        let seg_name = format!("{segment_id}.seg");
        let sidx_name = format!("{segment_id}.sidx");
        let ids_name = format!("{segment_id}.ids");
        std::fs::write(segments.join(&seg_name), b"segment").unwrap();
        std::fs::write(segments.join(&sidx_name), b"sidx").unwrap();
        std::fs::write(segments.join(&ids_name), b"ids").unwrap();
        let meta = SegmentMeta {
            id: segment_id.to_owned(),
            doc_count: 2,
            size_bytes: 7,
            min_seq_no: 10,
            max_seq_no: 11,
            created_at_ms: 0,
            has_tombstones: false,
            seg_path: seg_name.clone(),
            sidx_path: format!("{segment_id}.sidx"),
        };
        store.write_flush_completion_manifest(&meta).unwrap();
        assert!(store.validate_flush_completion_manifest(segment_id, 2, 10, 11));

        let complete = segments.join(format!("{segment_id}.complete"));
        let canonical = std::fs::read(&complete).unwrap();
        let write_records = |records: &[(&str, u64, u32)]| {
            let mut body = Vec::new();
            body.extend_from_slice(b"ZCM1");
            body.extend_from_slice(&(segment_id.len() as u16).to_le_bytes());
            body.extend_from_slice(segment_id.as_bytes());
            body.extend_from_slice(&2u64.to_le_bytes());
            body.extend_from_slice(&10u64.to_le_bytes());
            body.extend_from_slice(&11u64.to_le_bytes());
            body.extend_from_slice(&(records.len() as u32).to_le_bytes());
            for (name, size, crc) in records {
                body.extend_from_slice(&(name.len() as u16).to_le_bytes());
                body.extend_from_slice(name.as_bytes());
                body.extend_from_slice(&size.to_le_bytes());
                body.extend_from_slice(&crc.to_le_bytes());
            }
            body.extend_from_slice(&crc32fast::hash(&body).to_le_bytes());
            std::fs::write(&complete, body).unwrap();
        };
        let seg_record = (seg_name.as_str(), 7, crc32fast::hash(b"segment"));
        let sidx_record = (sidx_name.as_str(), 4, crc32fast::hash(b"sidx"));
        let ids_record = (ids_name.as_str(), 3, crc32fast::hash(b"ids"));

        let rewrite_crc = |bytes: &mut Vec<u8>| {
            let payload_len = bytes.len() - 4;
            let crc = crc32fast::hash(&bytes[..payload_len]);
            bytes[payload_len..].copy_from_slice(&crc.to_le_bytes());
        };
        let mut unknown_version = canonical.clone();
        unknown_version[..4].copy_from_slice(b"ZCM9");
        rewrite_crc(&mut unknown_version);
        std::fs::write(&complete, unknown_version).unwrap();
        assert!(!store.validate_flush_completion_manifest(segment_id, 2, 10, 11));

        let mut huge_count = canonical.clone();
        let count_offset = 4 + 2 + segment_id.len() + 8 * 3;
        huge_count[count_offset..count_offset + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        rewrite_crc(&mut huge_count);
        std::fs::write(&complete, huge_count).unwrap();
        assert!(!store.validate_flush_completion_manifest(segment_id, 2, 10, 11));

        let mut corrupt_envelope = canonical.clone();
        *corrupt_envelope.last_mut().unwrap() ^= 1;
        std::fs::write(&complete, corrupt_envelope).unwrap();
        assert!(!store.validate_flush_completion_manifest(segment_id, 2, 10, 11));

        let mut corrupt_payload = canonical.clone();
        corrupt_payload[6] ^= 1;
        std::fs::write(&complete, corrupt_payload).unwrap();
        assert!(!store.validate_flush_completion_manifest(segment_id, 2, 10, 11));

        write_records(&[seg_record, sidx_record]);
        assert!(!store.validate_flush_completion_manifest(segment_id, 2, 10, 11));
        write_records(&[
            (seg_name.as_str(), 8, seg_record.2),
            sidx_record,
            ids_record,
        ]);
        assert!(!store.validate_flush_completion_manifest(segment_id, 2, 10, 11));
        write_records(&[(seg_name.as_str(), 7, 0), sidx_record, ids_record]);
        assert!(!store.validate_flush_completion_manifest(segment_id, 2, 10, 11));
        write_records(&[seg_record, sidx_record, ids_record]);
        assert!(!store.validate_flush_completion_manifest(segment_id, 2, 10, 11));
        write_records(&[seg_record, seg_record, sidx_record, ids_record]);
        assert!(!store.validate_flush_completion_manifest(segment_id, 2, 10, 11));
        write_records(&[("../escape", 7, seg_record.2), sidx_record, ids_record]);
        assert!(!store.validate_flush_completion_manifest(segment_id, 2, 10, 11));

        std::fs::write(&complete, canonical).unwrap();
        std::fs::remove_file(segments.join(&ids_name)).unwrap();
        assert!(!store.validate_flush_completion_manifest(segment_id, 2, 10, 11));
        store.cleanup_orphaned_segment_files().unwrap();
        assert!(!complete.exists(), "orphan cleanup must remove `.complete`");
    }

    #[test]
    fn fts_layout_discriminator_is_manifested_and_removed_with_its_segment() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_test_store(dir.path());
        // `delete_segment_files` intentionally recognizes only the engine's
        // canonical UUID-shaped segment prefix. Use a real-shaped id so this
        // assertion exercises production cleanup rather than a no-op fixture.
        let segment_id = "12345678-1234-1234-1234-123456789abc";
        let segments = dir.path().join("segments");
        for (role, bytes) in [
            ("seg", b"segment".as_slice()),
            ("sidx", b"sidx".as_slice()),
            ("ids", b"ids".as_slice()),
            ("fts-layout-v2", b"XERJ_FTS_FILENAME_LAYOUT_V2\n".as_slice()),
        ] {
            std::fs::write(segments.join(format!("{segment_id}.{role}")), bytes).unwrap();
        }
        let meta = SegmentMeta {
            id: segment_id.to_owned(),
            doc_count: 1,
            size_bytes: 7,
            min_seq_no: 1,
            max_seq_no: 1,
            created_at_ms: 0,
            has_tombstones: false,
            seg_path: format!("{segment_id}.seg"),
            sidx_path: format!("{segment_id}.sidx"),
        };
        store.write_flush_completion_manifest(&meta).unwrap();
        assert!(store.validate_flush_completion_manifest(segment_id, 1, 1, 1));

        let (removed, _) = store.delete_segment_files(&[segment_id.to_owned()]);
        assert_eq!(removed, 5, "segment family includes the discriminator");
        assert!(std::fs::read_dir(&segments)
            .unwrap()
            .flatten()
            .all(|entry| !entry
                .file_name()
                .to_string_lossy()
                .starts_with(&format!("{segment_id}."))));
    }

    #[test]
    fn fts_layout_v3_discriminator_is_a_valid_flush_artifact() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_test_store(dir.path());
        let segment_id = "12345678-1234-1234-1234-123456789abd";
        let segments = dir.path().join("segments");
        for (role, bytes) in [
            ("seg", b"segment".as_slice()),
            ("sidx", b"sidx".as_slice()),
            ("ids", b"ids".as_slice()),
            ("fts-layout-v3", b"XERJ_FTS_FILENAME_LAYOUT_V3\n".as_slice()),
        ] {
            std::fs::write(segments.join(format!("{segment_id}.{role}")), bytes).unwrap();
        }
        let meta = SegmentMeta {
            id: segment_id.to_owned(),
            doc_count: 1,
            size_bytes: 7,
            min_seq_no: 1,
            max_seq_no: 1,
            created_at_ms: 0,
            has_tombstones: false,
            seg_path: format!("{segment_id}.seg"),
            sidx_path: format!("{segment_id}.sidx"),
        };
        store.write_flush_completion_manifest(&meta).unwrap();
        assert!(store.validate_flush_completion_manifest(segment_id, 1, 1, 1));
    }

    #[test]
    fn artifact_crc_streams_large_inputs_in_bounded_chunks() {
        struct TrackingReader {
            remaining: usize,
            max_request: Arc<std::sync::atomic::AtomicUsize>,
        }
        impl std::io::Read for TrackingReader {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                self.max_request.fetch_max(buffer.len(), Ordering::Relaxed);
                let count = self.remaining.min(buffer.len());
                buffer[..count].fill(0x5a);
                self.remaining -= count;
                Ok(count)
            }
        }
        let max_request = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let total = 8 * 1024 * 1024 + 17;
        let crc = IndexStore::stream_crc32_from_reader(TrackingReader {
            remaining: total,
            max_request: Arc::clone(&max_request),
        })
        .unwrap();
        let mut expected = crc32fast::Hasher::new();
        for _ in 0..128 {
            expected.update(&[0x5a; 64 * 1024]);
        }
        expected.update(&[0x5a; 17]);
        assert_eq!(crc, expected.finalize());
        assert_eq!(max_request.load(Ordering::Relaxed), 64 * 1024);
    }

    #[test]
    fn orphan_recovery_rejects_incomplete_v3_and_malformed_legacy_ids() {
        enum Mutation {
            V3WithoutComplete,
            OversizedComplete,
            LegacyPartial,
            LegacyTrailing,
            LegacyHeaderMismatch,
            LegacyInvalidUtf8,
        }
        for mutation in [
            Mutation::V3WithoutComplete,
            Mutation::OversizedComplete,
            Mutation::LegacyPartial,
            Mutation::LegacyTrailing,
            Mutation::LegacyHeaderMismatch,
            Mutation::LegacyInvalidUtf8,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let segment_id;
            {
                let store = open_test_store(dir.path());
                store.save_snapshot().unwrap();
                let empty_snapshot = std::fs::read(dir.path().join("snapshot.json")).unwrap();
                store.index("doc", serde_json::json!({"v": 1})).unwrap();
                segment_id = store.flush().unwrap().unwrap().id;
                std::fs::write(dir.path().join("snapshot.json"), empty_snapshot).unwrap();
                let segments = dir.path().join("segments");
                let ids = segments.join(format!("{segment_id}.ids"));
                let complete = segments.join(format!("{segment_id}.complete"));
                if !matches!(mutation, Mutation::OversizedComplete) {
                    std::fs::remove_file(&complete).unwrap();
                }
                match mutation {
                    Mutation::V3WithoutComplete => {}
                    Mutation::OversizedComplete => {
                        std::fs::write(complete, vec![0u8; 4 * 1024 * 1024 + 1]).unwrap();
                    }
                    Mutation::LegacyPartial => {
                        let mut bytes = Vec::from(&b"ZID1"[..]);
                        bytes.extend_from_slice(&1u32.to_le_bytes());
                        bytes.extend_from_slice(&1u64.to_le_bytes());
                        bytes.extend_from_slice(&4u16.to_le_bytes());
                        bytes.extend_from_slice(b"do");
                        std::fs::write(ids, bytes).unwrap();
                    }
                    Mutation::LegacyTrailing => {
                        let mut bytes = Vec::from(&b"ZID1"[..]);
                        bytes.extend_from_slice(&1u32.to_le_bytes());
                        bytes.extend_from_slice(&1u64.to_le_bytes());
                        bytes.extend_from_slice(&3u16.to_le_bytes());
                        bytes.extend_from_slice(b"doc");
                        bytes.push(0xff);
                        std::fs::write(ids, bytes).unwrap();
                    }
                    Mutation::LegacyHeaderMismatch => {
                        store
                            .write_ids_sidecar(&segment_id, &[(999, "doc")])
                            .unwrap();
                    }
                    Mutation::LegacyInvalidUtf8 => {
                        let mut bytes = Vec::from(&b"ZID1"[..]);
                        bytes.extend_from_slice(&1u32.to_le_bytes());
                        bytes.extend_from_slice(&1u64.to_le_bytes());
                        bytes.extend_from_slice(&1u16.to_le_bytes());
                        bytes.push(0xff);
                        std::fs::write(ids, bytes).unwrap();
                    }
                }
                drop(store);
            }
            let reopened = open_test_store(dir.path());
            assert!(
                reopened
                    .snapshot()
                    .segments
                    .iter()
                    .all(|segment| segment.id != segment_id),
                "malformed/incomplete orphan was recovered"
            );
            assert!(
                !dir.path()
                    .join("segments")
                    .join(format!("{segment_id}.seg"))
                    .exists(),
                "rejected orphan family must be cleaned"
            );
        }
    }

    #[test]
    fn completed_zid3_orphan_recovers_exactly_once() {
        let dir = tempfile::tempdir().unwrap();
        let empty_snapshot;
        let segment_id;
        {
            let store = open_test_store(dir.path());
            store.save_snapshot().unwrap();
            empty_snapshot = std::fs::read(dir.path().join("snapshot.json")).unwrap();
            store.index("doc", serde_json::json!({"v": 1})).unwrap();
            segment_id = store.flush().unwrap().unwrap().id;
            assert!(dir
                .path()
                .join("segments")
                .join(format!("{segment_id}.complete"))
                .exists());
        }
        std::fs::write(dir.path().join("snapshot.json"), empty_snapshot).unwrap();
        let reopened = open_test_store(dir.path());
        assert_eq!(reopened.snapshot().segments.len(), 1);
        assert_eq!(reopened.snapshot().segments[0].id, segment_id);
        assert_eq!(
            reopened.version_map.get("doc").unwrap().segment_id.as_ref(),
            segment_id
        );
        drop(reopened);
        let reopened_again = open_test_store(dir.path());
        assert_eq!(reopened_again.snapshot().segments.len(), 1);
        assert_eq!(reopened_again.snapshot().segments[0].id, segment_id);
    }

    #[test]
    fn direct_flush_failure_restores_for_retry_and_restart() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_test_store(dir.path());
        store
            .index("direct-survivor", serde_json::json!({"value": 7}))
            .unwrap();
        let failed = store.flush_with_publisher(|_| {
            Err(StorageError::Io(std::io::Error::other(
                "injected direct publisher failure",
            )))
        });
        assert!(failed.is_err());
        assert!(store.snapshot().segments.is_empty());
        assert_eq!(
            store
                .memtable_shards
                .iter()
                .map(|shard| shard.lock().unwrap().len())
                .sum::<usize>(),
            1
        );
        assert_eq!(
            store
                .version_map
                .get("direct-survivor")
                .unwrap()
                .segment_id
                .as_ref(),
            IN_MEMORY_SEGMENT_ID
        );

        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = store.flush_with_publisher(|_| -> Result<()> {
                panic!("injected direct publisher panic")
            });
        }));
        assert!(panicked.is_err());
        assert_eq!(
            store
                .memtable_shards
                .iter()
                .map(|shard| shard.lock().unwrap().len())
                .sum::<usize>(),
            1,
            "direct panic must restore exactly one retry owner"
        );

        let meta = store.flush().unwrap().expect("restored drain must retry");
        assert_eq!(meta.doc_count, 1);
        drop(store);

        let reopened = open_test_store(dir.path());
        assert_eq!(reopened.snapshot().segments.len(), 1);
        assert_eq!(
            reopened
                .version_map
                .get("direct-survivor")
                .unwrap()
                .segment_id
                .as_ref(),
            meta.id
        );
    }

    #[test]
    fn prepublication_rollback_cannot_recover_restored_nonmarker_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_test_store(dir.path());
        store
            .index("rollback-doc", serde_json::json!({"v": 1}))
            .unwrap();
        let drained = store.take_memtable_for_flush().unwrap();
        store.publication_failpoint.store(1, Ordering::Release);
        assert!(store
            .finalize_flush_with_publisher(&drained, |_| Ok(()))
            .is_err());
        store.publication_failpoint.store(0, Ordering::Release);

        let segments = dir.path().join("segments");
        let segment_id = std::fs::read_dir(&segments)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .find_map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                name.strip_suffix(".seg").map(str::to_owned)
            });
        assert!(segment_id.is_none(), "ordinary cleanup should remove data");

        // Model a crash image that retained non-marker files after the
        // directory fsync. No complete/ids evidence may accompany them.
        let fake_id = uuid::Uuid::new_v4().to_string();
        std::fs::write(segments.join(format!("{fake_id}.seg")), b"leftover").unwrap();
        std::fs::write(segments.join(format!("{fake_id}.sidx")), b"leftover").unwrap();
        assert!(!segments.join(format!("{fake_id}.complete")).exists());
        assert!(!segments.join(format!("{fake_id}.ids")).exists());
        drop(store);

        let reopened = open_test_store(dir.path());
        assert!(reopened
            .snapshot()
            .segments
            .iter()
            .all(|segment| segment.id != fake_id));
        assert!(!segments.join(format!("{fake_id}.seg")).exists());
    }

    #[test]
    fn partial_multi_input_disarm_aborts_merge_and_restarts_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_test_store(dir.path());
        store.index("merge-a", serde_json::json!({"v": 1})).unwrap();
        store.flush().unwrap();
        store.index("merge-b", serde_json::json!({"v": 2})).unwrap();
        store.flush().unwrap();
        let ids: Vec<_> = store
            .snapshot()
            .segments
            .iter()
            .map(|segment| segment.id.clone())
            .collect();
        assert_eq!(ids.len(), 2);
        store.orphan_disarm_fail_after.store(0, Ordering::Release);
        let executor = crate::merge::MergeExecutor::new(
            Arc::clone(&store),
            crate::merge::MergeConfig {
                io_rate_mb_per_sec: 0,
                ..Default::default()
            },
        );
        assert!(executor.execute_merge(&ids).is_err());
        assert_eq!(store.snapshot().segments.len(), 2);
        for id in &ids {
            assert!(!dir
                .path()
                .join("segments")
                .join(format!("{id}.complete"))
                .exists());
            assert!(store.open_segment(id).is_ok());
        }
        store
            .orphan_disarm_fail_after
            .store(usize::MAX, Ordering::Release);
        assert_eq!(
            IndexStore::load_snapshot(dir.path())
                .unwrap()
                .unwrap()
                .segments
                .len(),
            2,
            "failed merge must not change the persisted snapshot"
        );
        drop(store);

        let reopened = open_test_store(dir.path());
        assert_eq!(reopened.snapshot().segments.len(), 2);
        for id in &ids {
            assert!(reopened.open_segment(id).is_ok());
        }
        assert!(reopened.version_map.get("merge-a").is_some());
        assert!(reopened.version_map.get("merge-b").is_some());
    }

    fn rewrite_ids_as_legacy(segments: &Path, segment_id: &str, magic: &[u8; 4]) {
        let path = segments.join(format!("{segment_id}.ids"));
        let current = std::fs::read(&path).unwrap();
        assert_eq!(&current[..4], b"ZID3");
        let mut legacy = Vec::from(&magic[..]);
        legacy.extend_from_slice(&current[4..8]);
        if magic == b"ZID1" {
            legacy.extend_from_slice(&lz4_flex::decompress_size_prepended(&current[8..]).unwrap());
        } else {
            legacy.extend_from_slice(&current[8..]);
        }
        std::fs::write(path, legacy).unwrap();
        std::fs::remove_file(segments.join(format!("{segment_id}.complete"))).unwrap();
    }

    #[test]
    fn valid_zid1_and_zid2_orphans_recover_exactly_once() {
        for magic in [b"ZID1", b"ZID2"] {
            let dir = tempfile::tempdir().unwrap();
            let empty_snapshot;
            let segment_id;
            {
                let store = open_test_store(dir.path());
                store.save_snapshot().unwrap();
                empty_snapshot = std::fs::read(dir.path().join("snapshot.json")).unwrap();
                store
                    .index("legacy-doc", serde_json::json!({"v": 1}))
                    .unwrap();
                segment_id = store.flush().unwrap().unwrap().id;
            }
            rewrite_ids_as_legacy(&dir.path().join("segments"), &segment_id, magic);
            std::fs::write(dir.path().join("snapshot.json"), &empty_snapshot).unwrap();

            let reopened = open_test_store(dir.path());
            assert_eq!(reopened.snapshot().segments.len(), 1);
            assert_eq!(reopened.snapshot().segments[0].id, segment_id);
            assert_eq!(
                reopened
                    .version_map
                    .get("legacy-doc")
                    .unwrap()
                    .segment_id
                    .as_ref(),
                segment_id
            );
            drop(reopened);

            let reopened_again = open_test_store(dir.path());
            assert_eq!(reopened_again.snapshot().segments.len(), 1);
            assert_eq!(reopened_again.snapshot().segments[0].id, segment_id);
        }
    }

    #[test]
    fn snapshot_listed_legacy_segments_open_after_upgrade_without_complete_manifest() {
        for magic in [b"ZID1", b"ZID2"] {
            let dir = tempfile::tempdir().unwrap();
            let segment_id;
            {
                let store = open_test_store(dir.path());
                store
                    .index("legacy-doc", serde_json::json!({"v": 1}))
                    .unwrap();
                segment_id = store.flush().unwrap().unwrap().id;
            }
            rewrite_ids_as_legacy(&dir.path().join("segments"), &segment_id, magic);

            let reopened = open_test_store(dir.path());
            assert_eq!(reopened.snapshot().segments.len(), 1);
            assert_eq!(reopened.snapshot().segments[0].id, segment_id);
            assert_eq!(
                reopened
                    .open_segment(&segment_id)
                    .unwrap()
                    .header()
                    .doc_count,
                1
            );
            assert_eq!(
                reopened
                    .version_map
                    .get("legacy-doc")
                    .unwrap()
                    .segment_id
                    .as_ref(),
                segment_id
            );
        }
    }

    #[test]
    fn postpublication_maintenance_failures_retain_wal_and_never_duplicate() {
        for fail_snapshot in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let segment_id;
            {
                let store = open_test_store(dir.path());
                store.index("only", serde_json::json!({"v": 1})).unwrap();
                if fail_snapshot {
                    store.fail_next_snapshot_save.store(true, Ordering::Release);
                } else {
                    store
                        .fail_next_wal_maintenance
                        .store(true, Ordering::Release);
                }
                let meta = store
                    .flush()
                    .expect("post-publication maintenance is deferred, not a flush error")
                    .expect("one segment published");
                segment_id = meta.id;
                assert_eq!(store.snapshot().segments.len(), 1);
                assert_eq!(
                    store.version_map.get("only").unwrap().segment_id.as_ref(),
                    segment_id
                );
                assert!(
                    wal_bytes(&store).iter().any(|(_, bytes)| !bytes.is_empty()),
                    "deferred maintenance must retain a replayable WAL"
                );
                assert!(store.flush().unwrap().is_none(), "retry must not duplicate");
                assert_eq!(store.snapshot().segments.len(), 1);
            }

            let reopened = open_test_store(dir.path());
            let snap = reopened.snapshot();
            assert_eq!(snap.segments.len(), 1, "restart must recover exactly once");
            assert_eq!(snap.segments[0].id, segment_id);
            let live = reopened.version_map.get("only").unwrap();
            assert!(!live.deleted);
            assert_eq!(live.segment_id.as_ref(), segment_id);
            drop(snap);
            assert!(reopened.flush().unwrap().is_none());
            assert_eq!(reopened.snapshot().segments.len(), 1);
        }
    }

    #[test]
    fn publication_journal_rolls_back_before_rcu_and_commits_after_rcu() {
        for stage in 1u8..=4 {
            let dir = tempfile::tempdir().unwrap();
            let store = open_test_store(dir.path());
            store.index("only", serde_json::json!({"v": 1})).unwrap();
            let drained = store.take_memtable_for_flush().unwrap();
            store.publication_failpoint.store(stage, Ordering::Release);
            let outcome = store.finalize_flush_with_publisher(&drained, |_| Ok(()));

            if stage <= 3 {
                assert!(outcome.is_err(), "stage {stage} is pre-publication");
                assert!(store.snapshot().segments.is_empty());
                let current = store.version_map.get("only").unwrap();
                assert_eq!(
                    current.segment_id.as_ref(),
                    crate::version_map::IN_MEMORY_SEGMENT_ID
                );
                assert!(
                    std::fs::read_dir(dir.path().join("segments"))
                        .unwrap()
                        .flatten()
                        .next()
                        .is_none(),
                    "precommit rollback must remove the complete artifact family"
                );
            } else {
                let FlushFinalizeOutcome::Published {
                    meta,
                    maintenance_deferred,
                } = outcome.unwrap()
                else {
                    panic!("post-RCU panic must return Published")
                };
                assert!(maintenance_deferred);
                assert_eq!(store.snapshot().segments.len(), 1);
                assert_eq!(store.snapshot().segments[0].id, meta.id);
                assert_eq!(
                    store.version_map.get("only").unwrap().segment_id.as_ref(),
                    meta.id
                );
            }
            assert!(
                wal_bytes(&store).iter().any(|(_, bytes)| !bytes.is_empty()),
                "publication failpoint must retain WAL"
            );
            drop(store);
            let reopened = open_test_store(dir.path());
            assert!(reopened
                .version_map
                .get("only")
                .filter(|entry| !entry.deleted)
                .is_some());
            assert!(reopened.snapshot().segments.len() <= 1);
        }
    }

    #[test]
    fn publication_rollback_never_overwrites_newer_put_or_delete() {
        for stage in [5u8, 6u8] {
            let dir = tempfile::tempdir().unwrap();
            let store = open_test_store(dir.path());
            store.index("same", serde_json::json!({"v": 1})).unwrap();
            let drained = store.take_memtable_for_flush().unwrap();
            let old_seq = drained.entries[0].seq_no;
            store.publication_failpoint.store(stage, Ordering::Release);
            assert!(store
                .finalize_flush_with_publisher(&drained, |_| Ok(()))
                .is_err());
            let current = store.version_map.get("same").unwrap();
            assert_eq!(current.seq_no, old_seq + 1);
            assert_eq!(current.deleted, stage == 6);
            assert_eq!(
                current.segment_id.as_ref(),
                crate::version_map::IN_MEMORY_SEGMENT_ID
            );
            assert!(store.snapshot().segments.is_empty());
            assert!(std::fs::read_dir(dir.path().join("segments"))
                .unwrap()
                .flatten()
                .next()
                .is_none());
        }
    }

    #[test]
    fn raw_wal_batch_rejects_entire_invalid_batch_without_side_effects() {
        let invalid_payloads: &[&[u8]] = &[
            br#"{"truncated":"#,
            br#"{"valid":true} trailing"#,
            &[0xff, 0xfe, 0xfd],
        ];

        for (case, invalid) in invalid_payloads.iter().enumerate() {
            for bad_at in 0..3 {
                let dir = tempfile::tempdir().unwrap();
                let store = open_test_store(dir.path());
                let before_seq = store.current_seq_no();
                let before_wal = wal_bytes(&store);
                let mut docs = vec![
                    (
                        "first".to_owned(),
                        Arc::<[u8]>::from(br#"{"v":1}"#.as_slice()),
                    ),
                    (
                        "middle".to_owned(),
                        Arc::<[u8]>::from(br#"{"v":2}"#.as_slice()),
                    ),
                    (
                        "last".to_owned(),
                        Arc::<[u8]>::from(br#"{"v":3}"#.as_slice()),
                    ),
                ];
                docs[bad_at].1 = Arc::<[u8]>::from(*invalid);

                let error = IndexStore::validate_raw_batch(docs.clone()).unwrap_err();
                assert!(
                    matches!(
                        error,
                        StorageError::RawBatchValidation {
                            ref doc_id,
                            position,
                            ..
                        } if doc_id == &docs[bad_at].0 && position == bad_at + 1
                    ),
                    "case {case}, position {bad_at}: {error:?}"
                );
                let rendered = error.to_string();
                assert!(rendered.contains("Fix:"));
                assert!(rendered.contains("Related help:"));
                assert_eq!(store.current_seq_no(), before_seq);
                assert_eq!(wal_bytes(&store), before_wal);
                for (id, _) in &docs {
                    assert!(store.version_map.get(id).is_none(), "{id} became visible");
                }

                drop(store);
                let reopened = open_test_store(dir.path());
                assert_eq!(reopened.current_seq_no(), before_seq);
                for (id, _) in &docs {
                    assert!(
                        reopened.version_map.get(id).is_none(),
                        "{id} appeared after replay"
                    );
                }
            }
        }
    }

    #[test]
    fn raw_wal_batch_accepts_complete_scalar_object_and_array_values() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_test_store(dir.path());
        let docs = vec![
            ("scalar".to_owned(), Arc::<[u8]>::from(b"42".as_slice())),
            (
                "object".to_owned(),
                Arc::<[u8]>::from(br#"{"answer":42}"#.as_slice()),
            ),
            (
                "array".to_owned(),
                Arc::<[u8]>::from(br#"[1,2,3]"#.as_slice()),
            ),
        ];
        let start_seq = store.current_seq_no();
        let validated = IndexStore::validate_raw_batch(docs.clone()).unwrap();
        assert_eq!(
            store.wal_append_batch_raw(&validated).unwrap(),
            vec![start_seq, start_seq + 1, start_seq + 2]
        );
        for (id, _) in &docs {
            assert!(store.version_map.get(id).is_some(), "{id} not visible");
        }
        drop(store);

        let reopened = open_test_store(dir.path());
        for (id, _) in &docs {
            assert!(
                reopened.version_map.get(id).is_some(),
                "{id} missing after replay"
            );
        }
    }

    /// RC4 W1 #8 regression — bulk-during-flush + kill -9 must lose ZERO
    /// acked writes.
    ///
    /// Live repro this encodes (stream C evidence, 2026-07-12): 50 000-doc
    /// bulk A, `_flush` dispatched, 50-doc bulk B acked while A's flush
    /// finalize was in flight, kill -9 after the flush returned, restart →
    /// `total=50000`, bulk-B survivors **0/50**.  Root cause: flush-time
    /// WAL maintenance checkpointed every shard with a global max_seq
    /// (`current_seq_no()-1` / the fresh segment's max) + full file
    /// offset, then `prune()` deleted any checkpointed generation — B's
    /// WAL entries (memtable-only) were destroyed while B sat in RAM.
    ///
    /// In-process kill simulation: `drop(store)` without a flush is
    /// equivalent to SIGKILL for durability purposes — the memtable (RAM)
    /// is gone, and the WAL bytes that survive are exactly those the
    /// appends already pushed to the kernel (every batched append
    /// soft-flushes, so the userspace buffer is empty at kill time).
    #[test]
    fn bulk_during_flush_kill9_loses_zero_acked_writes() {
        let dir = tempfile::tempdir().unwrap();
        {
            let store = open_test_store(dir.path());

            // Bulk A: acked, then drained for a flush (segment write "in
            // flight" — this is the `_flush` racing point).
            for i in 0..100 {
                store
                    .index(format!("a{i}"), serde_json::json!({"v": i}))
                    .unwrap();
            }
            let drained = store.take_memtable_for_flush().unwrap();

            // Bulk B: 50 docs acked AFTER the drain — they miss the
            // in-flight segment and live only in WAL + memtable.
            for i in 0..50 {
                store
                    .index(format!("b{i}"), serde_json::json!({"v": 100000 + i}))
                    .unwrap();
            }

            // Finalize A's flush — runs the gated WAL maintenance
            // (pre-fix: checkpoint covering B + rotate + prune = B's WAL
            // destroyed).
            store
                .finalize_flush_with_publisher(&drained, |_| Ok(()))
                .unwrap();
            // The user-visible flush boundary forces maintenance again
            // (pre-fix with `current_seq_no() - 1`).
            store.force_wal_maintenance().unwrap();

            // kill -9.
            drop(store);
        }

        // Restart: every acked write must be recoverable.
        let store2 = open_test_store(dir.path());
        for i in 0..100 {
            let e = store2.version_map.get(&format!("a{i}"));
            assert!(
                e.map(|e| !e.deleted).unwrap_or(false),
                "flushed doc a{i} lost after kill+restart"
            );
        }
        let mut lost = Vec::new();
        for i in 0..50 {
            let alive = store2
                .version_map
                .get(&format!("b{i}"))
                .map(|e| !e.deleted)
                .unwrap_or(false);
            if !alive {
                lost.push(i);
            }
        }
        assert!(
            lost.is_empty(),
            "acked bulk-during-flush docs lost after kill -9: {}/50 (ids {:?})",
            lost.len(),
            lost
        );
    }

    /// #3324 — a WAL maintenance pass holds a shard's WAL mutex only to
    /// rotate. The fsync, decode, checkpoint and prune of the frozen
    /// generation run without it, so an append to the shard completes while
    /// the pass is parked there. Before, the pass held the mutex across four
    /// fsyncs and every append (and the search waiting on that append's
    /// publication bracket) waited for the disk.
    #[test]
    fn appends_complete_while_wal_maintenance_works_on_a_frozen_generation() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_test_store(dir.path());
        for i in 0..50 {
            store
                .index(format!("flushed{i}"), serde_json::json!({"v": i}))
                .unwrap();
        }
        store.flush().unwrap().expect("segment");
        // Unflushed, so the frozen generation keeps an unproven entry.
        store
            .index("pending", serde_json::json!({"v": -1}))
            .unwrap();
        let pause = Arc::new(std::sync::Barrier::new(2));
        *store.frozen_work_pause.lock().unwrap() = Some(Arc::clone(&pause));
        let maintenance = {
            let store = Arc::clone(&store);
            std::thread::spawn(move || store.force_wal_maintenance())
        };
        pause.wait();
        // The pass is parked between its rotation and its fsync.
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let appender = {
            let store = Arc::clone(&store);
            std::thread::spawn(move || {
                for i in 0..20 {
                    store
                        .index(format!("during{i}"), serde_json::json!({"v": i}))
                        .unwrap();
                }
                done_tx.send(()).unwrap();
            })
        };
        let appended = done_rx.recv_timeout(std::time::Duration::from_secs(10));
        *store.frozen_work_pause.lock().unwrap() = None;
        pause.wait();
        maintenance.join().unwrap().unwrap();
        appender.join().unwrap();
        assert!(
            appended.is_ok(),
            "appends waited on WAL maintenance's frozen-generation work"
        );
        // Nothing acked was pruned: reopen and replay.
        drop(store);
        let reopened = open_test_store(dir.path());
        for id in std::iter::once("pending".to_string())
            .chain((0..20).map(|i| format!("during{i}")))
            .chain((0..50).map(|i| format!("flushed{i}")))
        {
            assert!(
                reopened
                    .version_map
                    .get(&id)
                    .map(|e| !e.deleted)
                    .unwrap_or(false),
                "{id} lost after maintenance + reopen"
            );
        }
    }

    /// RC4 W1 #8 — after everything is flushed and maintenance runs, the
    /// verified prune must still reclaim the WAL (no retention leak from
    /// the new conservatism).
    #[test]
    fn verified_prune_still_reclaims_fully_flushed_wal() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_test_store(dir.path());
        for i in 0..100 {
            store
                .index(format!("d{i}"), serde_json::json!({"v": i}))
                .unwrap();
        }
        store.flush().unwrap().expect("segment");
        store.force_wal_maintenance().unwrap();

        // All docs are segment-resident → every generation must be gone
        // except the fresh empty active one.
        let wal_dir = store.wal_dir();
        let mut wal_bytes = 0u64;
        let mut wal_files = 0usize;
        for entry in walk_wal_files(&wal_dir) {
            wal_files += 1;
            wal_bytes += entry;
        }
        // Each surviving file may only be an empty active generation
        // (16-byte header).
        assert!(
            wal_bytes <= wal_files as u64 * 16,
            "fully-flushed WAL not reclaimed: {wal_files} files, {wal_bytes} bytes"
        );
    }

    /// RC4 W1 #8 follow-up — a generation frozen with unproven entries is
    /// retained via the verdict cache (no re-decode on later ticks) and
    /// pruned by the cached-pairs recheck once a later flush makes its
    /// entries durable.
    #[test]
    fn prune_cache_reclaims_after_late_flush() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_test_store(dir.path());

        for i in 0..20 {
            store
                .index(format!("a{i}"), serde_json::json!({"v": i}))
                .unwrap();
        }
        let drained = store.take_memtable_for_flush().unwrap();
        // Acked while the flush is in flight — unproven at maintenance #1.
        for i in 0..10 {
            store
                .index(format!("late{i}"), serde_json::json!({"v": i}))
                .unwrap();
        }
        store
            .finalize_flush_with_publisher(&drained, |_| Ok(()))
            .unwrap();
        store.force_wal_maintenance().unwrap();

        // The late docs' generation must be retained (bytes on disk).
        let retained: u64 = walk_wal_files(&store.wal_dir()).iter().sum();
        assert!(
            retained > walk_wal_files(&store.wal_dir()).len() as u64 * 16,
            "late docs' WAL generation must be retained while unflushed"
        );

        // A later flush makes them durable; the cached-pairs recheck must
        // then reclaim everything.
        store.flush().unwrap().expect("late docs flush");
        store.force_wal_maintenance().unwrap();
        let files = walk_wal_files(&store.wal_dir());
        let bytes: u64 = files.iter().sum();
        assert!(
            bytes <= files.len() as u64 * 16,
            "WAL not reclaimed after late flush: {} files, {bytes} bytes",
            files.len()
        );

        // And nothing was lost.
        drop(store);
        let store2 = open_test_store(dir.path());
        for i in 0..10 {
            assert!(
                store2
                    .version_map
                    .get(&format!("late{i}"))
                    .map(|e| !e.deleted)
                    .unwrap_or(false),
                "late{i} lost"
            );
        }
    }

    /// #320 — the WAL-consumer retention floor must be honoured by the prune
    /// pass the ENGINE runs, which is `wal_maintain_all_verified`, not
    /// `WalWriter::prune_verified`.
    ///
    /// `prune_verified` has no production caller anywhere in the tree
    /// (`rg 'prune_verified\('` hits `wal.rs` and its own unit tests only), so
    /// a floor implemented and unit-tested there alone was decoration: on a
    /// live node every rotated generation was still deleted the moment a flush
    /// made it redundant, and a tap whose target was down for longer than one
    /// flush interval still lost entries.
    ///
    /// Fails before the fix with `rotated after maintenance: 0`.
    #[test]
    fn the_retention_floor_holds_generations_through_engine_wal_maintenance() {
        fn rotated_wal_files(store: &IndexStore) -> usize {
            // One file per shard is the ACTIVE generation and is never a prune
            // candidate; everything beyond that is retained-rotated.
            walk_wal_files(&store.wal_dir()).len() - store.wal_min_retained_generations().len()
        }

        // Control: the default floor of 0 reclaims everything it can prove
        // durable, exactly as before this change.
        let bare_dir = tempfile::tempdir().unwrap();
        let bare = open_test_store(bare_dir.path());
        for round in 0..4 {
            for i in 0..5 {
                bare.index(format!("b{round}_{i}"), serde_json::json!({"v": i}))
                    .unwrap();
            }
            bare.flush().unwrap();
            bare.force_wal_maintenance().unwrap();
        }
        assert_eq!(
            rotated_wal_files(&bare),
            0,
            "floor 0 must keep pruning to the active generation, files: {:?}",
            walk_wal_files(&bare.wal_dir())
        );

        // Floor 2: the newest two rotated generations survive every
        // maintenance pass, so a consumer two generations behind still finds
        // its entries.
        let dir = tempfile::tempdir().unwrap();
        let store = open_test_store(dir.path());
        store.set_wal_min_retained_generations(2);
        for round in 0..4 {
            for i in 0..5 {
                store
                    .index(format!("d{round}_{i}"), serde_json::json!({"v": i}))
                    .unwrap();
            }
            store.flush().unwrap();
            store.force_wal_maintenance().unwrap();
        }
        let retained = rotated_wal_files(&store);
        assert_eq!(
            retained,
            2 * store.wal_min_retained_generations().len(),
            "the floor must hold 2 rotated generations per shard through the maintenance \
             path the engine actually runs; files on disk: {:?}",
            walk_wal_files(&store.wal_dir())
        );

        // And it is a floor, not a lease: it holds the same two however many
        // more passes run, so a stalled consumer cannot grow the WAL without
        // bound.
        for _ in 0..3 {
            store.force_wal_maintenance().unwrap();
        }
        assert_eq!(
            rotated_wal_files(&store),
            retained,
            "a floor must not grow with the number of maintenance passes"
        );

        // Lowering it back to 0 releases them on the next pass — the knob is
        // live in both directions.
        store.set_wal_min_retained_generations(0);
        store.force_wal_maintenance().unwrap();
        assert_eq!(
            rotated_wal_files(&store),
            0,
            "clearing the floor must release the held generations, files: {:?}",
            walk_wal_files(&store.wal_dir())
        );
    }

    /// RC4 W2 #14 regression — a plain, never-re-indexed DELETE must not
    /// pin its WAL shard forever.  Pre-fix: the delete's tombstone lived
    /// only in RAM + WAL, `sweep_pending_deletes` never unpinned it, and
    /// maintenance skipped the shard for the life of the process (live
    /// repro: single-shard WAL grew 866 KB → 3.06 MB across 6 flushed
    /// rounds, control index pruned to 16 B).  Post-fix the flush writes
    /// a seq-aware ZTB2 tombstone, the version map repoints it
    /// segment-resident, sweep unpins, prune reclaims — and the delete
    /// STAYS durable across BOTH the first and second restart (the
    /// second restart is the resurrection trap: no WAL entry left).
    #[test]
    fn plain_delete_unpins_wal_and_stays_deleted_across_restarts() {
        let dir = tempfile::tempdir().unwrap();
        {
            let store = open_test_store(dir.path());
            for i in 0..50 {
                store
                    .index(format!("d{i}"), serde_json::json!({"v": i}))
                    .unwrap();
            }
            store.flush().unwrap().expect("segment");

            // The plain delete — tombstone only, never re-indexed.
            store.delete("d7").unwrap().expect("d7 existed");

            // Flush drains the delete into a ZTB2 tombstone section;
            // maintenance must then be able to unpin + reclaim the WAL.
            for i in 50..60 {
                store
                    .index(format!("d{i}"), serde_json::json!({"v": i}))
                    .unwrap();
            }
            store.flush().unwrap().expect("segment 2");
            store.force_wal_maintenance().unwrap();

            let files = walk_wal_files(&store.wal_dir());
            let bytes: u64 = files.iter().sum();
            assert!(
                bytes <= files.len() as u64 * 16,
                "delete-bearing WAL must be reclaimed once the tombstone is \
                 segment-resident (pre-fix: pinned forever): {} files, {bytes} bytes",
                files.len()
            );
            drop(store);
        }

        // Restart 1: the delete must hold WITHOUT its WAL entry.
        {
            let store2 = open_test_store(dir.path());
            let e = store2.version_map.get("d7");
            assert!(
                e.map(|e| e.deleted).unwrap_or(true),
                "d7 resurrected after restart 1 (tombstone not rebuilt from segment)"
            );
            assert!(
                store2
                    .version_map
                    .get("d8")
                    .map(|e| !e.deleted)
                    .unwrap_or(false),
                "sibling doc d8 must stay live"
            );
            drop(store2);
        }
        // Restart 2 (the resurrection trap when durability leaned on a
        // replayed-then-repinned WAL entry).
        let store3 = open_test_store(dir.path());
        assert!(
            store3
                .version_map
                .get("d7")
                .map(|e| e.deleted)
                .unwrap_or(true),
            "d7 resurrected after restart 2"
        );
        for i in [0usize, 8, 49, 59] {
            assert!(
                store3
                    .version_map
                    .get(&format!("d{i}"))
                    .map(|e| !e.deleted)
                    .unwrap_or(false),
                "live doc d{i} lost"
            );
        }
    }

    /// RC4 W2 #14 — engine-path shape: the delete's tombstone never flows
    /// through a data flush (the engine drains its own memtable), so
    /// maintenance itself must persist it (tombstone-only segment) and
    /// then reclaim the WAL.  Survives restart with the WAL gone.
    #[test]
    fn maintenance_persists_pending_tombstones_without_data_flush() {
        let dir = tempfile::tempdir().unwrap();
        {
            let store = open_test_store(dir.path());
            for i in 0..20 {
                store
                    .index(format!("e{i}"), serde_json::json!({"v": i}))
                    .unwrap();
            }
            store.flush().unwrap().expect("segment");
            store.force_wal_maintenance().unwrap();

            // Delete with NO subsequent data flush — only maintenance runs
            // (the engine flush path never hands deletes to finalize).
            store.delete("e3").unwrap().expect("e3 existed");
            store.force_wal_maintenance().unwrap();

            let files = walk_wal_files(&store.wal_dir());
            let bytes: u64 = files.iter().sum();
            assert!(
                bytes <= files.len() as u64 * 16,
                "maintenance must persist the pending tombstone and reclaim \
                 the WAL: {} files, {bytes} bytes",
                files.len()
            );
            // A tombstone-only segment must be registered.
            let snap = store.snapshot.load();
            assert!(
                snap.segments
                    .iter()
                    .any(|m| m.doc_count == 0 && m.has_tombstones),
                "tombstone-only segment missing from snapshot"
            );
            drop(store);
        }

        let store2 = open_test_store(dir.path());
        assert!(
            store2
                .version_map
                .get("e3")
                .map(|e| e.deleted)
                .unwrap_or(true),
            "e3 resurrected after restart (tombstone-only segment not applied)"
        );
        assert!(
            store2
                .version_map
                .get("e4")
                .map(|e| !e.deleted)
                .unwrap_or(false),
            "sibling doc e4 must stay live"
        );
    }

    /// RC4 W2 #14 — crash-window coverage: a tombstone-only segment left
    /// ORPHANED (crash between the WAL prune and `save_snapshot`) must be
    /// resurrected on reopen, not GC'd — with the WAL entry pruned it is
    /// the only remaining record of the delete.
    #[test]
    fn orphan_tombstone_only_segment_is_resurrected() {
        let dir = tempfile::tempdir().unwrap();
        let snapshot_backup;
        {
            let store = open_test_store(dir.path());
            for i in 0..10 {
                store
                    .index(format!("o{i}"), serde_json::json!({"v": i}))
                    .unwrap();
            }
            store.flush().unwrap().expect("segment");
            store.force_wal_maintenance().unwrap();
            // Snapshot state BEFORE the delete becomes segment-durable.
            snapshot_backup = std::fs::read(dir.path().join("snapshot.json")).unwrap();

            store.delete("o5").unwrap().expect("o5 existed");
            store.force_wal_maintenance().unwrap(); // persists tombstone + prunes WAL
            drop(store);
        }
        // Simulate the crash window: the persisted snapshot never saw the
        // tombstone-only segment (WAL already pruned).
        std::fs::write(dir.path().join("snapshot.json"), &snapshot_backup).unwrap();

        let store2 = open_test_store(dir.path());
        assert!(
            store2
                .version_map
                .get("o5")
                .map(|e| e.deleted)
                .unwrap_or(true),
            "o5 resurrected: orphan tombstone-only segment was not recovered"
        );
        assert!(
            store2
                .version_map
                .get("o4")
                .map(|e| !e.deleted)
                .unwrap_or(false),
            "sibling doc o4 must stay live"
        );
    }

    fn walk_wal_files(root: &Path) -> Vec<u64> {
        let mut sizes = Vec::new();
        let mut dirs = vec![root.to_path_buf()];
        while let Some(d) = dirs.pop() {
            let Ok(rd) = std::fs::read_dir(&d) else {
                continue;
            };
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    dirs.push(p);
                } else if p.extension().map(|x| x == "wal").unwrap_or(false) {
                    sizes.push(e.metadata().map(|m| m.len()).unwrap_or(0));
                }
            }
        }
        sizes
    }

    #[test]
    fn index_and_flush() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_test_store(dir.path());

        store
            .index("doc-1", serde_json::json!({"title": "hello"}))
            .unwrap();
        store
            .index("doc-2", serde_json::json!({"title": "world"}))
            .unwrap();

        let meta = store.flush().unwrap().expect("flush produced a segment");
        assert_eq!(meta.doc_count, 2);

        let snap = store.snapshot();
        assert_eq!(snap.segments.len(), 1);
        assert_eq!(snap.generation, 1);
    }

    #[test]
    fn empty_flush_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_test_store(dir.path());
        assert!(store.flush().unwrap().is_none());
    }

    #[test]
    fn delete_tombstones_segment() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_test_store(dir.path());

        store.index("doc-1", serde_json::json!({})).unwrap();
        store.delete("doc-1").unwrap();

        let meta = store.flush().unwrap().unwrap();
        assert!(meta.has_tombstones);
    }

    #[test]
    fn version_map_updated_after_flush() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_test_store(dir.path());

        store.index("doc-1", serde_json::json!({})).unwrap();
        let meta = store.flush().unwrap().unwrap();

        let entry = store.version_map.get("doc-1").unwrap();
        assert_eq!(&*entry.segment_id, meta.id.as_str());
    }

    #[test]
    fn multiple_flushes_accumulate_segments() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_test_store(dir.path());

        for i in 0..3 {
            store
                .index(format!("doc-{i}"), serde_json::json!({"i": i}))
                .unwrap();
            store.flush().unwrap();
        }

        let snap = store.snapshot();
        assert_eq!(snap.segments.len(), 3);
        assert_eq!(snap.generation, 3);
    }

    #[test]
    fn snapshot_persisted_and_loaded() {
        let dir = tempfile::tempdir().unwrap();

        {
            let store = open_test_store(dir.path());
            store.index("doc-1", serde_json::json!({"x": 1})).unwrap();
            store.flush().unwrap();
        }

        // Re-open
        let store2 = open_test_store(dir.path());
        let snap = store2.snapshot();
        // Segments from the persisted snapshot should be loaded back
        assert_eq!(snap.segments.len(), 1);
    }

    /// A partial delete of the index directory leaves `snapshot.json` naming
    /// a segment whose `.seg` is gone and whose `.ids` sidecar survived.
    /// Reopening used to rebuild the version map from that sidecar and then
    /// fail every `_search` with `Segment … not found` — the `--fresh`
    /// catalog read-back after a wiped brain data dir. The missing id is
    /// dropped; a sibling segment that is still on disk stays readable.
    #[test]
    fn reopen_drops_a_snapshot_segment_whose_file_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let kept_id;
        let missing_id;
        {
            let store = open_test_store(dir.path());
            store.index("kept", serde_json::json!({"k": 1})).unwrap();
            kept_id = store.flush().unwrap().unwrap().id;
            store.index("gone", serde_json::json!({"k": 2})).unwrap();
            let gone = store.flush().unwrap().unwrap();
            missing_id = gone.id.clone();
            store.force_wal_maintenance().unwrap();
            let snap = store.snapshot();
            assert!(
                snap.segments.iter().any(|meta| meta.id == missing_id),
                "the segment must be published before its file is removed"
            );
            let seg_path = dir.path().join("segments").join(&gone.seg_path);
            std::fs::remove_file(&seg_path).unwrap();
            assert!(
                dir.path()
                    .join("segments")
                    .join(format!("{missing_id}.ids"))
                    .exists(),
                "the sidecar that used to resurrect the dangling id must still be there"
            );
        }

        let store = open_test_store(dir.path());
        {
            let snap = store.snapshot();
            let ids: Vec<&str> = snap.segments.iter().map(|meta| meta.id.as_str()).collect();
            assert!(
                ids.iter().all(|id| *id != missing_id.as_str()),
                "a missing segment file must not stay in the snapshot: {ids:?}"
            );
            assert!(
                snap.segments.iter().any(|meta| meta.id == kept_id),
                "a sibling segment whose file is present must stay"
            );
        }
        let kept = store.version_map.get("kept").expect("kept doc");
        assert_eq!(&*kept.segment_id, kept_id.as_str());
        assert!(!kept.deleted, "the surviving document must still be live");
        match store.version_map.get("gone") {
            None => {}
            Some(entry) => {
                assert_ne!(
                    &*entry.segment_id,
                    missing_id.as_str(),
                    "the version map must not point at the missing segment"
                );
            }
        }
        store
            .open_segment_arc(&kept_id)
            .expect("the surviving segment file opens");
        store.index("fresh", serde_json::json!({"k": 3})).unwrap();
        let fresh = store.flush().unwrap().unwrap();
        store
            .open_segment_arc(&fresh.id)
            .expect("a segment written after the repair opens");

        drop(store);
        let again = open_test_store(dir.path());
        assert!(
            again
                .snapshot()
                .segments
                .iter()
                .all(|meta| meta.id != missing_id),
            "the repaired snapshot must stay repaired across a second open"
        );
        assert!(again.version_map.get("kept").is_some());
        assert!(again.version_map.get("fresh").is_some());
    }

    #[test]
    fn open_segment_reader() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_test_store(dir.path());

        store
            .index("doc-1", serde_json::json!({"hello": "world"}))
            .unwrap();
        let meta = store.flush().unwrap().unwrap();

        let reader = store.open_segment(&meta.id).unwrap();
        assert_eq!(reader.header().doc_count, 1);
    }

    // ── Object-store backed flush tests (issue #965) ──────────────────────────
    //
    // Every test here uses `SimulatedObjectStore`: a directory that mirrors
    // the key hierarchy a real bucket would hold. No cloud credential is
    // ever involved (the same rule as `XERJ_TEST_OBJECT_STORE_DIR` on the
    // engine side).

    /// Open an object-store-mode store over `data_dir` backed by `backend`.
    /// The `cache_dir` is throwaway and DORMANT (#965): families materialize
    /// in `data_dir/segments`.
    fn open_object_store(data_dir: &Path, backend: &Arc<dyn StorageBackend>) -> Arc<IndexStore> {
        let cache = tempfile::tempdir().unwrap();
        IndexStore::open(
            data_dir,
            IndexStoreConfig {
                sync_mode: SyncMode::Batched,
                storage_mode: StorageMode::ObjectStore {
                    backend: Arc::clone(backend),
                    cache_dir: cache.keep(),
                },
                ..Default::default()
            },
        )
        .unwrap()
    }

    /// The concrete simulated store plus its `dyn` handle, so tests can both
    /// assert on bucket contents by key and tamper with the bytes on disk.
    fn simulated_backend(
        s3_dir: &Path,
    ) -> (
        crate::backend::SimulatedObjectStore,
        Arc<dyn StorageBackend>,
    ) {
        let sim = crate::backend::SimulatedObjectStore::new(s3_dir, "test-bucket", "xerj/");
        let backend: Arc<dyn StorageBackend> = Arc::new(sim.clone());
        (sim, backend)
    }

    /// Every local file of one segment's family (anything named
    /// `{segment_id}.*`), for wiping the local copy to force hydration.
    fn local_family_files(data_dir: &Path, segment_id: &str) -> Vec<PathBuf> {
        std::fs::read_dir(data_dir.join("segments"))
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(segment_id))
            })
            .collect()
    }

    /// The bucket catalogue, parsed.
    async fn bucket_catalog(backend: &Arc<dyn StorageBackend>) -> IndexSnapshot {
        let bytes = backend
            .read_range(crate::bundle::CATALOG_KEY, 0, u64::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn catalog_ids(snap: &IndexSnapshot) -> Vec<String> {
        snap.segments.iter().map(|m| m.id.to_string()).collect()
    }

    /// Two stores publishing to ONE bucket prefix (two nodes writing one
    /// index — outside the single-writer contract). Before the conditional
    /// catalogue PUT the second publish silently overwrote the first
    /// writer's catalogue, and the first writer's segment vanished from the
    /// bucket view. Now the second publish is refused, the catalogue keeps
    /// the first writer's generation, and the loser fences itself: writes
    /// refuse, bucket deletes stop, and its data directory refuses to reopen
    /// until an operator moves it aside.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_second_writer_on_one_prefix_is_refused_and_fenced() {
        let s3_dir = tempfile::tempdir().unwrap();
        let (_sim, backend) = simulated_backend(s3_dir.path());

        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let a = open_object_store(dir_a.path(), &backend);
        a.index("a-1", serde_json::json!({"w": "a"})).unwrap();
        a.flush().unwrap().unwrap();

        // B boots from A's catalogue: same view, same version.
        let b = open_object_store(dir_b.path(), &backend);
        assert_eq!(b.snapshot().segments.len(), 1);

        // A moves the catalogue on.
        a.index("a-2", serde_json::json!({"w": "a"})).unwrap();
        a.flush().unwrap().unwrap();
        let after_a = bucket_catalog(&backend).await;
        assert_eq!(after_a.segments.len(), 2);

        // B, still holding the version it booted from, publishes.
        b.index("b-1", serde_json::json!({"w": "b"})).unwrap();
        let b_meta = b.flush().unwrap().unwrap();

        let after_b = bucket_catalog(&backend).await;
        assert_eq!(
            after_b.generation, after_a.generation,
            "the second writer must not move the catalogue"
        );
        assert_eq!(
            catalog_ids(&after_b),
            catalog_ids(&after_a),
            "the catalogue must still be exactly the first writer's"
        );
        assert!(!catalog_ids(&after_b).contains(&b_meta.id.to_string()));

        // The loser is fenced: writes refuse with the conflict, loudly.
        assert!(b.is_writer_fenced());
        let err = b
            .index("b-2", serde_json::json!({"w": "b"}))
            .expect_err("a fenced store must refuse writes");
        assert!(
            matches!(err, StorageError::CatalogConflict(_)),
            "unexpected error: {err}"
        );
        assert!(
            err.to_string().contains("move the index directory"),
            "{err}"
        );
        assert!(b.delete("a-1").is_err());
        assert!(b.wal_append_index("b-3", &serde_json::json!({})).is_err());
        // Reads keep working.
        assert_eq!(b.snapshot().segments.len(), 2);

        // A fenced store never deletes bucket objects: the winner's
        // catalogue still names the segment both views share.
        let shared = catalog_ids(&after_a)[0].clone();
        b.delete_segment_files(std::slice::from_ref(&shared));
        assert!(
            backend
                .exists(&crate::bundle::bundle_key(&shared))
                .await
                .unwrap(),
            "a fenced store must not delete a bundle the winner's catalogue names"
        );

        // The winner keeps writing.
        assert!(!a.is_writer_fenced());
        a.index("a-3", serde_json::json!({"w": "a"})).unwrap();
        a.flush().unwrap().unwrap();
        assert_eq!(bucket_catalog(&backend).await.segments.len(), 3);

        // The loser's directory refuses to reopen (a restart must not adopt
        // its divergent view over the winner's catalogue)…
        drop(b);
        assert!(dir_b.path().join(OBJECT_STORE_FENCE_FILE).exists());
        let reopen = IndexStore::open(
            dir_b.path(),
            IndexStoreConfig {
                sync_mode: SyncMode::Batched,
                storage_mode: StorageMode::ObjectStore {
                    backend: Arc::clone(&backend),
                    cache_dir: tempfile::tempdir().unwrap().keep(),
                },
                ..Default::default()
            },
        );
        match reopen {
            Err(StorageError::CatalogConflict(msg)) => {
                assert!(msg.contains(OBJECT_STORE_FENCE_FILE), "{msg}")
            }
            Err(other) => panic!("expected CatalogConflict, got {other}"),
            Ok(_) => panic!("a fenced directory must refuse to open"),
        }

        // …and the documented recovery works: a fresh directory hydrates the
        // winner's view and can write.
        let dir_c = tempfile::tempdir().unwrap();
        let c = open_object_store(dir_c.path(), &backend);
        assert_eq!(c.snapshot().segments.len(), 3);
        drop(a);
        c.index("c-1", serde_json::json!({"w": "c"})).unwrap();
        c.flush().unwrap().unwrap();
        assert_eq!(bucket_catalog(&backend).await.segments.len(), 4);
    }

    /// A stale writer: node A publishes, goes away, node B takes over from
    /// the bucket and publishes, then A comes back with a local snapshot
    /// whose generation is AHEAD of the bucket's (A had deferred publishes).
    /// The boot rule "higher generation wins" would adopt A's view and its
    /// next publish would overwrite B's catalogue. The base-version check
    /// refuses the open instead. The control half: with no other writer in
    /// between, the same ahead-of-bucket local snapshot (this node's own
    /// deferred publish) still opens and adopts, as before.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stale_writer_whose_local_view_is_ahead_refuses_to_open() {
        fn bump_local_generation(dir: &Path, to: u64) {
            let path = dir.join("snapshot.json");
            let mut snap: IndexSnapshot =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            snap.generation = to;
            std::fs::write(&path, serde_json::to_vec(&snap).unwrap()).unwrap();
        }

        // Control: own deferred publish → opens and adopts.
        {
            let s3_dir = tempfile::tempdir().unwrap();
            let (_sim, backend) = simulated_backend(s3_dir.path());
            let dir_a = tempfile::tempdir().unwrap();
            {
                let a = open_object_store(dir_a.path(), &backend);
                a.index("a-1", serde_json::json!({})).unwrap();
                a.flush().unwrap().unwrap();
            }
            bump_local_generation(dir_a.path(), 100);
            let a = open_object_store(dir_a.path(), &backend);
            a.index("a-2", serde_json::json!({})).unwrap();
            a.flush().unwrap().unwrap();
            assert!(!a.is_writer_fenced());
            assert!(bucket_catalog(&backend).await.generation > 100);
        }

        let s3_dir = tempfile::tempdir().unwrap();
        let (_sim, backend) = simulated_backend(s3_dir.path());
        let dir_a = tempfile::tempdir().unwrap();
        {
            let a = open_object_store(dir_a.path(), &backend);
            a.index("a-1", serde_json::json!({})).unwrap();
            a.flush().unwrap().unwrap();
        }
        {
            let dir_b = tempfile::tempdir().unwrap();
            let b = open_object_store(dir_b.path(), &backend);
            b.index("b-1", serde_json::json!({})).unwrap();
            b.flush().unwrap().unwrap();
        }
        let before = bucket_catalog(&backend).await;
        bump_local_generation(dir_a.path(), 100);
        let reopen = IndexStore::open(
            dir_a.path(),
            IndexStoreConfig {
                sync_mode: SyncMode::Batched,
                storage_mode: StorageMode::ObjectStore {
                    backend: Arc::clone(&backend),
                    cache_dir: tempfile::tempdir().unwrap().keep(),
                },
                ..Default::default()
            },
        );
        match reopen {
            Err(StorageError::CatalogConflict(msg)) => {
                assert!(msg.contains("another writer has published"), "{msg}")
            }
            Err(other) => panic!("expected CatalogConflict, got {other}"),
            Ok(_) => panic!("a stale writer ahead of the bucket must refuse to open"),
        }
        let after = bucket_catalog(&backend).await;
        assert_eq!(after.generation, before.generation);
        assert_eq!(catalog_ids(&after), catalog_ids(&before));
    }

    /// The conditional PUT's own retry: the first attempt landed but its
    /// response was lost, so the retried attempt is refused (the object
    /// "changed" — to our own bytes). That must count as success, not as
    /// another writer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lost_response_on_the_catalogue_put_is_not_a_conflict() {
        struct LostFirstResponse {
            inner: crate::backend::SimulatedObjectStore,
            armed: std::sync::atomic::AtomicBool,
        }
        #[async_trait::async_trait]
        impl StorageBackend for LostFirstResponse {
            async fn read_range(&self, p: &str, o: u64, l: u64) -> Result<bytes::Bytes> {
                self.inner.read_range(p, o, l).await
            }
            async fn write(&self, p: &str, d: &[u8]) -> Result<()> {
                self.inner.write(p, d).await
            }
            async fn delete(&self, p: &str) -> Result<()> {
                self.inner.delete(p).await
            }
            async fn exists(&self, p: &str) -> Result<bool> {
                self.inner.exists(p).await
            }
            async fn list(&self, p: &str) -> Result<Vec<String>> {
                self.inner.list(p).await
            }
            async fn metadata(&self, p: &str) -> Result<crate::backend::FileMetadata> {
                self.inner.metadata(p).await
            }
            fn supports_conditional_write(&self) -> bool {
                true
            }
            async fn read_with_etag(&self, p: &str) -> Result<(bytes::Bytes, Option<String>)> {
                self.inner.read_with_etag(p).await
            }
            async fn write_conditional(
                &self,
                p: &str,
                d: &[u8],
                c: crate::backend::WriteCondition,
            ) -> Result<crate::backend::ConditionalWrite> {
                let out = self.inner.write_conditional(p, d, c).await?;
                if self.armed.swap(false, Ordering::SeqCst) {
                    // Landed, but the caller is told 412.
                    return Ok(crate::backend::ConditionalWrite::PreconditionFailed);
                }
                Ok(out)
            }
        }

        let s3_dir = tempfile::tempdir().unwrap();
        let sim = crate::backend::SimulatedObjectStore::new(s3_dir.path(), "b", "xerj/");
        let flaky = Arc::new(LostFirstResponse {
            inner: sim,
            armed: std::sync::atomic::AtomicBool::new(false),
        });
        let backend: Arc<dyn StorageBackend> = flaky.clone();
        let dir = tempfile::tempdir().unwrap();
        let store = open_object_store(dir.path(), &backend);
        store.index("d-1", serde_json::json!({})).unwrap();
        store.flush().unwrap().unwrap();

        flaky.armed.store(true, Ordering::SeqCst);
        store.index("d-2", serde_json::json!({})).unwrap();
        store.flush().unwrap().unwrap();
        assert!(
            !store.is_writer_fenced(),
            "our own landed write is not a conflict"
        );
        assert_eq!(bucket_catalog(&backend).await.segments.len(), 2);

        // And the store kept the right version: the next publish matches.
        store.index("d-3", serde_json::json!({})).unwrap();
        store.flush().unwrap().unwrap();
        assert!(!store.is_writer_fenced());
        assert_eq!(bucket_catalog(&backend).await.segments.len(), 3);
    }

    /// Fault modes for [`AmbiguousCatalog`].
    const CATALOG_PASS: u8 = 0;
    /// The next conditional catalogue PUT lands, then the caller gets an
    /// error (every retry timed out after the first attempt committed).
    const CATALOG_LAND_THEN_ERR: u8 = 1;
    /// Every conditional catalogue PUT errors without landing.
    const CATALOG_ERR_NO_LAND: u8 = 2;

    /// A simulated bucket whose conditional catalogue PUT can be made to
    /// land and still report an error — the lost-response case where the
    /// retries end in timeouts or 5xx rather than a 412.
    struct AmbiguousCatalog {
        inner: crate::backend::SimulatedObjectStore,
        mode: std::sync::atomic::AtomicU8,
    }

    #[async_trait::async_trait]
    impl StorageBackend for AmbiguousCatalog {
        async fn read_range(&self, p: &str, o: u64, l: u64) -> Result<bytes::Bytes> {
            self.inner.read_range(p, o, l).await
        }
        async fn write(&self, p: &str, d: &[u8]) -> Result<()> {
            self.inner.write(p, d).await
        }
        async fn delete(&self, p: &str) -> Result<()> {
            self.inner.delete(p).await
        }
        async fn exists(&self, p: &str) -> Result<bool> {
            self.inner.exists(p).await
        }
        async fn list(&self, p: &str) -> Result<Vec<String>> {
            self.inner.list(p).await
        }
        async fn metadata(&self, p: &str) -> Result<crate::backend::FileMetadata> {
            self.inner.metadata(p).await
        }
        fn supports_conditional_write(&self) -> bool {
            true
        }
        async fn read_with_etag(&self, p: &str) -> Result<(bytes::Bytes, Option<String>)> {
            self.inner.read_with_etag(p).await
        }
        async fn write_conditional(
            &self,
            p: &str,
            d: &[u8],
            c: crate::backend::WriteCondition,
        ) -> Result<crate::backend::ConditionalWrite> {
            match self.mode.load(Ordering::SeqCst) {
                CATALOG_LAND_THEN_ERR => {
                    self.mode.store(CATALOG_PASS, Ordering::SeqCst);
                    self.inner.write_conditional(p, d, c).await?;
                    Err(StorageError::Backend(
                        "PutObject: timed out after 4 attempts".into(),
                    ))
                }
                CATALOG_ERR_NO_LAND => Err(StorageError::Backend(
                    "PutObject: service unavailable".into(),
                )),
                _ => self.inner.write_conditional(p, d, c).await,
            }
        }
    }

    fn ambiguous_backend(s3_dir: &Path) -> (Arc<AmbiguousCatalog>, Arc<dyn StorageBackend>) {
        let flaky = Arc::new(AmbiguousCatalog {
            inner: crate::backend::SimulatedObjectStore::new(s3_dir, "b", "xerj/"),
            mode: std::sync::atomic::AtomicU8::new(CATALOG_PASS),
        });
        let backend: Arc<dyn StorageBackend> = flaky.clone();
        (flaky, backend)
    }

    /// Review finding 1, scenario A (PR #3758): the catalogue PUT commits,
    /// the client is told it failed (no 412, just errors), and the flush
    /// defers. The next publish must recognise its own earlier bytes in the
    /// bucket and carry on, not fence the only writer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_publish_that_landed_but_errored_does_not_fence_the_only_writer() {
        let s3_dir = tempfile::tempdir().unwrap();
        let (flaky, backend) = ambiguous_backend(s3_dir.path());
        let dir = tempfile::tempdir().unwrap();
        let store = open_object_store(dir.path(), &backend);
        store.index("d-1", serde_json::json!({})).unwrap();
        store.flush().unwrap().unwrap();

        flaky.mode.store(CATALOG_LAND_THEN_ERR, Ordering::SeqCst);
        store.index("d-2", serde_json::json!({})).unwrap();
        // Publication errors are deferred maintenance; flush itself succeeds.
        let _ = store.flush();
        assert!(!store.is_writer_fenced());
        assert_eq!(bucket_catalog(&backend).await.segments.len(), 2);

        store.index("d-3", serde_json::json!({})).unwrap();
        store.flush().unwrap().unwrap();
        assert!(
            !store.is_writer_fenced(),
            "the bucket held this store's own earlier catalogue, not another writer's"
        );
        assert!(!dir.path().join(OBJECT_STORE_FENCE_FILE).exists());
        assert_eq!(bucket_catalog(&backend).await.segments.len(), 3);

        // The version is right again: one more publish matches cleanly.
        store.index("d-4", serde_json::json!({})).unwrap();
        store.flush().unwrap().unwrap();
        assert_eq!(bucket_catalog(&backend).await.segments.len(), 4);
    }

    /// The same lost response, then a crash before any clean publish: the
    /// local snapshot is ahead of the bucket and the base file still names
    /// the pre-ambiguity tag. Boot must recognise the bucket catalogue as
    /// this directory's own attempt and open, not refuse as a stale writer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_restart_after_a_landed_but_errored_publish_opens() {
        let s3_dir = tempfile::tempdir().unwrap();
        let (flaky, backend) = ambiguous_backend(s3_dir.path());
        let dir = tempfile::tempdir().unwrap();
        {
            let store = open_object_store(dir.path(), &backend);
            store.index("d-1", serde_json::json!({})).unwrap();
            store.flush().unwrap().unwrap();
            flaky.mode.store(CATALOG_LAND_THEN_ERR, Ordering::SeqCst);
            store.index("d-2", serde_json::json!({})).unwrap();
            let _ = store.flush();
            // The next publish never reaches the bucket at all.
            flaky.mode.store(CATALOG_ERR_NO_LAND, Ordering::SeqCst);
            store.index("d-3", serde_json::json!({})).unwrap();
            let _ = store.flush();
            assert!(!store.is_writer_fenced());
            // The local snapshot reaches disk ahead of the bucket.
            store.save_snapshot().unwrap();
        }
        flaky.mode.store(CATALOG_PASS, Ordering::SeqCst);
        let cache = tempfile::tempdir().unwrap();
        let store = match IndexStore::open(
            dir.path(),
            IndexStoreConfig {
                sync_mode: SyncMode::Batched,
                storage_mode: StorageMode::ObjectStore {
                    backend: Arc::clone(&backend),
                    cache_dir: cache.keep(),
                },
                ..Default::default()
            },
        ) {
            Ok(store) => store,
            Err(error) => panic!("own landed publish must not refuse the open: {error}"),
        };
        store.index("d-4", serde_json::json!({})).unwrap();
        store.flush().unwrap().unwrap();
        assert!(!store.is_writer_fenced());
        assert_eq!(bucket_catalog(&backend).await.segments.len(), 4);
    }

    /// Review round 2 (PR #3758): the restart above accepts the bucket
    /// catalogue as this directory's own, then a later publish fails without
    /// landing and the node crashes again. The accepted publish must still
    /// be recognised on the second restart; before the fix boot left the
    /// base file at the pre-ambiguity tag, the failed publish overwrote its
    /// pending list, and the second open refused as a stale writer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_second_restart_after_an_accepted_own_publish_opens() {
        let s3_dir = tempfile::tempdir().unwrap();
        let (flaky, backend) = ambiguous_backend(s3_dir.path());
        let dir = tempfile::tempdir().unwrap();
        let reopen = |what: &str| match IndexStore::open(
            dir.path(),
            IndexStoreConfig {
                sync_mode: SyncMode::Batched,
                storage_mode: StorageMode::ObjectStore {
                    backend: Arc::clone(&backend),
                    cache_dir: tempfile::tempdir().unwrap().keep(),
                },
                ..Default::default()
            },
        ) {
            Ok(store) => store,
            Err(error) => panic!("{what}: own landed publish must not refuse: {error}"),
        };
        {
            let store = open_object_store(dir.path(), &backend);
            store.index("d-1", serde_json::json!({})).unwrap();
            store.flush().unwrap().unwrap();
            flaky.mode.store(CATALOG_LAND_THEN_ERR, Ordering::SeqCst);
            store.index("d-2", serde_json::json!({})).unwrap();
            let _ = store.flush();
            flaky.mode.store(CATALOG_ERR_NO_LAND, Ordering::SeqCst);
            store.index("d-3", serde_json::json!({})).unwrap();
            let _ = store.flush();
            store.save_snapshot().unwrap();
        }
        {
            // First restart during the same outage: boot accepts the landed
            // publish, the next publish fails again, the node crashes again.
            let store = reopen("first restart");
            store.index("d-4", serde_json::json!({})).unwrap();
            let _ = store.flush();
            assert!(!store.is_writer_fenced());
            store.save_snapshot().unwrap();
        }
        flaky.mode.store(CATALOG_PASS, Ordering::SeqCst);
        let store = reopen("second restart");
        store.index("d-5", serde_json::json!({})).unwrap();
        store.flush().unwrap().unwrap();
        assert!(!store.is_writer_fenced());
        assert_eq!(bucket_catalog(&backend).await.segments.len(), 5);
    }

    /// Review finding 1, scenario B: the PUT lands but the local base-file
    /// persist fails. The in-memory version must still move to the new tag,
    /// so the next publish matches instead of fencing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_base_persist_after_a_landed_publish_does_not_fence() {
        let s3_dir = tempfile::tempdir().unwrap();
        let (_sim, backend) = simulated_backend(s3_dir.path());
        let dir = tempfile::tempdir().unwrap();
        let store = open_object_store(dir.path(), &backend);
        store.index("d-1", serde_json::json!({})).unwrap();
        store.flush().unwrap().unwrap();

        // A non-empty directory where the base file goes: the rename fails.
        let base = dir.path().join(OBJECT_STORE_BASE_FILE);
        std::fs::remove_file(&base).unwrap();
        std::fs::create_dir(&base).unwrap();
        std::fs::write(base.join("block"), b"x").unwrap();
        store.index("d-2", serde_json::json!({})).unwrap();
        let _ = store.flush();
        assert_eq!(bucket_catalog(&backend).await.segments.len(), 2);

        std::fs::remove_dir_all(&base).unwrap();
        store.index("d-3", serde_json::json!({})).unwrap();
        store.flush().unwrap().unwrap();
        assert!(
            !store.is_writer_fenced(),
            "a local disk error is not a conflict"
        );
        assert_eq!(bucket_catalog(&backend).await.segments.len(), 3);
    }

    /// Control for the two tests above: an ambiguous publish does not open
    /// a hole for a real second writer. B publishes after A's ambiguous
    /// attempt; A's next publish still fences.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_second_writer_after_an_ambiguous_publish_is_still_fenced() {
        let s3_dir = tempfile::tempdir().unwrap();
        let (flaky, backend) = ambiguous_backend(s3_dir.path());
        let dir_a = tempfile::tempdir().unwrap();
        let a = open_object_store(dir_a.path(), &backend);
        a.index("a-1", serde_json::json!({})).unwrap();
        a.flush().unwrap().unwrap();
        flaky.mode.store(CATALOG_LAND_THEN_ERR, Ordering::SeqCst);
        a.index("a-2", serde_json::json!({})).unwrap();
        let _ = a.flush();

        let dir_b = tempfile::tempdir().unwrap();
        let b = open_object_store(dir_b.path(), &backend);
        b.index("b-1", serde_json::json!({})).unwrap();
        b.flush().unwrap().unwrap();
        let winner = bucket_catalog(&backend).await;

        a.index("a-3", serde_json::json!({})).unwrap();
        let _ = a.flush();
        assert!(a.is_writer_fenced());
        let after = bucket_catalog(&backend).await;
        assert_eq!(catalog_ids(&after), catalog_ids(&winner));
    }

    /// Boot-side control: a recorded unconfirmed publish does not excuse a
    /// bucket catalogue another writer published. The stale directory still
    /// refuses to open.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stale_writer_with_an_unconfirmed_publish_still_refuses_to_open() {
        let s3_dir = tempfile::tempdir().unwrap();
        let (flaky, backend) = ambiguous_backend(s3_dir.path());
        let dir_a = tempfile::tempdir().unwrap();
        {
            let a = open_object_store(dir_a.path(), &backend);
            a.index("a-1", serde_json::json!({})).unwrap();
            a.flush().unwrap().unwrap();
            flaky.mode.store(CATALOG_ERR_NO_LAND, Ordering::SeqCst);
            a.index("a-2", serde_json::json!({})).unwrap();
            let _ = a.flush();
            a.index("a-3", serde_json::json!({})).unwrap();
            let _ = a.flush();
            a.save_snapshot().unwrap();
        }
        let base: ObjectStoreBase = serde_json::from_slice(
            &std::fs::read(dir_a.path().join(OBJECT_STORE_BASE_FILE)).unwrap(),
        )
        .unwrap();
        assert!(
            !base.pending.is_empty(),
            "the unconfirmed attempts are recorded"
        );
        flaky.mode.store(CATALOG_PASS, Ordering::SeqCst);
        {
            let dir_b = tempfile::tempdir().unwrap();
            let b = open_object_store(dir_b.path(), &backend);
            b.index("b-1", serde_json::json!({})).unwrap();
            b.flush().unwrap().unwrap();
        }
        let reopen = IndexStore::open(
            dir_a.path(),
            IndexStoreConfig {
                sync_mode: SyncMode::Batched,
                storage_mode: StorageMode::ObjectStore {
                    backend: Arc::clone(&backend),
                    cache_dir: tempfile::tempdir().unwrap().keep(),
                },
                ..Default::default()
            },
        );
        match reopen {
            Err(StorageError::CatalogConflict(msg)) => {
                assert!(msg.contains("another writer has published"), "{msg}")
            }
            Err(other) => panic!("expected CatalogConflict, got {other}"),
            Ok(_) => panic!("another writer's catalogue must still refuse the stale open"),
        }
    }

    /// Review finding 2: the fence marker goes through the durable
    /// tmp + fsync + rename path, so a finished write leaves exactly the
    /// marker and no temporary file.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_fence_marker_is_written_whole() {
        let s3_dir = tempfile::tempdir().unwrap();
        let (_sim, backend) = simulated_backend(s3_dir.path());
        let dir = tempfile::tempdir().unwrap();
        let store = open_object_store(dir.path(), &backend);
        let _ = store.fence_writer("test".into());
        let marker: serde_json::Value = serde_json::from_slice(
            &std::fs::read(dir.path().join(OBJECT_STORE_FENCE_FILE)).unwrap(),
        )
        .unwrap();
        assert_eq!(marker["reason"], "test");
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    /// COS Sequential Catalog Invariant 1 (Gap Bypass): even when a lagging
    /// writer's local `snapshot.generation` jumps ahead of the bucket's
    /// generation (e.g. multiple local flushes/merges while offline), it must
    /// still claim strictly `last_confirmed_seq + 1` with `IfAbsent`, collide
    /// with the winner, and fence itself.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sequential_catalog_fences_gap_bypass_writer() {
        let cos_dir = tempfile::tempdir().unwrap();
        let sim = crate::backend::SimulatedObjectStore::new(
            cos_dir.path(),
            "b-125",
            "xerj/indices/cos-gap/",
        )
        .with_sequential_catalog(true);
        let backend: Arc<dyn StorageBackend> = Arc::new(sim);

        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let a = open_object_store(dir_a.path(), &backend);
        a.index("a-1", serde_json::json!({"w": "a"})).unwrap();
        a.flush().unwrap().unwrap();
        assert!(backend.exists(&sequential_catalog_key(1)).await.unwrap());

        // B boots from seq-1.
        let b = open_object_store(dir_b.path(), &backend);
        assert_eq!(b.snapshot().segments.len(), 1);

        // A advances the bucket to seq-2.
        a.index("a-2", serde_json::json!({"w": "a"})).unwrap();
        a.flush().unwrap().unwrap();
        assert!(backend.exists(&sequential_catalog_key(2)).await.unwrap());

        // Simulate B jumping its local snapshot generation ahead (gap bypass attempt).
        {
            let cur = b.snapshot();
            let mut jumped = (**cur).clone();
            jumped.generation += 5;
            b.snapshot.store(Arc::new(jumped));
        }

        // B flushes with local generation far ahead of bucket generation, yet
        // Sequential Catalog forces it to claim seq-2, colliding with A.
        b.index("b-1", serde_json::json!({"w": "b"})).unwrap();
        let _ = b.flush().unwrap();

        assert!(b.is_writer_fenced(), "gap-bypass writer must be fenced");
        assert!(dir_b.path().join(OBJECT_STORE_FENCE_FILE).exists());
        assert!(
            !backend.exists(&sequential_catalog_key(3)).await.unwrap(),
            "fenced writer must not have skipped ahead to a higher seq"
        );
        let auth = fetch_authoritative_catalog(&*backend)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(auth.catalog_seq, Some(2));
        assert_eq!(auth.snapshot.segments.len(), 2);

        // Winner A keeps publishing cleanly as seq-3.
        a.index("a-3", serde_json::json!({"w": "a"})).unwrap();
        a.flush().unwrap().unwrap();
        let auth = fetch_authoritative_catalog(&*backend)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(auth.catalog_seq, Some(3));
        assert_eq!(auth.snapshot.segments.len(), 3);
    }

    /// COS Sequential Catalog Invariant 2 (Stale-Slot Reuse after GC Prune):
    /// if GC has pruned an old sequential slot `seq-2` while the winner is at
    /// `seq-4`, a stale writer waking up from `seq-1` succeeds on `IfAbsent`
    /// for `seq-2` — the immediate `list_after` high-water probe catches the
    /// higher `seq-3`/`seq-4`, deletes the misplaced `seq-2`, and fences the
    /// stale writer before it can update the mirror or retire any segments.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sequential_catalog_fences_stale_writer_after_gc_prune() {
        let cos_dir = tempfile::tempdir().unwrap();
        let sim = crate::backend::SimulatedObjectStore::new(
            cos_dir.path(),
            "b-125",
            "xerj/indices/cos-gc/",
        )
        .with_sequential_catalog(true);
        let backend: Arc<dyn StorageBackend> = Arc::new(sim);

        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let a = open_object_store(dir_a.path(), &backend);
        a.index("a-1", serde_json::json!({"w": "a"})).unwrap();
        a.flush().unwrap().unwrap(); // seq-1

        // B boots from seq-1 and then stalls.
        let b = open_object_store(dir_b.path(), &backend);

        // A advances to seq-4.
        for i in 2..=4u32 {
            a.index(&format!("a-{i}"), serde_json::json!({"w": "a"}))
                .unwrap();
            a.flush().unwrap().unwrap();
        }
        assert!(backend.exists(&sequential_catalog_key(4)).await.unwrap());

        // Simulate GC pruning seq-1 and seq-2, opening up slot seq-2.
        backend.delete(&sequential_catalog_key(1)).await.unwrap();
        backend.delete(&sequential_catalog_key(2)).await.unwrap();
        assert!(!backend.exists(&sequential_catalog_key(2)).await.unwrap());

        // Stale writer B wakes up and flushes (claims seq-2 -> IfAbsent succeeds
        // -> high-water list_after spots seq-3 -> deletes misplaced seq-2 & fences!).
        b.index("b-stale", serde_json::json!({"w": "b"})).unwrap();
        let _ = b.flush().unwrap();

        assert!(
            b.is_writer_fenced(),
            "stale writer reclaiming a GC-pruned slot must be fenced"
        );
        assert!(
            !backend.exists(&sequential_catalog_key(2)).await.unwrap(),
            "misplaced seq-2 written by stale writer must be deleted immediately"
        );
        let auth = fetch_authoritative_catalog(&*backend)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(auth.catalog_seq, Some(4));
        assert_eq!(auth.snapshot.segments.len(), 4);
    }

    /// A flush in object-store mode must leave the bucket holding exactly
    /// ONE segment object — the whole family as a ZBM1 bundle, `.complete`
    /// included — plus the catalogue that names it. Before #965 this path
    /// uploaded only the `.seg` while a family is many files, which is the
    /// gap the old pinning test recorded.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn object_store_flush_uploads_one_bundle_and_the_catalog() {
        let data_dir = tempfile::tempdir().unwrap();
        let s3_dir = tempfile::tempdir().unwrap();
        let (_sim, backend) = simulated_backend(s3_dir.path());

        let store = open_object_store(data_dir.path(), &backend);
        store
            .index("doc-1", serde_json::json!({"title": "hello s3"}))
            .unwrap();
        let meta = store.flush().unwrap().expect("should produce a segment");

        // One bundle object per segment, under the reserved key.
        let bundle_key = crate::bundle::bundle_key(meta.id.as_str());
        assert!(
            backend.exists(&bundle_key).await.unwrap(),
            "segment bundle not found in object store: {bundle_key}"
        );
        let uploaded = backend.list("segments/").await.unwrap();
        assert_eq!(
            uploaded,
            vec![bundle_key.clone()],
            "a one-segment flush must upload exactly one object, got {uploaded:?}"
        );

        // The bundle carries the ENTIRE family: every local file the flush
        // wrote, plus the synthesized `.complete` manifest. That is what
        // makes a hydrated directory byte-identical to a post-flush one.
        // (`footer.files` is the raw file table; `artifact_set()` excludes
        // `.complete` because ZCM1 never lists itself.)
        let object_bytes = backend.read_range(&bundle_key, 0, u64::MAX).await.unwrap();
        let (footer, _footer_start) = crate::bundle::parse_footer(&object_bytes).unwrap();
        let bundled: std::collections::HashSet<&str> =
            footer.files.iter().map(|f| f.name.as_str()).collect();
        let local: std::collections::HashSet<String> =
            local_family_files(data_dir.path(), meta.id.as_str())
                .iter()
                .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
                .collect();
        for file in &local {
            assert!(
                bundled.contains(file.as_str()),
                "local family file {file} is not inside the bundle: {:?}",
                bundled
            );
        }
        assert!(
            bundled.contains(format!("{}.complete", meta.id).as_str()),
            "the bundle must carry the .complete manifest: {:?}",
            bundled
        );

        // And the catalogue — the thing a fresh node boots from — is there
        // the moment the flush returns, naming exactly this segment.
        assert!(
            backend.exists(crate::bundle::CATALOG_KEY).await.unwrap(),
            "snapshot.json must be published to the bucket by the flush"
        );
        let catalog = backend
            .read_range(crate::bundle::CATALOG_KEY, 0, u64::MAX)
            .await
            .unwrap();
        let snapshot: IndexSnapshot = serde_json::from_slice(&catalog).unwrap();
        assert_eq!(snapshot.segments.len(), 1);
        assert_eq!(snapshot.segments[0].id, meta.id);
        assert_eq!(snapshot.segments[0].doc_count, 1);
    }

    /// Deleting the local family and re-opening the segment must fetch the
    /// bundle from the bucket and materialize the WHOLE family back into
    /// `data_dir/segments` — not a lone `.seg` in a cache directory.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn object_store_read_path_hydrates_the_whole_family() {
        let data_dir = tempfile::tempdir().unwrap();
        let s3_dir = tempfile::tempdir().unwrap();
        let (_sim, backend) = simulated_backend(s3_dir.path());

        let store = open_object_store(data_dir.path(), &backend);
        store
            .index("doc-1", serde_json::json!({"title": "cache test"}))
            .unwrap();
        let meta = store.flush().unwrap().unwrap();

        // Wipe every local family file: the next open must come from the bucket.
        let family = local_family_files(data_dir.path(), meta.id.as_str());
        assert!(
            family.len() >= 2,
            "a flush writes at least .seg and .ids locally: {family:?}"
        );
        for path in &family {
            std::fs::remove_file(path).unwrap();
        }

        let reader = store.open_segment(&meta.id).unwrap();
        assert_eq!(reader.header().doc_count, 1);

        // The family is back — the sidecars a query path needs (.ids for
        // doc-id lookup, .sidx for skipping) materialize with the .seg.
        let rehydrated = local_family_files(data_dir.path(), meta.id.as_str());
        let names: Vec<String> = rehydrated
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            rehydrated.len(),
            family.len(),
            "hydration must restore every family file, got {names:?} had {family:?}"
        );
        assert!(names.iter().any(|n| n.ends_with(".ids")));
        assert!(names.iter().any(|n| n.ends_with(".sidx")));

        // A second open is served from the local copy (no re-fetch needed,
        // and the reader still agrees).
        let reader2 = store.open_segment(&meta.id).unwrap();
        assert_eq!(reader2.header().doc_count, 1);
    }

    /// THE #965 pinning test, flipped from its pre-wiring form
    /// (`object_store_mode_does_not_yet_make_an_index_stateless`, which
    /// asserted the gap: only the `.seg` uploaded, no `snapshot.json`, a
    /// fresh node seeing zero segments).
    ///
    /// A node that indexes, flushes and dies leaves a bucket a fresh node
    /// with an EMPTY data directory can boot from alone: the catalogue names
    /// the segment, its bundle is durable, and the family hydrates on
    /// demand. That is single-writer compute-storage separation — one node
    /// per index at a time, which is the v1 contract in docs/OBJECT_STORAGE.md.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn object_store_mode_makes_a_single_writer_index_stateless() {
        let s3_dir = tempfile::tempdir().unwrap();
        let (_sim, backend) = simulated_backend(s3_dir.path());

        // ── A node indexes, flushes, and dies. ───────────────────────────────
        let first_data_dir = tempfile::tempdir().unwrap();
        let meta = {
            let store = open_object_store(first_data_dir.path(), &backend);
            store
                .index("doc-1", serde_json::json!({"title": "stateless?"}))
                .unwrap();
            store
                .index("doc-2", serde_json::json!({"title": "yes"}))
                .unwrap();
            let meta = store.flush().unwrap().expect("a segment");
            assert_eq!(store.snapshot().segments.len(), 1);
            meta
        };

        // The bucket holds the whole family as ONE object per segment…
        let bundle_key = crate::bundle::bundle_key(meta.id.as_str());
        let uploaded = backend.list("segments/").await.unwrap();
        assert_eq!(
            uploaded,
            vec![bundle_key.clone()],
            "one segment in the snapshot means one bundle object: {uploaded:?}"
        );
        // …and the catalogue that makes it findable.
        assert!(
            backend.exists(crate::bundle::CATALOG_KEY).await.unwrap(),
            "snapshot.json must be in the bucket the moment the flush returns"
        );

        // ── A fresh node, empty disk, same bucket. ───────────────────────────
        let second_data_dir = tempfile::tempdir().unwrap();
        let revived = open_object_store(second_data_dir.path(), &backend);

        assert_eq!(
            revived.snapshot().segments.len(),
            1,
            "a fresh node must see the dead node's segment: the catalogue is \
             in the bucket and the boot path selects it"
        );
        assert_eq!(revived.snapshot().segments[0].doc_count, 2);
        let reader = revived
            .open_segment(meta.id.as_str())
            .expect("the family must hydrate from the bundle on first open");
        assert_eq!(reader.header().doc_count, 2);
        let family = local_family_files(second_data_dir.path(), meta.id.as_str());
        assert!(
            family.len() >= 2,
            "hydration materializes the family in data_dir/segments: {family:?}"
        );

        // A second flush on the fresh node republishes a strictly newer
        // catalogue — the generation is the single-writer staleness guard.
        revived
            .index("doc-3", serde_json::json!({"title": "again"}))
            .unwrap();
        revived.flush().unwrap().unwrap();
        let catalog = backend
            .read_range(crate::bundle::CATALOG_KEY, 0, u64::MAX)
            .await
            .unwrap();
        let snapshot: IndexSnapshot = serde_json::from_slice(&catalog).unwrap();
        assert_eq!(
            snapshot.segments.len(),
            2,
            "the catalogue must now name both segments"
        );
        assert!(
            snapshot.generation > 1,
            "generation must advance past the adopted catalogue's"
        );
    }

    /// Durability order, failure half: a bundle that landed without its
    /// catalogue (crash between the two PUTs, or the catalog PUT failing)
    /// must leave a fresh node on the OLD view — not an error, and not a
    /// half-open index. The bundle is a harmless orphan until GC exists.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bundle_without_catalog_leaves_a_fresh_node_on_the_old_view() {
        let s3_dir = tempfile::tempdir().unwrap();
        let (_sim, backend) = simulated_backend(s3_dir.path());

        let first_data_dir = tempfile::tempdir().unwrap();
        let meta = {
            let store = open_object_store(first_data_dir.path(), &backend);
            store
                .index("doc-1", serde_json::json!({"title": "orphan"}))
                .unwrap();
            store.flush().unwrap().unwrap()
        };

        // Simulate the crash window: keep the bundle, lose the catalogue.
        backend.delete(crate::bundle::CATALOG_KEY).await.unwrap();

        let second_data_dir = tempfile::tempdir().unwrap();
        let revived = open_object_store(second_data_dir.path(), &backend);
        assert_eq!(
            revived.snapshot().segments.len(),
            0,
            "no catalogue means the old (empty) view — the bundle is an orphan, \
             not a half-open index"
        );
        // And the local snapshot the fresh node just persisted (empty) is a
        // LOWER generation than nothing at all: it must not have re-published
        // an empty catalogue over anything.
        let still_gone = !backend.exists(crate::bundle::CATALOG_KEY).await.unwrap() || {
            // If the empty view was published, it must not reference the
            // orphaned bundle (it cannot — it has no segments).
            let bytes = backend
                .read_range(crate::bundle::CATALOG_KEY, 0, u64::MAX)
                .await
                .unwrap();
            let snap: IndexSnapshot = serde_json::from_slice(&bytes).unwrap();
            snap.segments.iter().all(|m| m.id != meta.id)
        };
        assert!(
            still_gone,
            "the orphaned bundle must never be re-named by a catalogue it did not come from"
        );
    }

    /// The refuse-to-open half of the boot contract: a catalogue that names a
    /// segment whose bundle is missing would silently lose that segment's
    /// documents on every query — open must fail instead of shrinking the
    /// view.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn catalog_referencing_a_missing_bundle_refuses_to_open() {
        let s3_dir = tempfile::tempdir().unwrap();
        let (_sim, backend) = simulated_backend(s3_dir.path());

        let first_data_dir = tempfile::tempdir().unwrap();
        let meta = {
            let store = open_object_store(first_data_dir.path(), &backend);
            store
                .index("doc-1", serde_json::json!({"title": "lost"}))
                .unwrap();
            store.flush().unwrap().unwrap()
        };

        // Delete the bundle but keep the catalogue that names it.
        backend
            .delete(&crate::bundle::bundle_key(meta.id.as_str()))
            .await
            .unwrap();

        let second_data_dir = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let opened = IndexStore::open(
            second_data_dir.path(),
            IndexStoreConfig {
                sync_mode: SyncMode::Batched,
                storage_mode: StorageMode::ObjectStore {
                    backend: Arc::clone(&backend),
                    cache_dir: cache.path().to_path_buf(),
                },
                ..Default::default()
            },
        );
        let err = match opened {
            Err(err) => err,
            Ok(_) => panic!("a catalogue naming a missing bundle must refuse to open"),
        };
        assert!(
            err.to_string().contains("no bundle"),
            "the error must say which bundle is missing: {err}"
        );
    }

    /// Corruption: one flipped BODY byte in the bucket. Hydration must fail
    /// with a typed checksum error and write NOTHING — a partial family is
    /// worse than an error, because a later open would treat it as complete.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn corrupted_bundle_body_writes_nothing() {
        let data_dir = tempfile::tempdir().unwrap();
        let s3_dir = tempfile::tempdir().unwrap();
        let (sim, backend) = simulated_backend(s3_dir.path());

        let store = open_object_store(data_dir.path(), &backend);
        store
            .index("doc-1", serde_json::json!({"title": "bit rot"}))
            .unwrap();
        let meta = store.flush().unwrap().unwrap();

        // Wipe the local copy so the read path must fetch the bundle.
        for path in local_family_files(data_dir.path(), meta.id.as_str()) {
            std::fs::remove_file(&path).unwrap();
        }

        // Flip one byte in the middle of the BODY (before the footer).
        let bundle_path = s3_dir
            .path()
            .join(sim.object_key(&crate::bundle::bundle_key(meta.id.as_str())));
        let mut bytes = std::fs::read(&bundle_path).unwrap();
        let (footer, footer_start) = crate::bundle::parse_footer(&bytes).unwrap();
        let _ = footer;
        let body_mid = footer_start / 2;
        bytes[body_mid] ^= 0x01;
        std::fs::write(&bundle_path, &bytes).unwrap();

        let err = match store.open_segment(&meta.id) {
            Err(err) => err,
            Ok(_) => panic!("a corrupted bundle must fail the open"),
        };
        let msg = err.to_string();
        assert!(
            msg.to_lowercase().contains("checksum"),
            "a flipped body byte is a checksum error, got: {msg}"
        );
        assert!(
            local_family_files(data_dir.path(), meta.id.as_str()).is_empty(),
            "no partial family may be written on a failed hydration"
        );
    }

    /// Corruption: a flipped trailer magic is a typed invalid-magic error,
    /// not a mysterious parse failure.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn corrupted_bundle_trailer_magic_is_a_typed_error() {
        let msg = tamper_trailer(|trailer| trailer[15] ^= 0x01).await;
        assert!(
            msg.contains("Invalid magic"),
            "a flipped trailer magic is an invalid-magic error, got: {msg}"
        );
    }

    /// Corruption: an unknown trailer version is a typed unsupported-version
    /// error — the reader of a future format says so instead of guessing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn corrupted_bundle_version_is_a_typed_error() {
        let msg = tamper_trailer(|trailer| {
            trailer[8..12].copy_from_slice(&99u32.to_le_bytes());
        })
        .await;
        assert!(
            msg.contains("Unsupported format version"),
            "an unknown trailer version is an unsupported-version error, got: {msg}"
        );
    }

    /// Shared body of the two trailer-tamper tests above: flush, wipe the
    /// local family, corrupt the trailer, and return the open error's
    /// message for the caller's typed assertion.
    async fn tamper_trailer<F: FnOnce(&mut [u8])>(edit: F) -> String {
        let data_dir = tempfile::tempdir().unwrap();
        let s3_dir = tempfile::tempdir().unwrap();
        let (sim, backend) = simulated_backend(s3_dir.path());

        let store = open_object_store(data_dir.path(), &backend);
        store
            .index("doc-1", serde_json::json!({"title": "trailer"}))
            .unwrap();
        let meta = store.flush().unwrap().unwrap();

        for path in local_family_files(data_dir.path(), meta.id.as_str()) {
            std::fs::remove_file(&path).unwrap();
        }

        let bundle_path = s3_dir
            .path()
            .join(sim.object_key(&crate::bundle::bundle_key(meta.id.as_str())));
        let mut bytes = std::fs::read(&bundle_path).unwrap();
        let total = bytes.len();
        edit(&mut bytes[total - crate::bundle::BUNDLE_TRAILER_LEN..]);
        std::fs::write(&bundle_path, &bytes).unwrap();

        let err = match store.open_segment(&meta.id) {
            Err(err) => err,
            Ok(_) => panic!("a tampered trailer must fail the open"),
        };
        assert!(
            !matches!(err, StorageError::SegmentNotFound(_)),
            "a present-but-corrupt bundle is not a miss: {err}"
        );
        assert!(
            local_family_files(data_dir.path(), meta.id.as_str()).is_empty(),
            "no partial family may be written on a failed hydration"
        );
        err.to_string()
    }

    /// A merged segment follows the same publish-then-retire order as a
    /// flush: after `finalize_merge_output` and retirement the bucket holds
    /// ONE bundle (the merged one), the inputs' bundles are deleted, and a
    /// fresh node sees the merged view.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn merge_in_object_mode_publishes_output_and_retires_inputs() {
        let data_dir = tempfile::tempdir().unwrap();
        let s3_dir = tempfile::tempdir().unwrap();
        let (_sim, backend) = simulated_backend(s3_dir.path());

        let store = open_object_store(data_dir.path(), &backend);
        store.index("doc-1", serde_json::json!({"v": 1})).unwrap();
        store.flush().unwrap().unwrap();
        store.index("doc-2", serde_json::json!({"v": 2})).unwrap();
        store.flush().unwrap().unwrap();

        let ids: Vec<SegmentId> = store
            .snapshot()
            .segments
            .iter()
            .map(|s| s.id.clone())
            .collect();
        assert_eq!(ids.len(), 2);

        // The engine's sequence: execute → apply (snapshot swap) → finalize
        // (ids + ZCM1 + bundle + catalog) → retire the inputs.
        let executor = crate::merge::MergeExecutor::new(
            Arc::clone(&store),
            crate::merge::MergeConfig {
                io_rate_mb_per_sec: 0,
                ..Default::default()
            },
        );
        // `execute_merge` applies the merge itself (snapshot swapped, inputs
        // repointed) — the engine then runs the #965 finalize step and retires.
        let merged = executor.execute_merge(&ids).unwrap();
        let mut id_pairs: Vec<(u64, String)> = Vec::new();
        for doc in ["doc-1", "doc-2"] {
            if let Some(entry) = store.version_map.get(doc) {
                id_pairs.push((entry.seq_no, doc.to_string()));
            }
        }
        let pairs: Vec<(u64, &str)> = id_pairs
            .iter()
            .map(|(seq, doc)| (*seq, doc.as_str()))
            .collect();
        store.finalize_merge_output(&merged, &pairs).unwrap();
        store.retire_segment_files(&ids).unwrap();

        let uploaded = backend.list("segments/").await.unwrap();
        assert_eq!(
            uploaded,
            vec![crate::bundle::bundle_key(merged.id.as_str())],
            "after the merge only the output bundle may remain: {uploaded:?}"
        );

        // A fresh node sees the merged view — one segment, both documents.
        let fresh_dir = tempfile::tempdir().unwrap();
        let fresh = open_object_store(fresh_dir.path(), &backend);
        assert_eq!(fresh.snapshot().segments.len(), 1);
        assert_eq!(fresh.snapshot().segments[0].doc_count, 2);
        let reader = fresh.open_segment(&merged.id).unwrap();
        assert_eq!(reader.header().doc_count, 2);
    }

    /// Migration: an existing LOCAL data directory pointed at an empty
    /// bucket is adopted on boot — its segments' bundles are backfilled and
    /// the first catalogue published — so a fresh node recovers from the
    /// bucket alone. This is the no-downtime migration path for #965.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn local_directory_is_adopted_into_an_empty_bucket() {
        let data_dir = tempfile::tempdir().unwrap();
        let s3_dir = tempfile::tempdir().unwrap();
        let (_sim, backend) = simulated_backend(s3_dir.path());

        // Phase 1: a purely local index (the pre-#965 world).
        let meta = {
            let store = open_test_store(data_dir.path());
            store
                .index("doc-1", serde_json::json!({"title": "adopt me"}))
                .unwrap();
            store
                .index("doc-2", serde_json::json!({"title": "please"}))
                .unwrap();
            let meta = store.flush().unwrap().unwrap();
            assert!(
                !backend.exists(crate::bundle::CATALOG_KEY).await.unwrap(),
                "nothing is in the bucket yet"
            );
            meta
        };

        // Phase 2: reboot the SAME directory in object-store mode with the
        // empty bucket. Adoption must upload the bundle and publish the
        // catalogue without losing or duplicating anything.
        {
            let adopted = open_object_store(data_dir.path(), &backend);
            assert_eq!(adopted.snapshot().segments.len(), 1);
            assert!(
                backend
                    .exists(&crate::bundle::bundle_key(meta.id.as_str()))
                    .await
                    .unwrap(),
                "adoption backfills the segment bundle"
            );
            assert!(
                backend.exists(crate::bundle::CATALOG_KEY).await.unwrap(),
                "adoption publishes the first catalogue"
            );
        }

        // Phase 3: a fresh node with an empty directory recovers from the
        // bucket alone — the adoption actually completed.
        let fresh_dir = tempfile::tempdir().unwrap();
        let fresh = open_object_store(fresh_dir.path(), &backend);
        assert_eq!(fresh.snapshot().segments.len(), 1);
        assert_eq!(fresh.snapshot().segments[0].doc_count, 2);
        let reader = fresh.open_segment(&meta.id).unwrap();
        assert_eq!(reader.header().doc_count, 2);
    }

    /// An upload failure must fail the flush loudly: no bundle key in the
    /// bucket, no segment in the snapshot. The data stays in WAL+memtable
    /// (retention, not loss) and a later flush retries.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn upload_failure_fails_the_flush() {
        use async_trait::async_trait;

        /// Wraps the simulated store; `write` always fails while armed.
        struct FailingBackend {
            inner: crate::backend::SimulatedObjectStore,
        }

        #[async_trait]
        impl StorageBackend for FailingBackend {
            async fn read_range(
                &self,
                path: &str,
                offset: u64,
                length: u64,
            ) -> Result<bytes::Bytes> {
                self.inner.read_range(path, offset, length).await
            }
            async fn write(&self, _path: &str, _data: &[u8]) -> Result<()> {
                Err(StorageError::Backend("injected upload failure".into()))
            }
            async fn delete(&self, path: &str) -> Result<()> {
                self.inner.delete(path).await
            }
            async fn exists(&self, path: &str) -> Result<bool> {
                self.inner.exists(path).await
            }
            async fn list(&self, prefix: &str) -> Result<Vec<String>> {
                self.inner.list(prefix).await
            }
            async fn metadata(&self, path: &str) -> Result<crate::backend::FileMetadata> {
                self.inner.metadata(path).await
            }
        }

        let data_dir = tempfile::tempdir().unwrap();
        let s3_dir = tempfile::tempdir().unwrap();
        let (sim, _real) = simulated_backend(s3_dir.path());
        let backend: Arc<dyn StorageBackend> = Arc::new(FailingBackend { inner: sim });

        let store = open_object_store(data_dir.path(), &backend);
        store
            .index("doc-1", serde_json::json!({"title": "do not lose me"}))
            .unwrap();
        let err = store
            .flush()
            .expect_err("a failed bundle upload must fail the flush");
        assert!(
            err.to_string().contains("injected upload failure"),
            "the flush error must carry the backend failure: {err}"
        );
        assert!(
            store.snapshot().segments.is_empty(),
            "the segment must not be published to a snapshot whose bundle never landed"
        );
        // …and the real (non-failing) view of the same directory confirms no
        // bundle object was left behind.
        assert!(
            _real.list("segments/").await.unwrap().is_empty(),
            "no bundle key may exist after a failed upload"
        );
    }

    // ── Merge-race read-lease tests (2026-07) ────────────────────────────────

    /// Build two flushed segments and merge them, returning
    /// (store, input_ids, merged_meta).  The merge is applied
    /// (snapshot swapped) but the input files are NOT yet retired.
    fn two_segments_merged(dir: &Path) -> (Arc<IndexStore>, Vec<SegmentId>, SegmentMeta) {
        let store = open_test_store(dir);
        store.index("doc-1", serde_json::json!({"v": 1})).unwrap();
        store.flush().unwrap();
        store.index("doc-2", serde_json::json!({"v": 2})).unwrap();
        store.flush().unwrap();
        let ids: Vec<SegmentId> = store
            .snapshot()
            .segments
            .iter()
            .map(|s| s.id.clone())
            .collect();
        assert_eq!(ids.len(), 2);
        let executor = crate::merge::MergeExecutor::new(
            Arc::clone(&store),
            crate::merge::MergeConfig {
                io_rate_mb_per_sec: 0,
                ..Default::default()
            },
        );
        let merged = executor.execute_merge(&ids).unwrap();
        (store, ids, merged)
    }

    #[test]
    fn retire_without_lease_deletes_immediately() {
        let dir = tempfile::tempdir().unwrap();
        let (store, ids, merged) = two_segments_merged(dir.path());
        let segments_dir = dir.path().join("segments");

        for id in &ids {
            assert!(segments_dir.join(format!("{id}.seg")).exists());
        }
        let (files, _bytes) = store.retire_segment_files(&ids).unwrap();
        assert!(
            files >= 2,
            "expected immediate deletion, removed {files} files"
        );
        for id in &ids {
            assert!(
                !segments_dir.join(format!("{id}.seg")).exists(),
                "input segment file should be gone with no lease outstanding"
            );
        }
        assert!(segments_dir.join(format!("{}.seg", merged.id)).exists());
    }

    #[test]
    fn retire_defers_deletion_while_lease_held_and_scan_stays_consistent() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_test_store(dir.path());
        store.index("doc-1", serde_json::json!({"v": 1})).unwrap();
        store.flush().unwrap();
        store.index("doc-2", serde_json::json!({"v": 2})).unwrap();
        store.flush().unwrap();

        // A "query" snapshots the segment list BEFORE the merge commits.
        let query_snap = store.snapshot();
        let ids: Vec<SegmentId> = query_snap.segments.iter().map(|s| s.id.clone()).collect();
        assert_eq!(ids.len(), 2);

        // Merge commits and retires the inputs while the query is in flight
        // (mirrors run_merge_once: evict reader cache, then retire).
        let executor = crate::merge::MergeExecutor::new(
            Arc::clone(&store),
            crate::merge::MergeConfig {
                io_rate_mb_per_sec: 0,
                ..Default::default()
            },
        );
        executor.execute_merge(&ids).unwrap();
        for id in &ids {
            store.evict_segment_reader_cache(id.as_str());
        }
        let (files, _bytes) = store.retire_segment_files(&ids).unwrap();
        assert_eq!(files, 0, "deletion must be deferred while a lease is held");

        let segments_dir = dir.path().join("segments");
        for id in &ids {
            assert!(
                segments_dir.join(format!("{id}.seg")).exists(),
                "retired segment file must survive until the last lease drops"
            );
            assert!(
                !segments_dir.join(format!("{id}.ids")).exists(),
                ".ids resurrection marker must be unlinked at retire time"
            );
            // The in-flight query can still open every segment of ITS
            // snapshot (fallback open path — the ids are no longer in the
            // current snapshot and the reader cache was evicted).
            let reader = store.open_segment_arc(id.as_str()).unwrap();
            assert_eq!(reader.header().doc_count, 1);
        }

        // Query finishes → last lease drops → graveyard swept.
        drop(query_snap);
        for id in &ids {
            assert!(
                !segments_dir.join(format!("{id}.seg")).exists(),
                "retired segment file must be deleted once the last lease drops"
            );
        }
    }

    #[test]
    fn lease_drop_fast_path_never_strands_a_retired_segment() {
        // #1394: the last lease drop skips the graveyard lock when
        // `retired_segments_non_empty` is false. Race retires against a
        // storm of lease take/drop and check that, once every lease is
        // gone, nothing is left parked: a retire is swept either by itself
        // (it saw zero leases) or by the drop that ended the last lease.
        let dir = tempfile::tempdir().unwrap();
        let store = open_test_store(dir.path());
        let stop = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    while !stop.load(Ordering::Relaxed) {
                        drop(store.snapshot());
                    }
                });
            }
            for i in 0..5_000 {
                store
                    .retire_segment_files(&[SegmentId::from(format!("ghost-{i}"))])
                    .unwrap();
            }
            stop.store(true, Ordering::Relaxed);
        });
        assert_eq!(store.read_leases.load(Ordering::SeqCst), 0);
        assert!(
            store.retired_segments.lock().unwrap().is_empty(),
            "a retired id was left in the graveyard after the last lease dropped"
        );
        assert!(!store
            .retired_segments_non_empty
            .load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn read_leases_sit_on_their_own_cache_line() {
        assert_eq!(
            std::mem::align_of::<CacheLine<std::sync::atomic::AtomicUsize>>(),
            64
        );
        let dir = tempfile::tempdir().unwrap();
        let store = open_test_store(dir.path());
        let leases = (&raw const store.read_leases) as usize;
        let bytes = (&raw const store.memtable_bytes) as usize;
        assert_eq!(leases % 64, 0);
        assert_ne!(leases / 64, bytes / 64);
    }

    #[test]
    fn crash_with_deferred_retire_does_not_resurrect_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let (store, ids, merged) = two_segments_merged(dir.path());
        let segments_dir = dir.path().join("segments");

        // Hold a lease so retire defers, then "crash" (leak the lease and
        // drop the store). apply_merge already persisted the post-merge
        // snapshot and durably disarmed every recovery marker before commit.
        let leaked = store.snapshot();
        let (files, _bytes) = store.retire_segment_files(&ids).unwrap();
        assert_eq!(files, 0);
        for id in &ids {
            assert!(!segments_dir.join(format!("{id}.complete")).exists());
            assert!(!segments_dir.join(format!("{id}.ids")).exists());
        }

        // The leased readers keep non-marker segment data alive. Model a crash
        // at exactly this deferred-retirement point: data remains, while both
        // recovery marker families are durably absent.
        for id in &ids {
            assert!(segments_dir.join(format!("{id}.seg")).exists());
            assert!(!segments_dir.join(format!("{id}.complete")).exists());
            assert!(!segments_dir.join(format!("{id}.ids")).exists());
        }
        std::mem::forget(leaked);
        drop(store);

        // Reopen: recover_orphaned_segments must NOT resurrect the
        // merged-away inputs, and on-open cleanup must reclaim their leftover
        // non-marker files.
        let store2 = open_test_store(dir.path());
        let snap = store2.snapshot();
        assert_eq!(snap.segments.len(), 1, "only the merged segment survives");
        assert_eq!(snap.segments[0].id, merged.id);
        for id in &ids {
            assert!(
                !segments_dir.join(format!("{id}.seg")).exists(),
                "crash leftovers must be cleaned on open"
            );
        }
    }

    // ── RC4 W3 #10 — data-dir format marker + refuse-on-corrupt-snapshot ──────

    /// Ingest `n` docs and flush, so the dir has a real `snapshot.json`
    /// manifest plus segment files. Returns the doc-ids written.
    fn flush_n_docs(dir: &Path, n: usize) -> Vec<String> {
        let ids: Vec<String> = (0..n).map(|i| format!("doc-{i}")).collect();
        {
            let store = open_test_store(dir);
            for id in &ids {
                store
                    .index(id.clone(), serde_json::json!({"v": id}))
                    .unwrap();
            }
            store.flush().unwrap().expect("a segment was written");
            drop(store);
        }
        ids
    }

    fn assert_all_served(store: &Arc<IndexStore>, ids: &[String]) {
        for id in ids {
            let entry = store.version_map.get(id);
            assert!(
                entry.as_ref().map(|e| !e.deleted).unwrap_or(false),
                "doc {id} must be live and served after reopen"
            );
        }
    }

    /// A successful open stamps the data-dir format marker.
    #[test]
    fn open_stamps_data_dir_format_marker() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join(DATA_DIR_META_FILE);
        assert!(!marker.exists(), "fresh dir has no marker yet");

        let store = open_test_store(dir.path());
        drop(store);

        assert!(marker.exists(), "open() must stamp {DATA_DIR_META_FILE}");
        let meta: DataDirMeta = serde_json::from_slice(&std::fs::read(&marker).unwrap()).unwrap();
        assert_eq!(meta.format_version, DATA_DIR_BASE_FORMAT_VERSION);
    }

    #[test]
    fn ordinary_reopen_does_not_advance_the_baseline_format_marker() {
        let dir = tempfile::tempdir().unwrap();
        drop(open_test_store(dir.path()));
        drop(open_test_store(dir.path()));

        let marker = dir.path().join(DATA_DIR_META_FILE);
        let meta: DataDirMeta = serde_json::from_slice(&std::fs::read(marker).unwrap()).unwrap();
        assert_eq!(meta.format_version, DATA_DIR_BASE_FORMAT_VERSION);
    }

    #[test]
    fn encoded_fts_preflight_advances_marker_and_v1_refuses_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_test_store(dir.path());
        let marker = dir.path().join(DATA_DIR_META_FILE);
        let mut before: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&marker).unwrap()).unwrap();
        before["future_provenance"] = serde_json::json!({"keep": true});
        std::fs::write(&marker, serde_json::to_vec(&before).unwrap()).unwrap();

        store.ensure_fts_encoded_field_component_format().unwrap();
        // The transition is idempotent and may be called by concurrent flush
        // or merge preflights without changing its result.
        store.ensure_fts_encoded_field_component_format().unwrap();

        let marker_value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&marker).unwrap()).unwrap();
        let meta: DataDirMeta = serde_json::from_value(marker_value.clone()).unwrap();
        assert_eq!(
            meta.format_version,
            DATA_DIR_FTS_ENCODED_FIELD_COMPONENT_VERSION
        );
        assert_eq!(marker_value["future_provenance"]["keep"], true);
        assert!(IndexStore::check_data_dir_version_with_max(
            dir.path(),
            DATA_DIR_BASE_FORMAT_VERSION
        )
        .is_err());
        assert!(IndexStore::check_data_dir_version(dir.path()).is_ok());

        drop(store);
        drop(open_test_store(dir.path()));
    }

    #[test]
    fn failed_encoded_fts_marker_persistence_is_conservative_at_every_boundary() {
        for (failpoint, expected_version) in [
            (DataDirFormatWriteFailpoint::BeforeTempWrite, 1),
            (DataDirFormatWriteFailpoint::BeforeRename, 1),
            (DataDirFormatWriteFailpoint::BeforeParentFsync, 2),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let store = open_test_store(dir.path());
            store.set_data_dir_format_write_failpoint_for_test(failpoint);

            assert!(store.ensure_fts_encoded_field_component_format().is_err());
            assert_eq!(store.fts_v2_marker_durability_confirmations_for_test(), 0);
            let marker = dir.path().join(DATA_DIR_META_FILE);
            let meta: DataDirMeta =
                serde_json::from_slice(&std::fs::read(&marker).unwrap()).unwrap();
            assert_eq!(meta.format_version, expected_version, "{failpoint:?}");
            assert!(IndexStore::check_data_dir_version(dir.path()).is_ok());
            if expected_version == 2 {
                assert!(IndexStore::check_data_dir_version_with_max(dir.path(), 1).is_err());
            }

            // In the post-rename case the v2 bytes are already visible, but
            // retry must not treat visibility as durability. It crosses one
            // platform-appropriate durable replacement confirmation before
            // the store records success.
            store.ensure_fts_encoded_field_component_format().unwrap();
            assert_eq!(store.fts_v2_marker_durability_confirmations_for_test(), 1);
            store.ensure_fts_encoded_field_component_format().unwrap();
            assert_eq!(store.fts_v2_marker_durability_confirmations_for_test(), 1);
        }
    }

    #[test]
    fn concurrent_encoded_fts_preflights_are_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_test_store(dir.path());
        let barrier = Arc::new(std::sync::Barrier::new(9));
        let mut workers = Vec::new();
        for _ in 0..8 {
            let store = Arc::clone(&store);
            let barrier = Arc::clone(&barrier);
            workers.push(std::thread::spawn(move || {
                barrier.wait();
                store.ensure_fts_encoded_field_component_format()
            }));
        }
        barrier.wait();
        for worker in workers {
            worker.join().unwrap().unwrap();
        }

        let marker = dir.path().join(DATA_DIR_META_FILE);
        let meta: DataDirMeta = serde_json::from_slice(&std::fs::read(marker).unwrap()).unwrap();
        assert_eq!(
            meta.format_version,
            DATA_DIR_FTS_ENCODED_FIELD_COMPONENT_VERSION
        );
        assert_eq!(store.fts_v2_marker_durability_confirmations_for_test(), 1);
    }

    #[test]
    fn concurrent_retries_confirm_visible_unconfirmed_v2_marker_once() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_test_store(dir.path());
        store.set_data_dir_format_write_failpoint_for_test(
            DataDirFormatWriteFailpoint::BeforeParentFsync,
        );
        assert!(store.ensure_fts_encoded_field_component_format().is_err());
        assert_eq!(store.fts_v2_marker_durability_confirmations_for_test(), 0);

        let marker = dir.path().join(DATA_DIR_META_FILE);
        let meta: DataDirMeta = serde_json::from_slice(&std::fs::read(&marker).unwrap()).unwrap();
        assert_eq!(
            meta.format_version, DATA_DIR_FTS_ENCODED_FIELD_COMPONENT_VERSION,
            "the injected post-rename failure must leave v2 visible but unconfirmed"
        );

        let barrier = Arc::new(std::sync::Barrier::new(9));
        let mut workers = Vec::new();
        for _ in 0..8 {
            let store = Arc::clone(&store);
            let barrier = Arc::clone(&barrier);
            workers.push(std::thread::spawn(move || {
                barrier.wait();
                store.ensure_fts_encoded_field_component_format()
            }));
        }
        barrier.wait();
        for worker in workers {
            worker.join().unwrap().unwrap();
        }

        assert_eq!(
            store.fts_v2_marker_durability_confirmations_for_test(),
            1,
            "the format mutex must serialize visible-marker durability confirmation"
        );
    }

    #[test]
    fn case_distinguished_fts_preflight_advances_to_v3_and_v2_does_not_downgrade() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_test_store(dir.path());
        let marker = dir.path().join(DATA_DIR_META_FILE);

        store
            .ensure_fts_case_distinguished_field_component_format()
            .unwrap();
        store
            .ensure_fts_case_distinguished_field_component_format()
            .unwrap();
        assert_eq!(store.fts_v3_marker_durability_confirmations_for_test(), 1);

        let meta: DataDirMeta = serde_json::from_slice(&std::fs::read(&marker).unwrap()).unwrap();
        assert_eq!(
            meta.format_version,
            DATA_DIR_FTS_CASE_DISTINGUISHED_FIELD_COMPONENT_VERSION
        );
        assert!(IndexStore::check_data_dir_version_with_max(dir.path(), 2).is_err());
        assert!(IndexStore::check_data_dir_version(dir.path()).is_ok());

        store.ensure_fts_encoded_field_component_format().unwrap();
        let meta: DataDirMeta = serde_json::from_slice(&std::fs::read(&marker).unwrap()).unwrap();
        assert_eq!(
            meta.format_version, DATA_DIR_FTS_CASE_DISTINGUISHED_FIELD_COMPONENT_VERSION,
            "a v2 preflight must not rewrite a v3 marker"
        );
        assert_eq!(
            store.fts_v2_marker_durability_confirmations_for_test(),
            0,
            "latching the v2 flag from v3 is not a v2 confirmation"
        );
    }

    #[test]
    fn case_distinguished_fts_preflight_upgrades_a_confirmed_v2_marker() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_test_store(dir.path());
        store.ensure_fts_encoded_field_component_format().unwrap();
        assert_eq!(store.fts_v2_marker_durability_confirmations_for_test(), 1);

        store
            .ensure_fts_case_distinguished_field_component_format()
            .unwrap();
        let marker = dir.path().join(DATA_DIR_META_FILE);
        let meta: DataDirMeta = serde_json::from_slice(&std::fs::read(&marker).unwrap()).unwrap();
        assert_eq!(meta.format_version, 3);
        store.ensure_fts_encoded_field_component_format().unwrap();
        let meta: DataDirMeta = serde_json::from_slice(&std::fs::read(&marker).unwrap()).unwrap();
        assert_eq!(meta.format_version, 3);
        assert_eq!(store.fts_v2_marker_durability_confirmations_for_test(), 1);
    }

    /// THE UPGRADE PATH: an rc3-vintage data dir has NO format marker (rc3
    /// never wrote one). Reopening under this (rc4) binary must serve every
    /// doc AND stamp a marker so subsequent opens are versioned. This is the
    /// "open an rc3-vintage fixture and serve it" test.
    #[test]
    fn rc3_vintage_dir_without_marker_opens_and_serves() {
        let dir = tempfile::tempdir().unwrap();
        let ids = flush_n_docs(dir.path(), 12);

        // Simulate rc3 vintage: delete the marker this binary stamped.
        let marker = dir.path().join(DATA_DIR_META_FILE);
        std::fs::remove_file(&marker).unwrap();
        assert!(!marker.exists());

        // Reopen — must succeed and serve every doc.
        let store2 = open_test_store(dir.path());
        assert!(
            !store2.snapshot().segments.is_empty(),
            "rc3 segments must be loaded, not orphaned"
        );
        assert_all_served(&store2, &ids);

        // The upgrade re-stamps the marker.
        assert!(marker.exists(), "reopen must re-stamp the format marker");
    }

    /// serde(default) hygiene: a manifest written by a different xerj version
    /// that OMITS optional segment/snapshot fields still loads (missing
    /// fields take their defaults) rather than failing to deserialize.
    #[test]
    fn snapshot_missing_optional_fields_still_loads() {
        let dir = tempfile::tempdir().unwrap();
        let ids = flush_n_docs(dir.path(), 8);

        // Rewrite snapshot.json stripping fields we marked #[serde(default)]:
        // per-segment `sidx_path` / `has_tombstones` / `created_at_ms`, and
        // the snapshot-level `generation`.
        let snap_path = dir.path().join("snapshot.json");
        let mut v: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&snap_path).unwrap()).unwrap();
        v.as_object_mut().unwrap().remove("generation");
        for seg in v["segments"].as_array_mut().unwrap() {
            let o = seg.as_object_mut().unwrap();
            o.remove("sidx_path");
            o.remove("has_tombstones");
            o.remove("created_at_ms");
        }
        std::fs::write(&snap_path, serde_json::to_vec(&v).unwrap()).unwrap();

        let store2 = open_test_store(dir.path());
        assert!(!store2.snapshot().segments.is_empty());
        assert_all_served(&store2, &ids);
    }

    /// THE DATA-LOSS GUARD: a PRESENT-but-corrupt `snapshot.json` must make
    /// open REFUSE loudly (Err), NOT silently return an empty store. And the
    /// refusal must happen before the orphan GC, so every segment file is
    /// still on disk afterwards. Then restoring a valid manifest reopens
    /// cleanly and serves the data — proving the refusal preserved it.
    #[test]
    fn corrupt_snapshot_is_refused_and_segments_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let ids = flush_n_docs(dir.path(), 10);

        let snap_path = dir.path().join("snapshot.json");
        let good_bytes = std::fs::read(&snap_path).unwrap();

        // Count the segment files that exist before the bad open.
        let segments_dir = dir.path().join("segments");
        let seg_files_before: Vec<_> = std::fs::read_dir(&segments_dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".seg"))
            .map(|e| e.path())
            .collect();
        assert!(!seg_files_before.is_empty());

        // Corrupt the manifest (a torn write — invalid JSON).
        std::fs::write(&snap_path, b"{\"segments\": [ {\"id\": \"deadbeef\", tr").unwrap();

        // Open must REFUSE, not return an empty store.
        let err = match IndexStore::open(
            dir.path(),
            IndexStoreConfig {
                sync_mode: SyncMode::Batched,
                ..Default::default()
            },
        ) {
            Ok(_) => panic!("corrupt snapshot must refuse to open, not silently empty"),
            Err(e) => e,
        };
        assert!(
            matches!(err, StorageError::IncompatibleDataDir(_)),
            "expected IncompatibleDataDir, got {err:?}"
        );

        // Every segment file must survive the refused open (no orphan GC ran).
        for p in &seg_files_before {
            assert!(
                p.exists(),
                "segment file {p:?} must NOT be deleted when the manifest is corrupt"
            );
        }

        // Restore the good manifest → opens cleanly and serves everything.
        std::fs::write(&snap_path, &good_bytes).unwrap();
        let store2 = open_test_store(dir.path());
        assert_all_served(&store2, &ids);
    }

    /// The version gate refuses a data dir written by a NEWER xerj (marker
    /// format_version greater than this binary supports), and accepts it
    /// again once the marker is compatible.
    #[test]
    fn newer_format_marker_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let ids = flush_n_docs(dir.path(), 5);

        let marker = dir.path().join(DATA_DIR_META_FILE);
        let future = serde_json::json!({
            "format_version": DATA_DIR_FORMAT_VERSION + 1,
            "xerj_version": "9.9.9-from-the-future",
        });
        std::fs::write(&marker, serde_json::to_vec(&future).unwrap()).unwrap();

        let err = match IndexStore::open(
            dir.path(),
            IndexStoreConfig {
                sync_mode: SyncMode::Batched,
                ..Default::default()
            },
        ) {
            Ok(_) => panic!("a newer-format data dir must be refused"),
            Err(e) => e,
        };
        assert!(
            matches!(err, StorageError::IncompatibleDataDir(_)),
            "expected IncompatibleDataDir, got {err:?}"
        );

        // Segments preserved (refusal is before any GC).
        let segments_dir = dir.path().join("segments");
        assert!(std::fs::read_dir(&segments_dir)
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().ends_with(".seg")));

        // Compatible marker → opens and serves.
        let ok = serde_json::json!({ "format_version": DATA_DIR_FORMAT_VERSION });
        std::fs::write(&marker, serde_json::to_vec(&ok).unwrap()).unwrap();
        let store2 = open_test_store(dir.path());
        assert_all_served(&store2, &ids);
    }

    /// A genuinely ABSENT manifest (a fresh index that never flushed) must
    /// still open as empty — the refuse-on-corrupt change must not break the
    /// happy path of a brand-new data dir.
    #[test]
    fn absent_snapshot_opens_empty_without_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!dir.path().join("snapshot.json").exists());
        let store = open_test_store(dir.path());
        assert_eq!(store.snapshot().segments.len(), 0);
        // And ingest still works on the fresh store.
        store.index("x", serde_json::json!({"a": 1})).unwrap();
        assert!(store.version_map.get("x").is_some());
    }

    #[test]
    fn apply_merge_manifest_failure_restores_exact_input_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_test_store(dir.path());
        store.index("a", serde_json::json!({"value": "a"})).unwrap();
        store.flush().unwrap().unwrap();
        store.index("b", serde_json::json!({"value": "b"})).unwrap();
        store.flush().unwrap().unwrap();
        let before = store.snapshot();
        assert_eq!(before.segments.len(), 2);
        let before_ids: std::collections::HashSet<_> =
            before.segments.iter().map(|meta| meta.id.clone()).collect();

        let mut output = before.segments[0].clone();
        output.id = "injected-unpublished-output".into();
        output.seg_path = "segments/injected-unpublished-output.seg".into();
        output.sidx_path = "segments/injected-unpublished-output.sidx".into();
        let input_ids: Vec<_> = before.segments.iter().map(|meta| meta.id.clone()).collect();
        // apply_merge first persists the authoritative inputs before it
        // disarms recovery markers; fail the following publication save.
        store.fail_snapshot_save_after.store(1, Ordering::Release);
        assert!(store.apply_merge(&input_ids, output).is_err());

        let after_ids: std::collections::HashSet<_> = store
            .snapshot()
            .segments
            .iter()
            .map(|meta| meta.id.clone())
            .collect();
        assert_eq!(after_ids, before_ids);
        drop(before);
        drop(store);

        let reopened = open_test_store(dir.path());
        let reopened_ids: std::collections::HashSet<_> = reopened
            .snapshot()
            .segments
            .iter()
            .map(|meta| meta.id.clone())
            .collect();
        assert_eq!(reopened_ids, before_ids);
        assert_eq!(reopened.version_map.live_count(), 2);
    }

    #[test]
    fn apply_merge_reports_indeterminate_when_publication_and_rollback_saves_fail() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_test_store(dir.path());
        store.index("a", serde_json::json!({"value": "a"})).unwrap();
        store.flush().unwrap().unwrap();
        store.index("b", serde_json::json!({"value": "b"})).unwrap();
        store.flush().unwrap().unwrap();
        let before = store.snapshot();
        let mut output = before.segments[0].clone();
        output.id = "indeterminate-output".into();
        let input_ids: Vec<_> = before.segments.iter().map(|meta| meta.id.clone()).collect();
        let transaction =
            VersionRepointTransaction::with_capacity(Arc::clone(&store.version_map), 0);
        // The pre-disarm input save succeeds; publication and rollback saves
        // then both fail. The API must not claim exact rollback durability.
        store.fail_snapshot_save_after.store(1, Ordering::Release);
        store
            .snapshot_save_failures_remaining
            .store(2, Ordering::Release);
        let inputs = store.disarm_merge_inputs(&input_ids).unwrap();
        let error = store
            .apply_merge_with_repoints(inputs, output, transaction)
            .unwrap_err();
        assert!(matches!(error, MergePublicationError::Indeterminate { .. }));
    }

    /// #3351 — the engine disarms merge inputs before it opens its reader
    /// bracket, so the publication step must do no disarm work of its own
    /// (exactly one snapshot save), and a merge that stops between the two
    /// steps must leave the inputs listed, readable and restartable.
    #[test]
    fn disarmed_merge_inputs_publish_with_one_save_or_stay_listed_when_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_test_store(dir.path());
        store.index("a", serde_json::json!({"value": "a"})).unwrap();
        store.flush().unwrap().unwrap();
        store.index("b", serde_json::json!({"value": "b"})).unwrap();
        store.flush().unwrap().unwrap();
        let before = store.snapshot();
        let input_ids: Vec<_> = before.segments.iter().map(|meta| meta.id.clone()).collect();
        let segments = dir.path().join("segments");

        let dropped = store.disarm_merge_inputs(&input_ids).unwrap();
        assert_eq!(dropped.segment_ids(), input_ids.as_slice());
        for id in &input_ids {
            assert!(!segments.join(format!("{id}.complete")).exists());
        }
        drop(dropped);
        assert_eq!(store.snapshot().segments.len(), 2);
        for id in &input_ids {
            assert!(store.open_segment(id).is_ok());
        }

        let mut output = before.segments[0].clone();
        output.id = "one-save-output".into();
        let inputs = store.disarm_merge_inputs(&input_ids).unwrap();
        // Fail the next two saves. If apply ran a disarm save first, that
        // save would fail and return NotPublished before the swap. With the
        // disarm already done, the two failures are the publication save and
        // the rollback save: Indeterminate.
        store.fail_snapshot_save_after.store(0, Ordering::Release);
        store
            .snapshot_save_failures_remaining
            .store(2, Ordering::Release);
        let transaction =
            VersionRepointTransaction::with_capacity(Arc::clone(&store.version_map), 0);
        let error = store
            .apply_merge_with_repoints(inputs, output, transaction)
            .unwrap_err();
        assert!(matches!(error, MergePublicationError::Indeterminate { .. }));
        let after: std::collections::HashSet<_> = store
            .snapshot()
            .segments
            .iter()
            .map(|meta| meta.id.clone())
            .collect();
        assert_eq!(after, input_ids.iter().cloned().collect());
        drop(before);
        drop(store);

        let reopened = open_test_store(dir.path());
        assert_eq!(reopened.snapshot().segments.len(), 2);
        assert!(reopened.version_map.get("a").is_some());
        assert!(reopened.version_map.get("b").is_some());
    }

    /// #3351 Option 2 — `publish_merge_in_memory` does zero `save_snapshot()`
    /// calls; if `persist_published_merge`'s post-bracket `save_snapshot()`
    /// fails, it keeps the in-memory snapshot published, returns
    /// `maintenance_deferred: true`, and leaves input `.seg` files intact for
    /// lossless reopen.
    #[test]
    fn split_merge_publish_deferred_save_keeps_inputs_for_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_test_store(dir.path());
        store.index("a", serde_json::json!({"value": "a"})).unwrap();
        store.flush().unwrap().unwrap();
        store.index("b", serde_json::json!({"value": "b"})).unwrap();
        store.flush().unwrap().unwrap();

        let before = store.snapshot();
        assert_eq!(before.segments.len(), 2);
        let input_ids: Vec<_> = before.segments.iter().map(|m| m.id.clone()).collect();
        let segments_dir = dir.path().join("segments");

        let inputs = store.disarm_merge_inputs(&input_ids).unwrap();
        let mut output = before.segments[0].clone();
        output.id = "split-deferred-output".into();
        output.doc_count = 2;
        output.seg_path = "segments/split-deferred-output.seg".into();
        output.sidx_path = "segments/split-deferred-output.sidx".into();

        // Count `save_snapshot()` calls during Phase 1: must be strictly zero.
        let save_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let save_calls_hook = Arc::clone(&save_calls);
        store.set_snapshot_save_hook_for_test(Some(Arc::new(move || {
            save_calls_hook.fetch_add(1, Ordering::AcqRel);
        })));

        let mut tx = VersionRepointTransaction::with_capacity(Arc::clone(&store.version_map), 2);
        let out_arc: Arc<str> = Arc::from(output.id.as_str());
        for id in ["a", "b"] {
            let seq = store.version_map.get(id).unwrap().seq_no;
            tx.repoint_if_latest(id, seq, Arc::clone(&out_arc), false);
        }
        let pending = store.publish_merge_in_memory(inputs, output.clone(), tx);
        assert_eq!(
            save_calls.load(Ordering::Acquire),
            0,
            "publish_merge_in_memory must perform zero snapshot saves"
        );
        assert_eq!(store.snapshot().segments.len(), 1);
        assert_eq!(store.snapshot().segments[0].id, output.id);

        // Fail Phase 2's `save_snapshot()`.
        store.fail_next_snapshot_save_for_test();
        let outcome = store.persist_published_merge(pending).unwrap();
        assert!(matches!(
            outcome,
            MergePublicationOutcome::Published {
                maintenance_deferred: true
            }
        ));
        assert_eq!(save_calls.load(Ordering::Acquire), 1);
        // In-memory snapshot stays on `output`; input `.seg` files remain on disk.
        assert_eq!(store.snapshot().segments.len(), 1);
        assert_eq!(store.snapshot().segments[0].id, output.id);
        for id in &input_ids {
            assert!(segments_dir.join(format!("{id}.seg")).exists());
        }

        // Crash & reopen recovers the two persisted input segments cleanly.
        store.set_snapshot_save_hook_for_test(None);
        drop(before);
        drop(store);
        let reopened = open_test_store(dir.path());
        let reopened_ids: std::collections::HashSet<_> = reopened
            .snapshot()
            .segments
            .iter()
            .map(|m| m.id.clone())
            .collect();
        assert_eq!(reopened_ids, input_ids.iter().cloned().collect());
        assert_eq!(reopened.version_map.live_count(), 2);
        assert!(reopened.version_map.get("a").is_some());
        assert!(reopened.version_map.get("b").is_some());
    }

    /// #3351 Option 2 — once a subsequent `persist_published_merge` persists
    /// `snapshot.json` cleanly, previously deferred input retirements are
    /// drained and unlinked from disk.
    #[test]
    fn split_merge_publish_drains_deferred_retirements_on_next_successful_save() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_test_store(dir.path());
        for id in ["a", "b", "c", "d"] {
            store.index(id, serde_json::json!({"value": id})).unwrap();
            store.flush().unwrap().unwrap();
        }
        let segments_dir = dir.path().join("segments");
        let all_ids: Vec<_> = store
            .snapshot()
            .segments
            .iter()
            .map(|m| m.id.clone())
            .collect();
        assert_eq!(all_ids.len(), 4);

        let batch1 = all_ids[0..2].to_vec();
        let batch2 = all_ids[2..4].to_vec();

        // First merge: post-bracket save fails -> inputs stay on disk and are
        // queued for deferred retirement.
        let inputs1 = store.disarm_merge_inputs(&batch1).unwrap();
        let mut out1 = store.snapshot().segments[0].clone();
        out1.id = "drain-merged-1".into();
        out1.doc_count = 2;
        let tx1 = VersionRepointTransaction::with_capacity(Arc::clone(&store.version_map), 0);
        let pending1 = store.publish_merge_in_memory(inputs1, out1, tx1);
        store.fail_next_snapshot_save_for_test();
        assert!(matches!(
            store.persist_published_merge(pending1).unwrap(),
            MergePublicationOutcome::Published {
                maintenance_deferred: true
            }
        ));
        for id in &batch1 {
            assert!(segments_dir.join(format!("{id}.seg")).exists());
        }

        // Second merge: post-bracket save succeeds -> snapshot.json now omits
        // batch1, and deferred retirements are drained immediately.
        let inputs2 = store.disarm_merge_inputs(&batch2).unwrap();
        let mut out2 = store.snapshot().segments[0].clone();
        out2.id = "drain-merged-2".into();
        out2.doc_count = 2;
        let tx2 = VersionRepointTransaction::with_capacity(Arc::clone(&store.version_map), 0);
        let pending2 = store.publish_merge_in_memory(inputs2, out2, tx2);
        assert!(matches!(
            store.persist_published_merge(pending2).unwrap(),
            MergePublicationOutcome::Published {
                maintenance_deferred: false
            }
        ));
        for id in &batch1 {
            assert!(
                !segments_dir.join(format!("{id}.seg")).exists(),
                "deferred input {id}.seg should be retired once a subsequent snapshot save succeeds"
            );
        }
    }

    /// #3351 Option 2 — `snapshot_save_lock` serializes `save_snapshot()` across
    /// load → write → sync → rename → fsync_dir so a concurrent earlier save
    /// cannot regress `snapshot.json` back to retired merge inputs.
    #[test]
    fn snapshot_save_lock_keeps_concurrent_merge_save_monotonic() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_test_store(dir.path());
        store.index("a", serde_json::json!({"value": "a"})).unwrap();
        store.flush().unwrap().unwrap();
        store.index("b", serde_json::json!({"value": "b"})).unwrap();
        store.flush().unwrap().unwrap();

        let before = store.snapshot();
        let input_ids: Vec<_> = before.segments.iter().map(|m| m.id.clone()).collect();
        let mut output = before.segments[0].clone();
        output.id = "monotonic-merged-output".into();
        output.doc_count = 2;
        let inputs = store.disarm_merge_inputs(&input_ids).unwrap();

        // Park the first `save_snapshot()` (simulating an in-flight flush save)
        // while `snapshot_save_lock` is held, then publish the merge in memory
        // and invoke `persist_published_merge` concurrently.
        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (resume_tx, resume_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let entered_tx = Mutex::new(Some(entered_tx));
        let resume_rx = Mutex::new(Some(resume_rx));
        let hook_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hook_calls_clone = Arc::clone(&hook_calls);
        store.set_snapshot_save_hook_for_test(Some(Arc::new(move || {
            if hook_calls_clone.fetch_add(1, Ordering::AcqRel) == 0 {
                let _ = entered_tx.lock().unwrap().take().unwrap().send(());
                resume_rx
                    .lock()
                    .unwrap()
                    .take()
                    .unwrap()
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .expect("resume signal");
            }
        })));

        let flush_store = Arc::clone(&store);
        let flush_save = std::thread::spawn(move || flush_store.save_snapshot().unwrap());
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("flush save entered lock");

        // Publish merge in memory while flush save holds `snapshot_save_lock`.
        let tx = VersionRepointTransaction::with_capacity(Arc::clone(&store.version_map), 0);
        let pending = store.publish_merge_in_memory(inputs, output.clone(), tx);
        let merge_store = Arc::clone(&store);
        let merge_save =
            std::thread::spawn(move || merge_store.persist_published_merge(pending).unwrap());

        // Release the flush save; merge save must run strictly after it.
        resume_tx.send(()).unwrap();
        flush_save.join().unwrap();
        let outcome = merge_save.join().unwrap();
        assert!(matches!(
            outcome,
            MergePublicationOutcome::Published {
                maintenance_deferred: false
            }
        ));
        store.set_snapshot_save_hook_for_test(None);

        // On-disk `snapshot.json` must carry the post-merge output, never the
        // pre-merge inputs.
        let on_disk = IndexStore::load_snapshot(dir.path()).unwrap().unwrap();
        assert_eq!(on_disk.segments.len(), 1);
        assert_eq!(on_disk.segments[0].id, output.id);
        drop(before);
    }

    // ── #948: storage memtable prune on flush completion ────────────────────

    fn store_with_memtable(path: &std::path::Path) -> Arc<IndexStore> {
        IndexStore::open(
            path,
            IndexStoreConfig {
                sync_mode: SyncMode::Batched,
                ..Default::default()
            },
        )
        .unwrap()
    }

    /// The engine flush path reproduces the #948 leak at its smallest:
    /// `store.index()` pushes a `MemEntry` into `memtable_shards`, the
    /// engine finalises a flush built from an EXTERNAL `DrainedMemtable`
    /// (its own FTS memtable drain) which repoints the version map at the
    /// new segment — and pre-#948 nothing ever removed the storage-side
    /// entry, retaining one `Arc<Value>` per explicit-id write for the
    /// life of the process.
    ///
    /// FAIL-BEFORE: with the `prune_published_memtable()` call in
    /// `finalize_flush_with_publisher` reverted (test and accessors kept),
    /// `resident == 0` fails — the entry survives the publish.
    #[test]
    fn flush_finalize_prunes_published_storage_memtable() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_with_memtable(dir.path());
        let source = serde_json::json!({"v": 1});
        let seq_no = store.index("doc-1", source.clone()).unwrap();
        assert_eq!(store.resident_memtable_entries(), 1);

        // Exactly what `Index::do_flush_shard` does: hand finalize a
        // DrainedMemtable built from the engine-side (FTS) drain — the
        // storage shards are NOT drained and still hold the entry above.
        let drained = DrainedMemtable {
            entries: vec![MemEntry {
                seq_no,
                doc_id: "doc-1".to_string(),
                source: Some(std::sync::Arc::new(source)),
                source_bytes: std::sync::Arc::from(&[][..]),
                charge: 64,
            }],
        };
        match store
            .finalize_flush_with_publisher(&drained, |_| Ok(()))
            .unwrap()
        {
            FlushFinalizeOutcome::Published { .. } => {}
            other => panic!("expected Published, got {other:?}"),
        }

        assert_eq!(
            store.resident_memtable_entries(),
            0,
            "#948: once the version map repoints at the published segment, \
             the storage memtable entry must be pruned"
        );
    }

    /// The prune is conservative where it must be and exact where it can:
    /// a still-live write and a memtable-resident tombstone survive, while
    /// an entry superseded by a newer write of the same doc (still in the
    /// memtable, nothing published) is stale and dropped.
    #[test]
    fn prune_keeps_unpublished_entries() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_with_memtable(dir.path());
        store.index("live", serde_json::json!({"v": 1})).unwrap();
        store
            .index("overwritten", serde_json::json!({"v": 1}))
            .unwrap();
        store.delete("overwritten").unwrap();
        assert_eq!(
            store.resident_memtable_entries(),
            3,
            "two writes + one tombstone"
        );

        let removed = store.prune_published_memtable();
        assert_eq!(
            removed, 1,
            "only the entry superseded by the newer tombstone is prunable"
        );
        let resident = store.resident_memtable_entries();
        assert_eq!(resident, 2, "the live write and the tombstone stay");
    }
}

#[cfg(test)]
mod object_io_runtime_tests {
    /// #1122: the off-runtime object driver used to `.expect` a multi-thread
    /// runtime into existence. `build()` failing, or the worker's signal-stack
    /// mmap failing, aborted the node. The driver now runs on the caller.
    #[test]
    fn an_off_runtime_object_call_finishes_and_a_second_caller_does_too() {
        let first = super::block_on_backend(async { Ok::<u32, crate::StorageError>(7) }).unwrap();
        assert_eq!(first, 7);
        let left = std::thread::spawn(|| {
            super::block_on_backend(async { Ok::<u32, crate::StorageError>(1) })
        });
        let right = std::thread::spawn(|| {
            super::block_on_backend(async { Ok::<u32, crate::StorageError>(2) })
        });
        assert_eq!(left.join().unwrap().unwrap(), 1);
        assert_eq!(right.join().unwrap().unwrap(), 2);
    }

    /// #3353: a flush finalizer is a `spawn_blocking` task. It holds
    /// `object_publish_lock` and drives the catalog PUT through
    /// `block_on_backend`, and that PUT is `tokio::fs`, which is one more
    /// `spawn_blocking`. tokio 1.52.0 shipped a sharded blocking pool
    /// (tokio-rs/tokio#7757) in which two back-to-back `spawn_blocking` calls
    /// could both "notify" the same idle thread and start no new one. The
    /// sibling shard's finalizer took that thread, and the PUT stayed queued
    /// with no thread to run it: the object_storage_e2e hang (2-3 runs in 20).
    /// tokio reverted it in 1.52.1 (#8057).
    ///
    /// This pins what the bridge relies on: a blocking task that waits on a
    /// blocking task queued right after it, while one pool thread is idle,
    /// finishes. Each round fails after 10 s instead of hanging. On 1.52.0 a
    /// round goes wrong when the idle thread picks the waiter (about half of
    /// them), so 20 rounds catch it.
    #[test]
    fn a_blocking_task_that_waits_on_the_next_blocking_task_finishes() {
        use std::time::Duration;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            for round in 0..20 {
                // Leave exactly one blocking thread idle.
                tokio::task::spawn_blocking(|| ()).await.unwrap();
                tokio::time::sleep(Duration::from_millis(20)).await;
                let (tx, rx) = std::sync::mpsc::channel::<()>();
                let waiter = tokio::task::spawn_blocking(move || {
                    rx.recv_timeout(Duration::from_secs(10)).is_ok()
                });
                let sender = tokio::task::spawn_blocking(move || {
                    let _ = tx.send(());
                });
                assert!(
                    waiter.await.unwrap(),
                    "round {round}: the second spawn_blocking never ran while the first \
                     waited on it (tokio blocking-pool lost wakeup, #3353)"
                );
                sender.await.unwrap();
            }
        });
    }

    #[test]
    fn parallel_wal_batch_raw_roundtrip_and_crash_replay() {
        use super::{IndexStore, IndexStoreConfig};
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let padding = "x".repeat(512);
        let docs: Vec<(String, Arc<[u8]>, Arc<serde_json::Value>)> = (0..200usize)
            .map(|i| {
                let id = format!("doc-{i:04}");
                let val = serde_json::json!({
                    "title": format!("entry {i}"),
                    "pad": padding,
                    "n": i,
                });
                let bytes = Arc::<[u8]>::from(serde_json::to_vec(&val).unwrap());
                (id, bytes, Arc::new(val))
            })
            .collect();

        {
            let store = IndexStore::open(dir.path(), IndexStoreConfig::default()).unwrap();
            let batch = IndexStore::validate_preparsed_raw_batch(docs.clone()).unwrap();
            let seqs = store.wal_append_batch_raw(&batch).unwrap();
            assert_eq!(seqs.len(), 200);
            for (i, seq) in seqs.iter().enumerate() {
                assert_eq!(*seq, (i as u64) + 1);
            }
            // Drop without flushing so reopen must replay every frame from WAL.
        }

        let reopened = IndexStore::open(dir.path(), IndexStoreConfig::default()).unwrap();
        assert_eq!(reopened.version_map.live_count(), 200);
        let drained = reopened
            .take_memtable_for_flush()
            .expect("replayed WAL entries must populate memtable");
        assert_eq!(drained.entries.len(), 200);
        let by_id: std::collections::HashMap<String, (u64, serde_json::Value)> = drained
            .entries
            .into_iter()
            .map(|e| {
                (
                    e.doc_id,
                    (e.seq_no, e.source.expect("live entry").as_ref().clone()),
                )
            })
            .collect();
        for (i, (id, _, expected)) in docs.iter().enumerate() {
            let (seq, got) = by_id
                .get(id)
                .unwrap_or_else(|| panic!("missing replayed doc {id}"));
            assert_eq!(*seq, (i as u64) + 1, "seq_no mismatch for doc {i}");
            assert_eq!(got, expected.as_ref(), "payload mismatch for doc {i}");
        }
    }
}

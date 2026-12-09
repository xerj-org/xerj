//! Key-value separation and blob-file garbage-collection candidate selection,
//! ported from the `lsm-tree` crate (fjall-rs) that backs fjall's blob trees.

/// Options for key-value separation (large values live in blob files).
#[derive(Clone, Debug, PartialEq)]
pub struct KvSeparationOptions {
    /// Blob file target size in bytes.
    pub file_target_size: u64,
    /// Key-value separation threshold in bytes.
    pub separation_threshold: u32,
    /// Fraction of a blob file's bytes that must be stale before it is a
    /// rewrite candidate.
    pub staleness_threshold: f32,
    /// Fraction of the (id-ordered) stale candidates that one compaction may
    /// rewrite.
    pub age_cutoff: f32,
}

impl Default for KvSeparationOptions {
    /// The peer's defaults.
    fn default() -> Self {
        todo!("port the peer's default KvSeparationOptions")
    }
}

/// Whether a value of `value_len` bytes is written to a blob file (separated)
/// rather than stored inline in the table.
pub fn is_separated(value_len: u32, opts: &KvSeparationOptions) -> bool {
    let _ = (value_len, opts);
    todo!("port the peer's separation predicate")
}

/// One blob file referenced by a table that is being compacted.
#[derive(Clone, Debug, PartialEq)]
pub struct BlobFileInfo {
    /// Blob file id.
    pub id: u64,
    /// Total uncompressed bytes in the blob file.
    pub total_uncompressed_bytes: u64,
    /// Stale bytes recorded for this file in the version's GC stats
    /// (fragmentation map). `None` = the file has no entry there.
    pub stale_bytes: Option<u64>,
}

/// Choose which blob files a compaction rewrites (relocates), the way the peer
/// does it when it picks blob files for a compaction.
///
/// * `linked` - one entry per blob-file reference found in the tables being
///   compacted, in arbitrary order; the same file may appear more than once.
/// * `referenced_by_other_tables` - ids of blob files that are also referenced
///   by tables that are NOT part of this compaction.
///
/// Returns the chosen blob file ids, in the order the peer returns them.
pub fn pick_blob_files_to_rewrite(
    linked: &[BlobFileInfo],
    referenced_by_other_tables: &[u64],
    opts: &KvSeparationOptions,
) -> Vec<u64> {
    let _ = (linked, referenced_by_other_tables, opts);
    todo!("port the peer's blob-file rewrite candidate selection")
}

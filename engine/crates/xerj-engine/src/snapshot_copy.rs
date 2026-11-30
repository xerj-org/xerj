//! File copy with integrity data for `_snapshot` create and restore (#3745).
//!
//! A snapshot used to be a plain `std::fs::copy` of the index directory: no
//! checksum, no fsync, and restore deleted the live index before it knew the
//! snapshot was readable. This module holds the pieces both directions share:
//!
//! * [`copy_tree_hashed`] copies a directory tree, hashing every file with
//!   SHA-256 while it streams through, `fsync`s each file and each directory,
//!   and records `relative path -> (size, sha256)`;
//! * [`verify_digests`] compares the digests of a staged copy against the
//!   ones a snapshot recorded, so a flipped byte, a truncated file, a missing
//!   file or an extra file is refused before anything live is touched;
//! * [`segment_file_id`] recognises the per-segment files under `segments/`,
//!   so a snapshot copies only the segments its leased catalogue names.
//!
//! The digests are written into the snapshot's `manifest.json` under
//! [`MANIFEST_FILES_KEY`]. Snapshots written before this change (and Corpus
//! Hub packs built from them) have no such key; restore treats them as
//! legacy and skips verification, still using the staged swap.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::Path;

use sha2::{Digest, Sha256};

/// `manifest.json` key holding `{ index: { relpath: {size, sha256} } }`.
pub(crate) const MANIFEST_FILES_KEY: &str = "xerj_files";

/// Size and SHA-256 (lowercase hex) of one copied file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileDigest {
    pub size: u64,
    pub sha256: String,
}

/// Relative path (`/`-separated) -> digest, ordered for stable manifests.
pub(crate) type FileDigests = BTreeMap<String, FileDigest>;

const COPY_BUF: usize = 1 << 20;

/// Copy `src` to `dst` (which must not exist yet as a file), hashing the
/// bytes as they stream and `fsync`ing `dst` before returning.
fn copy_file_hashed(src: &Path, dst: &Path) -> std::io::Result<FileDigest> {
    let mut input = std::fs::File::open(src)?;
    let mut output = std::fs::File::create(dst)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; COPY_BUF];
    let mut size: u64 = 0;
    loop {
        let n = match input.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        hasher.update(&buf[..n]);
        output.write_all(&buf[..n])?;
        size += n as u64;
    }
    output.flush()?;
    output.sync_all()?;
    Ok(FileDigest {
        size,
        sha256: hex_lower(&hasher.finalize()),
    })
}

fn hex_lower(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// Recursively copy `src` into `dst` (created if absent), recording every
/// copied file's digest under its `/`-separated path relative to the root.
///
/// `keep(rel_path)` is asked for every file; a file it rejects is not
/// copied. Each file and each directory is `fsync`ed, so once this returns
/// the copy survives power loss.
pub(crate) fn copy_tree_hashed(
    src: &Path,
    dst: &Path,
    keep: &dyn Fn(&str) -> bool,
    out: &mut FileDigests,
) -> std::io::Result<()> {
    copy_tree_inner(src, dst, "", keep, out)
}

fn copy_tree_inner(
    src: &Path,
    dst: &Path,
    prefix: &str,
    keep: &dyn Fn(&str) -> bool,
    out: &mut FileDigests,
) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let src_path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let rel = if prefix.is_empty() {
            name.to_string()
        } else {
            format!("{prefix}/{name}")
        };
        let dst_path = dst.join(entry.file_name());
        if src_path.is_dir() {
            // Transient streaming pack/hydrate workspace (COS/S3): never copy
            // in-flight bundle temp files into snapshots.
            if name == xerj_storage::bundle::BUNDLE_TMP_DIR {
                continue;
            }
            copy_tree_inner(&src_path, &dst_path, &rel, keep, out)?;
        } else {
            if !keep(&rel) {
                continue;
            }
            let digest = copy_file_hashed(&src_path, &dst_path)?;
            out.insert(rel, digest);
        }
    }
    xerj_common::fsio::fsync_dir(dst)?;
    Ok(())
}

/// The segment id a file under `segments/` belongs to: its 36-character
/// UUID prefix (`<uuid>.seg`, `<uuid>.ids`, …). Same shape test as
/// `IndexStore::recover_orphaned_segments`, which resurrects any `.seg`
/// whose id the catalogue does not name — so a snapshot must not carry one.
pub(crate) fn segment_file_id(rel_path: &str) -> Option<&str> {
    let name = rel_path.strip_prefix("segments/")?;
    if name.contains('/') || name.len() < 37 {
        return None;
    }
    let prefix = name.get(..36)?;
    let b = prefix.as_bytes();
    if b[8] != b'-' || b[13] != b'-' || b[18] != b'-' || b[23] != b'-' {
        return None;
    }
    if name.as_bytes()[36] != b'.' {
        return None;
    }
    Some(prefix)
}

/// Serialize digests for `manifest.json`.
pub(crate) fn digests_to_json(d: &FileDigests) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    for (path, fd) in d {
        map.insert(
            path.clone(),
            serde_json::json!({ "size": fd.size, "sha256": fd.sha256 }),
        );
    }
    serde_json::Value::Object(map)
}

/// Parse digests back out of `manifest.json`. `None` when the shape is wrong.
pub(crate) fn digests_from_json(v: &serde_json::Value) -> Option<FileDigests> {
    let obj = v.as_object()?;
    let mut out = FileDigests::new();
    for (path, fd) in obj {
        let size = fd.get("size")?.as_u64()?;
        let sha256 = fd.get("sha256")?.as_str()?.to_string();
        out.insert(path.clone(), FileDigest { size, sha256 });
    }
    Some(out)
}

/// Compare a staged copy's digests against the recorded ones. Returns the
/// first problems found (at most a handful, so the error stays readable).
pub(crate) fn verify_digests(expected: &FileDigests, actual: &FileDigests) -> Result<(), String> {
    let mut problems: Vec<String> = Vec::new();
    for (path, want) in expected {
        match actual.get(path) {
            None => problems.push(format!("file [{path}] is missing")),
            Some(got) if got.size != want.size => problems.push(format!(
                "file [{path}] is {} bytes, expected {}",
                got.size, want.size
            )),
            Some(got) if got.sha256 != want.sha256 => {
                problems.push(format!("file [{path}] sha256 mismatch"))
            }
            Some(_) => {}
        }
    }
    for path in actual.keys() {
        if !expected.contains_key(path) {
            problems.push(format!("file [{path}] is not in the manifest"));
        }
    }
    if problems.is_empty() {
        return Ok(());
    }
    let total = problems.len();
    problems.truncate(5);
    let mut msg = problems.join("; ");
    if total > 5 {
        msg.push_str(&format!("; and {} more", total - 5));
    }
    Err(msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segment_file_id_matches_only_segment_files() {
        let id = "0b7c1f0e-3c3e-4f7e-9a1d-2a6b5c4d3e2f";
        assert_eq!(segment_file_id(&format!("segments/{id}.seg")), Some(id));
        assert_eq!(segment_file_id(&format!("segments/{id}.ids")), Some(id));
        assert_eq!(segment_file_id(&format!("wal/{id}.seg")), None);
        assert_eq!(segment_file_id("segments/snapshot.json"), None);
        assert_eq!(segment_file_id(&format!("segments/x/{id}.seg")), None);
    }

    #[test]
    fn copy_and_verify_round_trip_and_detect_changes() {
        let dir = tempfile::TempDir::new().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::write(src.join("a"), b"hello").unwrap();
        std::fs::write(src.join("sub/b"), b"world").unwrap();
        let mut first = FileDigests::new();
        copy_tree_hashed(&src, &dir.path().join("dst"), &|_| true, &mut first).unwrap();
        assert_eq!(first.len(), 2);
        assert_eq!(first["sub/b"].size, 5);
        // sha256("hello")
        assert_eq!(
            first["a"].sha256,
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
        let parsed = digests_from_json(&digests_to_json(&first)).unwrap();
        assert_eq!(parsed, first);
        verify_digests(&first, &parsed).unwrap();

        let mut changed = first.clone();
        changed.get_mut("a").unwrap().sha256 = "00".into();
        assert!(verify_digests(&first, &changed)
            .unwrap_err()
            .contains("sha256 mismatch"));
        let mut missing = first.clone();
        missing.remove("a");
        assert!(verify_digests(&first, &missing)
            .unwrap_err()
            .contains("missing"));
        let mut extra = first.clone();
        extra.insert("c".into(), first["a"].clone());
        assert!(verify_digests(&first, &extra)
            .unwrap_err()
            .contains("not in the manifest"));
    }

    #[test]
    fn copy_tree_skips_bundle_tmp_directory() {
        let dir = tempfile::TempDir::new().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(src.join(xerj_storage::bundle::BUNDLE_TMP_DIR)).unwrap();
        std::fs::write(src.join("snapshot.json"), b"{}").unwrap();
        std::fs::write(
            src.join(xerj_storage::bundle::BUNDLE_TMP_DIR)
                .join("pack-inflight.tmp"),
            b"half-written-bundle",
        )
        .unwrap();

        let dst = dir.path().join("dst");
        let mut digests = FileDigests::new();
        copy_tree_hashed(&src, &dst, &|_| true, &mut digests).unwrap();
        assert!(digests.contains_key("snapshot.json"));
        assert!(!dst.join(xerj_storage::bundle::BUNDLE_TMP_DIR).exists());
        assert_eq!(digests.len(), 1);
    }
}

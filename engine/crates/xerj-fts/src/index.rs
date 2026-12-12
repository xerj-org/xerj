//! FTS inverted index: writer and reader for one segment.
//!
//! ## On-disk layout
//!
//! For each indexed field `<field-component>` a segment produces four files:
//!
//! ```text
//! seg-<id>.<field-component>.fst       — FST term dictionary
//!                              value = byte offset into .post file
//! seg-<id>.<field-component>.post      — concatenated posting lists
//! seg-<id>.<field-component>.meta      — FieldStats + per-term metadata
//! seg-<id>.<field-component>.norms     — encoded per-doc field lengths
//! seg-<id>.fts-layout-v2               — exact marker when components are encoded
//! seg-<id>.fts-layout-v3               — exact marker when a literal would
//!                                        case-fold into another field on NTFS
//! ```
//!
//! Short portable field names are used literally for on-disk compatibility;
//! all other logical field names map to a bounded digest component. Layout v3
//! also digests a name whose Windows case-identity is not the name itself
//! (`page_Id`, `ı`, `ß`), so two fields cannot share one side-car file.
//!
//! The FST key is the term text (UTF-8 bytes, lexicographically sorted by construction).
//! The FST output value is the byte offset in the `.post` file.
//! `TermPostings` metadata (doc_freq, ttf) is stored in the `.meta` JSON.

use crate::{
    analyzer::AnalyzerRegistry,
    bm25::FieldStats,
    postings::{PostingsWriter, TermPostings},
};
use anyhow::{bail, Context, Result};
use byteorder::{LittleEndian, ReadBytesExt, WriteBytesExt};
use fst::{Map, MapBuilder};
use memmap2::Mmap;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    borrow::Cow,
    collections::HashMap,
    fs::{self, File},
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

/// Longest field name that can remain literal inside an FTS side-car filename.
///
/// The complete filename also carries a segment UUID, separators, an extension,
/// and sometimes `.tmp`. Keeping the user-controlled component at 128 bytes
/// leaves comfortable room below the common 255-byte component limit.
const MAX_LITERAL_FIELD_COMPONENT_BYTES: usize = 128;

/// Namespace for field names that cannot safely be used as portable filesystem
/// components. Literal names in this namespace are encoded too, so a user field
/// cannot alias another field's digest-derived component.
const ENCODED_FIELD_COMPONENT_PREFIX: &str = "__xerj_fts_field_sha256_";

/// Immutable per-segment discriminator for encoded field filename components.
///
/// This name has no FTS side-car extension, so it cannot equal any v1 file:
/// every historical file is `<segment>.<raw-field>.(fst|post|meta|norms)`.
/// It retains the segment prefix so publication manifests, rollback, orphan
/// recovery, and retirement treat it as part of the same artifact family.
const FTS_FILENAME_LAYOUT_V2_MARKER_SUFFIX: &str = "fts-layout-v2";
const FTS_FILENAME_LAYOUT_V2_MARKER_BYTES: &[u8] = b"XERJ_FTS_FILENAME_LAYOUT_V2\n";

/// Layout v3. Same digest function as v2 for names v2 already hashed. Names
/// v2 kept as literals, but which NTFS case-folds onto a different literal,
/// are hashed too. The marker is the only authority: a v2 segment that stored
/// `page_Id` literally must still open as v2.
const FTS_FILENAME_LAYOUT_V3_MARKER_SUFFIX: &str = "fts-layout-v3";
const FTS_FILENAME_LAYOUT_V3_MARKER_BYTES: &[u8] = b"XERJ_FTS_FILENAME_LAYOUT_V3\n";

/// Which filename function a segment's side-cars were written with.
///
/// Chosen from the marker file alone. Existence of a side-car is never
/// evidence: a v1 literal can alias a v2 digest component.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FilenameLayout {
    /// No marker. Paths are the raw field name when that stays inside the
    /// segment directory.
    Legacy,
    /// `fts-layout-v2`. Unsafe names are SHA-256 components; mixed-case
    /// portable names stay literal.
    Encoded,
    /// `fts-layout-v3`. v2's digests, plus a digest for any remaining literal
    /// whose Windows case-identity is not the field name itself.
    CaseDistinguished,
}

fn segment_filename_layout_v2_marker_path(segment_dir: &Path, segment_id: &str) -> PathBuf {
    segment_dir.join(format!(
        "{segment_id}.{FTS_FILENAME_LAYOUT_V2_MARKER_SUFFIX}"
    ))
}

fn segment_filename_layout_v3_marker_path(segment_dir: &Path, segment_id: &str) -> PathBuf {
    segment_dir.join(format!(
        "{segment_id}.{FTS_FILENAME_LAYOUT_V3_MARKER_SUFFIX}"
    ))
}

enum LayoutMarkerRead {
    Absent,
    Exact,
}

fn read_layout_marker(path: &Path, expected: &[u8]) -> Result<LayoutMarkerRead> {
    match fs::read(path) {
        Ok(bytes) if bytes == expected => Ok(LayoutMarkerRead::Exact),
        Ok(_) => bail!("corrupt FTS filename-layout discriminator {:?}", path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(LayoutMarkerRead::Absent),
        Err(error) => Err(error)
            .with_context(|| format!("reading FTS filename-layout discriminator {:?}", path)),
    }
}

/// v3 wins when its marker is present. A corrupt marker fails closed and does
/// not fall through to an older layout. File-family existence is never
/// layout evidence.
fn segment_filename_layout(segment_dir: &Path, segment_id: &str) -> Result<FilenameLayout> {
    let v3 = segment_filename_layout_v3_marker_path(segment_dir, segment_id);
    if matches!(
        read_layout_marker(&v3, FTS_FILENAME_LAYOUT_V3_MARKER_BYTES)?,
        LayoutMarkerRead::Exact
    ) {
        return Ok(FilenameLayout::CaseDistinguished);
    }
    let v2 = segment_filename_layout_v2_marker_path(segment_dir, segment_id);
    if matches!(
        read_layout_marker(&v2, FTS_FILENAME_LAYOUT_V2_MARKER_BYTES)?,
        LayoutMarkerRead::Exact
    ) {
        return Ok(FilenameLayout::Encoded);
    }
    Ok(FilenameLayout::Legacy)
}

/// Per-segment record of the analyzer each field's postings were built with
/// (#937). Written by [`FtsIndexWriter::finish`] as JSON
/// `{"fields":{"<field>":"<analyzer>"}}`, but ONLY when some field was
/// indexed with an analyzer other than `standard` — an index that declares
/// no analyzers produces byte- and directory-identical flushes to a
/// pre-#937 build.
///
/// The consumer is the engine's merge gate (`fts_merge_readers`): a merge
/// may replay input postings verbatim only when they were produced by the
/// same analyzer the merge output would use. Segments written by pre-#937
/// builds have no marker; their text postings are `standard` by
/// construction, which is exactly what absence reports.
const FTS_ANALYZER_MARKER_SUFFIX: &str = "ftsan";

fn segment_analyzer_marker_path(segment_dir: &Path, segment_id: &str) -> PathBuf {
    segment_dir.join(format!("{segment_id}.{FTS_ANALYZER_MARKER_SUFFIX}"))
}

/// The per-field analyzers a segment's FTS side-cars were written with.
///
/// `None` (file absent or unreadable) means "no field deviates from
/// `standard`" — the pre-#937 state. An unreadable marker on a segment
/// that WAS written with a declared analyzer can only come from
/// post-publication corruption; reporting `None` keeps the merge gate
/// conservative in the direction of re-analysis whenever the expected
/// analyzer is not `standard`, and is exactly yesterday's behaviour when
/// it is.
pub fn segment_recorded_analyzers(
    segment_dir: &Path,
    segment_id: &str,
) -> Option<HashMap<String, String>> {
    #[derive(serde::Deserialize)]
    struct Marker {
        fields: HashMap<String, String>,
    }
    let bytes = fs::read(segment_analyzer_marker_path(segment_dir, segment_id)).ok()?;
    let parsed: Marker = serde_json::from_slice(&bytes).ok()?;
    Some(parsed.fields)
}

fn is_windows_reserved_device_name(field: &str) -> bool {
    let stem = field.split('.').next().unwrap_or(field);
    if ["CON", "PRN", "AUX", "NUL"]
        .iter()
        .any(|reserved| stem.eq_ignore_ascii_case(reserved))
    {
        return true;
    }
    let bytes = stem.as_bytes();
    bytes.len() == 4
        && (bytes[..3].eq_ignore_ascii_case(b"COM") || bytes[..3].eq_ignore_ascii_case(b"LPT"))
        && matches!(bytes[3], b'1'..=b'9')
}

/// Return the bounded, portable component used for every side-car of `field`.
///
/// Existing short field names that are portable across supported filesystems
/// remain byte-for-byte compatible with the historical on-disk layout.
/// Everything else is represented by a SHA-256 digest. In particular, path
/// separators, traversal-like names, platform-reserved punctuation, controls,
/// and overlong names can never create a child path or exceed a normal
/// filesystem's component limit. Unicode, `@`, and internal spaces are valid
/// portable literals; trailing spaces and dots are not portable to Windows.
/// Preserving literals also preserves a limitation layout v2 left in place:
/// distinct portable names can alias on a filesystem that case-folds.
/// Layout v3 digests any literal whose Windows case-identity is not the name
/// itself, so `page_Id` and `page_id` (and the NTFS pairs `ı`/`i`, `ß`/`ss`,
/// `ſ`/`s`) cannot share a file. Digest-derived names remain distinct by
/// exact UTF-8 bytes modulo a SHA-256 collision. Unicode normalization
/// (NFC versus NFD) is still not encoded.
fn field_file_component(field: &str) -> Cow<'_, str> {
    if portable_literal_field(field) {
        return Cow::Borrowed(field);
    }
    Cow::Owned(digest_field_component(field))
}

fn portable_literal_field(field: &str) -> bool {
    !field.is_empty()
        && field.len() <= MAX_LITERAL_FIELD_COMPONENT_BYTES
        && field != "."
        && field != ".."
        && !field.starts_with(ENCODED_FIELD_COMPONENT_PREFIX)
        && !is_windows_reserved_device_name(field)
        && !field.ends_with(' ')
        && !field.ends_with('.')
        && field.chars().all(|character| {
            !character.is_control()
                && !matches!(
                    character,
                    '/' | '\\' | '<' | '>' | ':' | '"' | '|' | '?' | '*'
                )
        })
}

fn digest_field_component(field: &str) -> String {
    let digest = Sha256::digest(field.as_bytes());
    format!("{ENCODED_FIELD_COMPONENT_PREFIX}{digest:x}")
}

/// Layout v3 component. Unsafe names hash exactly as in v2 (the digest is of
/// the field's UTF-8 bytes, not of the v2 component). A portable literal is
/// hashed only when NTFS would treat it as the same file as a different
/// spelling.
fn field_file_component_v3(field: &str) -> Cow<'_, str> {
    if field_needs_case_distinguished_component(field) {
        Cow::Owned(digest_field_component(field))
    } else {
        field_file_component(field)
    }
}

/// `true` when v2 would keep `field` as a literal AND that literal's Windows
/// case-identity is a different string.
///
/// The identity is Unicode lowercase plus the NTFS upcase-table exceptions
/// that lowercase does not collapse: U+0131 `ı` → `i`, U+017F `ſ` → `s`,
/// U+212A `K` → `k`, U+00DF `ß` → `ss`. A name that is already that identity
/// (`page_id`, `i`, `ss`) stays a literal. Every other spelling of the same
/// identity is a digest, so the two cannot land on one NTFS file. Hashing the
/// exact bytes also keeps `Page` and `PAGE` apart from each other.
fn field_needs_case_distinguished_component(field: &str) -> bool {
    portable_literal_field(field) && !windows_case_identity_is_self(field)
}

fn windows_case_identity_is_self(field: &str) -> bool {
    if field.is_ascii() {
        return !field.bytes().any(|byte| byte.is_ascii_uppercase());
    }
    windows_case_identity(field) == field
}

fn windows_case_identity(field: &str) -> String {
    let mut identity = String::with_capacity(field.len());
    for character in field.chars() {
        push_windows_case_folded(character, &mut identity);
    }
    identity
}

fn push_windows_case_folded(character: char, out: &mut String) {
    match character {
        '\u{0131}' => out.push('i'),
        '\u{017f}' => out.push('s'),
        '\u{212a}' => out.push('k'),
        '\u{00df}' => out.push_str("ss"),
        other => {
            for lower in other.to_lowercase() {
                match lower {
                    '\u{0131}' => out.push('i'),
                    '\u{017f}' => out.push('s'),
                    '\u{212a}' => out.push('k'),
                    '\u{00df}' => out.push_str("ss"),
                    folded => out.push(folded),
                }
            }
        }
    }
}

/// Temp path beside `path` whose name cannot collide with another field's
/// temp in this process, including on a case-folding volume. The FST temp
/// used to be `{segment}.{component}.fst.tmp` with no nonce: two components
/// that NTFS treats as one name shared that temp, the first rename consumed
/// it, and the second failed with `ERROR_FILE_NOT_FOUND` inside
/// `publishing FTS side-cars`.
fn unique_temp_sibling(path: &Path) -> PathBuf {
    static NONCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let nonce = NONCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    path.with_file_name(format!("{file_name}.tmp.{}.{nonce}", std::process::id()))
}

/// Removes `path` on drop unless [`DeleteOnDrop::disarm`] ran. The FST temp
/// is not a [`xerj_common::fsio::StagedFile`] until `stage_written_file`
/// returns; a panic inside `MapBuilder` would otherwise leave the temp behind.
struct DeleteOnDrop {
    path: PathBuf,
    armed: bool,
}

impl DeleteOnDrop {
    fn arm(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for DeleteOnDrop {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn panic_payload_message(payload: &Box<dyn std::any::Any + Send>) -> String {
    // Take `&Box<_>`, not `&(dyn Any + Send)`. A function argument of the
    // trait-object type unsizes the box itself, so `downcast_ref` looks for
    // `&str` inside a payload whose concrete type is the box and misses the
    // string `panic!` actually boxed.
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "non-string panic payload".to_owned()
    }
}

/// `true` when `file_name` is an FTS side-car, layout marker, analyzer marker,
/// or unpublished temp belonging to `segment_id`. Stored-segment files
/// (`.seg`, `.sidx`, `.ids`, `.dv`) are not.
fn is_segment_fts_artifact(segment_id: &str, file_name: &str) -> bool {
    let Some(rest) = file_name
        .strip_prefix(segment_id)
        .and_then(|suffix| suffix.strip_prefix('.'))
    else {
        return false;
    };
    if rest.is_empty() {
        return false;
    }
    if rest.contains(".tmp.") {
        return true;
    }
    matches!(rest, "fts-layout-v2" | "fts-layout-v3" | "ftsan")
        || matches!(
            rest.rsplit_once('.').map(|(_, extension)| extension),
            Some("fst" | "post" | "meta" | "norms")
        )
}

/// Remove this segment's FTS side-cars, filename-layout markers, analyzer
/// marker, and unpublished temps. `.seg`, `.sidx`, `.ids`, and `.dv` stay.
///
/// `Ok(())` means none of those FTS names remain, so the stored segment can
/// be published and searched by a stored-document scan. `Err` names every
/// path that could not be removed, with that path's OS error — a partial
/// family must not be published.
pub fn discard_segment_fts_files(segment_dir: &Path, segment_id: &str) -> std::io::Result<()> {
    let entries = match fs::read_dir(segment_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let mut failures: Vec<String> = Vec::new();
    for entry in entries {
        let entry = entry?;
        let file_name = entry.file_name();
        let file_name = file_name.to_string_lossy();
        if !is_segment_fts_artifact(segment_id, &file_name) {
            continue;
        }
        let path = entry.path();
        if let Err(error) = fs::remove_file(&path) {
            if error.kind() != std::io::ErrorKind::NotFound {
                failures.push(format!("{}: {error}", path.display()));
            }
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "could not remove FTS side-cars for segment {segment_id}: {}",
            failures.join("; ")
        )))
    }
}

/// Derive one FTS side-car path from controlled components only.
fn field_sidecar_path(
    segment_dir: &Path,
    segment_id: &str,
    field_name: &str,
    extension: &str,
) -> PathBuf {
    let field_component = field_file_component(field_name);
    segment_dir.join(format!("{segment_id}.{field_component}.{extension}"))
}

fn field_sidecar_path_for_layout(
    segment_dir: &Path,
    segment_id: &str,
    field_name: &str,
    extension: &str,
    layout: FilenameLayout,
) -> PathBuf {
    match layout {
        FilenameLayout::CaseDistinguished => {
            let field_component = field_file_component_v3(field_name);
            segment_dir.join(format!("{segment_id}.{field_component}.{extension}"))
        }
        FilenameLayout::Encoded | FilenameLayout::Legacy => {
            field_sidecar_path(segment_dir, segment_id, field_name, extension)
        }
    }
}

/// Return the exact pre-fix raw path only when it remains one child of the
/// segment directory on this host.
///
/// This reader-only bridge keeps already-published Linux fields such as a raw
/// backslash, a reserved digest-prefix literal, or a formerly accepted long
/// component readable after upgrade. It never creates a path and it refuses
/// slash/backslash-as-separator shapes through the parent equality check.
fn legacy_field_sidecar_path(
    segment_dir: &Path,
    segment_id: &str,
    field_name: &str,
    extension: &str,
) -> Option<PathBuf> {
    let candidate = segment_dir.join(format!("{segment_id}.{field_name}.{extension}"));
    (candidate.parent() == Some(segment_dir)).then_some(candidate)
}

// ── FieldIndexConfig ──────────────────────────────────────────────────────────

/// Per-field indexing configuration.
#[derive(Debug, Clone)]
pub struct FieldIndexConfig {
    /// Name of the analyzer to use for this field.
    pub analyzer: String,
    /// Whether to store positions (required for phrase queries).
    pub store_positions: bool,
    /// Whether to store term vectors (for highlight / more-like-this).
    pub store_term_vectors: bool,
}

impl Default for FieldIndexConfig {
    fn default() -> Self {
        Self {
            analyzer: "standard".to_owned(),
            store_positions: true,
            store_term_vectors: false,
        }
    }
}

// ── Meta file structures ──────────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct FieldMeta {
    stats: FieldStats,
    terms: HashMap<String, SerialTermPostings>,
    /// When `false` the posting lists for this field omit both freq
    /// blocks and position blocks — each posting is just the doc_id.
    /// Readers must treat term_freq as 1 for every match.  Stored on
    /// disk as part of the `ZFM2` header.  Legacy `ZFM1` segments are
    /// implicitly `has_positions = true`.
    has_positions: bool,
    /// Format version used to read the field's FST values.
    ///
    /// * `FstValueFormat::PostingsOffset` — legacy ZFM1/ZFM2.  The FST
    ///   value is the byte offset into the `.post` file where this
    ///   term's postings start.  All of `{doc_freq, ttf, length}` are
    ///   looked up in `terms` keyed by the term string.
    /// * `FstValueFormat::MetaByteOffset` — ZFM3.  The FST value is the
    ///   byte offset of this term's 24-byte `{df, ttf, offset, length}`
    ///   record inside the `.meta` binary array.  The `.meta` file no
    ///   longer stores the term string — a 22 B/term saving on
    ///   high-cardinality keyword fields.
    fst_value_format: FstValueFormat,
    /// Raw bytes of the ZFM3 flat 24-byte-per-term records (in the same
    /// sorted-by-term order the FST enumerates).  Empty for ZFM1/ZFM2
    /// where metadata lives inside `terms`.
    flat_records: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FstValueFormat {
    /// Legacy: FST value is `postings_offset`.
    PostingsOffset,
    /// ZFM3: FST value is the byte offset of this term's record in the
    /// `.meta` flat array.  `meta[value..value+24]` holds
    /// `{doc_frequency: u32, total_term_frequency: u64,
    /// postings_offset: u64, postings_length: u32}`.
    MetaByteOffset,
}

/// Serializable version of TermPostings (all fields stored).
#[derive(Debug, Clone, Copy)]
struct SerialTermPostings {
    doc_frequency: u32,
    total_term_frequency: u64,
    postings_offset: u64,
    postings_length: u32,
}

impl From<&TermPostings> for SerialTermPostings {
    fn from(tp: &TermPostings) -> Self {
        Self {
            doc_frequency: tp.doc_frequency,
            total_term_frequency: tp.total_term_frequency,
            postings_offset: tp.postings_offset,
            postings_length: tp.postings_length,
        }
    }
}

impl From<SerialTermPostings> for TermPostings {
    fn from(s: SerialTermPostings) -> Self {
        Self {
            doc_frequency: s.doc_frequency,
            total_term_frequency: s.total_term_frequency,
            postings_offset: s.postings_offset,
            postings_length: s.postings_length,
        }
    }
}

// Binary `.meta` file format (V4 M4.7 — replaces pretty-JSON serde).
//
// Pretty-JSON was ~120 B/term (field names, quotes, indentation, newlines)
// on a dataset where the actual data per term is 24 B.  On the 66.5 M
// nginx battle that ballooned `.meta` to 8.37 GB = 126 B/doc across 2253
// segments × ~10 fields.  The binary format below is 4-20 B/term
// depending on term length — a 6-20× reduction.
//
// Layout:
//
// ```
// "ZFM1"  4 bytes magic  (legacy — implies has_positions = true)
// "ZFM2"  4 bytes magic  (adds 1-byte has_positions flag after num_terms)
// "ZFM3"  4 bytes magic  (drops term names — FST value = meta byte offset)
// u64    total_docs             (FieldStats.total_docs)
// u64    total_field_length     (FieldStats.total_field_length)
// u32    num_terms
// [ZFM2 + ZFM3] u8   has_positions
// ZFM1/ZFM2 per term (num_terms times):
//     u16  term_len
//     term_len bytes             (UTF-8 term)
//     u32  doc_frequency
//     u64  total_term_frequency
//     u64  postings_offset
//     u32  postings_length
// ZFM3 per term (fixed 24 bytes each, no term string):
//     u32  doc_frequency
//     u64  total_term_frequency
//     u64  postings_offset
//     u32  postings_length
// ```
const META_MAGIC_V1: &[u8; 4] = b"ZFM1";
const META_MAGIC_V2: &[u8; 4] = b"ZFM2";
const META_MAGIC_V3: &[u8; 4] = b"ZFM3";
/// ZFM4 = ZFM3 records section wrapped in a Zstd-19 envelope.  The
/// header bytes (magic + total_docs + total_field_length + num_terms +
/// has_positions) stay uncompressed so they're cheap to read; only
/// the per-term fixed-24-byte records (which dominate the file at
/// high-cardinality fields — 60 % of segment bytes on the bench)
/// get compressed.  Records are highly redundant (small u32/u64s,
/// monotonic offsets) so Zstd-19 typically squeezes 6-10× on them.
/// On read we decompress once into the same in-memory `flat_records`
/// `Vec<u8>` ZFM3 already populates, so the lookup hot path is
/// completely unchanged.
const META_MAGIC_V4: &[u8; 4] = b"ZFM4";
/// ZFM5 = the ZFM4 records section replaced by four columnar varint
/// streams before the Zstd envelope.  ZFM4 kept the fixed 24-byte
/// `{df u32, ttf u64, off u64, len u32}` record stride; Zstd cannot
/// match across that stride's alternating widths, so on the 100 k-doc
/// harness segment `doc_id.meta` (100 k unique terms, every one
/// `ttf == df`, every postings gap zero) still cost 138.7 KB on disk
/// for ~200 B of information.  ZFM5 stores, per term, only varints of
/// what actually varies:
///
/// ```text
///   df stream     num_terms × uvarint(doc_frequency)
///   [ttf stream]  num_terms × uvarint(ttf − df)   — elided when every
///                 term in the field has ttf == df (keyword-shaped fields)
///   gap stream    num_terms × uvarint(off − prev_off − prev_len)
///   len stream    num_terms × uvarint(postings_length)
/// ```
///
/// Measured on that segment the `.meta` family drops 200,826 → 13,774 B
/// (−93.1 %), and the win scales with term cardinality, which is exactly
/// the shape of the 66.5 M-doc nginx battle's id fields.  Peer pattern:
/// tantivy's `TermInfoValueWriter::serialize_block`
/// (`src/termdict/sstable_termdict/mod.rs:92-105`, MIT — postings-peers
/// corpus) writes block-leading absolute range starts once and then only
/// per-term `VInt(doc_freq)` + `VInt(range.len)`, reconstructing offsets
/// by accumulation.  ZFM5 keeps an explicit gap varint rather than
/// assuming contiguity — one byte per term pre-compression, and the
/// decoder never has to trust that every writer packed tightly.
///
/// On read the streams are expanded once at open time into the same
/// in-memory `flat_records` 24-byte-stride `Vec<u8>` ZFM3/ZFM4 build, so
/// the FST byte-offset lookup hot path is completely unchanged.
const META_MAGIC_V5: &[u8; 4] = b"ZFM5";
/// Postings file wrapped in a whole-file LZ4 envelope — magic prefix
/// lets the reader auto-detect and decompress while legacy `.post`
/// files (no prefix) continue to work via the raw mmap path.
const POST_MAGIC_LZ4: &[u8; 4] = b"ZPL1";
/// Postings file wrapped in a Zstd envelope, with the LEGACY ZPS1 inner
/// block framing (`[num_bits ≥ 1][u32 byte_len][payload]`, freq stream
/// always present on positioned fields).  Still written by no current
/// code path; the read side keeps these segments decodable.
const POST_MAGIC_ZSTD: &[u8; 4] = b"ZPS1";
/// Postings file wrapped in a Zstd envelope with the ZPS2 inner block
/// framing: frame-of-reference packed blocks (`[width][vbyte min]`,
/// width 0 = constant block, payload length derived), positions without
/// the derivable `u32` length prefix, and the freq stream omitted
/// entirely for a term whose `ttf == df`.  The envelope magic doubles as
/// the inner-framing version — same envelope layout as ZPS1, so only the
/// decode-time codec choice differs.  See `xerj_fts::postings`'s module
/// docs for the framing and the peer citations.
const POST_MAGIC_ZSTD_V2: &[u8; 4] = b"ZPS2";
/// Zstd compression level used for the durable segment artifacts
/// (`.meta` ZFM4, `.post` ZPS1).  Reverted from 19 to 3: this constant
/// is invoked at **flush** time, not just merge, so the ~25 MB/s/core
/// throughput of level 19 is not "out of band" — it stalls the back-
/// pressure-critical flush path.  Level 3 (~250 MB/s/core) restores
/// 1 M+ docs/s sustained ingest at a ~5 % steady-state disk cost
/// (merge-dominated long-term storage barely changes; only the
/// freshest tier-0 segments are larger before they merge).  See
/// `engine/reports/2026-04-25T21-50-00_ingest_perf_regression_zstd19.md`.
///
/// This is the **flush** level and the writer default. A merge-time caller
/// raises it via [`FtsIndexWriter::with_zstd_level`] to honour the operator's
/// `compression.level` (#318) — merge is off the ingest critical path, which
/// is exactly the distinction the paragraph above is about.
pub const ZSTD_DURABLE_LEVEL: i32 = 3;
const ZFM3_RECORD_LEN: usize = 4 + 8 + 8 + 4; // 24 bytes: df, ttf, off, len

/// Header byte length for a ZFM3 file (magic + total_docs + total_field_length
/// + num_terms + has_positions).
const ZFM3_HEADER_LEN: usize = 4 + 8 + 8 + 4 + 1;

/// Header byte length for a ZFM5 file (ZFM3 header + the `flags` byte).
const ZFM5_HEADER_LEN: usize = ZFM3_HEADER_LEN + 1;

/// Encode a `.meta` file in the ZFM3 flat format.
///
/// `sorted_terms` must be the same term-sorted order used to insert
/// into the FST; the i-th term's record lives at byte offset
/// `ZFM3_HEADER_LEN + i * ZFM3_RECORD_LEN`, which is what the FST
/// value stores for that term.  Drops the ~20 B/term term-string
/// duplication that ZFM1/ZFM2 carried, since the `.fst` already owns
/// the authoritative sorted dictionary.
/// Encode a `.meta` file in the ZFM4 format = ZFM3 header + Zstd
/// envelope around the records section.  See `META_MAGIC_V4` for the
/// motivation; on a 100 k-doc XERJ bench segment this drops the two
/// largest meta files (`.k.meta`, `.name.meta`) from 2.25 MB each to
/// ~250 KB — the single biggest disk-efficiency win.
///
/// Layout:
/// ```text
///   "ZFM4" 4
///   total_docs           u64
///   total_field_length   u64
///   num_terms            u32
///   has_positions        u8
///   uncompressed_len     u32  (= num_terms * 24, sanity check)
///   compressed_len       u32  (= len(zstd_payload), tail follows)
///   zstd_payload         compressed_len bytes
/// ```
/// Kept for the test fixtures that need a real on-disk ZFM4 segment —
/// the writer default moved to ZFM5, and the ZFM4 decode arm (upgrade
/// path for segments written between M4.7 and ZFM5) must stay exercised.
#[cfg(test)]
fn encode_field_meta_v4(
    stats: &FieldStats,
    has_positions: bool,
    sorted_terms: &[String],
    term_postings: &HashMap<String, TermPostings>,
    zstd_level: i32,
) -> Result<Vec<u8>> {
    let num_terms = sorted_terms.len();
    // Build the records section in the same byte layout that ZFM3
    // would write — that way `flat_records` in memory is identical to
    // the ZFM3 path and `lookup_term` works unchanged.
    let mut records: Vec<u8> = Vec::with_capacity(num_terms * ZFM3_RECORD_LEN);
    for term in sorted_terms {
        let tp = term_postings
            .get(term)
            .expect("sorted_terms must match term_postings keys");
        records.write_u32::<LittleEndian>(tp.doc_frequency).unwrap();
        records
            .write_u64::<LittleEndian>(tp.total_term_frequency)
            .unwrap();
        records
            .write_u64::<LittleEndian>(tp.postings_offset)
            .unwrap();
        records
            .write_u32::<LittleEndian>(tp.postings_length)
            .unwrap();
    }
    let uncompressed_len = records.len() as u32;
    let compressed =
        zstd::bulk::compress(&records, zstd_level).with_context(|| "ZFM4 zstd compress")?;
    let mut out: Vec<u8> = Vec::with_capacity(ZFM3_HEADER_LEN + 4 + 4 + compressed.len());
    out.extend_from_slice(META_MAGIC_V4);
    out.write_u64::<LittleEndian>(stats.total_docs).unwrap();
    out.write_u64::<LittleEndian>(stats.total_field_length)
        .unwrap();
    out.write_u32::<LittleEndian>(num_terms as u32).unwrap();
    out.push(if has_positions { 1u8 } else { 0u8 });
    out.write_u32::<LittleEndian>(uncompressed_len).unwrap();
    out.write_u32::<LittleEndian>(compressed.len() as u32)
        .unwrap();
    out.extend_from_slice(&compressed);
    Ok(out)
}

/// `flags` bit assignments for the ZFM5 header.
const ZFM5_FLAG_TTF_STREAM: u8 = 0x01;

/// Encode a `.meta` file in the ZFM5 format — see [`META_MAGIC_V5`].
///
/// Same header contract as ZFM4 (`num_terms`, `uncompressed_len` sanity
/// check) so the decode side can share its validation, with one extra
/// `flags` byte recording whether the ttf stream is present.
fn encode_field_meta_v5(
    stats: &FieldStats,
    has_positions: bool,
    sorted_terms: &[String],
    term_postings: &HashMap<String, TermPostings>,
    zstd_level: i32,
) -> Result<Vec<u8>> {
    use crate::postings::uvarint_encode;
    let num_terms = sorted_terms.len();
    // The ttf stream is all-or-nothing per field, decided up front: a
    // per-term "needs an entry" decision made in scan order would leave
    // the terms before the first ttf != df term without their zero
    // entries, and the reader splits sections by fixed counts.
    let mut ttf_stream_needed = false;
    for term in sorted_terms {
        let tp = term_postings
            .get(term)
            .ok_or_else(|| anyhow::anyhow!("field meta is missing postings for term '{term}'"))?;
        if tp.total_term_frequency < tp.doc_frequency as u64 {
            // A panic here aborted the flush task (`resume_unwind`) during
            // indexing. rc.97 reports described that as a panic in the fst
            // merge: this encode runs while the merged field's FST is built.
            bail!(
                "total_term_frequency {} is below doc_frequency {} for term '{term}'",
                tp.total_term_frequency,
                tp.doc_frequency
            );
        }
        if tp.total_term_frequency != tp.doc_frequency as u64 {
            ttf_stream_needed = true;
        }
    }
    let flags = if ttf_stream_needed {
        ZFM5_FLAG_TTF_STREAM
    } else {
        0u8
    };
    let mut dfs: Vec<u8> = Vec::with_capacity(num_terms);
    let mut ttf_deltas: Vec<u8> = Vec::new();
    let mut gaps: Vec<u8> = Vec::with_capacity(num_terms);
    let mut lens: Vec<u8> = Vec::with_capacity(num_terms);
    let mut prev_end = 0u64;
    for term in sorted_terms {
        let tp = term_postings
            .get(term)
            .ok_or_else(|| anyhow::anyhow!("field meta is missing postings for term '{term}'"))?;
        uvarint_encode(tp.doc_frequency as u64, &mut dfs);
        if ttf_stream_needed {
            uvarint_encode(
                tp.total_term_frequency - tp.doc_frequency as u64,
                &mut ttf_deltas,
            );
        }
        if tp.postings_offset < prev_end {
            return Err(anyhow::anyhow!(
                "ZFM5 requires monotone postings offsets (term '{term}' at {} after {})",
                tp.postings_offset,
                prev_end
            ));
        }
        uvarint_encode(tp.postings_offset - prev_end, &mut gaps);
        uvarint_encode(tp.postings_length as u64, &mut lens);
        prev_end = tp.postings_offset + tp.postings_length as u64;
    }
    let mut streams = dfs;
    streams.extend_from_slice(&ttf_deltas);
    streams.extend_from_slice(&gaps);
    streams.extend_from_slice(&lens);
    let compressed =
        zstd::bulk::compress(&streams, zstd_level).with_context(|| "ZFM5 zstd compress")?;
    let uncompressed_len = (num_terms * ZFM3_RECORD_LEN) as u32;
    let mut out: Vec<u8> = Vec::with_capacity(ZFM5_HEADER_LEN + 8 + compressed.len());
    out.extend_from_slice(META_MAGIC_V5);
    out.write_u64::<LittleEndian>(stats.total_docs).unwrap();
    out.write_u64::<LittleEndian>(stats.total_field_length)
        .unwrap();
    out.write_u32::<LittleEndian>(num_terms as u32).unwrap();
    out.push(if has_positions { 1u8 } else { 0u8 });
    out.push(flags);
    out.write_u32::<LittleEndian>(uncompressed_len).unwrap();
    out.write_u32::<LittleEndian>(compressed.len() as u32)
        .unwrap();
    out.extend_from_slice(&compressed);
    Ok(out)
}

fn decode_field_meta_binary(bytes: &[u8]) -> Result<FieldMeta> {
    use std::io::Cursor;
    if bytes.len() < 4 {
        return Err(anyhow::anyhow!("field meta: too short"));
    }
    // ZFM5 path — columnar varint streams under the Zstd envelope,
    // expanded once at open time into the ZFM3 flat-record layout.
    if &bytes[..4] == META_MAGIC_V5 {
        use crate::postings::uvarint_decode;
        // Header + flags + the two trailing length u32s
        let zfm5_prefix = ZFM5_HEADER_LEN + 4 + 4;
        if bytes.len() < zfm5_prefix {
            return Err(anyhow::anyhow!("field meta: ZFM5 truncated header"));
        }
        let mut cur = Cursor::new(&bytes[4..zfm5_prefix]);
        let total_docs = cur.read_u64::<LittleEndian>()?;
        let total_field_length = cur.read_u64::<LittleEndian>()?;
        let num_terms = cur.read_u32::<LittleEndian>()? as usize;
        let has_positions = cur.read_u8()? != 0;
        let flags = cur.read_u8()?;
        let uncompressed_len = cur.read_u32::<LittleEndian>()? as usize;
        let compressed_len = cur.read_u32::<LittleEndian>()? as usize;
        let expected_uncompressed = num_terms
            .checked_mul(ZFM3_RECORD_LEN)
            .ok_or_else(|| anyhow::anyhow!("field meta: ZFM5 num_terms overflow ({num_terms})"))?;
        if uncompressed_len != expected_uncompressed {
            return Err(anyhow::anyhow!(
                "field meta: ZFM5 length mismatch (uncompressed_len={uncompressed_len}, num_terms*24={expected_uncompressed})"
            ));
        }
        if bytes.len() != zfm5_prefix + compressed_len {
            return Err(anyhow::anyhow!(
                "field meta: ZFM5 payload length mismatch (expected {compressed_len} bytes, got {})",
                bytes.len() - zfm5_prefix
            ));
        }
        let streams = zstd::bulk::decompress(
            &bytes[zfm5_prefix..],
            // A u64 varint is at most 10 bytes, so 4 sections bound the
            // streams at 40 B/term; anything larger is corruption.
            num_terms.saturating_mul(4 * 10).max(64),
        )
        .with_context(|| "ZFM5 zstd decompress")?;
        let mut scur = Cursor::new(streams.as_slice());
        let mut read_section = |count: usize| -> Result<Vec<u64>> {
            (0..count)
                .map(|_| {
                    uvarint_decode(&mut scur).map_err(|error| {
                        anyhow::anyhow!("field meta: ZFM5 stream truncated ({error})")
                    })
                })
                .collect()
        };
        let dfs = read_section(num_terms)?;
        let ttf_deltas = if flags & ZFM5_FLAG_TTF_STREAM != 0 {
            read_section(num_terms)?
        } else {
            vec![0u64; num_terms]
        };
        let gap_section = read_section(num_terms)?;
        let len_section = read_section(num_terms)?;
        if scur.position() as usize != streams.len() {
            return Err(anyhow::anyhow!(
                "field meta: ZFM5 trailing stream bytes ({} of {})",
                streams.len() - scur.position() as usize,
                streams.len()
            ));
        }
        let mut flat_records: Vec<u8> = Vec::with_capacity(expected_uncompressed);
        let mut offset = 0u64;
        for i in 0..num_terms {
            let df = u32::try_from(dfs[i])
                .map_err(|_| anyhow::anyhow!("field meta: ZFM5 df exceeds u32"))?;
            // The delta is an untrusted varint up to u64::MAX — an
            // unchecked add would wrap in release (panic in dev) and
            // hand the ZPS2 freq-elision predicate a ttf < df, so this
            // lane fails closed exactly like the offset lanes below.
            let ttf = (df as u64)
                .checked_add(ttf_deltas[i])
                .ok_or_else(|| anyhow::anyhow!("field meta: ZFM5 ttf overflow"))?;
            offset = offset
                .checked_add(gap_section[i])
                .ok_or_else(|| anyhow::anyhow!("field meta: ZFM5 offset overflow"))?;
            let len = u32::try_from(len_section[i])
                .map_err(|_| anyhow::anyhow!("field meta: ZFM5 postings_length exceeds u32"))?;
            flat_records.write_u32::<LittleEndian>(df).unwrap();
            flat_records.write_u64::<LittleEndian>(ttf).unwrap();
            flat_records.write_u64::<LittleEndian>(offset).unwrap();
            flat_records.write_u32::<LittleEndian>(len).unwrap();
            offset = offset
                .checked_add(len as u64)
                .ok_or_else(|| anyhow::anyhow!("field meta: ZFM5 offset overflow"))?;
        }
        if flat_records.len() != expected_uncompressed {
            return Err(anyhow::anyhow!(
                "field meta: ZFM5 record expansion mismatch (got {}, expected {expected_uncompressed})",
                flat_records.len()
            ));
        }
        return Ok(FieldMeta {
            stats: FieldStats {
                total_docs,
                total_field_length,
            },
            terms: HashMap::new(),
            has_positions,
            fst_value_format: FstValueFormat::MetaByteOffset,
            flat_records,
        });
    }
    // ZFM4 path — Zstd-compressed records section.  Decompresses
    // once at open time into the same `flat_records` Vec<u8> ZFM3
    // populates, so the per-query lookup path is unchanged.
    if &bytes[..4] == META_MAGIC_V4 {
        // Header + the two trailing length u32s = 4 + 8 + 8 + 4 + 1 + 4 + 4
        let zfm4_prefix = ZFM3_HEADER_LEN + 4 + 4;
        if bytes.len() < zfm4_prefix {
            return Err(anyhow::anyhow!("field meta: ZFM4 truncated header"));
        }
        let mut cur = Cursor::new(&bytes[4..zfm4_prefix]);
        let total_docs = cur.read_u64::<LittleEndian>()?;
        let total_field_length = cur.read_u64::<LittleEndian>()?;
        let num_terms = cur.read_u32::<LittleEndian>()? as usize;
        let has_positions = cur.read_u8()? != 0;
        let uncompressed_len = cur.read_u32::<LittleEndian>()? as usize;
        let compressed_len = cur.read_u32::<LittleEndian>()? as usize;
        let expected_uncompressed = num_terms * ZFM3_RECORD_LEN;
        if uncompressed_len != expected_uncompressed {
            return Err(anyhow::anyhow!(
                "field meta: ZFM4 length mismatch (uncompressed_len={uncompressed_len}, num_terms*24={expected_uncompressed})"
            ));
        }
        if bytes.len() < zfm4_prefix + compressed_len {
            return Err(anyhow::anyhow!(
                "field meta: ZFM4 payload truncated (expected {compressed_len} bytes, got {})",
                bytes.len() - zfm4_prefix
            ));
        }
        let payload = &bytes[zfm4_prefix..zfm4_prefix + compressed_len];
        let flat_records = zstd::bulk::decompress(payload, uncompressed_len)
            .with_context(|| "ZFM4 zstd decompress")?;
        if flat_records.len() != uncompressed_len {
            return Err(anyhow::anyhow!(
                "field meta: ZFM4 decompressed size mismatch (got {}, expected {uncompressed_len})",
                flat_records.len()
            ));
        }
        return Ok(FieldMeta {
            stats: FieldStats {
                total_docs,
                total_field_length,
            },
            terms: HashMap::new(),
            has_positions,
            fst_value_format: FstValueFormat::MetaByteOffset,
            flat_records,
        });
    }
    // ZFM3 path — flat 24-byte records, no term strings stored.
    if &bytes[..4] == META_MAGIC_V3 {
        if bytes.len() < ZFM3_HEADER_LEN {
            return Err(anyhow::anyhow!("field meta: ZFM3 truncated header"));
        }
        let mut cur = Cursor::new(&bytes[4..ZFM3_HEADER_LEN]);
        let total_docs = cur.read_u64::<LittleEndian>()?;
        let total_field_length = cur.read_u64::<LittleEndian>()?;
        let num_terms = cur.read_u32::<LittleEndian>()? as usize;
        let has_positions = cur.read_u8()? != 0;
        let expected = ZFM3_HEADER_LEN + num_terms * ZFM3_RECORD_LEN;
        if bytes.len() < expected {
            return Err(anyhow::anyhow!(
                "field meta: ZFM3 body truncated (expected {expected}, got {})",
                bytes.len()
            ));
        }
        return Ok(FieldMeta {
            stats: FieldStats {
                total_docs,
                total_field_length,
            },
            // ZFM3 doesn't populate `terms` — lookups go through
            // `flat_records` via the FST byte-offset value instead.
            terms: HashMap::new(),
            has_positions,
            fst_value_format: FstValueFormat::MetaByteOffset,
            flat_records: bytes[ZFM3_HEADER_LEN..expected].to_vec(),
        });
    }

    // ZFM1 / ZFM2 path — term names + metadata interleaved.
    let is_v2 = if &bytes[..4] == META_MAGIC_V2 {
        true
    } else if &bytes[..4] == META_MAGIC_V1 {
        false
    } else {
        return Err(anyhow::anyhow!("field meta: missing ZFM1/ZFM2/ZFM3 magic"));
    };
    let mut cur = Cursor::new(&bytes[4..]);
    let total_docs = cur.read_u64::<LittleEndian>()?;
    let total_field_length = cur.read_u64::<LittleEndian>()?;
    let num_terms = cur.read_u32::<LittleEndian>()? as usize;
    let has_positions = if is_v2 {
        cur.read_u8()? != 0
    } else {
        true // legacy default
    };
    let mut terms: HashMap<String, SerialTermPostings> = HashMap::with_capacity(num_terms);
    for _ in 0..num_terms {
        let term_len = cur.read_u16::<LittleEndian>()? as usize;
        let pos = cur.position() as usize + 4;
        if bytes.len() < pos + term_len {
            return Err(anyhow::anyhow!("field meta: truncated term"));
        }
        let term_bytes = &bytes[pos..pos + term_len];
        let term = std::str::from_utf8(term_bytes)
            .map_err(|e| anyhow::anyhow!("field meta: bad utf8: {e}"))?
            .to_owned();
        cur.set_position((pos + term_len - 4) as u64);
        let doc_frequency = cur.read_u32::<LittleEndian>()?;
        let total_term_frequency = cur.read_u64::<LittleEndian>()?;
        let postings_offset = cur.read_u64::<LittleEndian>()?;
        let postings_length = cur.read_u32::<LittleEndian>()?;
        terms.insert(
            term,
            SerialTermPostings {
                doc_frequency,
                total_term_frequency,
                postings_offset,
                postings_length,
            },
        );
    }
    Ok(FieldMeta {
        stats: FieldStats {
            total_docs,
            total_field_length,
        },
        terms,
        has_positions,
        fst_value_format: FstValueFormat::PostingsOffset,
        flat_records: Vec::new(),
    })
}

// ── Multi-valued field input ──────────────────────────────────────────────────

/// Position gap inserted between two values of the same multi-valued field.
///
/// Mirrors Lucene/Elasticsearch's default `position_increment_gap` of 100.
/// Without it, `["alpha bravo", "charlie"]` would put `bravo` at position 1 and
/// `charlie` at position 2, so `match_phrase: "bravo charlie"` would match a
/// phrase that exists in NEITHER value.  100 is large enough that no realistic
/// `slop` bridges the boundary, and small enough to stay in the VByte fast path.
pub const POSITION_INCREMENT_GAP: u32 = 100;

/// The values a single document supplies for a single field.
///
/// A JSON document field is either a scalar or an array, and Elasticsearch
/// treats the array as N independent values of the field — not as one
/// concatenated value.  That distinction is invisible for an analyzed `text`
/// field only by accident (the standard tokenizer re-splits on the joining
/// space); for a `keyword` field, which is indexed with the whole input as one
/// token, joining `["red","blue"]` into `"red blue"` produces a term that
/// matches neither `red` nor `blue`.  See issue #332.
///
/// `One` exists so the overwhelmingly common single-valued case costs no extra
/// allocation on the flush/merge path — the `String` is moved in as-is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FieldValues {
    /// Exactly one value (a JSON scalar, or a one-element array).
    One(String),
    /// Two or more values (a JSON array). Never constructed with < 2 elements
    /// by [`FieldValues::from_values`], but tolerated if built directly.
    Many(Vec<String>),
}

impl FieldValues {
    /// Build from an iterator, collapsing the single-value case to `One`.
    pub fn from_values<I: IntoIterator<Item = String>>(values: I) -> Self {
        let mut v: Vec<String> = values.into_iter().collect();
        if v.len() == 1 {
            FieldValues::One(v.pop().unwrap())
        } else {
            FieldValues::Many(v)
        }
    }

    /// Iterate every value in document order.
    pub fn iter(&self) -> impl Iterator<Item = &str> {
        match self {
            FieldValues::One(s) => std::slice::from_ref(s).iter(),
            FieldValues::Many(v) => v.iter(),
        }
        .map(|s| s.as_str())
    }

    /// Number of values.
    pub fn len(&self) -> usize {
        match self {
            FieldValues::One(_) => 1,
            FieldValues::Many(v) => v.len(),
        }
    }

    /// True when the field carries no value at all (only reachable via a
    /// directly-constructed `Many(vec![])`).
    pub fn is_empty(&self) -> bool {
        match self {
            FieldValues::One(s) => s.is_empty(),
            FieldValues::Many(v) => v.iter().all(|s| s.is_empty()),
        }
    }
}

impl From<String> for FieldValues {
    fn from(s: String) -> Self {
        FieldValues::One(s)
    }
}

impl From<&str> for FieldValues {
    fn from(s: &str) -> Self {
        FieldValues::One(s.to_owned())
    }
}

impl From<Vec<String>> for FieldValues {
    fn from(v: Vec<String>) -> Self {
        FieldValues::from_values(v)
    }
}

/// Analyze every value of one field for one document and fold the tokens into
/// `field_data`.
///
/// Shared by [`FtsIndexWriter::add_document`] and
/// [`FtsIndexWriter::add_documents_parallel`] so the serial and parallel paths
/// cannot drift — the two used to hold independent copies of this loop.
///
/// Semantics per value:
/// * positions restart from `base`, which advances past the previous value's
///   last position plus [`POSITION_INCREMENT_GAP`];
/// * the norm (field length) is the SUM of every value's token count, matching
///   Lucene, so BM25 length-normalisation sees the whole field;
/// * exactly one norm entry and one `total_docs` increment per (doc, field),
///   however many values the field has.
fn index_field_values<'a>(
    field_data: &mut FieldData,
    analyzer: &crate::analyzer::AnalyzerPipeline,
    doc_ord: u32,
    values: impl Iterator<Item = &'a str>,
) {
    let mut field_len: u64 = 0;
    let mut base: u32 = 0;
    let mut first = true;
    for value in values {
        if !first {
            base = base.saturating_add(POSITION_INCREMENT_GAP);
        }
        first = false;
        let tokens = analyzer.analyze(value);
        let mut max_position = 0u32;
        for token in &tokens {
            field_data.postings.add_occurrence(
                &token.text,
                doc_ord,
                base.saturating_add(token.position),
            );
            max_position = max_position.max(token.position);
        }
        if !tokens.is_empty() {
            base = base.saturating_add(max_position).saturating_add(1);
        }
        field_len += tokens.len() as u64;
    }

    field_data
        .norms
        .push((doc_ord, norm_len_to_byte(field_len)));
    field_data.stats.total_docs += 1;
    field_data.stats.total_field_length += field_len;
}

// ── FtsIndexWriter ────────────────────────────────────────────────────────────

/// Builds the FTS inverted index for one segment.
///
/// Usage:
/// ```text
/// let mut writer = FtsIndexWriter::new(dir, segment_id, registry);
/// for doc in docs { writer.add_document(doc_id, &fields); }
/// if writer.uses_case_distinguished_field_filename_components() {
///     // The engine advances its data-directory format to v3 before this step.
///     writer.publish_case_distinguished_filename_layout()?;
/// } else if writer.uses_encoded_field_filename_components() {
///     // The engine advances its data-directory format to v2 before this step.
///     writer.publish_encoded_filename_layout()?;
/// }
/// writer.finish()?;
/// ```
pub struct FtsIndexWriter {
    segment_dir: PathBuf,
    segment_id: String,
    registry: Arc<AnalyzerRegistry>,
    /// Per-field: (config, postings_writer, field_stats, norms)
    fields: HashMap<String, FieldData>,
    /// Layout marker this writer has durably published, if any.
    published_filename_layout: Option<FilenameLayout>,
    /// Zstd effort for the `.meta` (ZFM4) and `.post` (ZPS1) envelopes.
    /// [`ZSTD_DURABLE_LEVEL`] unless [`Self::with_zstd_level`] raised it.
    zstd_level: i32,
    /// Test-only. When `finish` writes this field, it panics inside the
    /// `catch_unwind` that turns an `fst` builder panic into `Err`. Per
    /// writer, so parallel tests do not share a process-global flag.
    #[cfg(test)]
    panic_on_field: Option<String>,
}

struct FieldData {
    config: FieldIndexConfig,
    postings: PostingsWriter,
    stats: FieldStats,
    /// `(doc_id, quantised norm byte)` in insertion order.
    ///
    /// The quantisation happens HERE rather than in `write_field_static` so
    /// that the merge path can carry a source segment's norm byte through
    /// verbatim.  The legacy scale was not invertible (its byte 9
    /// dequantised to length 8, which re-quantised to byte 8), and
    /// [`FtsIndexReader::field_length`] saturates at `u16::MAX`, so a merge
    /// that read lengths back out of a source segment and re-quantised them
    /// could change BM25 length normalisation for merged documents.
    norms: Vec<(u32, u8)>,
}

impl FtsIndexWriter {
    /// Create a new writer that will output files to `segment_dir`.
    pub fn new(
        segment_dir: impl AsRef<Path>,
        segment_id: impl Into<String>,
        registry: Arc<AnalyzerRegistry>,
    ) -> Self {
        Self {
            segment_dir: segment_dir.as_ref().to_path_buf(),
            segment_id: segment_id.into(),
            registry,
            fields: HashMap::new(),
            published_filename_layout: None,
            zstd_level: ZSTD_DURABLE_LEVEL,
            #[cfg(test)]
            panic_on_field: None,
        }
    }

    /// The next [`Self::finish`] panics while writing `field`. The panic is
    /// caught and returned as that field's error, which is what an `fst`
    /// `MapBuilder` assert does on this path.
    #[cfg(test)]
    fn panic_while_writing_field(&mut self, field: impl Into<String>) {
        self.panic_on_field = Some(field.into());
    }

    /// The configuration an UNCONFIGURED field is indexed with.
    ///
    /// Pre-#937 this was always [`FieldIndexConfig::default`]
    /// (`standard`). It now resolves the registry's `default` analyzer
    /// when the index settings declared one, so a dynamically-mapped
    /// field that never entered `build_fts_field_configs` is analysed
    /// the same way at flush as the memtable analysed it at insert
    /// (`get_analyzer("default").or_else(standard)`). With no declared
    /// `default` the resolution is `standard` and behaviour is
    /// unchanged.
    fn unconfigured_field_config(registry: &AnalyzerRegistry) -> FieldIndexConfig {
        let analyzer = if registry.get_analyzer("default").is_some() {
            "default"
        } else {
            "standard"
        };
        FieldIndexConfig {
            analyzer: analyzer.to_owned(),
            store_positions: true,
            store_term_vectors: false,
        }
    }

    /// Re-encode this segment's `.meta` / `.post` at `level` instead of the
    /// flush default [`ZSTD_DURABLE_LEVEL`].
    ///
    /// For merge callers only — flush must not raise the level, and
    /// [`ZSTD_DURABLE_LEVEL`] records the measured reason. Both envelopes
    /// stay byte-format-identical across levels (zstd decode does not consult
    /// the level a payload was written at), so this changes only how hard the
    /// encoder works and how large the result is.
    pub fn with_zstd_level(mut self, level: i32) -> Self {
        self.zstd_level = level;
        self
    }

    /// Register a field with its indexing configuration.
    /// Must be called before `add_document` uses this field.
    pub fn configure_field(&mut self, field: impl Into<String>, config: FieldIndexConfig) {
        let postings = if config.store_positions {
            PostingsWriter::new()
        } else {
            PostingsWriter::new_no_positions()
        };
        self.fields.insert(
            field.into(),
            FieldData {
                config,
                postings,
                stats: FieldStats::default(),
                norms: Vec::new(),
            },
        );
    }

    /// Whether finishing this writer can create a v2 digest-derived field
    /// filename (a name that is not a portable literal).
    ///
    /// This is false for a mixed-case literal such as `page_Id`. That name
    /// needs [`Self::uses_case_distinguished_field_filename_components`].
    /// Engine callers use this after configuration/document ingestion and
    /// before [`Self::finish`] to durably advance the data-directory marker.
    pub fn uses_encoded_field_filename_components(&self) -> bool {
        self.fields
            .keys()
            .any(|field| matches!(field_file_component(field), Cow::Owned(_)))
    }

    /// Whether a portable literal in this writer would alias another field
    /// on a case-folding filesystem (`page_Id` / `page_id`, `ı` / `i`).
    pub fn uses_case_distinguished_field_filename_components(&self) -> bool {
        self.fields
            .keys()
            .any(|field| field_needs_case_distinguished_component(field))
    }

    fn required_filename_layout(&self) -> FilenameLayout {
        if self.uses_case_distinguished_field_filename_components() {
            FilenameLayout::CaseDistinguished
        } else if self.uses_encoded_field_filename_components() {
            FilenameLayout::Encoded
        } else {
            FilenameLayout::Legacy
        }
    }

    /// Durably publish this segment's immutable v2 filename discriminator.
    ///
    /// The engine must durably advance the data-directory format first, call
    /// this method second, and call [`Self::finish`] last. `finish` refuses to
    /// emit encoded side-cars without this proof. An existing discriminator is
    /// accepted only when it contains the exact v2 magic. A writer that also
    /// needs layout v3 must call
    /// [`Self::publish_case_distinguished_filename_layout`] instead: a v2
    /// marker would keep `page_Id` literal.
    pub fn publish_encoded_filename_layout(&mut self) -> Result<()> {
        if !self.uses_encoded_field_filename_components() {
            return Ok(());
        }
        if self.uses_case_distinguished_field_filename_components() {
            bail!("case-distinguished FTS field filenames require filename layout v3, not v2");
        }
        self.publish_layout_marker(FilenameLayout::Encoded, FTS_FILENAME_LAYOUT_V2_MARKER_BYTES)
    }

    /// Durably publish this segment's immutable v3 filename discriminator.
    ///
    /// The engine must durably advance the data-directory format to v3 first.
    /// A v2 reader looks `page_Id` up as a literal and would silently skip the
    /// field, so the directory marker has to refuse that binary before any v3
    /// side-car exists. No-op when no field needs the distinction.
    pub fn publish_case_distinguished_filename_layout(&mut self) -> Result<()> {
        if !self.uses_case_distinguished_field_filename_components() {
            return Ok(());
        }
        self.publish_layout_marker(
            FilenameLayout::CaseDistinguished,
            FTS_FILENAME_LAYOUT_V3_MARKER_BYTES,
        )
    }

    fn publish_layout_marker(&mut self, layout: FilenameLayout, magic: &[u8]) -> Result<()> {
        fs::create_dir_all(&self.segment_dir)
            .with_context(|| format!("creating segment dir {:?}", self.segment_dir))?;
        let marker = match layout {
            FilenameLayout::Encoded => {
                segment_filename_layout_v2_marker_path(&self.segment_dir, &self.segment_id)
            }
            FilenameLayout::CaseDistinguished => {
                segment_filename_layout_v3_marker_path(&self.segment_dir, &self.segment_id)
            }
            FilenameLayout::Legacy => return Ok(()),
        };
        match fs::read(&marker) {
            Ok(bytes) if bytes == magic => {
                // A previous attempt can have made the rename visible and
                // then failed its durability confirmation. A fresh writer has
                // no process-local proof, so confirm the directory entry
                // before authorizing encoded side-cars.
                #[cfg(not(windows))]
                xerj_common::fsio::fsync_dir(&self.segment_dir).with_context(|| {
                    format!("confirming FTS filename-layout discriminator {:?}", marker)
                })?;
                // Windows has no parent-directory fsync contract. Replacing
                // the exact marker through MoveFileExW WRITE_THROUGH also
                // repairs a visible discriminator produced by an older build
                // whose Windows directory-sync shim was a no-op.
                #[cfg(windows)]
                xerj_common::fsio::write_file_durable(&marker, magic).with_context(|| {
                    format!("confirming FTS filename-layout discriminator {:?}", marker)
                })?;
            }
            Ok(_) => bail!("corrupt FTS filename-layout discriminator {:?}", marker),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                xerj_common::fsio::write_file_durable(&marker, magic).with_context(|| {
                    format!("publishing FTS filename-layout discriminator {:?}", marker)
                })?;
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("reading FTS filename-layout discriminator {:?}", marker)
                });
            }
        }
        self.published_filename_layout = Some(layout);
        Ok(())
    }

    /// Index all text fields of one document.
    ///
    /// `fields` is a map of field name → that field's [`FieldValues`].  Each
    /// value is analyzed independently and separated from the next by
    /// [`POSITION_INCREMENT_GAP`] — a JSON array is N values of the field, not
    /// one joined value (issue #332).
    ///
    /// Fields not previously registered via `configure_field` are indexed
    /// with the default configuration (standard analyzer, positions on).
    pub fn add_document(&mut self, doc_id: u32, fields: &HashMap<String, FieldValues>) {
        for (field_name, values) in fields {
            let registry = Arc::clone(&self.registry);

            // Ensure field entry exists
            if !self.fields.contains_key(field_name) {
                self.fields.insert(
                    field_name.clone(),
                    FieldData {
                        config: Self::unconfigured_field_config(&registry),
                        postings: PostingsWriter::new(),
                        stats: FieldStats::default(),
                        norms: Vec::new(),
                    },
                );
            }

            let field_data = self.fields.get_mut(field_name).unwrap();

            // Resolve analyzer
            let analyzer_name = &field_data.config.analyzer;
            let analyzer = registry
                .get_analyzer(analyzer_name)
                .or_else(|| registry.get_analyzer("standard"))
                .unwrap();

            index_field_values(field_data, &analyzer, doc_id, values.iter());
        }
    }

    /// V4 M4 — **parallel batch** add for flush time.
    ///
    /// Reshapes `(doc_id, field, values)` from row-major (per-doc) into
    /// column-major (per-field) then tokenises + builds per-field
    /// postings in parallel via rayon.  The underlying PostingsWriter
    /// state is still single-threaded per field, but fields run in
    /// parallel, which is the biggest win since nginx logs have ~10
    /// fields and the machine has 32 cores.
    ///
    /// Correctness notes:
    /// - Every field in any doc pre-registers the same `FieldIndexConfig`
    ///   via `configure_field`, so the analyzer resolution is identical
    ///   across threads.
    /// - Doc ordinals are assigned by position in the input `docs` vec,
    ///   matching the row index the caller used with
    ///   `add_document(ordinal, ...)`.
    ///
    /// Generic over the third tuple element (a source payload the caller
    /// keeps alongside for its own use — `serde_json::Value`,
    /// `Arc<serde_json::Value>`, …): this method never reads it.
    pub fn add_documents_parallel<S: Sync>(
        &mut self,
        docs: &[(String, HashMap<String, FieldValues>, S)],
    ) {
        use rayon::prelude::*;
        use std::collections::HashMap as StdHashMap;

        // Column-major reshape: field_name → Vec<(doc_ordinal, values)>.
        // Lookup-first so the common case (field already seen) skips the
        // per-doc-field `field_name.clone()` the `entry()` API forced.
        let mut per_field: StdHashMap<String, Vec<(u32, &FieldValues)>> = StdHashMap::new();
        for (ord, (_id, fields, _src)) in docs.iter().enumerate() {
            for (field_name, values) in fields {
                if let Some(v) = per_field.get_mut(field_name) {
                    v.push((ord as u32, values));
                } else {
                    per_field
                        .entry(field_name.clone())
                        .or_default()
                        .push((ord as u32, values));
                }
            }
        }

        // Pre-register every field so the parallel build picks up the
        // right config.
        for name in per_field.keys() {
            if !self.fields.contains_key(name) {
                self.fields.insert(
                    name.clone(),
                    FieldData {
                        config: Self::unconfigured_field_config(&self.registry),
                        postings: PostingsWriter::new(),
                        stats: FieldStats::default(),
                        norms: Vec::new(),
                    },
                );
            }
        }

        // Process fields in parallel.  Each task owns its own
        // `FieldData` — we swap them back in once the parallel work
        // finishes.
        let registry = Arc::clone(&self.registry);
        let field_configs: StdHashMap<String, FieldIndexConfig> = self
            .fields
            .iter()
            .map(|(k, v)| (k.clone(), v.config.clone()))
            .collect();

        let per_field_vec: Vec<(String, Vec<(u32, &FieldValues)>)> =
            per_field.into_iter().collect();

        let built: Vec<(String, FieldData)> = per_field_vec
            .into_par_iter()
            .map(|(field_name, entries)| {
                let cfg = field_configs
                    .get(&field_name)
                    .cloned()
                    .unwrap_or_else(|| Self::unconfigured_field_config(&registry));
                let analyzer = registry
                    .get_analyzer(&cfg.analyzer)
                    .or_else(|| registry.get_analyzer("standard"))
                    .unwrap();

                let postings = if cfg.store_positions {
                    PostingsWriter::new()
                } else {
                    PostingsWriter::new_no_positions()
                };
                let mut fd = FieldData {
                    config: cfg,
                    postings,
                    stats: FieldStats::default(),
                    norms: Vec::with_capacity(entries.len()),
                };

                for (doc_ord, values) in entries {
                    index_field_values(&mut fd, &analyzer, doc_ord, values.iter());
                }
                (field_name, fd)
            })
            .collect();

        // Swap the built field data back in.
        for (name, fd) in built {
            self.fields.insert(name, fd);
        }
    }

    /// Build every field of this segment by REPLAYING the source segments'
    /// postings, instead of re-analysing their documents.
    ///
    /// This is the merge path.  `write_field_static` has always taken a
    /// `PostingsWriter`, and `PostingsWriter`'s ingest unit has always been a
    /// (term, doc, position) occurrence — never a document — so nothing in
    /// the segment writer needs an analyzer.  The engine's merge nevertheless
    /// walked back to each surviving document's stored JSON, re-extracted its
    /// field values and re-ran the whole analyzer chain, recomputing postings
    /// that were already on disk and already correct.  Under size-tiered
    /// levelling that re-analyses every document O(log N) times (#876).
    ///
    /// What this reproduces exactly, and what it does not:
    ///
    /// * **postings** — doc ids (remapped), term frequencies and positions
    ///   are replayed verbatim from the source `.post` blobs, so `doc_freq`
    ///   and every posting list are identical to a re-analysed merge.
    /// * **norms** — the source's *quantised* byte is carried through
    ///   untouched.  It cannot be recomputed from `field_length`, which
    ///   saturates at `u16::MAX` tokens.  Every byte a
    ///   reader can observe is the byte re-analysis would have written, but
    ///   the dense array may be SHORTER: byte 0 spells both "field absent"
    ///   and "field length <= 1", `load_norms` drops it on read, so a
    ///   trailing run of byte-0 documents cannot be replayed and the array
    ///   stops at the last non-zero document.  A single-token keyword field
    ///   is entirely byte 0, so its `.norms` shrinks to its header.  Nothing
    ///   a query reads changes — both files load to the identical table.
    /// * **field statistics** — `total_docs` / `total_field_length` are
    ///   carried from the source `.meta` and reduced by the dropped
    ///   documents' contribution.  With no dropped documents (the ordinary
    ///   merge) they are exact.  Two blind spots when documents ARE dropped:
    ///   a dropped document whose value analysed to zero tokens leaves no
    ///   trace in either the postings or the norms, so its `total_docs` seat
    ///   is not reclaimed; and for a docs-only field a dropped document's
    ///   length is read back from the quantised norm byte, which is exact
    ///   only up to length 7.
    /// * **`total_term_frequency`** of a docs-only field becomes its doc
    ///   frequency, because the docs-only `.post` format never stored a
    ///   per-document frequency — its reader synthesises `term_freq = 1`.
    ///   That is the value every reader of the source segment already sees,
    ///   and nothing outside this crate reads `total_term_frequency`.
    ///
    /// Returns `Err` (leaving the writer untouched) when the inputs cannot be
    /// merged this way — a field whose sources disagree about positions, or
    /// whose on-disk shape contradicts the merge-time configuration.  The
    /// caller is expected to fall back to re-analysis rather than to fail the
    /// merge.
    pub fn merge_from_segments(&mut self, sources: &[FtsMergeSource<'_>]) -> Result<()> {
        use rayon::prelude::*;

        let mut field_names: Vec<String> = Vec::new();
        let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for source in sources {
            for field in source.reader.indexed_fields() {
                if seen.insert(field) {
                    field_names.push(field.to_owned());
                }
            }
        }
        drop(seen);
        // Deterministic field order keeps a merge reproducible run to run.
        field_names.sort_unstable();

        // Snapshot the configs before the parallel pass so the closure never
        // borrows `self.fields` while the results are being inserted.
        let configs: Vec<FieldIndexConfig> = field_names
            .iter()
            .map(|field| {
                self.fields
                    .get(field)
                    .map(|data| data.config.clone())
                    .unwrap_or_default()
            })
            .collect();

        let built: Vec<Result<FieldData>> = field_names
            .par_iter()
            .zip(configs.par_iter())
            .map(|(field, config)| merge_field_from_segments(field, config, sources))
            .collect();

        // Collect every field before mutating anything: a failure must leave
        // the writer exactly as the caller configured it, so the fallback
        // path starts from a clean slate.
        let mut merged: Vec<(String, FieldData)> = Vec::with_capacity(field_names.len());
        for (field, data) in field_names.into_iter().zip(built) {
            merged.push((field, data?));
        }
        for (field, data) in merged {
            self.fields.insert(field, data);
        }
        Ok(())
    }

    /// Flush all data to disk and return field stats for the segment manifest.
    ///
    /// Field writes run in parallel via Rayon — each thread owns one field's
    /// FST + postings + meta + norms build and writes its four side-car
    /// files independently.  On a 2-text-field nginx log this halves the
    /// flush stall; on a 10-text-field catalog index it's closer to 5×.
    pub fn finish(self) -> Result<HashMap<String, FieldStats>> {
        use rayon::prelude::*;

        let layout = self.required_filename_layout();
        if layout != FilenameLayout::Legacy && self.published_filename_layout != Some(layout) {
            bail!(
                "FTS filename layout {layout:?} requires a durable per-segment layout discriminator"
            );
        }

        fs::create_dir_all(&self.segment_dir)
            .with_context(|| format!("creating segment dir {:?}", self.segment_dir))?;

        let segment_dir = self.segment_dir.clone();
        let segment_id = self.segment_id.clone();
        let zstd_level = self.zstd_level;
        #[cfg(test)]
        let panic_on_field = self.panic_on_field.clone();

        // Drain fields into a Vec so we can parallelise the iterator.
        // Cloning `stats` before consuming `field_data` — `stats` goes into
        // the returned map, `field_data` goes into the writer.
        let fields: Vec<(String, FieldStats, FieldData)> = self
            .fields
            .into_iter()
            .map(|(name, fd)| {
                let stats = fd.stats.clone();
                (name, stats, fd)
            })
            .collect();

        // #937 — record which analyzer each field's postings were built
        // with, but only when some field deviates from `standard`. The
        // engine's merge gate reads this to refuse replaying postings
        // into a term space they were not produced by (a pre-#937
        // `standard` segment inside an index that now honours a declared
        // `default`). An index that declares nothing writes no marker, so
        // its flushes stay byte- and directory-identical to a pre-#937
        // build.
        let recorded: HashMap<&str, &str> = fields
            .iter()
            .map(|(name, _stats, fd)| (name.as_str(), fd.config.analyzer.as_str()))
            .filter(|(_name, analyzer)| *analyzer != "standard")
            .collect();
        // Every side-car of this segment is staged (temp file written and
        // synced) and published together at the end: see `publish_staged`
        // for why that is as durable as one durable write per file, and for
        // the cost it removes (two device flushes per file on Apple targets).
        let mut staged: Vec<xerj_common::fsio::StagedFile> = Vec::new();
        if !recorded.is_empty() {
            #[derive(serde::Serialize)]
            struct Marker<'a> {
                fields: HashMap<&'a str, &'a str>,
            }
            let bytes = serde_json::to_vec(&Marker { fields: recorded })
                .with_context(|| "encoding FTS analyzer marker")?;
            let path = segment_analyzer_marker_path(&segment_dir, &segment_id);
            staged.push(
                xerj_common::fsio::stage_file(&path, &bytes)
                    .with_context(|| format!("writing FTS analyzer marker {:?}", path))?,
            );
        }

        // Parallel field writes.  `write_field_static` is a pure function
        // of its inputs and touches only files named after the field, so
        // there's no cross-thread contention.
        let results: Vec<Result<(String, FieldStats, Vec<xerj_common::fsio::StagedFile>)>> = fields
            .into_par_iter()
            .map(|(field_name, stats, field_data)| {
                // A panic inside `fst::MapBuilder` (its `assert!(out.is_zero())`
                // on a duplicate key the checker missed) or in the meta
                // encoder used to escape the rayon worker and `resume_unwind`
                // the flush task. Indexing then died with no path and no OS
                // error. The same failure is now this field's `Err`.
                #[cfg(test)]
                let panic_this_field = panic_on_field.as_deref() == Some(field_name.as_str());
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    #[cfg(test)]
                    if panic_this_field {
                        panic!("simulated fst merge panic");
                    }
                    Self::write_field_static(
                        &segment_dir,
                        &segment_id,
                        &field_name,
                        field_data,
                        zstd_level,
                        layout,
                    )
                }));
                match outcome {
                    Ok(result) => {
                        let files =
                            result.with_context(|| format!("writing field '{field_name}'"))?;
                        Ok((field_name, stats, files))
                    }
                    Err(payload) => {
                        bail!(
                            "writing field '{field_name}' panicked: {}",
                            panic_payload_message(&payload)
                        )
                    }
                }
            })
            .collect();

        // Surface any error (dropping `staged` removes every temp file);
        // otherwise build the stats map and publish the side-cars.
        let mut all_stats = HashMap::new();
        for r in results {
            let (name, stats, files) = r?;
            staged.extend(files);
            all_stats.insert(name, stats);
        }
        xerj_common::fsio::publish_staged(&segment_dir, staged)
            .with_context(|| format!("publishing FTS side-cars in {:?}", segment_dir))?;

        Ok(all_stats)
    }

    fn write_field_static(
        segment_dir: &Path,
        segment_id: &str,
        field_name: &str,
        field_data: FieldData,
        zstd_level: i32,
        layout: FilenameLayout,
    ) -> Result<Vec<xerj_common::fsio::StagedFile>> {
        let mut staged = Vec::with_capacity(4);
        // NOTE: `PathBuf::with_extension` replaces the final `.ext` in the path,
        // so using `segment_dir.join("segment_id.field_name")` followed by
        // `with_extension("fst")` would strip `.field_name` and collapse every
        // field to the same file. The shared helper also keeps untrusted field
        // names from becoming paths.
        let filename = |ext: &str| {
            field_sidecar_path_for_layout(segment_dir, segment_id, field_name, ext, layout)
        };
        let fst_path = filename("fst");
        let post_path = filename("post");
        let meta_path = filename("meta");
        let norms_path = filename("norms");

        // 1. Build posting data and collect (term → TermPostings) in sorted order
        let mut post_data: Vec<u8> = Vec::new();
        let mut term_postings: HashMap<String, TermPostings> = HashMap::new();

        // Collect sorted terms (FST requires lexicographic order)
        let mut sorted_terms: Vec<String> =
            field_data.postings.terms().map(|s| s.to_owned()).collect();
        sorted_terms.sort_unstable();

        // Pre-compute per-term (doc_freq, ttf) ONCE.  The previous code
        // called `term_stats().find(..)` INSIDE the per-term loop — an
        // O(T²) scan that also re-summed every candidate's ttf on each
        // probe.  On numeric-heavy segments (thousands of distinct terms
        // per field, e.g. `latency_ms`/`@timestamp` string tokens) this
        // was the dominant flush-finalize CPU cost.
        let stats_by_term: HashMap<&str, (u32, u64)> = field_data
            .postings
            .term_stats()
            .map(|(t, df, ttf)| (t, (df, ttf)))
            .collect();

        for term in &sorted_terms {
            if let Some((offset, _skip)) = field_data.postings.encode_term(term, &mut post_data) {
                // Calculate doc_freq and ttf from the writer's internal stats
                let (doc_freq, ttf) = stats_by_term.get(term.as_str()).copied().unwrap_or((0, 0));

                let end_offset = post_data.len() as u64;
                let length = (end_offset - offset) as u32;

                term_postings.insert(
                    term.clone(),
                    TermPostings {
                        doc_frequency: doc_freq,
                        total_term_frequency: ttf,
                        postings_offset: offset,
                        postings_length: length,
                    },
                );
            }
        }

        // 2. Write postings file, wrapped in the `ZPS2` Zstd envelope.
        //
        // Bit-packed doc-id blocks look high-entropy to casual eyes
        // but the residual sections, vbyte run-lengths, and block-
        // level `num_bits` headers carry enough repetition that the
        // wrapper is worth it.  Zstd-19 squeezes ~1.4× tighter than
        // LZ4 on the XERJ bench's keyword-heavy postings (`name`
        // and `k` fields dominate).  Old segments using the ZPS1/ZPL1
        // envelopes and the pre-magic raw mmap path are still
        // readable — see the open path's auto-detect block.
        //
        // Layout:
        //   "ZPS2"             4 bytes magic (also the inner-framing version)
        //   uncompressed_len   u32 little-endian
        //   payload            compressed_len bytes (zstd)
        let post_bytes_wrapped: Vec<u8> = if post_data.is_empty() {
            Vec::new()
        } else {
            let uncompressed_len = post_data.len() as u32;
            let compressed = zstd::bulk::compress(&post_data, zstd_level)
                .with_context(|| "ZPS2 zstd compress")?;
            let mut out = Vec::with_capacity(4 + 4 + compressed.len());
            out.extend_from_slice(POST_MAGIC_ZSTD_V2);
            out.write_u32::<LittleEndian>(uncompressed_len).unwrap();
            out.extend_from_slice(&compressed);
            out
        };
        // RC4 W1 #10 — every FTS side-car below is staged (synced temp file)
        // and published durably by `finish` through `fsio::publish_staged`:
        // rename and parent-directory fsync on Unix, write-through
        // replacement on Windows. These files are part of the segment publish
        // chain: the WAL entries they cover are pruned ~1 s after the flush,
        // so side-cars sitting only in the volatile page cache meant a power
        // loss could leave a registered segment with missing/torn FTS data
        // (silently wrong query results or unreadable fields) with no WAL to
        // recover from.
        staged.push(
            xerj_common::fsio::stage_file(&post_path, &post_bytes_wrapped)
                .with_context(|| format!("writing postings to {:?}", post_path))?,
        );

        // 3. Build and write FST (term → meta byte offset).
        //
        // Pre-ZFM3 the FST value was `postings_offset` and the reader
        // had to look up `{df, ttf, length}` via a second HashMap<String,
        // TermPostings> lookup in the meta file.  Storing term strings
        // twice (once in the FST, once in the meta) was pure overhead on
        // high-cardinality keyword fields (~20 B/term).  Now the FST
        // value is the byte offset of the term's fixed-24-byte record
        // inside the meta's flat array — `meta[offset..offset + 24]`
        // holds df + ttf + postings_offset + length, so one FST hit →
        // one bounded mmap read.
        // FST streams into a same-directory temp file; fsync + rename +
        // platform-specific durable replacement publishes it (RC4 W1 #10 —
        // see the postings note above).
        let fst_tmp = unique_temp_sibling(&fst_path);
        // Declared before the builder so unwind drops the file (closes it)
        // and only then deletes the temp. Armed until `stage_written_file`
        // takes ownership.
        let mut fst_tmp_cleanup = DeleteOnDrop::arm(fst_tmp.clone());
        let fst_file = BufWriter::new(
            File::create(&fst_tmp).with_context(|| format!("creating FST file {:?}", fst_tmp))?,
        );
        let mut fst_builder = MapBuilder::new(fst_file).with_context(|| "creating FST builder")?;

        // The i-th sorted term gets record slot `i`, whose byte offset
        // inside the flat meta array is `ZFM3_HEADER_LEN + i * 24`.  We
        // iterate the same sorted_terms list that built the meta body,
        // so ordering is consistent.
        for (i, term) in sorted_terms.iter().enumerate() {
            if term_postings.contains_key(term) {
                let meta_offset = (ZFM3_HEADER_LEN + i * ZFM3_RECORD_LEN) as u64;
                fst_builder
                    .insert(term.as_bytes(), meta_offset)
                    .with_context(|| format!("inserting term '{}' into FST", term))?;
            }
        }
        let mut fst_out = fst_builder.into_inner().with_context(|| "finishing FST")?;
        fst_out.flush().with_context(|| "flushing FST")?;
        staged.push(
            xerj_common::fsio::stage_written_file(&fst_tmp, &fst_path, fst_out.get_ref())
                .with_context(|| "fsyncing FST")?,
        );
        fst_tmp_cleanup.disarm();
        drop(fst_out);

        // 4. Write meta in the ZFM5 format — columnar varint streams
        //    (df, ttf-delta, gaps, lengths) under the Zstd envelope;
        //    ZFM3-compatible header so `lookup_term` can expand once at
        //    open time and use the in-memory `flat_records` Vec exactly
        //    as before.
        let has_positions = field_data.config.store_positions;
        let meta_bytes = encode_field_meta_v5(
            &field_data.stats,
            has_positions,
            &sorted_terms,
            &term_postings,
            zstd_level,
        )?;
        staged.push(
            xerj_common::fsio::stage_file(&meta_path, &meta_bytes)
                .with_context(|| format!("writing meta to {:?}", meta_path))?,
        );

        // 5. Write norms file — V4 M4.7 compact format.
        //
        // Old format was `(u32 doc_id, u16 norm)` pairs = 6 B per live
        // doc per field.  On 66.5 M nginx × 10 fields that was 3.99 GB
        // for norms alone (60 B/doc).  The new format stores ONE byte
        // per doc at the implicit index `doc_id`, using Lucene's
        // logarithmic quantisation: `byte ≈ norm_to_byte(field_len)`.
        // Missing docs get byte 0 (norm = 0).  Sparse fields still benefit
        // because the file is LZ4-compressed when > 1 KB of runs-of-zeros
        // make it worthwhile.
        //
        // Layout:
        //   "ZNM1"     4 bytes magic
        //   u8         encoding: 0 = dense u8, 1 = dense u8 + LZ4, OR'd
        //              with NORMS_ENCODING_SCALE_V2 (0x10) when the bytes use
        //              the `norm_len_to_byte` scale (#3007)
        //   u32        max_doc_id + 1   (size of implicit array)
        //   u32        payload_len
        //   payload    dense array (u8 × max_doc_id+1) or LZ4(dense)
        let mut norms = field_data.norms;
        norms.sort_unstable_by_key(|(doc_id, _)| *doc_id);
        let max_doc_id: u32 = norms.last().map(|(d, _)| *d).unwrap_or(0);
        let dense_len = (max_doc_id as usize).saturating_add(1);
        let mut dense: Vec<u8> = vec![0u8; dense_len];
        for (doc_id, norm_byte) in &norms {
            dense[*doc_id as usize] = *norm_byte;
        }

        // Try LZ4 when the dense array is big enough for compression
        // to pay off (long runs of identical norms on low-entropy fields
        // like nginx `method` compress ~8×).
        let lz4_try = lz4_flex::compress_prepend_size(&dense);
        let (encoding, payload): (u8, &[u8]) = if dense.len() > 1024 && lz4_try.len() < dense.len()
        {
            (1, &lz4_try[..])
        } else {
            (0, &dense[..])
        };

        let mut norms_bytes: Vec<u8> = Vec::with_capacity(4 + 1 + 4 + 4 + payload.len());
        norms_bytes.extend_from_slice(NORMS_MAGIC);
        norms_bytes.push(encoding | NORMS_ENCODING_SCALE_V2);
        norms_bytes.extend_from_slice(&(dense_len as u32).to_le_bytes());
        norms_bytes.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        norms_bytes.extend_from_slice(payload);
        staged.push(
            xerj_common::fsio::stage_file(&norms_path, &norms_bytes)
                .with_context(|| format!("writing norms to {:?}", norms_path))?,
        );

        Ok(staged)
    }
}

/// One input segment of a postings-level merge.
///
/// See [`FtsIndexWriter::merge_from_segments`].
pub struct FtsMergeSource<'a> {
    /// A full (NOT `open_stats_only`) reader over the source segment.
    pub reader: &'a FtsIndexReader,
    /// Source document ordinal → merged document ordinal, `None` for a
    /// document the merge drops.  Exactly one entry per document in the
    /// source segment, in that segment's own ordinal order — which is the
    /// order its stored section holds, the same alignment the doc-values
    /// side-car already relies on.
    pub doc_map: &'a [Option<u32>],
}

/// Build one merged field by replaying every source segment's postings.
fn merge_field_from_segments(
    field: &str,
    config: &FieldIndexConfig,
    sources: &[FtsMergeSource<'_>],
) -> Result<FieldData> {
    let inputs: Vec<&FtsMergeSource<'_>> = sources
        .iter()
        .filter(|source| source.reader.field_stats(field).is_some())
        .collect();

    let Some(first) = inputs.first() else {
        return Ok(FieldData {
            config: config.clone(),
            postings: if config.store_positions {
                PostingsWriter::new()
            } else {
                PostingsWriter::new_no_positions()
            },
            stats: FieldStats::default(),
            norms: Vec::new(),
        });
    };

    // A posting list's on-disk shape decides how it decodes, so every input
    // must agree with every other AND with what this writer would emit.
    // Anything else would be a re-encode, not a merge — the caller
    // re-analyses instead.
    let has_positions = first.reader.field_has_positions(field);
    for source in &inputs {
        if source.reader.field_has_positions(field) != has_positions {
            bail!("FTS merge: sources disagree on positions for field '{field}'");
        }
    }
    if has_positions != config.store_positions {
        bail!(
            "FTS merge: field '{field}' is stored with store_positions={has_positions} but the \
             merge configuration asks for {}",
            config.store_positions
        );
    }

    let mut postings = if has_positions {
        PostingsWriter::new()
    } else {
        PostingsWriter::new_no_positions()
    };
    let mut norms: Vec<(u32, u8)> = Vec::new();
    let mut stats = FieldStats::default();

    for source in &inputs {
        let source_stats = source
            .reader
            .field_stats(field)
            .expect("filtered to the sources that carry this field")
            .clone();
        let doc_count = source.doc_map.len();
        // One flag per source document: which documents the postings mention.
        // A dropped document that no posting mentions had zero tokens, and
        // its `total_docs` seat is unreclaimable — see the method docs.
        let mut had_posting = vec![false; doc_count];
        let mut dropped_token_count: u64 = 0;
        let mut failure: Option<String> = None;

        source.reader.for_each_term(field, |term| {
            let Some(term_postings) = source.reader.lookup_term(field, term) else {
                failure = Some(format!(
                    "term '{term}' of field '{field}' is in the FST but not in the .meta"
                ));
                return false;
            };
            let Some(data) = source.reader.postings_data(field, &term_postings) else {
                failure = Some(format!(
                    "field '{field}' has no postings bytes for term '{term}' (a stats-only \
                     reader cannot be merged)"
                ));
                return false;
            };
            let codec = if source.reader.field_post_block_v2(field) {
                crate::postings::PostCodec::v2_for(
                    has_positions,
                    term_postings.total_term_frequency,
                    term_postings.doc_frequency,
                )
            } else {
                crate::postings::PostCodec::V1
            };
            let mut decoded = crate::postings::PostingsReader::new_with_codec(
                data,
                term_postings.doc_frequency,
                has_positions,
                codec,
            );
            // One run per (source, term), handed to the writer in one call:
            // a per-occurrence hand-off would re-descend the term BTreeMap
            // for every token in the corpus.
            let mut run: Vec<crate::postings::DecodedPosting> =
                Vec::with_capacity(term_postings.doc_frequency as usize);
            while let Some(mut posting) = decoded.next() {
                let ordinal = posting.doc_id as usize;
                if ordinal >= doc_count {
                    failure = Some(format!(
                        "field '{field}' has a posting for doc {ordinal}, past the {doc_count} \
                         documents the caller mapped"
                    ));
                    return false;
                }
                had_posting[ordinal] = true;
                match source.doc_map[ordinal] {
                    Some(merged) => {
                        posting.doc_id = merged;
                        run.push(posting);
                    }
                    None => dropped_token_count += posting.term_freq as u64,
                }
            }
            postings.extend_postings(term, run);
            true
        });
        if let Some(message) = failure {
            bail!("FTS merge: {message}");
        }
        // An input that maps no documents puts nothing into the output, so it
        // contributes no statistics either.  Any input that DOES have
        // postings while mapping no documents was already refused above.
        if doc_count == 0 {
            continue;
        }

        let mut norm_bytes = vec![0u8; doc_count];
        for (doc_id, byte) in source.reader.field_norm_bytes(field) {
            let ordinal = doc_id as usize;
            if ordinal >= doc_count {
                bail!(
                    "FTS merge: field '{field}' has a norm for doc {ordinal}, past the \
                     {doc_count} documents the caller mapped"
                );
            }
            norm_bytes[ordinal] = byte;
        }

        let mut dropped_docs: u64 = 0;
        let mut dropped_quantised_length: u64 = 0;
        for (ordinal, &byte) in norm_bytes.iter().enumerate() {
            match source.doc_map[ordinal] {
                // Byte 0 is how the dense norms array spells BOTH "field
                // absent" and "field length 1", and `load_norms` drops it on
                // read, so a byte-0 entry cannot be recovered here and is not
                // pushed.  Every byte a reader can observe is therefore the
                // byte a re-analysing writer would have written — but NOT the
                // array's length: re-analysis pushes an entry for every doc
                // that CARRIES the field, byte 0 included, and
                // `write_field_static` sizes the dense array from the last
                // entry.  When the highest-ordinal doc carrying the field
                // quantises to 0 (field length <= 1: every single-token
                // keyword field), the replayed `.norms` stops at the last
                // NON-zero doc and is shorter, with the difference being
                // trailing zeros only.  `load_norms` filters `b != 0`, so both
                // files load to the identical norms table and no hit, score or
                // `field_length` moves.  Pinned by
                // `merge_postings_equivalence.rs::
                // a_single_token_field_replays_an_equivalent_shorter_norms_array`.
                Some(merged) => {
                    if byte != 0 {
                        norms.push((merged, byte));
                    }
                }
                None => {
                    if had_posting[ordinal] {
                        dropped_docs += 1;
                        dropped_quantised_length += norm_byte_to_len(byte) as u64;
                    }
                }
            }
        }

        stats.total_docs += source_stats.total_docs.saturating_sub(dropped_docs);
        // A positioned field knows each dropped document's exact token count
        // (the sum of its term frequencies).  A docs-only field does not —
        // its `.post` never stored one — so its dropped length comes from the
        // quantised norm byte, which is exact up to length 7.
        let dropped_length = if has_positions {
            dropped_token_count
        } else {
            dropped_quantised_length
        };
        stats.total_field_length += source_stats
            .total_field_length
            .saturating_sub(dropped_length);
    }

    // The inputs' surviving documents interleave in the merged ordinal space,
    // so a term shared by several of them arrives as several ascending runs.
    postings.sort_postings_by_doc();

    Ok(FieldData {
        config: config.clone(),
        postings,
        stats,
        norms,
    })
}

/// Every field name each of `segment_ids` holds FTS side-cars for, in the same
/// order as `segment_ids`.
///
/// A segment's field set is whatever its documents happened to carry, so it is
/// not derivable from the mapping; the merge path needs it to know which
/// readers to open.  A portable field name IS its own filename component and
/// reads straight back; a digest-encoded component is resolved against
/// `known_fields`, and an unresolvable one is an error rather than a silent
/// omission — dropping a field here would drop its postings from the merged
/// segment and silently stop its terms matching.
///
/// Takes the whole batch at once because it costs ONE directory scan. A
/// converging index keeps thousands of segments in this directory (tens of
/// thousands of side-car files), and a merge batch has up to sixteen inputs:
/// scanning per input would re-walk that directory sixteen times per batch.
pub fn segments_indexed_field_names(
    segment_dir: &Path,
    segment_ids: &[&str],
    known_fields: &[String],
) -> Result<Vec<Vec<String>>> {
    let mut encoded: HashMap<String, &str> = HashMap::new();
    for name in known_fields {
        // v2 and v3 hash unsafe names identically. v3 also hashes case-unstable
        // literals (`page_Id`) that v2 stored under the raw spelling, so a
        // directory scan has to recognize both components.
        for component in [field_file_component(name), field_file_component_v3(name)] {
            if let Cow::Owned(component) = component {
                encoded.insert(component, name.as_str());
            }
        }
    }

    let prefixes: Vec<String> = segment_ids.iter().map(|id| format!("{id}.")).collect();
    let mut per_segment: Vec<Vec<String>> = vec![Vec::new(); segment_ids.len()];
    let mut seen: Vec<std::collections::HashSet<String>> =
        vec![std::collections::HashSet::new(); segment_ids.len()];

    let entries = fs::read_dir(segment_dir)
        .with_context(|| format!("listing segment dir {:?}", segment_dir))?;
    for entry in entries {
        let entry = entry.with_context(|| format!("reading segment dir {:?}", segment_dir))?;
        let file_name = entry.file_name();
        let Some(file_name) = file_name.to_str() else {
            continue;
        };
        for (index, prefix) in prefixes.iter().enumerate() {
            let Some(rest) = file_name.strip_prefix(prefix.as_str()) else {
                continue;
            };
            // Only the FST is enumerated: it is the file `FtsIndexReader::open`
            // gates a field's existence on, and taking one extension keeps a
            // four-file family from being counted four times.  `.fst.tmp`
            // leftovers fall out here too — their final component is `tmp`.
            let Some((component, extension)) = rest.rsplit_once('.') else {
                break;
            };
            if extension != "fst" || component.is_empty() {
                break;
            }
            let name = if component.starts_with(ENCODED_FIELD_COMPONENT_PREFIX) {
                match encoded.get(component) {
                    Some(name) => (*name).to_owned(),
                    None => bail!(
                        "segment {} has an FTS side-car component that no known field name \
                         digests to: {component}",
                        segment_ids[index]
                    ),
                }
            } else {
                component.to_owned()
            };
            if seen[index].insert(name.clone()) {
                per_segment[index].push(name);
            }
            break;
        }
    }

    for names in &mut per_segment {
        names.sort_unstable();
    }
    Ok(per_segment)
}

/// [`segments_indexed_field_names`] for a single segment.
pub fn segment_indexed_field_names(
    segment_dir: &Path,
    segment_id: &str,
    known_fields: &[String],
) -> Result<Vec<String>> {
    let mut names = segments_indexed_field_names(segment_dir, &[segment_id], known_fields)?;
    Ok(names.pop().unwrap_or_default())
}

const NORMS_MAGIC: &[u8; 4] = b"ZNM1";

/// Bit in the ZNM1 `encoding` byte: the payload bytes use the
/// [`norm_len_to_byte`] scale. Without it they use the legacy
/// [`norm_legacy_byte_to_len`] scale. The low bits keep their meaning (0 = dense,
/// 1 = dense + LZ4), so a binary that predates the bit refuses the file as
/// an unknown encoding rather than misreading its lengths.
const NORMS_ENCODING_SCALE_V2: u8 = 0x10;

/// Field lengths below this are stored exactly (Lucene `SmallFloat`'s
/// `NUM_FREE_VALUES` for `intToByte4`).
const NORM_EXACT_BELOW: u64 = 24;

/// Norm byte for a field length, on the scale Lucene's `SmallFloat.intToByte4`
/// uses for BM25 norms (lucene/core/src/java/org/apache/lucene/util/
/// SmallFloat.java:147, Apache-2.0, reimplemented here): exact below 24, then
/// a 3-bit mantissa, so the 256 bytes reach `i32::MAX` tokens.
///
/// #3007: the legacy scale ([`norm_legacy_byte_to_len`]) saturated at byte 255, which
/// decodes to 1,690 tokens. Every longer field was scored as if it were 1,690
/// tokens long while `avgdl` used the true lengths, so a 7,000-token page
/// collected the length-normalisation of a much shorter one and outranked
/// the page that answered the query (SearchTome medicine R@1 56.6 against
/// 65.2 for the same BM25 with true lengths).
///
/// Length 0 and 1 both map to byte 0, as on the legacy scale: the dense
/// norms array spells "field absent" as 0 and the merge path relies on it.
#[inline]
fn norm_len_to_byte(len: u64) -> u8 {
    if len <= 1 {
        return 0;
    }
    if len < NORM_EXACT_BELOW {
        return len as u8;
    }
    let rest = (len - NORM_EXACT_BELOW).min(i32::MAX as u64 - NORM_EXACT_BELOW);
    let bits = 64 - rest.leading_zeros();
    let int4 = if bits < 4 {
        rest
    } else {
        let shift = bits - 4;
        // The top four bits; the leading one is implied by the exponent.
        ((rest >> shift) & 0x07) | (u64::from(shift + 1) << 3)
    };
    (NORM_EXACT_BELOW + int4) as u8
}

/// Field length for a [`norm_len_to_byte`] byte, saturating at `u16::MAX`
/// (the width [`FtsIndexReader::field_length`] reports).
#[inline]
fn norm_byte_to_len(b: u8) -> u16 {
    let b = u64::from(b);
    if b == 0 {
        return 1;
    }
    if b < NORM_EXACT_BELOW {
        return b as u16;
    }
    let int4 = b - NORM_EXACT_BELOW;
    let mantissa = int4 & 0x07;
    let shift = (int4 >> 3) as i64 - 1;
    let rest = if shift < 0 {
        mantissa
    } else {
        (mantissa | 0x08) << shift
    };
    (NORM_EXACT_BELOW + rest).min(u64::from(u16::MAX)) as u16
}

/// The field length a segment scores a document with: `len` through the norm
/// encoding and back ([`norm_len_to_byte`] then [`norm_byte_to_len`]), so
/// exact below 24 tokens and quantised to Lucene's `SmallFloat.intToByte4`
/// scale above, saturating at `u16::MAX`; 0 and 1 both read as 1.
///
/// Every other BM25 scorer (the memtable's postings, the stored-document
/// scan) has the document's TRUE length in hand. Scoring with it instead of
/// this value gave a long document one score while it was buffered and
/// another once flushed (ES scores with the quantised norm in every segment).
#[inline]
pub fn scored_field_length(len: u64) -> u32 {
    u32::from(norm_byte_to_len(norm_len_to_byte(len)))
}

/// Field length for a byte on the legacy (pre-#3007) logarithmic scale,
/// `byte = (log2(len) - 3) * 32 + 8` with lengths 1..=8 stored as 0..=7.
/// That scale saturated at byte 255 = 1,690 tokens. New segments use
/// [`norm_len_to_byte`]; this only reads the norms of a segment written
/// before the [`NORMS_ENCODING_SCALE_V2`] bit.
#[inline]
fn norm_legacy_byte_to_len(b: u8) -> u16 {
    if b < 8 {
        return (b + 1) as u16;
    }
    let l = ((b - 8) as f64) / 32.0 + 3.0;
    let v = l.exp2();
    v.min(u16::MAX as f64) as u16
}

// ── FtsIndexReader ────────────────────────────────────────────────────────────

/// One field's norms, from [`FtsIndexReader::field_lengths`].
#[derive(Clone, Copy)]
pub struct FieldLengths<'a> {
    norms: &'a [(u32, u16, u8)],
}

impl FieldLengths<'_> {
    /// Same answer as [`FtsIndexReader::field_length`] for this field.
    ///
    /// Dense fast path: when every document up to `doc_id` carries the field,
    /// `norms[doc_id]` holds `doc_id` directly in O(1); otherwise fall back to
    /// binary search bounded at `doc_id` (doc IDs are strictly increasing, so
    /// `norms[i].0 >= i` and `doc_id` can never appear past index `doc_id`).
    #[inline]
    pub fn get(&self, doc_id: u32) -> Option<u16> {
        let idx = doc_id as usize;
        if let Some(&(id, len, _)) = self.norms.get(idx) {
            if id == doc_id {
                return Some(len);
            }
        }
        let upper = idx.min(self.norms.len());
        self.norms[..upper]
            .binary_search_by_key(&doc_id, |(id, _, _)| *id)
            .ok()
            .map(|i| self.norms[i].1)
    }
}

/// Provides term lookup into a segment's FTS data.
///
/// Designed for mmap-friendly usage: the FST and postings data can be backed
/// by `memmap2::Mmap` buffers; only the meta JSON and norms are read eagerly.
pub struct FtsIndexReader {
    #[allow(dead_code)]
    segment_dir: PathBuf,
    #[allow(dead_code)]
    segment_id: String,
    /// Loaded per-field data
    fields: rustc_hash::FxHashMap<String, LoadedField>,
    /// Upper-bound hint on segment doc count (max of loaded norms max doc_id+1
    /// and field stats doc_count) for sizing dense scratch accumulators.
    max_doc_hint: u32,
    /// Set by [`FtsIndexReader::open_stats_only`]: the postings envelope and
    /// the norms table were NOT loaded, so this reader can answer
    /// `field_stats` / `term_doc_freq` (FST + `.meta` only) and nothing else.
    /// `postings_data` and `field_length` fail closed (`None`) rather than
    /// silently returning empty payloads — a stats-only reader handed to the
    /// searcher must produce zero hits, never wrong ones.
    stats_only: bool,
}

/// Backing storage for a field's postings bytes.
///
/// We prefer `Mmap` so `FtsIndexReader::open` allocates almost nothing per
/// segment and the OS page cache serves hot byte ranges.  Falls back to an
/// owned `Vec<u8>` when the file is in a read-only filesystem / tmpfs that
/// refuses to mmap (rare in practice but safer than panicking).
enum PostData {
    Mmap(Mmap),
    Owned(Vec<u8>),
}

impl PostData {
    #[inline]
    fn as_bytes(&self) -> &[u8] {
        match self {
            PostData::Mmap(m) => &m[..],
            PostData::Owned(v) => v.as_slice(),
        }
    }
}

/// Backing storage for a field's FST (term dictionary).
///
/// `fst::Map` is generic over `T: AsRef<[u8]>`.  `Mmap` implements
/// `AsRef<[u8]>` so `Map<Mmap>` is the mmap-backed fast path;
/// `Map<Vec<u8>>` is the owned fallback for filesystems that refuse mmap.
enum FstData {
    Mmap(Map<Mmap>),
    Owned(Map<Vec<u8>>),
}

impl FstData {
    #[inline]
    fn get(&self, key: &[u8]) -> Option<u64> {
        match self {
            FstData::Mmap(m) => m.get(key),
            FstData::Owned(m) => m.get(key),
        }
    }
}

struct LoadedField {
    /// FST term dictionary — mmap'd where possible.
    fst: FstData,
    /// Raw postings bytes — mmap'd where possible.
    post_data: PostData,
    /// The envelope magic said `ZPS2`: the inner block framing is the
    /// frame-of-reference layout (see `xerj_fts::postings`).  Every other
    /// envelope (ZPS1, ZPL1, raw) predates it and decodes as `PostCodec::V1`.
    post_block_v2: bool,
    /// Pre-parsed metadata (term postings, field stats) — small, stays owned.
    meta: FieldMeta,
    /// `(doc_id, field_length, quantised norm byte)`, sorted by doc_id.
    ///
    /// The raw byte rides along beside the dequantised length because the
    /// merge path must reproduce the source segment's norms file byte for
    /// byte: the dequantised length saturates at `u16::MAX`, and a legacy
    /// segment's byte was re-scaled once on load (see `load_norms`), so
    /// re-quantising the length is not guaranteed to give the byte back.  `(u32, u16, u8)` still occupies 8 bytes
    /// after padding, so this costs no memory over the old `(u32, u16)`.
    norms: Vec<(u32, u16, u8)>,
}

impl FtsIndexReader {
    /// Load an existing segment's FTS data from disk.
    pub fn open(
        segment_dir: impl AsRef<Path>,
        segment_id: impl Into<String>,
        field_names: &[&str],
    ) -> Result<Self> {
        Self::open_inner(segment_dir, segment_id, field_names, false)
    }

    /// Upper estimate of the heap a full [`Self::open`] of `field_names`
    /// would retain, read from file headers and sizes only (#2427/#1122).
    ///
    /// Lets the engine reserve read memory *before* it pays the postings
    /// decompress. Per field: the uncompressed postings length from the
    /// `ZPS1`/`ZPS2`/`ZPL1` envelope header (or the file length of a raw
    /// `.post`), the `.fst` file length, 8 bytes per dense norms entry, and
    /// the decoded `.meta` term records (`num_terms` from its header). A field whose files are
    /// missing or unreadable counts as zero — `open` will fail or skip it.
    pub fn estimate_open_bytes(
        segment_dir: impl AsRef<Path>,
        segment_id: &str,
        field_names: &[&str],
    ) -> u64 {
        use std::io::Read;
        let segment_dir = segment_dir.as_ref();
        let Ok(layout) = segment_filename_layout(segment_dir, segment_id) else {
            return 0;
        };
        let head = |path: &Path, n: usize| -> Option<Vec<u8>> {
            let mut buf = vec![0u8; n];
            let mut file = fs::File::open(path).ok()?;
            file.read_exact(&mut buf).ok()?;
            Some(buf)
        };
        let mut total: u64 = 0;
        for &field_name in field_names {
            let filename = |ext: &str| -> Option<PathBuf> {
                match layout {
                    FilenameLayout::Legacy => {
                        legacy_field_sidecar_path(segment_dir, segment_id, field_name, ext)
                    }
                    FilenameLayout::Encoded | FilenameLayout::CaseDistinguished => {
                        Some(field_sidecar_path_for_layout(
                            segment_dir,
                            segment_id,
                            field_name,
                            ext,
                            layout,
                        ))
                    }
                }
            };
            total = total.saturating_add(field_name.len() as u64);
            if let Some(post) = filename("post") {
                if let Some(h) = head(&post, 8) {
                    let magic = &h[..4];
                    if magic == POST_MAGIC_ZSTD_V2
                        || magic == POST_MAGIC_ZSTD
                        || magic == POST_MAGIC_LZ4
                    {
                        let len = u32::from_le_bytes([h[4], h[5], h[6], h[7]]);
                        total = total.saturating_add(u64::from(len));
                    } else {
                        // Raw postings: mmap'd or read whole; count the file.
                        let len = fs::metadata(&post).map(|m| m.len()).unwrap_or(0);
                        total = total.saturating_add(len);
                    }
                }
            }
            if let Some(fst) = filename("fst") {
                // An FST that cannot be mmap'd is read whole.
                let len = fs::metadata(&fst).map(|m| m.len()).unwrap_or(0);
                total = total.saturating_add(len);
            }
            if let Some(norms) = filename("norms") {
                let entries = match head(&norms, 9) {
                    Some(h) if &h[..4] == NORMS_MAGIC => {
                        u64::from(u32::from_le_bytes([h[5], h[6], h[7], h[8]]))
                    }
                    _ => fs::metadata(&norms).map(|m| m.len()).unwrap_or(0),
                };
                total = total.saturating_add(entries.saturating_mul(8));
            }
            if let Some(meta) = filename("meta") {
                // `num_terms` sits at byte 20 of every ZFM header.
                // ZFM3/4/5 expand to 24-byte flat records; legacy ZFM1/2
                // keep a term map (`retained_bytes` counts 64 B per term)
                // plus the term strings, which the file length covers.
                let len = fs::metadata(&meta).map(|m| m.len()).unwrap_or(0);
                let add = match head(&meta, 24) {
                    Some(h) => {
                        let terms = u64::from(u32::from_le_bytes([h[20], h[21], h[22], h[23]]));
                        let magic = &h[..4];
                        if magic == META_MAGIC_V1 || magic == META_MAGIC_V2 {
                            terms.saturating_mul(64).saturating_add(len)
                        } else {
                            terms.saturating_mul(ZFM3_RECORD_LEN as u64)
                        }
                    }
                    None => len.saturating_mul(4),
                };
                total = total.saturating_add(add);
            }
        }
        total
    }

    /// Open ONLY what BM25 collection statistics need: the FST term
    /// dictionary (mmap'd) and the small `.meta` side-car.
    ///
    /// Skips the two expensive parts of a full [`Self::open`]:
    ///
    ///  * the postings envelope — a whole-file `fs::read` plus a zstd
    ///    decompress of every posting list in the field, O(index bytes);
    ///  * the norms table — a whole-file `fs::read` plus decode, O(docs).
    ///
    /// That makes the per-segment `field_stats` + `term_doc_freq` pre-pass
    /// the index-wide scorer needs (#188) cost, per field, one mmap plus one
    /// `.meta` read-and-decode — for the current ZFM4 format that decode is
    /// a zstd decompress of the `num_terms × 24`-byte records section, i.e.
    /// O(field vocabulary), cheap but not free (#193) — instead of re-paying
    /// the full open a second time.
    ///
    /// The returned reader can answer [`Self::field_stats`],
    /// [`Self::term_doc_freq`] and [`Self::lookup_term`]; [`Self::postings_data`]
    /// and [`Self::field_length`] return `None` on it by construction, so
    /// handing one to a searcher yields zero hits rather than wrong ones.
    pub fn open_stats_only(
        segment_dir: impl AsRef<Path>,
        segment_id: impl Into<String>,
        field_names: &[&str],
    ) -> Result<Self> {
        Self::open_inner(segment_dir, segment_id, field_names, true)
    }

    fn open_inner(
        segment_dir: impl AsRef<Path>,
        segment_id: impl Into<String>,
        field_names: &[&str],
        stats_only: bool,
    ) -> Result<Self> {
        let segment_dir = segment_dir.as_ref().to_path_buf();
        let segment_id = segment_id.into();
        let layout = segment_filename_layout(&segment_dir, &segment_id)?;
        let mut fields = rustc_hash::FxHashMap::default();
        let mut max_doc_hint: u32 = 0;

        for &field_name in field_names {
            // The immutable segment discriminator is the sole authority.
            // Existence is deliberately irrelevant: otherwise a v1 field
            // whose literal name equals another field's digest component can
            // alias, and partial or stray files can alter layout selection.
            // A v2 marker keeps mixed-case literals (`page_Id.fst`) on the
            // v2 path; only a v3 marker looks up the case-distinguished digest.
            let filename = |ext: &str| -> Option<PathBuf> {
                match layout {
                    FilenameLayout::Legacy => {
                        legacy_field_sidecar_path(&segment_dir, &segment_id, field_name, ext)
                    }
                    FilenameLayout::Encoded | FilenameLayout::CaseDistinguished => {
                        Some(field_sidecar_path_for_layout(
                            &segment_dir,
                            &segment_id,
                            field_name,
                            ext,
                            layout,
                        ))
                    }
                }
            };
            let Some(fst_path) = filename("fst") else {
                continue;
            };
            let post_path =
                filename("post").expect("FTS family path containment is extension-invariant");
            let meta_path =
                filename("meta").expect("FTS family path containment is extension-invariant");
            let norms_path =
                filename("norms").expect("FTS family path containment is extension-invariant");

            // Skip fields that haven't been indexed yet
            if !fst_path.exists() {
                continue;
            }

            // ── FST ──────────────────────────────────────────────────
            // Prefer mmap; fall back to fs::read if mmap fails (tmpfs etc.).
            let fst = match Self::mmap_file(&fst_path) {
                Ok(mmap) => {
                    FstData::Mmap(Map::new(mmap).with_context(|| "parsing FST map (mmap)")?)
                }
                Err(_) => {
                    let fst_bytes = fs::read(&fst_path)
                        .with_context(|| format!("reading FST {:?}", fst_path))?;
                    FstData::Owned(Map::new(fst_bytes).with_context(|| "parsing FST map (owned)")?)
                }
            };

            // ── Postings ─────────────────────────────────────────────
            //
            // Format detection (in priority order):
            //   * `ZPS2` magic → Zstd envelope, ZPS2 inner framing (FOR
            //     blocks, derived lengths, freq elision on ttf == df).
            //     Current writer.
            //   * `ZPS1` magic → legacy Zstd envelope with the old inner
            //     framing; same decompress path, `PostCodec::V1` decode.
            //   * `ZPL1` magic → legacy LZ4 envelope; same path,
            //     different codec.  Old segments stay readable.
            //   * No magic → pre-envelope raw bytes; mmap if the FS
            //     allows it, otherwise read into an owned buffer.
            //
            // The query path references `post_data` by slice in all
            // cases, so there's no per-query decompress cost.
            //
            // STATS-ONLY: skip the read + decompress entirely — the caller
            // only wants `field_stats`/`term_doc_freq`, both of which live
            // in `.meta`/`.fst`.
            let raw_post = if stats_only {
                Vec::new()
            } else {
                fs::read(&post_path).with_context(|| format!("reading postings {:?}", post_path))?
            };
            let zstd_envelope = raw_post.len() >= 8
                && (&raw_post[..4] == POST_MAGIC_ZSTD_V2 || &raw_post[..4] == POST_MAGIC_ZSTD);
            let post_block_v2 = raw_post.len() >= 4 && &raw_post[..4] == POST_MAGIC_ZSTD_V2;
            let post_data = if zstd_envelope {
                let mut len_buf = [0u8; 4];
                len_buf.copy_from_slice(&raw_post[4..8]);
                let uncompressed_len = u32::from_le_bytes(len_buf) as usize;
                let decompressed = zstd::bulk::decompress(&raw_post[8..], uncompressed_len)
                    .map_err(|e| anyhow::anyhow!("ZPS postings decompress failed: {e}"))?;
                PostData::Owned(decompressed)
            } else if raw_post.len() >= 4 && &raw_post[..4] == POST_MAGIC_LZ4 {
                let decompressed = lz4_flex::decompress_size_prepended(&raw_post[4..])
                    .map_err(|e| anyhow::anyhow!("ZPL1 postings decompress failed: {e}"))?;
                PostData::Owned(decompressed)
            } else if !raw_post.is_empty() {
                // Legacy raw path — prefer mmap, fall back to owned.
                match Self::mmap_file(&post_path) {
                    Ok(mmap) => PostData::Mmap(mmap),
                    Err(_) => PostData::Owned(raw_post),
                }
            } else {
                PostData::Owned(Vec::new())
            };

            // ── Meta + norms — small, read eagerly ───────────────────
            // Auto-detect the on-disk format: ZFM1 binary (new) vs
            // legacy pretty-JSON (from pre-M4.7 segments).  We keep the
            // JSON fallback so upgrades don't require a reindex.
            let meta_bytes =
                fs::read(&meta_path).with_context(|| format!("reading meta {:?}", meta_path))?;
            let is_binary = meta_bytes.len() >= 4
                && (&meta_bytes[..4] == META_MAGIC_V1
                    || &meta_bytes[..4] == META_MAGIC_V2
                    || &meta_bytes[..4] == META_MAGIC_V3
                    || &meta_bytes[..4] == META_MAGIC_V4
                    || &meta_bytes[..4] == META_MAGIC_V5);
            let meta: FieldMeta = if is_binary {
                decode_field_meta_binary(&meta_bytes)
                    .with_context(|| "parsing binary field meta")?
            } else {
                // Legacy JSON path — same shape as before the refactor.
                #[derive(Deserialize)]
                struct LegacyFieldMeta {
                    stats: FieldStats,
                    terms: HashMap<String, LegacyTermPostings>,
                }
                #[derive(Deserialize)]
                struct LegacyTermPostings {
                    doc_frequency: u32,
                    total_term_frequency: u64,
                    postings_offset: u64,
                    postings_length: u32,
                }
                let legacy: LegacyFieldMeta = serde_json::from_slice(&meta_bytes)
                    .with_context(|| "parsing legacy field meta JSON")?;
                FieldMeta {
                    stats: legacy.stats,
                    terms: legacy
                        .terms
                        .into_iter()
                        .map(|(k, v)| {
                            (
                                k,
                                SerialTermPostings {
                                    doc_frequency: v.doc_frequency,
                                    total_term_frequency: v.total_term_frequency,
                                    postings_offset: v.postings_offset,
                                    postings_length: v.postings_length,
                                },
                            )
                        })
                        .collect(),
                    has_positions: true, // legacy segments always had positions
                    fst_value_format: FstValueFormat::PostingsOffset,
                    flat_records: Vec::new(),
                }
            };

            // STATS-ONLY: the norms table is a whole-file read + decode that
            // is O(docs); the statistics pre-pass never asks for a doc length.
            let norms = if stats_only {
                Vec::new()
            } else {
                Self::load_norms(&norms_path)?
            };

            if let Some(&(last_id, _, _)) = norms.last() {
                max_doc_hint = max_doc_hint.max(last_id.saturating_add(1));
            }
            max_doc_hint = max_doc_hint.max(meta.stats.total_docs.min(u32::MAX as u64) as u32);

            fields.insert(
                field_name.to_owned(),
                LoadedField {
                    fst,
                    post_data,
                    post_block_v2,
                    meta,
                    norms,
                },
            );
        }

        Ok(Self {
            segment_dir,
            segment_id,
            fields,
            max_doc_hint,
            stats_only,
        })
    }

    /// Memory-map a file.
    ///
    /// SAFETY: mmap is unsafe in Rust because another process could mutate
    /// the file under us.  In xerj segment files are written once to a
    /// staging path and `rename`d atomically; after rename they're
    /// immutable until merged away.  We only mmap these stable files, so
    /// this is safe in practice.
    fn mmap_file(path: &Path) -> Result<Mmap> {
        let file = File::open(path).with_context(|| format!("opening {:?} for mmap", path))?;
        // Zero-length files would panic — short-circuit.
        let len = file.metadata().with_context(|| "stat for mmap")?.len();
        if len == 0 {
            return Err(anyhow::anyhow!("empty file"));
        }
        let mmap = unsafe { Mmap::map(&file) }.with_context(|| format!("mmap {:?}", path))?;
        Ok(mmap)
    }

    fn load_norms(path: &Path) -> Result<Vec<(u32, u16, u8)>> {
        let bytes = fs::read(path).with_context(|| format!("opening norms {:?}", path))?;
        // V4 M4.7 compact format starts with `NORMS_MAGIC`; legacy starts
        // with a raw u32 count (whose first byte almost never matches 'Z').
        if bytes.len() >= 4 && &bytes[..4] == NORMS_MAGIC {
            if bytes.len() < 4 + 1 + 4 + 4 {
                return Err(anyhow::anyhow!("norms: truncated ZNM1 header"));
            }
            let encoding = bytes[4];
            let dense_len = u32::from_le_bytes(bytes[5..9].try_into().unwrap()) as usize;
            let payload_len = u32::from_le_bytes(bytes[9..13].try_into().unwrap()) as usize;
            let payload = &bytes[13..13 + payload_len];
            let scale_v2 = encoding & NORMS_ENCODING_SCALE_V2 != 0;
            let dense: Vec<u8> = match encoding & !NORMS_ENCODING_SCALE_V2 {
                0 => payload.to_vec(),
                1 => lz4_flex::decompress_size_prepended(payload)
                    .map_err(|e| anyhow::anyhow!("norms: lz4 decompress: {e}"))?,
                _ => return Err(anyhow::anyhow!("norms: unknown encoding {}", encoding)),
            };
            if dense.len() != dense_len {
                return Err(anyhow::anyhow!(
                    "norms: dense length mismatch {} != {}",
                    dense.len(),
                    dense_len
                ));
            }
            // Materialise (doc_id, norm) pairs only for live docs so the
            // rest of the engine (which expects `Vec<(u32, u16)>`) is
            // unchanged.  Zero bytes → missing.
            //
            // A segment written before the #3007 scale holds legacy bytes.
            // Its length is what that scale decodes (it cannot recover a
            // field longer than 1,690 tokens), and the byte is re-scaled
            // once so a merge carries a byte of the scale it writes.
            let mut norms = Vec::new();
            for (doc_id, &b) in dense.iter().enumerate() {
                if b == 0 {
                    continue;
                }
                if scale_v2 {
                    norms.push((doc_id as u32, norm_byte_to_len(b), b));
                } else {
                    let len = norm_legacy_byte_to_len(b);
                    norms.push((doc_id as u32, len, norm_len_to_byte(u64::from(len))));
                }
            }
            Ok(norms)
        } else {
            // Legacy path (pre-M4.7): u32 count + count × (u32 doc_id, u16 norm).
            let mut cur = std::io::Cursor::new(&bytes[..]);
            let count = cur.read_u32::<LittleEndian>()? as usize;
            let mut norms = Vec::with_capacity(count);
            for _ in 0..count {
                let doc_id = cur.read_u32::<LittleEndian>()?;
                let norm = cur.read_u16::<LittleEndian>()?;
                // The pre-M4.7 format stored an unquantised length; the byte a
                // writer would emit for it is what a merge must carry forward.
                norms.push((doc_id, norm, norm_len_to_byte(u64::from(norm))));
            }
            Ok(norms)
        }
    }

    /// Heap bytes this reader retains, for the segment-cache budget.
    ///
    /// Only *owned* allocations are counted. `Mmap` backings are deliberately
    /// excluded: they are page-cache pages the kernel can reclaim, not heap the
    /// process is responsible for, and charging them would make the budget
    /// refuse to cache readers that cost almost nothing to hold.
    ///
    /// The dominant terms are the two decompressed blobs. A compressed `.post`
    /// (`ZPS1`) or `.meta` (`ZFM4`) cannot be mmap'd — it must be inflated into
    /// an owned `Vec` at open time — so on a modern segment this is essentially
    /// `post_uncompressed + meta_uncompressed`.
    pub fn retained_bytes(&self) -> u64 {
        let mut total: u64 = 0;
        for (name, f) in &self.fields {
            total += name.len() as u64;
            if let PostData::Owned(v) = &f.post_data {
                total += v.len() as u64;
            }
            if let FstData::Owned(m) = &f.fst {
                total += m.as_fst().as_bytes().len() as u64;
            }
            total += f.meta.flat_records.len() as u64;
            // `norms` is Vec<(u32, u16, u8)>, which pads to 8 bytes per element.
            total += (f.norms.len() as u64) * 8;
            // Legacy ZFM1/ZFM2 keep per-term metadata in a HashMap instead of
            // the flat array; approximate it rather than walking every entry.
            total += (f.meta.terms.len() as u64) * 64;
        }
        total
    }

    /// Hint for the upper bound on `doc_id + 1` in this segment (for sizing
    /// dense scratch accumulators).
    #[inline]
    pub fn max_doc_hint(&self) -> u32 {
        self.max_doc_hint
    }

    #[inline]
    fn lookup_term_in_loaded(loaded: &LoadedField, term: &str) -> Option<TermPostings> {
        let fst_value = loaded.fst.get(term.as_bytes())?;
        match loaded.meta.fst_value_format {
            FstValueFormat::MetaByteOffset => {
                // ZFM3: the FST value is the byte offset of a 24-byte
                // record inside the flat `.meta` array.
                let off = fst_value as usize;
                let start = off.checked_sub(ZFM3_HEADER_LEN)?;
                let end = start.checked_add(ZFM3_RECORD_LEN)?;
                let rec = loaded.meta.flat_records.get(start..end)?;
                // rec is exactly 24 bytes: df(4) ttf(8) off(8) len(4).
                let doc_frequency = u32::from_le_bytes([rec[0], rec[1], rec[2], rec[3]]);
                let total_term_frequency = u64::from_le_bytes([
                    rec[4], rec[5], rec[6], rec[7], rec[8], rec[9], rec[10], rec[11],
                ]);
                let postings_offset = u64::from_le_bytes([
                    rec[12], rec[13], rec[14], rec[15], rec[16], rec[17], rec[18], rec[19],
                ]);
                let postings_length = u32::from_le_bytes([rec[20], rec[21], rec[22], rec[23]]);
                Some(TermPostings {
                    doc_frequency,
                    total_term_frequency,
                    postings_offset,
                    postings_length,
                })
            }
            FstValueFormat::PostingsOffset => {
                // Legacy ZFM1/ZFM2: term metadata lives in `terms`,
                // keyed by term string.
                let _ = fst_value;
                let serial = loaded.meta.terms.get(term)?;
                Some(TermPostings {
                    doc_frequency: serial.doc_frequency,
                    total_term_frequency: serial.total_term_frequency,
                    postings_offset: serial.postings_offset,
                    postings_length: serial.postings_length,
                })
            }
        }
    }

    /// Look up a term in a field.
    ///
    /// Returns `Some(TermPostings)` if the term exists, `None` otherwise.
    #[inline]
    pub fn lookup_term(&self, field: &str, term: &str) -> Option<TermPostings> {
        let loaded = self.fields.get(field)?;
        Self::lookup_term_in_loaded(loaded, term)
    }

    /// Single-lookup entry point for doc+freq scoring scans: resolves the
    /// field once in `self.fields` and returns `(TermPostings, PostingsReader,
    /// FieldLengths, &FieldStats)`.
    #[inline]
    pub fn open_term_scan<'a>(
        &'a self,
        field: &str,
        term: &str,
    ) -> Option<(
        TermPostings,
        crate::postings::PostingsReader<'a>,
        FieldLengths<'a>,
        &'a FieldStats,
    )> {
        if self.stats_only {
            return None;
        }
        let loaded = self.fields.get(field)?;
        let tp = Self::lookup_term_in_loaded(loaded, term)?;
        let start = tp.postings_offset as usize;
        let end = start + tp.postings_length as usize;
        let data = loaded.post_data.as_bytes().get(start..end)?;
        let has_positions = loaded.meta.has_positions;
        let codec = if loaded.post_block_v2 {
            crate::postings::PostCodec::v2_for(
                has_positions,
                tp.total_term_frequency,
                tp.doc_frequency,
            )
        } else {
            crate::postings::PostCodec::V1
        };
        let reader = crate::postings::PostingsReader::new_with_codec_doc_freq_only(
            data,
            tp.doc_frequency,
            has_positions,
            codec,
        );
        let lengths = FieldLengths {
            norms: loaded.norms.as_slice(),
        };
        Some((tp, reader, lengths, &loaded.meta.stats))
    }

    /// Single-lookup entry point for non-scoring `TermQuery` filter /
    /// `must_not` scans.
    #[inline]
    pub fn open_term_doc_ids<'a>(
        &'a self,
        field: &str,
        term: &str,
    ) -> Option<crate::postings::PostingsReader<'a>> {
        if self.stats_only {
            return None;
        }
        let loaded = self.fields.get(field)?;
        let tp = Self::lookup_term_in_loaded(loaded, term)?;
        let start = tp.postings_offset as usize;
        let end = start + tp.postings_length as usize;
        let data = loaded.post_data.as_bytes().get(start..end)?;
        let has_positions = loaded.meta.has_positions;
        let codec = if loaded.post_block_v2 {
            crate::postings::PostCodec::v2_for(
                has_positions,
                tp.total_term_frequency,
                tp.doc_frequency,
            )
        } else {
            crate::postings::PostCodec::V1
        };
        Some(
            crate::postings::PostingsReader::new_with_codec_doc_freq_only(
                data,
                tp.doc_frequency,
                has_positions,
                codec,
            ),
        )
    }

    /// Get the raw postings bytes for a term (to hand to `PostingsReader`).
    ///
    /// Always `None` on a [`Self::open_stats_only`] reader — it never read the
    /// postings envelope, so a caller that got this far would otherwise decode
    /// an empty buffer and silently see zero postings.
    pub fn postings_data<'a>(&'a self, field: &str, tp: &TermPostings) -> Option<&'a [u8]> {
        if self.stats_only {
            return None;
        }
        let loaded = self.fields.get(field)?;
        let start = tp.postings_offset as usize;
        let end = start + tp.postings_length as usize;
        loaded.post_data.as_bytes().get(start..end)
    }

    /// Build the postings iterator for one term, choosing the inner block
    /// codec the way the segment writer chose it.
    ///
    /// This is the sanctioned constructor for searchers and re-readers:
    /// the codec comes from the envelope magic this reader already
    /// decoded, and the freq-elision flag from the SAME `ttf == df`
    /// predicate the writer applied — facts the caller would otherwise
    /// have to thread through manually, and get wrong on the first
    /// mixed-version index.
    pub fn postings_reader<'a>(
        &'a self,
        field: &str,
        tp: &TermPostings,
    ) -> Option<crate::postings::PostingsReader<'a>> {
        let data = self.postings_data(field, tp)?;
        let has_positions = self.field_has_positions(field);
        let codec = if self.field_post_block_v2(field) {
            crate::postings::PostCodec::v2_for(
                has_positions,
                tp.total_term_frequency,
                tp.doc_frequency,
            )
        } else {
            crate::postings::PostCodec::V1
        };
        Some(crate::postings::PostingsReader::new_with_codec(
            data,
            tp.doc_frequency,
            has_positions,
            codec,
        ))
    }

    /// Like [`Self::postings_reader`], but skips decoding and allocating
    /// per-document position vectors. Callers iterate with
    /// [`crate::postings::PostingsReader::next_doc_freq`].
    pub fn postings_reader_doc_freq_only<'a>(
        &'a self,
        field: &str,
        tp: &TermPostings,
    ) -> Option<crate::postings::PostingsReader<'a>> {
        let data = self.postings_data(field, tp)?;
        let has_positions = self.field_has_positions(field);
        let codec = if self.field_post_block_v2(field) {
            crate::postings::PostCodec::v2_for(
                has_positions,
                tp.total_term_frequency,
                tp.doc_frequency,
            )
        } else {
            crate::postings::PostCodec::V1
        };
        Some(
            crate::postings::PostingsReader::new_with_codec_doc_freq_only(
                data,
                tp.doc_frequency,
                has_positions,
                codec,
            ),
        )
    }

    /// Whether this field's `.post` envelope is ZPS2 (FOR inner framing).
    fn field_post_block_v2(&self, field: &str) -> bool {
        self.fields
            .get(field)
            .map(|loaded| loaded.post_block_v2)
            .unwrap_or(false)
    }

    /// Per-segment document frequency for a term (number of docs containing
    /// the term in this segment's postings).  Returns `None` if the term is
    /// not present in the segment's FST.
    ///
    /// This is the O(1) hook used by the `shortcut_total_hit_count` fast
    /// path: `sum across segments` → total doc count for a `term` query
    /// without touching a single posting list.  Mirrors Lucene's
    /// `TermsEnum.docFreq()` contract.
    pub fn term_doc_freq(&self, field: &str, term: &str) -> Option<u32> {
        // Re-use the full lookup path — it handles ZFM3's flat-record
        // decode and ZFM1/ZFM2's HashMap lookup uniformly.
        self.lookup_term(field, term).map(|tp| tp.doc_frequency)
    }

    /// Get the field stats (for BM25 scorer construction).
    pub fn field_stats(&self, field: &str) -> Option<&FieldStats> {
        self.fields.get(field).map(|f| &f.meta.stats)
    }

    /// `true` when the field's posting lists carry term freqs + positions.
    /// `false` for docs-only fields (keyword, numeric, ip), in which case
    /// the caller must construct a `PostingsReader` with `has_positions
    /// = false` so the decoder synthesises freq=1 per posting.
    ///
    /// Returns `true` for unknown fields (safe default matching legacy
    /// ZFM1 segments).
    pub fn field_has_positions(&self, field: &str) -> bool {
        self.fields
            .get(field)
            .map(|f| f.meta.has_positions)
            .unwrap_or(true)
    }

    /// Look up the field length (norm) for a specific document.
    /// Returns `None` if the document has no data for this field — which is
    /// every document on a [`Self::open_stats_only`] reader, whose norms
    /// table was deliberately not loaded.
    pub fn field_length(&self, field: &str, doc_id: u32) -> Option<u16> {
        self.field_lengths(field).get(doc_id)
    }

    /// The field's norms table, resolved once: a postings loop that asks for
    /// one length per posting looks the field name up once instead of
    /// hashing it per posting (#3455: the per-posting `fields.get` was ~16%
    /// of a `bool` of two keyword terms over 496 segments).
    pub fn field_lengths(&self, field: &str) -> FieldLengths<'_> {
        FieldLengths {
            norms: self.fields.get(field).map_or(&[], |f| f.norms.as_slice()),
        }
    }

    /// Every `(doc_id, quantised norm byte)` this field records, ascending by
    /// doc id.  Docs whose norm byte is zero are absent — the dense on-disk
    /// array cannot tell "field missing" from "field length 1" (both encode
    /// as byte 0), and neither can this.
    ///
    /// Exists for the merge path: a merged segment must write the SAME norm
    /// byte the source segment holds, and [`Self::field_length`]'s
    /// dequantised `u16` cannot be re-quantised back to it.
    pub fn field_norm_bytes(&self, field: &str) -> impl Iterator<Item = (u32, u8)> + '_ {
        self.fields.get(field).into_iter().flat_map(|loaded| {
            loaded
                .norms
                .iter()
                .map(|(doc_id, _, byte)| (*doc_id, *byte))
        })
    }

    /// Stream every term of `field` through `f` in lexicographic order,
    /// stopping as soon as `f` returns `false`.
    ///
    /// Unlike [`Self::all_terms`] this never materialises the dictionary —
    /// multi-term expansion (prefix/wildcard/fuzzy) walks dictionaries with
    /// millions of entries, and building a `Vec<String>` first both doubles
    /// the walk cost and makes the whole enumeration an uninterruptible
    /// unit (RC4 blocker 12: search `timeout` could never fire during
    /// expansion). The callback's `bool` return is the cooperative
    /// cancellation hook.
    pub fn for_each_term<F: FnMut(&str) -> bool>(&self, field: &str, mut f: F) {
        let Some(loaded) = self.fields.get(field) else {
            return;
        };
        use fst::Streamer;
        match &loaded.fst {
            FstData::Mmap(m) => {
                let mut stream = m.stream();
                while let Some((key, _)) = stream.next() {
                    if let Ok(s) = std::str::from_utf8(key) {
                        if !f(s) {
                            return;
                        }
                    }
                }
            }
            FstData::Owned(m) => {
                let mut stream = m.stream();
                while let Some((key, _)) = stream.next() {
                    if let Ok(s) = std::str::from_utf8(key) {
                        if !f(s) {
                            return;
                        }
                    }
                }
            }
        }
    }

    /// [`Self::for_each_term`] over only the terms that start with `prefix`.
    ///
    /// The dictionary is sorted by bytes, so those terms are one contiguous
    /// run: seek to the first key `>= prefix` (`Map::range().ge`) and stop
    /// at the first key past the run. A keyword `prefix` query used to walk
    /// every term of the field and test each one; on an autoindex dataset
    /// whose `ax_locator` is unique per record (100k terms) one
    /// `prefix ax_locator "code@"` clause cost ~30 ms, and the agent's deepen
    /// read sends one per cited file. Same terms, same order, as the full
    /// walk filtered by `starts_with`. tantivy reads a prefix the same way,
    /// a term-dictionary range from `ge(prefix)` to the prefix's successor
    /// (`tantivy/src/query/phrase_prefix_query/phrase_prefix_weight.rs:67-73`,
    /// MIT); here the run ends at the first key without the prefix.
    pub fn for_each_term_with_prefix<F: FnMut(&str) -> bool>(
        &self,
        field: &str,
        prefix: &str,
        mut f: F,
    ) {
        let Some(loaded) = self.fields.get(field) else {
            return;
        };
        use fst::{IntoStreamer, Streamer};
        let p = prefix.as_bytes();
        macro_rules! walk {
            ($m:expr) => {{
                let mut stream = $m.range().ge(p).into_stream();
                while let Some((key, _)) = stream.next() {
                    if !key.starts_with(p) {
                        return;
                    }
                    if let Ok(s) = std::str::from_utf8(key) {
                        if !f(s) {
                            return;
                        }
                    }
                }
            }};
        }
        match &loaded.fst {
            FstData::Mmap(m) => walk!(m),
            FstData::Owned(m) => walk!(m),
        }
    }

    /// Enumerate all terms in a field (lexicographic order, for debugging/admin).
    pub fn all_terms(&self, field: &str) -> Vec<String> {
        let Some(loaded) = self.fields.get(field) else {
            return Vec::new();
        };
        use fst::Streamer;
        let mut terms = Vec::new();
        match &loaded.fst {
            FstData::Mmap(m) => {
                let mut stream = m.stream();
                while let Some((key, _)) = stream.next() {
                    if let Ok(s) = std::str::from_utf8(key) {
                        terms.push(s.to_owned());
                    }
                }
            }
            FstData::Owned(m) => {
                let mut stream = m.stream();
                while let Some((key, _)) = stream.next() {
                    if let Ok(s) = std::str::from_utf8(key) {
                        terms.push(s.to_owned());
                    }
                }
            }
        }
        terms
    }

    /// Returns `true` if a term exists in the field's FST (O(m) where m = term length).
    pub fn term_exists(&self, field: &str, term: &str) -> bool {
        self.fields
            .get(field)
            .map(|f| f.fst.get(term.as_bytes()).is_some())
            .unwrap_or(false)
    }

    pub fn indexed_fields(&self) -> Vec<&str> {
        self.fields.keys().map(|s| s.as_str()).collect()
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use tempfile::TempDir;

    fn make_registry() -> Arc<AnalyzerRegistry> {
        Arc::new(AnalyzerRegistry::default())
    }

    /// A registry built the way the engine builds one for
    /// `settings.analysis.analyzer.default = {"type": "english"}` — the
    /// built-in `english` pipeline registered under the name `default`.
    fn english_default_registry() -> Arc<AnalyzerRegistry> {
        let mut registry = AnalyzerRegistry::default();
        registry.apply_settings(&serde_json::json!({
            "analysis": {"analyzer": {"default": {"type": "english"}}}
        }));
        assert!(
            registry.get_analyzer("default").is_some(),
            "fixture: the declared default must resolve"
        );
        Arc::new(registry)
    }

    /// #937: a writer whose registry declares a `default` analyzer records
    /// it per field; a writer with no declaration writes no marker at all
    /// (byte- and directory-identical flushes for indexes that declare
    /// nothing).
    #[test]
    fn analyzer_marker_written_only_for_non_standard_analysis() {
        let plain = TempDir::new().unwrap();
        let mut writer = FtsIndexWriter::new(plain.path(), "seg0", make_registry());
        writer.configure_field(
            "body",
            FieldIndexConfig {
                analyzer: "standard".to_owned(),
                store_positions: true,
                store_term_vectors: false,
            },
        );
        let document = [("body".to_owned(), FieldValues::from("fast car"))]
            .into_iter()
            .collect();
        writer.add_document(0, &document);
        writer.finish().unwrap();
        assert!(
            segment_recorded_analyzers(plain.path(), "seg0").is_none(),
            "an all-standard segment must not grow a marker file"
        );
        assert!(
            !plain.path().join("seg0.ftsan").exists(),
            "the directory must stay identical to a pre-#937 flush"
        );

        let declared = TempDir::new().unwrap();
        let registry = english_default_registry();
        let mut writer = FtsIndexWriter::new(declared.path(), "seg0", Arc::clone(&registry));
        writer.configure_field(
            "body",
            FieldIndexConfig {
                analyzer: "default".to_owned(),
                store_positions: true,
                store_term_vectors: false,
            },
        );
        writer.configure_field(
            "tag",
            FieldIndexConfig {
                analyzer: "keyword".to_owned(),
                store_positions: false,
                store_term_vectors: false,
            },
        );
        let document = [
            ("body".to_owned(), FieldValues::from("the bagels")),
            ("tag".to_owned(), FieldValues::from("GET")),
        ]
        .into_iter()
        .collect();
        writer.add_document(0, &document);
        writer.finish().unwrap();
        let recorded = segment_recorded_analyzers(declared.path(), "seg0")
            .expect("a segment with non-standard fields records its analyzers");
        assert_eq!(recorded.get("body").map(String::as_str), Some("default"));
        assert_eq!(recorded.get("tag").map(String::as_str), Some("keyword"));
    }

    /// #937: an UNCONFIGURED field is analysed with the registry's declared
    /// `default` (matching the memtable's insert path), and with `standard`
    /// when nothing is declared.
    #[test]
    fn unconfigured_field_follows_the_declared_default() {
        let dir = TempDir::new().unwrap();

        // Declared english default: `bagels` stems to `bagel`, `the` drops.
        let registry = english_default_registry();
        let mut writer = FtsIndexWriter::new(dir.path(), "seg0", registry);
        let document = [("t".to_owned(), FieldValues::from("the bagels"))]
            .into_iter()
            .collect();
        writer.add_document(0, &document);
        writer.finish().unwrap();
        let reader = FtsIndexReader::open(dir.path(), "seg0", &["t"]).unwrap();
        assert!(reader.term_exists("t", "bagel"), "stemmed token present");
        assert!(!reader.term_exists("t", "bagels"), "unstemmed token absent");
        assert!(!reader.term_exists("t", "the"), "stop-word dropped");
        let recorded = segment_recorded_analyzers(dir.path(), "seg0").unwrap();
        assert_eq!(recorded.get("t").map(String::as_str), Some("default"));

        // No declaration: `standard` keeps `bagels` whole and `the` present.
        let dir2 = TempDir::new().unwrap();
        let mut writer = FtsIndexWriter::new(dir2.path(), "seg0", make_registry());
        let document = [("t".to_owned(), FieldValues::from("the bagels"))]
            .into_iter()
            .collect();
        writer.add_document(0, &document);
        writer.finish().unwrap();
        let reader = FtsIndexReader::open(dir2.path(), "seg0", &["t"]).unwrap();
        assert!(reader.term_exists("t", "bagels"));
        assert!(reader.term_exists("t", "the"));
        assert!(segment_recorded_analyzers(dir2.path(), "seg0").is_none());
    }

    /// #2427/#1122: the engine reserves read memory from this estimate before
    /// a full open, so it must not undercount what the open retains.
    #[test]
    fn estimate_open_bytes_covers_the_retained_postings_and_norms() {
        let dir = TempDir::new().unwrap();
        let mut writer = FtsIndexWriter::new(dir.path(), "seg-est", make_registry());
        for i in 0..2_000u32 {
            let text = format!("doc {i} alpha beta gamma term{} other{}", i % 97, i % 13);
            let doc: HashMap<String, FieldValues> = [("body".to_owned(), FieldValues::from(text))]
                .into_iter()
                .collect();
            writer.add_document(i, &doc);
        }
        writer.finish().unwrap();
        let reader = FtsIndexReader::open(dir.path(), "seg-est", &["body"]).unwrap();
        let estimate = FtsIndexReader::estimate_open_bytes(dir.path(), "seg-est", &["body"]);
        let retained = reader.retained_bytes();
        assert!(retained > 0);
        assert!(
            estimate >= retained,
            "estimate {estimate} must cover the {retained} bytes the open retains"
        );
        assert_eq!(
            FtsIndexReader::estimate_open_bytes(dir.path(), "seg-missing", &["body"]),
            "body".len() as u64,
            "a segment without side-cars costs (almost) nothing"
        );
    }

    #[test]
    fn write_and_read_single_field() {
        let dir = TempDir::new().unwrap();
        let registry = make_registry();

        let mut writer = FtsIndexWriter::new(dir.path(), "seg0", registry);

        let docs: Vec<HashMap<String, FieldValues>> = vec![
            [("body".to_owned(), FieldValues::from("the quick brown fox"))]
                .into_iter()
                .collect(),
            [("body".to_owned(), FieldValues::from("the lazy dog"))]
                .into_iter()
                .collect(),
            [("body".to_owned(), FieldValues::from("quick fox lazy dog"))]
                .into_iter()
                .collect(),
        ];

        for (i, doc) in docs.iter().enumerate() {
            writer.add_document(i as u32, doc);
        }

        let stats = writer.finish().unwrap();
        assert!(stats.contains_key("body"));
        assert_eq!(stats["body"].total_docs, 3);

        // Read back
        let reader = FtsIndexReader::open(dir.path(), "seg0", &["body"]).unwrap();

        // "fox" should appear in docs 0 and 2 (after stemming by standard analyzer → "fox")
        // "quick" → "quick" (not stemmed significantly)
        let all_terms = reader.all_terms("body");
        assert!(!all_terms.is_empty(), "should have indexed terms");

        // "lazi" is the Snowball stem of "lazy"
        let lazi_exists = reader.term_exists("body", "lazi") || reader.term_exists("body", "lazy");
        assert!(
            lazi_exists,
            "lazy/lazi should be indexed; terms={:?}",
            all_terms
        );

        // Field stats round-trip
        let fs = reader.field_stats("body").unwrap();
        assert_eq!(fs.total_docs, 3);

        // Norms: each doc should have a norm entry
        for i in 0u32..3 {
            let norm = reader.field_length("body", i);
            assert!(norm.is_some(), "doc {} should have a norm", i);
            assert!(norm.unwrap() > 0, "norm should be non-zero for doc {}", i);
        }
    }

    /// #332 — a `keyword`-analyzed field with N values must produce N terms,
    /// and must NOT produce the space-joined concatenation of them.
    #[test]
    fn keyword_field_indexes_each_value_as_its_own_term() {
        let dir = TempDir::new().unwrap();
        let mut writer = FtsIndexWriter::new(dir.path(), "seg-mv-kw", make_registry());
        writer.configure_field(
            "tags",
            FieldIndexConfig {
                analyzer: "keyword".to_owned(),
                ..Default::default()
            },
        );
        writer.add_document(
            0,
            &[(
                "tags".to_owned(),
                FieldValues::from(vec!["red".to_owned(), "blue".to_owned()]),
            )]
            .into_iter()
            .collect(),
        );
        writer.finish().unwrap();

        let reader = FtsIndexReader::open(dir.path(), "seg-mv-kw", &["tags"]).unwrap();
        let mut terms = reader.all_terms("tags");
        terms.sort();
        assert_eq!(
            terms,
            vec!["blue".to_owned(), "red".to_owned()],
            "each array element is its own keyword term, and \"red blue\" is not a term"
        );
        // The norm is the SUM over values, as in Lucene: one token each.
        assert_eq!(reader.field_length("tags", 0), Some(2));
        // One (doc, field) pair, however many values it carried.
        assert_eq!(reader.field_stats("tags").unwrap().total_docs, 1);
    }

    /// #332 — consecutive values are separated by `POSITION_INCREMENT_GAP`, so
    /// a phrase cannot straddle the boundary between two array elements.
    #[test]
    fn position_increment_gap_separates_consecutive_values() {
        let dir = TempDir::new().unwrap();
        let mut writer = FtsIndexWriter::new(dir.path(), "seg-mv-pos", make_registry());
        writer.configure_field(
            "notes",
            FieldIndexConfig {
                analyzer: "whitespace".to_owned(),
                ..Default::default()
            },
        );
        writer.add_document(
            0,
            &[(
                "notes".to_owned(),
                FieldValues::from(vec!["alpha bravo".to_owned(), "charlie delta".to_owned()]),
            )]
            .into_iter()
            .collect(),
        );
        writer.finish().unwrap();

        let reader = FtsIndexReader::open(dir.path(), "seg-mv-pos", &["notes"]).unwrap();
        let position_of = |term: &str| -> u32 {
            let tp = reader.lookup_term("notes", term).expect("term present");
            let mut pr = reader.postings_reader("notes", &tp).expect("postings");
            let p = pr.next().expect("one posting");
            p.positions[0]
        };

        // Value 0 occupies positions 0 and 1.
        assert_eq!(position_of("alpha"), 0);
        assert_eq!(position_of("bravo"), 1);
        // Value 1 restarts one past the previous value, plus the gap.
        assert_eq!(position_of("charlie"), 2 + POSITION_INCREMENT_GAP);
        assert_eq!(position_of("delta"), 3 + POSITION_INCREMENT_GAP);
        // `bravo charlie` is therefore 100 positions apart, not adjacent —
        // no realistic `slop` bridges it.
        assert_eq!(position_of("charlie") - position_of("bravo"), 101);
    }

    #[test]
    fn term_lookup_returns_correct_metadata() {
        let dir = TempDir::new().unwrap();
        let registry = make_registry();

        let mut writer = FtsIndexWriter::new(dir.path(), "seg1", registry);

        // Use keyword analyzer to avoid stemming surprises
        let cfg = FieldIndexConfig {
            analyzer: "whitespace".to_owned(),
            ..Default::default()
        };
        writer.configure_field("title", cfg);

        let docs = [
            [("title".to_owned(), FieldValues::from("hello world"))]
                .into_iter()
                .collect(),
            [("title".to_owned(), FieldValues::from("hello rust"))]
                .into_iter()
                .collect(),
        ];
        for (i, doc) in docs.iter().enumerate() {
            writer.add_document(i as u32, doc);
        }
        writer.finish().unwrap();

        let reader = FtsIndexReader::open(dir.path(), "seg1", &["title"]).unwrap();

        // "hello" appears in both docs
        let tp = reader
            .lookup_term("title", "hello")
            .expect("'hello' should be in index");
        assert_eq!(tp.doc_frequency, 2);
        assert_eq!(tp.total_term_frequency, 2);

        // "world" appears in 1 doc
        let tp = reader
            .lookup_term("title", "world")
            .expect("'world' should be in index");
        assert_eq!(tp.doc_frequency, 1);

        // Postings data retrievable
        let tp = reader.lookup_term("title", "hello").unwrap();
        let data = reader.postings_data("title", &tp);
        assert!(data.is_some() && !data.unwrap().is_empty());
    }

    /// The current writer stamps the `ZFM5` meta format, and lookups
    /// round-trip through the expanded flat records: a repeated term
    /// (ttf > df) exercises the ttf stream, a keyword field with all
    /// ttf == df exercises the elided-stream path, and both must agree
    /// with the postings envelope's own view of the data.
    #[test]
    fn zfm5_envelope_written_and_lookup_roundtrips() {
        let dir = TempDir::new().unwrap();
        let mut writer = FtsIndexWriter::new(dir.path(), "seg-zfm5", make_registry());
        writer.configure_field(
            "title",
            FieldIndexConfig {
                analyzer: "whitespace".to_owned(),
                ..Default::default()
            },
        );
        writer.configure_field(
            "tag",
            FieldIndexConfig {
                analyzer: "keyword".to_owned(),
                ..Default::default()
            },
        );
        let doc = |title: &str, tag: &str| -> HashMap<String, FieldValues> {
            vec![
                ("title".to_owned(), FieldValues::from(title)),
                ("tag".to_owned(), FieldValues::from(tag)),
            ]
            .into_iter()
            .collect()
        };
        writer.add_document(0, &doc("hello hello world", "alpha"));
        writer.add_document(1, &doc("hello rust", "beta"));
        writer.finish().unwrap();

        let meta = fs::read(dir.path().join("seg-zfm5.title.meta")).unwrap();
        assert_eq!(&meta[..4], META_MAGIC_V5, "writer must stamp ZFM5");

        let reader = FtsIndexReader::open(dir.path(), "seg-zfm5", &["title", "tag"]).unwrap();
        let tp = reader.lookup_term("title", "hello").unwrap();
        assert_eq!(tp.doc_frequency, 2);
        assert_eq!(tp.total_term_frequency, 3); // ttf stream carries 3 − 2
        let data = reader.postings_data("title", &tp).unwrap();
        assert!(!data.is_empty());
        let tp = reader.lookup_term("tag", "alpha").unwrap();
        assert_eq!(tp.doc_frequency, 1);
        assert_eq!(tp.total_term_frequency, 1); // elided stream ⇒ df + 0
        assert!(reader.postings_data("tag", &tp).is_some());
    }

    /// Stream-level properties: the ttf stream is elided only when every
    /// term has ttf == df, expansion reproduces the ZFM3 record layout
    /// byte-for-byte, and non-contiguous postings gaps reconstruct
    /// exactly.  The elided file must not be larger than the streamed one.
    #[test]
    fn zfm5_stream_elision_and_record_expansion_match_zfm3_layout() {
        let stats = FieldStats {
            total_docs: 9,
            total_field_length: 40,
        };
        // `a_extra`/`c_extra` are ttf−df deltas: (0, 0) keeps every term
        // at ttf == df (the elided shape); any non-zero forces the stream.
        let mk = |a_ttf: u64, c_extra: u64| {
            let mut map = HashMap::new();
            // Non-contiguous on purpose: gaps of 0, 7 and 90 bytes.
            map.insert(
                "a".to_owned(),
                TermPostings {
                    doc_frequency: 3,
                    total_term_frequency: 3 + a_ttf,
                    postings_offset: 100,
                    postings_length: 10,
                },
            );
            map.insert(
                "b".to_owned(),
                TermPostings {
                    doc_frequency: 1,
                    total_term_frequency: 1,
                    postings_offset: 117,
                    postings_length: 20,
                },
            );
            map.insert(
                "c".to_owned(),
                TermPostings {
                    doc_frequency: 0x2000_0001, // forces a 5-byte varint lane
                    total_term_frequency: 0x2000_0001 + c_extra,
                    postings_offset: 200,
                    postings_length: 5,
                },
            );
            map
        };
        let terms = ["a".to_owned(), "b".to_owned(), "c".to_owned()];
        let elided = encode_field_meta_v5(&stats, true, &terms, &mk(0, 0), 3).unwrap();
        let streamed = encode_field_meta_v5(&stats, true, &terms, &mk(1, 0), 3).unwrap();
        assert_eq!(&elided[..4], META_MAGIC_V5);
        // flags byte sits right after has_positions.
        assert_eq!(elided[25] & ZFM5_FLAG_TTF_STREAM, 0, "ttf==df must elide");
        assert_eq!(streamed[25] & ZFM5_FLAG_TTF_STREAM, ZFM5_FLAG_TTF_STREAM);
        assert!(elided.len() <= streamed.len());

        let decoded = decode_field_meta_binary(&elided).unwrap();
        let mut expected: Vec<u8> = Vec::new();
        for tp in [&mk(0, 0)["a"], &mk(0, 0)["b"], &mk(0, 0)["c"]] {
            expected
                .write_u32::<LittleEndian>(tp.doc_frequency)
                .unwrap();
            expected
                .write_u64::<LittleEndian>(tp.total_term_frequency)
                .unwrap();
            expected
                .write_u64::<LittleEndian>(tp.postings_offset)
                .unwrap();
            expected
                .write_u32::<LittleEndian>(tp.postings_length)
                .unwrap();
        }
        assert_eq!(decoded.flat_records, expected);
        assert_eq!(decoded.stats.total_docs, 9);
        assert!(decoded.has_positions);
    }

    /// Malformed input fails closed: truncated header, wrong
    /// uncompressed_len, trailing payload, trailing stream varints, and
    /// a missing section.  The encoder likewise refuses non-monotone
    /// offsets rather than silently clamping the gap.
    #[test]
    fn zfm5_rejects_malformed_and_non_monotone() {
        let stats = FieldStats {
            total_docs: 2,
            total_field_length: 4,
        };
        let mut map = HashMap::new();
        map.insert(
            "a".to_owned(),
            TermPostings {
                doc_frequency: 1,
                total_term_frequency: 1,
                postings_offset: 10,
                postings_length: 4,
            },
        );
        let terms = ["a".to_owned()];
        let good = encode_field_meta_v5(&stats, false, &terms, &map, 3).unwrap();

        // (prev_end = 10 + 4 = 14) > 0 — offset must not go backwards.
        let backwards = {
            let mut m = map.clone();
            m.get_mut("a").unwrap().postings_offset = 10;
            m.insert(
                "b".to_owned(),
                TermPostings {
                    doc_frequency: 1,
                    total_term_frequency: 1,
                    postings_offset: 5,
                    postings_length: 1,
                },
            );
            encode_field_meta_v5(&stats, false, &["a".to_owned(), "b".to_owned()], &m, 3)
        };
        assert!(backwards.is_err());

        assert!(decode_field_meta_binary(&good[..good.len() - 1]).is_err());
        let mut bad_len = good.clone();
        bad_len[26..30].copy_from_slice(&999u32.to_le_bytes()); // uncompressed_len
        assert!(decode_field_meta_binary(&bad_len).is_err());
        let mut trailing = good.clone();
        trailing.push(0);
        assert!(decode_field_meta_binary(&trailing).is_err());

        // Hand-assembled stream sections: one extra varint ⇒ trailing bytes.
        use crate::postings::uvarint_encode;
        let assemble = |flags: u8, streams: &[u8]| {
            let compressed = zstd::bulk::compress(streams, 3).unwrap();
            let mut out = Vec::new();
            out.extend_from_slice(META_MAGIC_V5);
            out.write_u64::<LittleEndian>(2).unwrap();
            out.write_u64::<LittleEndian>(4).unwrap();
            out.write_u32::<LittleEndian>(1).unwrap();
            out.push(0);
            out.push(flags);
            out.write_u32::<LittleEndian>(24).unwrap();
            out.write_u32::<LittleEndian>(compressed.len() as u32)
                .unwrap();
            out.extend_from_slice(&compressed);
            out
        };
        let mut extra = Vec::new();
        uvarint_encode(1, &mut extra); // df
        uvarint_encode(10, &mut extra); // gap
        uvarint_encode(4, &mut extra); // len
        uvarint_encode(9, &mut extra); // stray
        assert!(decode_field_meta_binary(&assemble(0, &extra)).is_err());
        let mut missing = Vec::new();
        uvarint_encode(1, &mut missing);
        uvarint_encode(10, &mut missing); // len stream absent
        assert!(decode_field_meta_binary(&assemble(0, &missing)).is_err());

        // A ttf delta is an untrusted varint up to u64::MAX.  df + delta
        // must fail closed rather than wrap — a wrapped ttf < df would
        // flip the ZPS2 freq-elision predicate downstream.
        let mut wrap = Vec::new();
        uvarint_encode(1, &mut wrap); // df
        uvarint_encode(u64::MAX, &mut wrap); // ttf delta
        uvarint_encode(10, &mut wrap); // gap
        uvarint_encode(4, &mut wrap); // len
        let error = decode_field_meta_binary(&assemble(ZFM5_FLAG_TTF_STREAM, &wrap)).unwrap_err();
        assert!(
            error.to_string().contains("ttf overflow"),
            "must reject the wrapped delta, got: {error}"
        );
    }

    /// The current writer stamps the `ZPS2` envelope, and the reader
    /// factory threads the codec that implies: a positioned term with
    /// ttf == df decodes with synthesised freqs (its freq stream was
    /// elided), a term with repeats keeps real freqs, and a docs-only
    /// keyword field synthesises freq 1 as it always has.
    #[test]
    fn zps2_envelope_written_and_factory_roundtrips() {
        let dir = TempDir::new().unwrap();
        let mut writer = FtsIndexWriter::new(dir.path(), "seg-zps2", make_registry());
        writer.configure_field(
            "body",
            FieldIndexConfig {
                analyzer: "whitespace".to_owned(),
                store_positions: true,
                store_term_vectors: false,
            },
        );
        writer.configure_field(
            "tag",
            FieldIndexConfig {
                analyzer: "keyword".to_owned(),
                store_positions: false,
                store_term_vectors: false,
            },
        );
        let docs: Vec<HashMap<String, FieldValues>> = (0..300)
            .map(|i| {
                [
                    (
                        "body".to_owned(),
                        FieldValues::from(format!("solo echo echo {i}")),
                    ),
                    ("tag".to_owned(), FieldValues::from(format!("tag{}", i % 7))),
                ]
                .into_iter()
                .collect()
            })
            .collect();
        for (i, doc) in docs.iter().enumerate() {
            writer.add_document(i as u32, doc);
        }
        writer.finish().unwrap();

        let raw = fs::read(dir.path().join("seg-zps2.body.post")).unwrap();
        assert_eq!(
            &raw[..4],
            b"ZPS2",
            "current writer stamps the ZPS2 envelope"
        );

        let reader = FtsIndexReader::open(dir.path(), "seg-zps2", &["body", "tag"]).unwrap();

        let tp = reader.lookup_term("body", "solo").unwrap();
        assert_eq!(tp.doc_frequency, 300);
        assert_eq!(tp.total_term_frequency, 300, "ttf == df => freqs elided");
        let mut pr = reader.postings_reader("body", &tp).unwrap();
        for i in 0u32..300 {
            let p = pr.next().expect("300 postings");
            assert_eq!(p.doc_id, i);
            assert_eq!(p.term_freq, 1, "elided freqs synthesise 1");
            assert_eq!(p.positions, vec![0], "solo is the first token");
        }
        assert!(pr.next().is_none());

        let tp = reader.lookup_term("body", "echo").unwrap();
        assert_eq!(tp.total_term_frequency, 600);
        let mut pr = reader.postings_reader("body", &tp).unwrap();
        let p = pr.next().unwrap();
        assert_eq!(p.term_freq, 2, "a term with repeats keeps real freqs");
        assert_eq!(p.positions, vec![1, 2]);

        let tp = reader.lookup_term("tag", "tag3").unwrap();
        let mut pr = reader.postings_reader("tag", &tp).unwrap();
        let mut count = 0u32;
        while let Some(p) = pr.next() {
            assert_eq!(p.term_freq, 1, "docs-only synthesises freq 1");
            count += 1;
        }
        assert_eq!(count, 43, "docs 3, 10, … 296 carry tag3");
    }

    /// A segment whose `.post` still carries the `ZPS1` envelope and the old
    /// inner framing decodes through `PostCodec::V1`.  The fixture rewrites
    /// one docs-only field's postings into a hand-built ZPS1 block stream
    /// (one full block, deltas all 1) and repairs the meta record to point
    /// at it — exactly the shape an on-disk segment written before the ZPS2
    /// bump has.
    #[test]
    fn zps1_envelope_segment_still_decodes() {
        let dir = TempDir::new().unwrap();
        let mut writer = FtsIndexWriter::new(dir.path(), "seg-zps1", make_registry());
        writer.configure_field(
            "tag",
            FieldIndexConfig {
                analyzer: "keyword".to_owned(),
                store_positions: false,
                store_term_vectors: false,
            },
        );
        for i in 0..128u32 {
            let document = [("tag".to_owned(), FieldValues::from("needle"))]
                .into_iter()
                .collect();
            writer.add_document(i, &document);
        }
        writer.finish().unwrap();

        // V1 inner blob: [num_bits = 1][u32 byte_len = 16][lanes 0,1,1,…]
        // (lane 0 = 0 = gap from prev doc 0; the rest hold delta 1).
        let mut inner: Vec<u8> = Vec::new();
        inner.push(1u8);
        inner.extend_from_slice(&16u32.to_le_bytes());
        inner.push(0xFE);
        inner.extend(std::iter::repeat_n(0xFFu8, 15));
        let mut wrapped: Vec<u8> = Vec::new();
        wrapped.extend_from_slice(POST_MAGIC_ZSTD);
        wrapped.extend_from_slice(&(inner.len() as u32).to_le_bytes());
        wrapped.extend_from_slice(&zstd::bulk::compress(&inner, 1).unwrap());
        fs::write(dir.path().join("seg-zps1.tag.post"), &wrapped).unwrap();

        // The original ZPS2 blob was 2 bytes (width-0 constant block); the
        // meta record's length must describe the replacement.
        let mut term_postings: HashMap<String, TermPostings> = HashMap::new();
        term_postings.insert(
            "needle".to_owned(),
            TermPostings {
                doc_frequency: 128,
                total_term_frequency: 128,
                postings_offset: 0,
                postings_length: inner.len() as u32,
            },
        );
        let rewritten = encode_field_meta_v4(
            &FieldStats {
                total_docs: 128,
                total_field_length: 128,
            },
            false,
            &["needle".to_owned()],
            &term_postings,
            1,
        )
        .unwrap();
        fs::write(dir.path().join("seg-zps1.tag.meta"), &rewritten).unwrap();

        let reader = FtsIndexReader::open(dir.path(), "seg-zps1", &["tag"]).unwrap();
        let tp = reader.lookup_term("tag", "needle").unwrap();
        assert_eq!(tp.doc_frequency, 128);
        assert_eq!(tp.postings_length, 21);
        let mut pr = reader.postings_reader("tag", &tp).unwrap();
        for i in 0u32..128 {
            let p = pr.next().expect("128 postings out of the legacy block");
            assert_eq!(p.doc_id, i, "contiguous deltas of 1 reconstruct 0..127");
            assert_eq!(p.term_freq, 1);
        }
        assert!(pr.next().is_none());
    }

    #[test]
    fn safe_field_component_preserves_existing_filename_layout() {
        let dir = TempDir::new().unwrap();
        let mut writer = FtsIndexWriter::new(dir.path(), "seg-safe", make_registry());
        let fields = ["title.body-2", "@timestamp", "space field", "配置.名字"];
        let document: HashMap<String, FieldValues> = fields
            .into_iter()
            .enumerate()
            .map(|(index, field)| (field.to_owned(), FieldValues::One(format!("needle{index}"))))
            .collect();
        writer.add_document(0, &document);
        writer.finish().unwrap();

        for field in fields {
            assert_eq!(field_file_component(field), Cow::Borrowed(field));
            for extension in ["fst", "post", "meta", "norms"] {
                assert!(dir
                    .path()
                    .join(format!("seg-safe.{field}.{extension}"))
                    .is_file());
            }
        }
    }

    fn write_legacy_raw_field_fixture(segment_dir: &Path, segment_id: &str, legacy_field: &str) {
        let source_field = "legacy_fixture_source";
        let mut writer = FtsIndexWriter::new(segment_dir, segment_id, make_registry());
        let document = [(source_field.to_owned(), FieldValues::from("legacyneedle"))]
            .into_iter()
            .collect();
        writer.add_document(0, &document);
        writer.finish().unwrap();
        for extension in ["fst", "post", "meta", "norms"] {
            let source = field_sidecar_path(segment_dir, segment_id, source_field, extension);
            let destination =
                legacy_field_sidecar_path(segment_dir, segment_id, legacy_field, extension)
                    .expect("test fixture must be one component on this host");
            fs::rename(source, destination).unwrap();
        }
    }

    #[test]
    fn new_reader_opens_existing_single_component_legacy_fields() {
        let root = TempDir::new().unwrap();
        let segment_dir = root.path().join("segments");
        fs::create_dir_all(&segment_dir).unwrap();
        let overlong = "a".repeat(MAX_LITERAL_FIELD_COMPONENT_BYTES + 1);
        let platform_fields: &[&str] = if cfg!(windows) {
            &[]
        } else {
            &[r"legacy\backslash", "legacy:colon*question?", "trailing "]
        };
        let fields: Vec<&str> = vec![
            "@timestamp",
            "space field",
            "配置.名字",
            "CON.txt",
            ENCODED_FIELD_COMPONENT_PREFIX,
            overlong.as_str(),
        ]
        .into_iter()
        .chain(platform_fields.iter().copied())
        .collect();

        for (index, field) in fields.iter().enumerate() {
            let segment_id = format!("legacy-{index}");
            write_legacy_raw_field_fixture(&segment_dir, &segment_id, field);
            let raw_fst = legacy_field_sidecar_path(&segment_dir, &segment_id, field, "fst")
                .expect("legacy field must remain contained");
            assert!(raw_fst.is_file());

            let reader = FtsIndexReader::open(&segment_dir, &segment_id, &[*field]).unwrap();
            assert!(reader.term_exists(field, "legacyneedle"));
        }
    }

    fn collision_fields() -> (String, String) {
        let unsafe_name = "CON".to_owned();
        let legacy_alias = format!(
            "{ENCODED_FIELD_COMPONENT_PREFIX}{:x}",
            Sha256::digest(unsafe_name.as_bytes())
        );
        (unsafe_name, legacy_alias)
    }

    fn write_v1_collision_fixture(segment_dir: &Path, segment_id: &str) -> (String, String) {
        let (unsafe_name, legacy_alias) = collision_fields();
        let source_fields = ["source_unsafe", "source_alias"];
        let mut writer = FtsIndexWriter::new(segment_dir, segment_id, make_registry());
        let document: HashMap<String, FieldValues> = [
            (
                source_fields[0].to_owned(),
                FieldValues::from("unsafeneedle"),
            ),
            (
                source_fields[1].to_owned(),
                FieldValues::from("aliasneedle"),
            ),
        ]
        .into_iter()
        .collect();
        writer.add_document(0, &document);
        writer.finish().unwrap();
        for (source, destination) in source_fields
            .into_iter()
            .zip([unsafe_name.as_str(), legacy_alias.as_str()])
        {
            for extension in ["fst", "post", "meta", "norms"] {
                fs::rename(
                    field_sidecar_path(segment_dir, segment_id, source, extension),
                    legacy_field_sidecar_path(segment_dir, segment_id, destination, extension)
                        .unwrap(),
                )
                .unwrap();
            }
        }
        (unsafe_name, legacy_alias)
    }

    fn assert_collision_fields_read(
        segment_dir: &Path,
        segment_id: &str,
        unsafe_name: &str,
        legacy_alias: &str,
    ) {
        for stats_only in [false, true] {
            let reader = if stats_only {
                FtsIndexReader::open_stats_only(
                    segment_dir,
                    segment_id,
                    &[unsafe_name, legacy_alias],
                )
            } else {
                FtsIndexReader::open(segment_dir, segment_id, &[unsafe_name, legacy_alias])
            }
            .unwrap();
            assert!(reader.term_exists(unsafe_name, "unsafeneedle"));
            assert!(!reader.term_exists(unsafe_name, "aliasneedle"));
            assert!(reader.term_exists(legacy_alias, "aliasneedle"));
            assert!(!reader.term_exists(legacy_alias, "unsafeneedle"));
        }
    }

    #[test]
    fn discriminator_prevents_same_segment_v1_digest_alias_collision_across_reader_reopens() {
        let root = TempDir::new().unwrap();
        let segment_dir = root.path().join("segments");
        fs::create_dir_all(&segment_dir).unwrap();
        let segment_id = "v1-collision";
        let (unsafe_name, legacy_alias) = write_v1_collision_fixture(&segment_dir, segment_id);
        assert!(!segment_filename_layout_v2_marker_path(&segment_dir, segment_id).exists());
        assert_collision_fields_read(&segment_dir, segment_id, &unsafe_name, &legacy_alias);
        // Reopening creates a fresh reader and must make the same selection.
        assert_collision_fields_read(&segment_dir, segment_id, &unsafe_name, &legacy_alias);
    }

    #[test]
    fn discriminator_keeps_same_segment_v2_digest_alias_fields_distinct_across_reader_reopens() {
        let root = TempDir::new().unwrap();
        let segment_dir = root.path().join("segments");
        let segment_id = "v2-collision";
        let (unsafe_name, legacy_alias) = collision_fields();
        let mut writer = FtsIndexWriter::new(&segment_dir, segment_id, make_registry());
        let document: HashMap<String, FieldValues> = [
            (unsafe_name.clone(), FieldValues::from("unsafeneedle")),
            (legacy_alias.clone(), FieldValues::from("aliasneedle")),
        ]
        .into_iter()
        .collect();
        writer.add_document(0, &document);
        writer.publish_encoded_filename_layout().unwrap();
        writer.finish().unwrap();
        assert!(segment_filename_layout_v2_marker_path(&segment_dir, segment_id).is_file());
        assert_ne!(
            field_sidecar_path(&segment_dir, segment_id, &unsafe_name, "fst"),
            field_sidecar_path(&segment_dir, segment_id, &legacy_alias, "fst")
        );
        assert_collision_fields_read(&segment_dir, segment_id, &unsafe_name, &legacy_alias);
        assert_collision_fields_read(&segment_dir, segment_id, &unsafe_name, &legacy_alias);
    }

    #[test]
    fn v1_discriminator_state_ignores_stray_and_partial_v2_families_and_fails_on_raw_corruption() {
        let root = TempDir::new().unwrap();
        let segment_dir = root.path().join("segments");
        fs::create_dir_all(&segment_dir).unwrap();
        let segment_id = "v1-stray-v2";
        let field = ".";
        write_legacy_raw_field_fixture(&segment_dir, segment_id, field);
        let raw_fst = legacy_field_sidecar_path(&segment_dir, segment_id, field, "fst").unwrap();
        let encoded_fst = field_sidecar_path(&segment_dir, segment_id, field, "fst");
        let encoded_meta = field_sidecar_path(&segment_dir, segment_id, field, "meta");
        fs::copy(&raw_fst, &encoded_fst).unwrap();
        fs::write(&encoded_meta, b"corrupt-stray-v2-meta").unwrap();

        let full = FtsIndexReader::open(&segment_dir, segment_id, &[field]).unwrap();
        assert!(full.term_exists(field, "legacyneedle"));
        let stats = FtsIndexReader::open_stats_only(&segment_dir, segment_id, &[field]).unwrap();
        assert!(stats.term_exists(field, "legacyneedle"));

        // The raw v1 family does not make an invalid visible discriminator
        // ignorable. Layout selection is discriminator-only and corruption
        // fails closed before either family is opened.
        let marker = segment_filename_layout_v2_marker_path(&segment_dir, segment_id);
        fs::write(&marker, b"corrupt-layout-marker-over-raw-v1-family").unwrap();
        assert!(FtsIndexReader::open(&segment_dir, segment_id, &[field]).is_err());
        assert!(FtsIndexReader::open_stats_only(&segment_dir, segment_id, &[field]).is_err());
        fs::remove_file(&marker).unwrap();

        let raw_post = legacy_field_sidecar_path(&segment_dir, segment_id, field, "post").unwrap();
        let raw_post_bytes = fs::read(&raw_post).unwrap();
        fs::remove_file(&raw_post).unwrap();
        assert!(FtsIndexReader::open(&segment_dir, segment_id, &[field]).is_err());
        assert!(
            FtsIndexReader::open_stats_only(&segment_dir, segment_id, &[field])
                .unwrap()
                .term_exists(field, "legacyneedle")
        );
        fs::write(&raw_post, raw_post_bytes).unwrap();

        let raw_meta = legacy_field_sidecar_path(&segment_dir, segment_id, field, "meta").unwrap();
        fs::write(&raw_meta, b"corrupt-selected-v1-meta").unwrap();
        assert!(FtsIndexReader::open(&segment_dir, segment_id, &[field]).is_err());
        assert!(FtsIndexReader::open_stats_only(&segment_dir, segment_id, &[field]).is_err());
    }

    #[test]
    fn v2_discriminator_state_ignores_raw_strays_and_fails_closed_on_partial_or_corrupt_state() {
        let root = TempDir::new().unwrap();
        let segment_dir = root.path().join("segments");
        let segment_id = "v2-partial";
        let field = ".";
        let mut writer = FtsIndexWriter::new(&segment_dir, segment_id, make_registry());
        writer.add_document(
            0,
            &[(field.to_owned(), FieldValues::from("encodedneedle"))]
                .into_iter()
                .collect(),
        );
        writer.publish_encoded_filename_layout().unwrap();
        writer.finish().unwrap();

        // A corrupt complete raw family is a stray in explicit v2 state.
        for extension in ["fst", "post", "meta", "norms"] {
            let raw =
                legacy_field_sidecar_path(&segment_dir, segment_id, field, extension).unwrap();
            fs::write(raw, b"corrupt-raw-stray").unwrap();
        }
        assert!(FtsIndexReader::open(&segment_dir, segment_id, &[field])
            .unwrap()
            .term_exists(field, "encodedneedle"));
        assert!(
            FtsIndexReader::open_stats_only(&segment_dir, segment_id, &[field])
                .unwrap()
                .term_exists(field, "encodedneedle")
        );

        // Full mode needs postings and norms; stats-only intentionally does not.
        let encoded_post = field_sidecar_path(&segment_dir, segment_id, field, "post");
        let encoded_post_bytes = fs::read(&encoded_post).unwrap();
        fs::remove_file(&encoded_post).unwrap();
        assert!(FtsIndexReader::open(&segment_dir, segment_id, &[field]).is_err());
        assert!(
            FtsIndexReader::open_stats_only(&segment_dir, segment_id, &[field])
                .unwrap()
                .term_exists(field, "encodedneedle")
        );
        fs::write(&encoded_post, encoded_post_bytes).unwrap();

        let encoded_meta = field_sidecar_path(&segment_dir, segment_id, field, "meta");
        let encoded_meta_bytes = fs::read(&encoded_meta).unwrap();
        fs::write(&encoded_meta, b"corrupt-selected-v2-meta").unwrap();
        assert!(FtsIndexReader::open(&segment_dir, segment_id, &[field]).is_err());
        assert!(FtsIndexReader::open_stats_only(&segment_dir, segment_id, &[field]).is_err());
        fs::write(&encoded_meta, encoded_meta_bytes).unwrap();

        fs::write(
            segment_filename_layout_v2_marker_path(&segment_dir, segment_id),
            b"corrupt-layout-marker",
        )
        .unwrap();
        assert!(FtsIndexReader::open(&segment_dir, segment_id, &[field]).is_err());
        assert!(FtsIndexReader::open_stats_only(&segment_dir, segment_id, &[field]).is_err());
    }

    #[test]
    fn writer_reports_when_filename_v2_preflight_is_required() {
        let dir = TempDir::new().unwrap();
        let mut writer = FtsIndexWriter::new(dir.path(), "seg", make_registry());
        writer.configure_field("title", FieldIndexConfig::default());
        assert!(!writer.uses_encoded_field_filename_components());
        writer.configure_field("bad/field", FieldIndexConfig::default());
        assert!(writer.uses_encoded_field_filename_components());
        assert!(writer.finish().is_err());
    }

    #[test]
    fn unsafe_field_components_are_bounded_portable_and_distinct() {
        let overlong = "a".repeat(MAX_LITERAL_FIELD_COMPONENT_BYTES + 1);
        let encoded_alias = format!(
            "{ENCODED_FIELD_COMPONENT_PREFIX}{:x}",
            Sha256::digest(b"bad/field")
        );
        let fields = vec![
            "bad/field",
            r"bad\field",
            "../traversal",
            ".",
            "..",
            "trailing ",
            "line\nfield",
            "nul\0field",
            "bad:windows*name?",
            "CON",
            "con.txt",
            "PRN",
            "aux.log",
            "NUL",
            "COM1",
            "com9.log",
            "LPT1",
            "lpt9.txt",
            ENCODED_FIELD_COMPONENT_PREFIX,
            encoded_alias.as_str(),
            overlong.as_str(),
        ];
        let components: Vec<String> = fields
            .iter()
            .map(|field| field_file_component(field).into_owned())
            .collect();

        assert_eq!(
            components.len(),
            components.iter().collect::<HashSet<_>>().len()
        );
        for (field, component) in fields.iter().zip(&components) {
            assert_eq!(component.as_str(), field_file_component(field).as_ref());
            assert!(component.starts_with(ENCODED_FIELD_COMPONENT_PREFIX));
            assert!(component.is_ascii());
            assert!(component
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'));
            assert!(component.len() < MAX_LITERAL_FIELD_COMPONENT_BYTES);
            assert!(!component.contains('/'));
            assert!(!component.contains('\\'));
        }
        assert_ne!(
            field_file_component("bad/field"),
            field_file_component(&encoded_alias),
            "an encoded component used as a literal field must enter the reserved namespace"
        );
        for field in ["COM0", "COM10", "LPT0", "CONSOLE"] {
            assert_eq!(field_file_component(field), Cow::Borrowed(field));
        }
    }

    #[test]
    fn unsafe_field_names_round_trip_without_creating_child_paths() {
        let root = TempDir::new().unwrap();
        let segment_dir = root.path().join("segments");
        let overlong = "long".repeat(80);
        let fields = [
            "bad/field",
            r"bad\field",
            "../../escape",
            "nul\0field",
            "bad:windows*name?",
            overlong.as_str(),
        ];
        for field in ["bad/field", "../../escape"] {
            assert!(legacy_field_sidecar_path(&segment_dir, "seg-unsafe", field, "fst").is_none());
        }
        let mut writer = FtsIndexWriter::new(&segment_dir, "seg-unsafe", make_registry());
        let document: HashMap<String, FieldValues> = fields
            .iter()
            .enumerate()
            .map(|(index, field)| {
                (
                    (*field).to_owned(),
                    FieldValues::One(format!("needle{index}")),
                )
            })
            .collect();
        writer.add_document(0, &document);
        writer.publish_encoded_filename_layout().unwrap();
        writer.finish().unwrap();

        let field_refs: Vec<&str> = fields.to_vec();
        let reader = FtsIndexReader::open(&segment_dir, "seg-unsafe", &field_refs).unwrap();
        for (index, field) in fields.iter().enumerate() {
            assert!(reader.term_exists(field, &format!("needle{index}")));
            for extension in ["fst", "post", "meta", "norms"] {
                let path = field_sidecar_path(&segment_dir, "seg-unsafe", field, extension);
                assert_eq!(path.parent(), Some(segment_dir.as_path()));
                assert!(path.is_file(), "missing {}", path.display());
            }
            assert!(!field_sidecar_path(&segment_dir, "seg-unsafe", field, "fst.tmp").exists());
        }

        let entries: Vec<_> = fs::read_dir(&segment_dir)
            .unwrap()
            .map(|entry| entry.unwrap())
            .collect();
        assert_eq!(entries.len(), fields.len() * 4 + 1);
        assert!(entries
            .iter()
            .all(|entry| entry.file_type().unwrap().is_file()));
        assert!(!root.path().join("escape").exists());
    }

    #[test]
    fn case_aliased_fields_get_distinct_v3_components_and_round_trip() {
        for (left, right) in [("page_Id", "page_id"), ("ı", "i"), ("ß", "ss"), ("ſ", "s")] {
            assert_ne!(
                windows_case_identity(field_file_component_v3(left).as_ref()),
                windows_case_identity(field_file_component_v3(right).as_ref()),
                "{left:?} and {right:?} still share a Windows case key"
            );
        }
        // Layout v2 still aliases these. The marker, not file existence,
        // selects which component function the reader uses.
        assert_eq!(
            windows_case_identity(field_file_component("page_Id").as_ref()),
            windows_case_identity("page_id")
        );
        assert_eq!(field_file_component_v3("page_id").as_ref(), "page_id");
        assert!(field_file_component_v3("page_Id")
            .as_ref()
            .starts_with(ENCODED_FIELD_COMPONENT_PREFIX));
        assert_eq!(
            field_file_component("bad/field"),
            field_file_component_v3("bad/field"),
            "unsafe names must keep the v2 digest under v3"
        );
        assert_eq!(field_file_component_v3("配置.名字").as_ref(), "配置.名字");

        let dir = TempDir::new().unwrap();
        let mut plain = FtsIndexWriter::new(dir.path(), "seg-plain", make_registry());
        plain.add_document(
            0,
            &[("page_id".to_owned(), FieldValues::from("only-lower"))]
                .into_iter()
                .collect(),
        );
        assert!(!plain.uses_case_distinguished_field_filename_components());
        plain.finish().unwrap();
        assert!(!segment_filename_layout_v3_marker_path(dir.path(), "seg-plain").exists());

        let document: HashMap<String, FieldValues> = [
            ("page_Id".to_owned(), FieldValues::from("upperneedle")),
            ("page_id".to_owned(), FieldValues::from("lowerneedle")),
            ("ı".to_owned(), FieldValues::from("dotlessneedle")),
            ("i".to_owned(), FieldValues::from("dottedneedle")),
        ]
        .into_iter()
        .collect();
        let mut refused = FtsIndexWriter::new(dir.path(), "seg-case", make_registry());
        refused.add_document(0, &document);
        assert!(refused.uses_case_distinguished_field_filename_components());
        assert!(refused.finish().is_err());

        let mut writer = FtsIndexWriter::new(dir.path(), "seg-case", make_registry());
        writer.add_document(0, &document);
        writer.publish_case_distinguished_filename_layout().unwrap();
        writer.finish().unwrap();
        assert!(segment_filename_layout_v3_marker_path(dir.path(), "seg-case").is_file());
        assert!(!segment_filename_layout_v2_marker_path(dir.path(), "seg-case").exists());

        let fields = ["page_Id", "page_id", "ı", "i"];
        let reader = FtsIndexReader::open(dir.path(), "seg-case", &fields).unwrap();
        assert!(reader.term_exists("page_Id", "upperneedle"));
        assert!(reader.term_exists("page_id", "lowerneedle"));
        assert!(!reader.term_exists("page_Id", "lowerneedle"));
        assert!(reader.term_exists("ı", "dotlessneedle"));
        assert!(reader.term_exists("i", "dottedneedle"));

        let known: Vec<String> = fields.iter().map(|field| (*field).to_owned()).collect();
        let listed = segment_indexed_field_names(dir.path(), "seg-case", &known).unwrap();
        assert_eq!(
            listed.iter().map(String::as_str).collect::<HashSet<_>>(),
            fields.into_iter().collect::<HashSet<_>>()
        );
    }

    #[test]
    fn v3_layout_reuses_v2_digests_for_unsafe_names() {
        let dir = TempDir::new().unwrap();
        let mut writer = FtsIndexWriter::new(dir.path(), "seg-both", make_registry());
        let document: HashMap<String, FieldValues> = [
            ("bad/field".to_owned(), FieldValues::from("slashneedle")),
            ("page_Id".to_owned(), FieldValues::from("caseneedle")),
        ]
        .into_iter()
        .collect();
        writer.add_document(0, &document);
        writer.publish_case_distinguished_filename_layout().unwrap();
        writer.finish().unwrap();
        assert!(!segment_filename_layout_v2_marker_path(dir.path(), "seg-both").exists());
        assert!(field_sidecar_path(dir.path(), "seg-both", "bad/field", "fst").is_file());
        let reader =
            FtsIndexReader::open(dir.path(), "seg-both", &["bad/field", "page_Id"]).unwrap();
        assert!(reader.term_exists("bad/field", "slashneedle"));
        assert!(reader.term_exists("page_Id", "caseneedle"));
    }

    #[test]
    fn v2_and_legacy_segments_still_read_a_literal_mixed_case_field() {
        let root = TempDir::new().unwrap();
        let segment_dir = root.path().join("segments");
        fs::create_dir_all(&segment_dir).unwrap();
        for (segment_id, write_v2) in [("legacy-page", false), ("v2-page", true)] {
            write_legacy_raw_field_fixture(&segment_dir, segment_id, "page_Id");
            if write_v2 {
                fs::write(
                    segment_filename_layout_v2_marker_path(&segment_dir, segment_id),
                    FTS_FILENAME_LAYOUT_V2_MARKER_BYTES,
                )
                .unwrap();
            }
            let reader = FtsIndexReader::open(&segment_dir, segment_id, &["page_Id"]).unwrap();
            assert!(
                reader.term_exists("page_Id", "legacyneedle"),
                "{segment_id} dropped the literal mixed-case side-car"
            );
        }
    }

    #[test]
    fn corrupt_v3_marker_does_not_fall_through_to_a_literal_family() {
        let dir = TempDir::new().unwrap();
        let mut writer = FtsIndexWriter::new(dir.path(), "seg-corrupt", make_registry());
        writer.add_document(
            0,
            &[("title".to_owned(), FieldValues::from("needle"))]
                .into_iter()
                .collect(),
        );
        writer.finish().unwrap();
        fs::write(
            segment_filename_layout_v3_marker_path(dir.path(), "seg-corrupt"),
            b"not-a-layout-marker",
        )
        .unwrap();
        assert!(FtsIndexReader::open(dir.path(), "seg-corrupt", &["title"]).is_err());
    }

    /// The two JeecgBoot rows from issue #2254: `onl_drag_comp` JImg and
    /// `onl_drag_page_comp` JBar3d. Linux finishes them; the publish abort was
    /// the Windows rename of their side-cars. `page_Id` is the mixed-case
    /// column, and the config strings carry the URL and CJK that distinguished
    /// these rows from the rest of the dump.
    #[test]
    fn jeecg_jimg_and_jbar3d_rows_finish_for_standard_and_keyword() {
        let jimg = [
            ("comp_type", "JImg"),
            ("comp_name", "图片"),
            ("icon", "ion:image-sharp"),
            (
                "comp_config",
                r#"{"url":"http://api.jeecg.com/mock/42/nav"}"#,
            ),
            ("update_by", "admin"),
        ];
        let jbar = [
            ("component", "JBar3d"),
            ("page_Id", "1212561321588641792"),
            (
                "config",
                r#"{"filed":"维度","url":"http://api.jeecg.com/mock/33/chart","name":"苹果"}"#,
            ),
            ("create_by", "admin"),
        ];
        for analyzer in ["standard", "keyword"] {
            let dir = TempDir::new().unwrap();
            let segment = format!("jeecg-{analyzer}");
            let mut writer = FtsIndexWriter::new(dir.path(), &segment, make_registry());
            let config = FieldIndexConfig {
                analyzer: analyzer.to_owned(),
                store_positions: analyzer != "keyword",
                store_term_vectors: false,
            };
            for (name, _) in jimg.iter().chain(jbar.iter()) {
                writer.configure_field((*name).to_owned(), config.clone());
            }
            let to_doc = |rows: &[(&str, &str)]| -> HashMap<String, FieldValues> {
                rows.iter()
                    .map(|(key, value)| ((*key).to_owned(), FieldValues::from(*value)))
                    .collect()
            };
            writer.add_document(0, &to_doc(&jimg));
            writer.add_document(1, &to_doc(&jbar));
            assert!(writer.uses_case_distinguished_field_filename_components());
            writer.publish_case_distinguished_filename_layout().unwrap();
            writer.finish().expect(analyzer);
            let fields: Vec<&str> = jimg
                .iter()
                .chain(jbar.iter())
                .map(|(name, _)| *name)
                .collect();
            let reader = FtsIndexReader::open(dir.path(), &segment, &fields).unwrap();
            if analyzer == "standard" {
                assert!(reader.term_exists("comp_type", "jimg"));
                assert!(reader.term_exists("component", "jbar3d"));
                assert!(reader.term_exists("update_by", "admin"));
                assert!(reader.term_exists("comp_config", "nav"));
                assert!(reader.term_exists("config", "chart"));
                assert!(reader.term_exists("page_Id", "1212561321588641792"));
            } else {
                assert!(reader.term_exists("comp_type", "JImg"));
                assert!(reader.term_exists("component", "JBar3d"));
                assert!(reader.term_exists("page_Id", "1212561321588641792"));
                assert!(reader.term_exists("comp_name", "图片"));
            }
            assert!(segment_filename_layout_v3_marker_path(dir.path(), &segment).is_file());
        }
    }

    #[test]
    fn total_term_frequency_below_doc_frequency_is_an_error() {
        let stats = FieldStats {
            total_docs: 2,
            total_field_length: 2,
        };
        let mut map = HashMap::new();
        map.insert(
            "alpha".to_owned(),
            TermPostings {
                doc_frequency: 2,
                total_term_frequency: 1,
                postings_offset: 0,
                postings_length: 4,
            },
        );
        let error = encode_field_meta_v5(&stats, true, &["alpha".to_owned()], &map, 3).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("alpha"), "{message}");
        assert!(message.contains("total_term_frequency"), "{message}");
        assert!(message.contains("doc_frequency"), "{message}");
    }

    #[test]
    fn a_panic_while_writing_a_field_is_an_error_naming_the_field() {
        let dir = TempDir::new().unwrap();
        let mut writer = FtsIndexWriter::new(dir.path(), "seg-panic", make_registry());
        writer.panic_while_writing_field("body");
        writer.add_document(
            0,
            &[("body".to_owned(), FieldValues::from("needle"))]
                .into_iter()
                .collect(),
        );
        let error = writer.finish().unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("simulated fst merge panic"), "{message}");
        assert!(message.contains("body"), "{message}");
        assert!(
            !dir.path().join("seg-panic.body.fst").exists(),
            "a panicked field write must not leave a published side-car"
        );
    }

    #[test]
    fn a_blocked_side_car_publish_names_the_path_and_the_os_error() {
        let dir = TempDir::new().unwrap();
        let mut writer = FtsIndexWriter::new(dir.path(), "seg-block", make_registry());
        writer.add_document(
            0,
            &[("body".to_owned(), FieldValues::from("needle"))]
                .into_iter()
                .collect(),
        );
        // The publish renames onto these names. A directory at every
        // destination makes whichever file is published first fail, the
        // same way a locked or unreplaceable side-car fails on Windows.
        for extension in ["fst", "post", "meta", "norms"] {
            fs::create_dir(dir.path().join(format!("seg-block.body.{extension}"))).unwrap();
        }
        let error = writer.finish().unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("seg-block.body."),
            "the failing side-car path must be in the error, got {message}"
        );
        assert!(
            message.contains("os error"),
            "the OS code must be in the error, got {message}"
        );
    }

    #[test]
    fn discard_segment_fts_files_keeps_the_stored_segment_and_names_a_stuck_file() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("seg.body.fst"), b"fst").unwrap();
        fs::write(dir.path().join("seg.fts-layout-v3"), b"marker").unwrap();
        fs::write(dir.path().join("seg.seg"), b"stored").unwrap();
        fs::write(dir.path().join("seg.ids"), b"ids").unwrap();
        fs::write(dir.path().join("seg.dv"), b"dv").unwrap();
        fs::write(dir.path().join("other.body.fst"), b"other").unwrap();
        discard_segment_fts_files(dir.path(), "seg").unwrap();
        assert!(!dir.path().join("seg.body.fst").exists());
        assert!(!dir.path().join("seg.fts-layout-v3").exists());
        assert_eq!(fs::read(dir.path().join("seg.seg")).unwrap(), b"stored");
        assert_eq!(fs::read(dir.path().join("seg.ids")).unwrap(), b"ids");
        assert_eq!(fs::read(dir.path().join("seg.dv")).unwrap(), b"dv");
        assert_eq!(
            fs::read(dir.path().join("other.body.fst")).unwrap(),
            b"other"
        );

        let stuck = dir.path().join("seg.body.post");
        fs::create_dir(&stuck).unwrap();
        fs::write(stuck.join("held"), b"x").unwrap();
        let error = discard_segment_fts_files(dir.path(), "seg").unwrap_err();
        let message = error.to_string();
        assert!(message.contains("seg.body.post"), "{message}");
        assert!(message.contains("os error"), "{message}");
        assert!(stuck.join("held").exists());
    }

    /// #3007: the norm scale is exact below 24, monotone, and its bytes
    /// decode to lengths that encode back to the same byte (up to the
    /// `u16::MAX` the reader reports).
    #[test]
    fn norm_scale_is_exact_short_monotone_and_round_trips() {
        assert_eq!(norm_len_to_byte(0), 0);
        assert_eq!(norm_len_to_byte(1), 0);
        assert_eq!(norm_byte_to_len(0), 1);
        for len in 2..24u64 {
            assert_eq!(u64::from(norm_byte_to_len(norm_len_to_byte(len))), len);
        }
        let mut last = 0u8;
        for len in 1..200_000u64 {
            let b = norm_len_to_byte(len);
            assert!(b >= last, "byte for {len} went down");
            last = b;
            let back = u64::from(norm_byte_to_len(b));
            assert!(back <= len.max(1), "length {len} decoded up to {back}");
        }
        // Byte 1 is never written: length 1 shares byte 0 with "absent".
        for b in (0..=255u8).filter(|b| *b != 1) {
            let len = norm_byte_to_len(b);
            if len < u16::MAX {
                assert_eq!(norm_len_to_byte(u64::from(len)), b, "byte {b}");
            }
        }
        // Lucene `SmallFloat.intToByte4` reference points.
        assert_eq!(norm_len_to_byte(24), 24);
        assert_eq!(norm_len_to_byte(1_000), 87);
        assert_eq!(norm_len_to_byte(i32::MAX as u64), 255);
        assert_eq!(norm_len_to_byte(u64::MAX), 255);
    }

    /// `scored_field_length` is exactly what a segment reads back for a
    /// written length, so a scorer holding the true length can match it.
    #[test]
    fn scored_field_length_is_the_segment_round_trip() {
        assert_eq!(scored_field_length(0), 1);
        assert_eq!(scored_field_length(1), 1);
        for len in 2..24u64 {
            assert_eq!(u64::from(scored_field_length(len)), len);
        }
        for len in [24u64, 31, 33, 1_000, 7_000, 70_000, u64::MAX] {
            assert_eq!(
                scored_field_length(len),
                u32::from(norm_byte_to_len(norm_len_to_byte(len))),
                "len {len}"
            );
        }
        assert_eq!(scored_field_length(43), 42);
    }

    /// #3007 root cause: a 7,000-token field used to read back as 1,690
    /// tokens (legacy byte 255), so long documents escaped length
    /// normalisation. It now reads back within the scale's 1/8 step.
    #[test]
    fn a_long_field_keeps_its_length_past_the_old_saturation() {
        let dir = TempDir::new().unwrap();
        let mut writer = FtsIndexWriter::new(dir.path(), "seg-long", make_registry());
        let long = vec!["word"; 7_000].join(" ");
        let fields: HashMap<String, FieldValues> =
            [("body".to_owned(), FieldValues::from(long.as_str()))]
                .into_iter()
                .collect();
        writer.add_document(0, &fields);
        writer.finish().unwrap();
        let reader = FtsIndexReader::open(dir.path(), "seg-long", &["body"]).unwrap();
        let len = reader.field_length("body", 0).unwrap();
        assert!((6_100..=7_000).contains(&len), "read back {len}");
        assert!(norm_legacy_byte_to_len(255) < 1_700);
    }

    /// A segment written before #3007 (no scale bit) still reads with the
    /// legacy scale, and its bytes are re-scaled so a merge writes bytes of
    /// the new scale.
    #[test]
    fn a_legacy_scale_norms_file_reads_with_the_legacy_scale() {
        let dir = TempDir::new().unwrap();
        let mut writer = FtsIndexWriter::new(dir.path(), "seg-old", make_registry());
        let fields: HashMap<String, FieldValues> =
            [("body".to_owned(), FieldValues::from("a b c d e f g h i j"))]
                .into_iter()
                .collect();
        writer.add_document(0, &fields);
        writer.finish().unwrap();
        let mut path = None;
        for entry in fs::read_dir(dir.path()).unwrap() {
            let p = entry.unwrap().path();
            if p.extension().and_then(|e| e.to_str()) == Some("norms") {
                path = Some(p);
            }
        }
        let path = path.expect("a norms file");
        let mut bytes = fs::read(&path).unwrap();
        assert_eq!(bytes[4] & NORMS_ENCODING_SCALE_V2, NORMS_ENCODING_SCALE_V2);
        assert_eq!(bytes[13], 10, "length 10 is exact on the new scale");
        // Legacy writer: encoding 0, byte (log2(10) - 3) * 32 + 8 = 18.
        bytes[4] = 0;
        bytes[13] = 18;
        fs::write(&path, &bytes).unwrap();
        let reader = FtsIndexReader::open(dir.path(), "seg-old", &["body"]).unwrap();
        let len = reader.field_length("body", 0).unwrap();
        assert_eq!(len, norm_legacy_byte_to_len(18));
        let carried: Vec<(u32, u8)> = reader.field_norm_bytes("body").collect();
        assert_eq!(carried, vec![(0, norm_len_to_byte(u64::from(len)))]);
    }
}

//! Stored-section codec.
//!
//! Supports two on-disk formats, selected per-segment:
//!
//! | Magic    | Version | Description                                        |
//! |----------|---------|----------------------------------------------------|
//! | `LZ4\0`  | v1      | LZ4 over a flat JSON array `[{_id,_seq_no,_source}]`|
//! | `ZBS2`   | v2      | Columnar block — per-column codec, cross-col dep, dict+bitpack |
//! | `ZBS3`   | v3      | A sparse present-null sidecar wrapping a `ZBS2` blob (#415) |
//! | `ZBS4`   | v4      | ZBS2 layout + typed-int columns, duplicate-column refs, per-column zstd effort (#1038) |
//!
//! The decoder detects the magic and returns a canonical JSON-array payload
//! for all three, so callers upstream do not need to change. `ZBS3` is
//! emitted only for segments that carry a *present* explicit `_source` null
//! (see [`wrap_stored_v3`]); every null-free segment stays byte-identical
//! `ZBS2`.
//!
//! V2 format exists because v1 LZ4 over flat JSON leaves structural
//! redundancy on the table: every row repeats the schema keys, and numeric
//! columns determined by keyword columns (URL → status, URL → bytes on
//! nginx logs) can be collapsed to mode+exceptions.  `~/cz/src/v7_column_*`
//! demonstrates 397× on this corpus; V2 is the random-access-friendly
//! subset of those techniques — the ones that survive when you still need
//! to materialise an individual document by `doc_ord`.
//!
//! V2 payload layout:
//!
//! ```text
//! "ZBS2"                           4 bytes
//! u32  num_docs
//! u32  num_columns
//! per column (num_columns times):
//!     u16  name_len; name_len bytes of UTF-8 name
//!     u8   codec_id
//!     u32  payload_size
//!     payload_size bytes           // see `col_codec` module below
//! ```
//!
//! Column codecs (u8 id in the header):
//!
//! * 0 — `RAW_JSON`: fallback for complex shapes (objects, arrays).  Payload
//!   is zstd-compressed JSON array of the column values.  Also the codec
//!   used when row count < `V2_MIN_DOCS`.
//! * 1 — `LZ4_JSON`: same as RAW but LZ4 instead of zstd.  Picked when
//!   content is compressible but CPU budget is tight.
//! * 2 — `DICT_BITPACK`: dictionary-encoded column.  Payload =
//!   `u32 dict_count; varint[dict_count] dict_entry_lens; dict_entries; u32 zstd_len; zstd(bitpacked_ids)`.
//!   Rows with `null` use dict id `dict_count` (reserved).
//! * 3 — `CROSS_DEP`: numeric column determined by another dict-encoded
//!   column's dict ids, ≥ 90 % deterministic.  Payload =
//!   `u32 src_col_ix; u32 mode_table_len; i64[mode_table_len] mode_values;
//!   u32 exc_count; (varint delta doc_ord, zigzag_varint target_value)[exc_count]`.
//!   Any source dict id that was never present in the block is represented
//!   by `i64::MIN` in `mode_values` (sentinel).
//! * 4 — `CONSTANT`: a single repeated value.  Payload = zstd(json_of_value).
//! * 5 — `TYPED_INT` (ZBS4): an all-integer column stored as 128-value
//!   frame-of-reference bit-packed blocks (`[width][varint min]`, width 0 =
//!   constant block, payload length derived) with a presence bitmap for
//!   nulls — the same block shape the `.post`/`.dv` codecs use (#1038).
//!   Payload = `u8 has_nulls; [bitmap num_docs bits]; blocks/residual over
//!   the non-null values in doc order`.
//! * 6 — `COPY_OF` (ZBS4): byte-identical to an earlier pass-1 column
//!   (e.g. `_id` and a `_source` field echoing it).  Payload = `u32
//!   src_col_ix`.  The writer only ever references an earlier column that
//!   was itself encoded with a pass-1 codec, so decode is a clone.
//!
//! `RAW_JSON` payloads come in two forms, told apart by their first byte
//! (zstd frames start `0x28`, so the form byte is unambiguous):
//!
//! * form `0` — the payload is a zstd frame written at the encode-time level
//!   (the only form ZBS2 segments can carry);
//! * form `1` — `[0x01][level: u8][window_log: u8][zstd frame]`, written by
//!   the merge-path effort chooser (see [`RAW_LONG_LEVEL`]): level 19 on an
//!   explicit `_forcemerge` (background merges do not run it), plus
//!   long-distance matching + an explicit window, which finds repeats tens
//!   of MB apart that a default window cannot.  `level`/`window_log` are
//!   informational — the zstd frame is self-describing.
//!
//! Decoder always returns the canonical v1 JSON-array shape so the rest of
//! the engine is oblivious to which codec was used.

use crate::{Result, StorageError};
use byteorder::{LittleEndian, ReadBytesExt, WriteBytesExt};
use std::collections::HashMap;
use std::io::{Cursor, Read, Write};

pub mod derived_vectors;
mod lazy_columns;
mod row_hydration;
pub use row_hydration::{
    decode_stored_v2_ids, decode_stored_v2_rows, decode_stored_v2_rows_controlled,
    decode_stored_v2_rows_projected, decode_stored_v2_rows_projected_controlled,
    decode_stored_v2_rows_projected_parallel, StoredV2HydratedRow, StoredV2RowHydrationResult,
    StoredV2RowHydrationStats,
};

pub const STORED_DECODE_CHECK_INTERVAL: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoredDecodePhase {
    BeforeColumn,
    Rows,
    AfterColumn,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StoredDecodeCheckpoint {
    pub phase: StoredDecodePhase,
    pub column_index: usize,
    pub rows_processed: usize,
}

#[derive(Debug, PartialEq)]
pub enum StoredDecodeRun<T> {
    Complete(T),
    Cancelled,
}

pub(crate) fn decode_cancelled<F>(
    checkpoint: &mut F,
    phase: StoredDecodePhase,
    column_index: usize,
    rows_processed: usize,
) -> bool
where
    F: FnMut(StoredDecodeCheckpoint) -> std::ops::ControlFlow<()> + ?Sized,
{
    checkpoint(StoredDecodeCheckpoint {
        phase,
        column_index,
        rows_processed,
    })
    .is_break()
}

/// Read buffer for the streaming JSON column parsers (#2422).
pub(crate) const JSON_STREAM_READ_BUFFER: usize = 64 * 1024;

/// Buffer a reader before `serde_json::Deserializer::from_reader`, which
/// pulls ONE byte per `read` call. Over zstd's streaming `Decoder` that was
/// one `ZSTD_decompressStream` call per byte of column JSON: hydrating one
/// row of a 20k-row, 87 MB stored section took ~1.3 s, five times the full
/// decode it exists to avoid. Buffering keeps the bounded memory of
/// streaming (one 64 KiB buffer) and drops that cost to the parse itself.
pub(crate) fn buffered_json_stream<R: std::io::Read>(reader: R) -> std::io::BufReader<R> {
    std::io::BufReader::with_capacity(JSON_STREAM_READ_BUFFER, reader)
}

// ── V1: flat LZ4 over JSON (legacy) ───────────────────────────────────────

/// Magic prefix for LZ4-compressed stored sections (v1, pre-columnar).
pub const STORED_LZ4_MAGIC: &[u8; 4] = b"LZ4\0";

/// Compress a stored-section blob using LZ4 and prepend the magic header.
/// Kept for tests and for the slow-path fallback.
pub fn encode_stored_lz4(uncompressed: &[u8]) -> Vec<u8> {
    // The bytes of `MAGIC ++ lz4_flex::compress_prepend_size(input)`,
    // compressed in place after the 8-byte header instead of into a second
    // buffer that is then copied (#2917: on a 723 MB force-merge input the
    // "never make things worse" check below held both copies).
    let max = lz4_flex::block::get_maximum_output_size(uncompressed.len());
    let mut out = vec![0u8; 8 + max];
    out[..4].copy_from_slice(STORED_LZ4_MAGIC);
    out[4..8].copy_from_slice(&(uncompressed.len() as u32).to_le_bytes());
    let written = lz4_flex::block::compress_into(uncompressed, &mut out[8..])
        .expect("the buffer is sized by get_maximum_output_size");
    out.truncate(8 + written);
    out.shrink_to_fit();
    out
}

// ── V2: columnar block with per-column codec ─────────────────────────────

/// Magic prefix for the V2 columnar format.
pub const STORED_V2_MAGIC: &[u8; 4] = b"ZBS2";

/// Magic prefix for the V4 columnar format (#1038): the ZBS2 layout plus
/// codec ids 5/6 and the form-1 `RAW_JSON` effort payload.  The writer emits
/// ZBS4 **only** when at least one column actually uses one of those — a
/// segment expressible as ZBS2 is written byte-identically as ZBS2, so the
/// flush-parity contract and the common-case downgrade blast radius are
/// unchanged.  The reader accepts either magic through
/// [`is_columnar_stored_magic`].
pub const STORED_V4_MAGIC: &[u8; 4] = b"ZBS4";

/// `true` when `bytes` starts with a columnar magic the current decoder
/// understands (ZBS2 or ZBS4).  Every dispatch that used to compare against
/// `STORED_V2_MAGIC` alone goes through here so ZBS4 segments flow down the
/// same paths.
pub fn is_columnar_stored_magic(bytes: &[u8]) -> bool {
    bytes.len() >= 4 && (&bytes[..4] == STORED_V2_MAGIC || &bytes[..4] == STORED_V4_MAGIC)
}

/// Magic prefix for the V3 wrapper (issue #415): a plain ZBS2 blob preceded
/// by a sparse present-null sidecar. The columnar V2 form stores an absent
/// field and a *present* explicit `null` identically (a NULL column slot),
/// so decode alone cannot tell them apart and drops both. V3 records the
/// `(doc_ord, col_ix)` positions that were a present explicit null so decode
/// re-inserts exactly those keys. Emitted ONLY for segments that actually
/// contain an explicit `_source` null — every other segment stays
/// byte-identical ZBS2, so the flush-parity contract and downgrade blast
/// radius are unchanged for the common case. See [`wrap_stored_v3`].
pub const STORED_V3_MAGIC: &[u8; 4] = b"ZBS3";

/// The parsed contents of a ZBS3 wrapper: the present-null `(doc_ord, col_ix)`
/// positions and the inner ZBS2 blob (which still carries its own magic).
type StoredV3Parts<'a> = (Vec<(u32, u32)>, &'a [u8]);

/// Minimum document count to bother with the columnar path.  Below this,
/// the per-column header overhead dominates and flat LZ4 wins.
const V2_MIN_DOCS: usize = 128;

/// Determinism threshold for `CROSS_DEP` — a numeric column is stored as
/// cross-dependent on a keyword column iff at least this fraction of rows
/// match the mode value for their source-key value.
const CROSS_DEP_MIN_DETERMINISM: f64 = 0.90;

/// Cardinality cap for `DICT_BITPACK`.  Above this, dict+bitpack loses to
/// zstd over LZ4-JSON.
const DICT_MAX_CARDINALITY: usize = 16_384;

/// Cardinality cap for CROSS_DEP candidate SOURCES.  A mode table with
/// thousands of entries (e.g. a `@timestamp` keyword column) is never a
/// good cross-dep source in practice, and probing one costs a full
/// O(rows) tally per (target, source) pair — flush-finalize profiling
/// showed this scan dominating the stored-encode time.  Skipping
/// high-cardinality sources only changes which codec a column picks
/// (all codecs decode identically); it never affects correctness.
const CROSS_DEP_MAX_SRC_CARDINALITY: usize = 256;

/// Zstd level used for every per-column / dict / cross-dep / fallback
/// payload in V2.
///
/// History: 3 → 9 → 19 → 3.  The level-19 pass (commit 73c6367) was
/// reverted because it ran on the **flush** path, not just merge.
/// Per-shard flush throughput is the back-pressure-critical bound on
/// sustained ingest.  Level-19 zstd at ~25 MB/s/core stacks behind two
/// other level-19 encoders (.dv per-column and .post / .meta in
/// xerj-fts), so a ~50 MB segment flush took 5-10 s instead of
/// ~250 ms — the memtable hit its 3× cap, back-pressure triggered, and
/// 32 parallel ingest workers blew through the retry budget.  Result:
/// 75 % rejected docs at 21 K docs/s sustained vs the previous 1.55 M
/// docs/s peak.
///
/// Level 3 puts ingest back at ~250 MB/s/core encode, restores the
/// 1 M+ docs/s ingest path, and grows steady-state segments by ~5 %
/// (merges are infrequent and dominated by long-term-stored data, so
/// the on-flush overhead is only paid by the freshest tier-0 segments
/// before they merge anyway).  See
/// `engine/reports/2026-04-25T21-50-00_ingest_perf_regression_zstd19.md`.
///
/// This is now the level used **on flush**, which the operator cannot raise —
/// that is the whole content of the paragraph above.  Merge re-encodes at
/// whatever `compression.level` resolves to (#318); see
/// [`encode_stored_v2_at_level`].
pub const STORED_ZSTD_LEVEL: i32 = 3;

#[repr(u8)]
#[derive(Copy, Clone, Debug, PartialEq)]
enum ColCodec {
    RawJson = 0,
    Lz4Json = 1,
    DictBitpack = 2,
    CrossDep = 3,
    Constant = 4,
    /// ZBS4: all-integer column as FOR bit-packed blocks (#1038).
    TypedInt = 5,
    /// ZBS4: byte-identical twin of an earlier pass-1 column (#1038).
    CopyOf = 6,
}

impl ColCodec {
    fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::RawJson),
            1 => Some(Self::Lz4Json),
            2 => Some(Self::DictBitpack),
            3 => Some(Self::CrossDep),
            4 => Some(Self::Constant),
            5 => Some(Self::TypedInt),
            6 => Some(Self::CopyOf),
            _ => None,
        }
    }
}

/// zstd effort the merge-path chooser tries for the JSON fallback columns,
/// alongside the operator's `compression.level` (see [`STORED_ZSTD_LEVEL`]
/// for why flush never runs this): level 19 with long-distance matching and
/// an explicit window log.  On the 100k `benchmarks/index-size` corpus
/// this took the `body` column from 1,400,153 B (level 3) to 333 KB — the
/// sentence pool repeats at distances just past a default window, which
/// LDM + a 16 MB window catches.  ~4 s of background merge CPU per 30 MB
/// column; the chooser keeps whichever candidate is smaller, so a column
/// that level 3 already answers (e.g. short ids) is stored exactly as
/// before.
///
/// Level 19 is reserved for an explicit `_forcemerge`
/// ([`encode_stored_v2_forcemerge_at_level`]) or an operator opt-in.
/// Background merges skip this candidate: zstd 19 encodes at ~2 MB/s per
/// thread, and on a 1M-doc / 200 MB corpus at a 2 GiB cap the stored
/// encode was 98% of every background merge (`XERJ_PROF merge-batch`:
/// stored_us 94-107 s vs 2.4-3.3 s before this chooser existed, rc.77).
/// While a merge runs its working set keeps RSS above the governor
/// watermark, so the parent breaker answered 429 to ingest for the whole
/// merge: bulk throughput fell from ~41k docs/s (rc.77) to ~5-14k docs/s
/// (rc.78-rc.99).
const RAW_LONG_LEVEL: i32 = 19;
const RAW_LONG_WINDOW_LOG_MAX: u32 = 24;

/// Largest column the long-effort candidate encodes at the requested level
/// (#2917). Level 19 runs at about 0.5-1 MB/s on one merge-pool thread, and
/// the merge holds its whole working set until the encode returns, so a
/// 730 MB vector index force-merged for many minutes with RSS at its peak.
/// Measured with the zstd 1.5.7 CLI, `--long=24`, on this box (2026-11-18):
///
/// | 28-29 MB column            | level 19        | level 12       | level 9        |
/// |----------------------------|-----------------|----------------|----------------|
/// | 1024-d float vectors, JSON | 10.07 MB, 54.9 s | 10.47 MB, 5.0 s | 10.73 MB, 0.6 s |
/// | Rust source text           | 4.93 MB, 32.5 s | 5.64 MB, 2.4 s | 5.87 MB, 0.6 s |
///
/// Up to this size the requested level runs (at most ~30 s per column).
const RAW_LONG_FULL_LEVEL_MAX_BYTES: usize = 16 * 1024 * 1024;
/// Columns up to this size use [`RAW_LONG_MID_LEVEL`]; larger ones
/// [`RAW_LONG_LARGE_LEVEL`]. Both keep long-distance matching and the
/// 16 MiB window, which is where most of the long-effort gain comes from.
const RAW_LONG_MID_LEVEL_MAX_BYTES: usize = 128 * 1024 * 1024;
const RAW_LONG_MID_LEVEL: i32 = 12;
const RAW_LONG_LARGE_LEVEL: i32 = 9;

/// The long-effort zstd level for a `len`-byte column (#2917): the
/// requested level up to [`RAW_LONG_FULL_LEVEL_MAX_BYTES`], then lower
/// levels so the encode time stays roughly linear in the column size.
fn long_effort_level_for_len(len: usize, requested: i32) -> i32 {
    if len <= RAW_LONG_FULL_LEVEL_MAX_BYTES {
        requested
    } else if len <= RAW_LONG_MID_LEVEL_MAX_BYTES {
        requested.min(RAW_LONG_MID_LEVEL)
    } else {
        requested.min(RAW_LONG_LARGE_LEVEL)
    }
}

/// The JSON fallback for a column given as its `[row,row,…]` text: zstd at
/// `level` (plus the long-effort candidate when requested) against LZ4,
/// smaller wins. Returns `(codec, payload, used_long_form)`. Matches the
/// tail of the parsed-column loop in [`encode_v2_columns_with_json`] for a
/// column that cannot take TYPED_INT.
fn encode_json_fallback(
    col_json: &[u8],
    level: i32,
    long_effort_level: Option<i32>,
) -> (ColCodec, Vec<u8>, bool) {
    let zstd_payload =
        zstd::encode_all(Cursor::new(col_json), level).unwrap_or_else(|_| col_json.to_vec());
    let (zstd_payload, zstd_form) = match long_effort_level {
        Some(long_level) => try_long_effort_zstd_at(
            col_json,
            zstd_payload,
            long_effort_level_for_len(col_json.len(), long_level),
        ),
        None => (zstd_payload, 0u8),
    };
    let lz4_payload = lz4_flex::compress_prepend_size(col_json);
    if lz4_payload.len() + 1 < zstd_payload.len() {
        (ColCodec::Lz4Json, lz4_payload, false)
    } else {
        (ColCodec::RawJson, zstd_payload, zstd_form != 0)
    }
}

/// Smallest row-text column (#2917) whose JSON fallback is compressed from
/// its rows as a stream instead of from a contiguous `[row,row,…]` copy.
/// Below it the column is built and encoded exactly as before.
const JSON_COLUMN_STREAM_MIN_BYTES: usize = 8 * 1024 * 1024;

/// A streamed column tries the LZ4 candidate only when the plain zstd form
/// saved less than `1 / LZ4_CANDIDATE_MIN_SAVING_DIVISOR` of the text.
const LZ4_CANDIDATE_MIN_SAVING_DIVISOR: usize = 8;

/// [`encode_json_fallback`] for a column held as row text (#2917).
///
/// The fallback used to build the whole column as one `[row,row,…]` buffer
/// and keep it, the plain zstd payload, the long-effort payload and the LZ4
/// payload alive together. For the 1024-d vector column of a force-merged
/// 74,600-doc index that buffer alone was 700 MB, beside the 723 MB merged
/// stored JSON the rows borrow from. A column of at least
/// `stream_min_bytes` is now fed to zstd row by row, with no contiguous
/// copy:
///
/// - the plain candidate goes through the same `zstd::stream::Encoder`
///   `zstd::encode_all` uses, so it is the same frame;
/// - the long-effort candidate runs the same parameters (level, LDM,
///   window log) with the column length pledged up front, as the one-shot
///   compressor knows it;
/// - LZ4 has no entropy stage, and on text zstd at level 1 or more beats
///   it by a wide margin, so the LZ4 candidate (which needs the contiguous
///   copy) is tried only when zstd saved less than
///   `1 / LZ4_CANDIDATE_MIN_SAVING_DIVISOR` of the column.
///
/// Peers stream the same way: tantivy's doc store compresses fixed-size
/// blocks as they fill (`tantivy/src/store/writer.rs:65,72`,
/// `send_current_block_to_compressor`), never the whole store at once.
fn encode_json_column_fallback(
    json: &lazy_columns::JsonColumn<'_>,
    level: i32,
    long_effort_level: Option<i32>,
    stream_min_bytes: usize,
) -> (ColCodec, Vec<u8>, bool) {
    let len = json.json_array_len();
    if len < stream_min_bytes {
        return encode_json_fallback(&json.to_json_array(), level, long_effort_level);
    }
    let materialised = || encode_json_fallback(&json.to_json_array(), level, long_effort_level);
    let Some(zstd_payload) = zstd_stream_rows(json, level, None) else {
        return materialised();
    };
    let (zstd_payload, zstd_form) = match long_effort_level {
        Some(long_level) => {
            let long_level = long_effort_level_for_len(len, long_level);
            let size_log = 64 - (len as u64).saturating_sub(1).leading_zeros();
            let window_log = RAW_LONG_WINDOW_LOG_MAX.min(size_log);
            match zstd_stream_rows(json, long_level, Some((window_log, len as u64))) {
                Some(long) if long.len() + 3 < zstd_payload.len() => {
                    let mut payload = Vec::with_capacity(3 + long.len());
                    payload.push(1u8);
                    payload.push(long_level.clamp(0, u8::MAX as i32) as u8);
                    payload.push(window_log as u8);
                    payload.extend_from_slice(&long);
                    (payload, 1u8)
                }
                _ => (zstd_payload, 0u8),
            }
        }
        None => (zstd_payload, 0u8),
    };
    if zstd_payload.len() > len - len / LZ4_CANDIDATE_MIN_SAVING_DIVISOR {
        let lz4_payload = lz4_flex::compress_prepend_size(&json.to_json_array());
        if lz4_payload.len() + 1 < zstd_payload.len() {
            return (ColCodec::Lz4Json, lz4_payload, false);
        }
    }
    (ColCodec::RawJson, zstd_payload, zstd_form != 0)
}

/// zstd over a row-text column's `[row,row,…]` bytes, fed row by row.
/// `long` = `(window_log, pledged length)` for the long-distance-matching
/// form; `None` = the plain stream `zstd::encode_all` writes.
fn zstd_stream_rows(
    json: &lazy_columns::JsonColumn<'_>,
    level: i32,
    long: Option<(u32, u64)>,
) -> Option<Vec<u8>> {
    let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), level).ok()?;
    if let Some((window_log, pledged)) = long {
        encoder.window_log(window_log).ok()?;
        encoder.long_distance_matching(true).ok()?;
        encoder.set_pledged_src_size(Some(pledged)).ok()?;
    }
    json.write_json_array(&mut encoder).ok()?;
    encoder.finish().ok()
}

/// Encode a stored section written as a JSON array of
/// `{"_id", "_seq_no", "_source"}` objects using the v2 columnar format.
///
/// On tiny segments (< `V2_MIN_DOCS` docs) or on any shape that doesn't
/// fit the column assumptions, the function silently falls back to the
/// v1 LZ4 encoder — the caller never has to care which was used.
///
/// Encodes at [`STORED_ZSTD_LEVEL`]; merge calls
/// [`encode_stored_v2_at_level`] instead to honour `compression.level`.
pub fn encode_stored_v2(stored_docs_json: &[u8]) -> Vec<u8> {
    encode_stored_v2_at_level(stored_docs_json, STORED_ZSTD_LEVEL)
}

/// [`encode_stored_v2`] at a caller-chosen zstd effort level.
///
/// Only the merge path passes anything but [`STORED_ZSTD_LEVEL`] — flush is
/// back-pressure-critical and stays pinned (see that constant). The output is
/// the same ZBS2 format at any level: zstd decode does not need to know the
/// level a payload was written at, so segments written before and after an
/// operator changes `compression.level` interleave with no migration and no
/// format flag.
pub fn encode_stored_v2_at_level(stored_docs_json: &[u8], level: i32) -> Vec<u8> {
    encode_stored_v2_at_level_inner(stored_docs_json, level, None)
}

/// Background-merge entry. Encodes exactly like [`encode_stored_v2_at_level`]
/// at the operator's level: **no** long-effort candidate. Background merges
/// are on the back-pressure path — their working set holds RSS at the
/// breaker watermark while they run, so their encode speed is ingest
/// throughput (see [`RAW_LONG_LEVEL`]). Use
/// [`encode_stored_v2_forcemerge_at_level`] for the max-effort encode.
pub fn encode_stored_v2_merge_at_level(stored_docs_json: &[u8], level: i32) -> Vec<u8> {
    encode_stored_v2_at_level_inner(stored_docs_json, level, None)
}

/// Explicit-`_forcemerge` (or operator opt-in) variant: in addition to the
/// operator's level, each JSON fallback column is also compressed at
/// [`RAW_LONG_LEVEL`] (19) with long-distance matching, and the smaller
/// payload is kept (the same measured-chooser rule the `.dv` ZNV2 codec
/// uses). A force-merge is an operator request for the smallest index.
pub fn encode_stored_v2_forcemerge_at_level(stored_docs_json: &[u8], level: i32) -> Vec<u8> {
    encode_stored_v2_at_level_inner(stored_docs_json, level, Some(RAW_LONG_LEVEL))
}

/// Bytes of the merged stored JSON whose `_source` values are arrays or
/// objects (#2917). The columnar encode keeps those as row text and streams
/// large columns into zstd, so they cost far less to encode than scalar
/// fields, which are parsed into `serde_json::Value`s. Merge admission uses
/// the split to charge a `_forcemerge` write. `None` = shape not handled
/// (the caller charges everything as scalar).
pub fn stored_json_row_text_bytes(stored_docs_json: &[u8]) -> Option<u64> {
    lazy_columns::row_text_bytes(stored_docs_json)
}

fn encode_stored_v2_at_level_inner(
    stored_docs_json: &[u8],
    level: i32,
    long_effort_level: Option<i32>,
) -> Vec<u8> {
    // #2917: build array/object columns from the rows' JSON text instead of
    // a parsed `Value` tree. `None` = a shape the lazy reader does not
    // handle; the tree build below then encodes exactly as before.
    if let Some(encoded) = lazy_columns::encode(stored_docs_json, level, long_effort_level) {
        return encoded;
    }
    encode_stored_v2_tree(stored_docs_json, level, long_effort_level)
}

/// The tree build: every document parsed into a `serde_json::Value`. Used
/// for every shape [`lazy_columns::encode`] declines, and by its tests as
/// the reference output.
fn encode_stored_v2_tree(
    stored_docs_json: &[u8],
    level: i32,
    long_effort_level: Option<i32>,
) -> Vec<u8> {
    // Parse the JSON array of documents.  Failure → v1 fallback.
    let mut docs: Vec<serde_json::Value> = match serde_json::from_slice(stored_docs_json) {
        Ok(v) => v,
        Err(_) => return encode_stored_lz4(stored_docs_json),
    };
    if docs.len() < V2_MIN_DOCS {
        return encode_stored_lz4(stored_docs_json);
    }
    // #1122/#2433: drop regenerable semantic_text vectors (see
    // `derived_vectors`). Must match `encode_stored_v2_from_values_inner`.
    {
        use rayon::prelude::*;
        docs.par_iter_mut().for_each(|doc| {
            let stripped = doc.get("_source").and_then(derived_vectors::strip_source);
            if let (Some(stripped), Some(obj)) = (stripped, doc.as_object_mut()) {
                obj.insert("_source".into(), stripped);
            }
        });
    }

    // Flatten each doc into (id, seq_no, source-fields).  Anything non-JSON
    // at the top level degrades to the RAW column codec.  Keys are
    // collected from _source; the top-level _id and _seq_no become
    // synthetic columns `__id` and `__seq_no` (names starting with `__`
    // are reserved).
    let num_docs = docs.len();

    // First pass: discover the union of _source field names preserving
    // insertion order, plus dtype hints.
    let mut col_order: Vec<String> = vec!["__id".into(), "__seq_no".into()];
    let mut col_seen: HashMap<String, usize> = HashMap::new();
    col_seen.insert("__id".into(), 0);
    col_seen.insert("__seq_no".into(), 1);

    for doc in &docs {
        if let Some(src) = doc.get("_source").and_then(|s| s.as_object()) {
            for key in src.keys() {
                if !col_seen.contains_key(key) {
                    col_seen.insert(key.clone(), col_order.len());
                    col_order.push(key.clone());
                }
            }
        }
    }

    // Second pass: materialise each column as Vec<&serde_json::Value>
    // (borrowed out of the parsed docs — no per-field clones).
    // `__id` and `__seq_no` are hydrated from the top-level doc object.
    static NULL: serde_json::Value = serde_json::Value::Null;
    let mut columns: Vec<Vec<&serde_json::Value>> =
        vec![Vec::with_capacity(num_docs); col_order.len()];

    // Present explicit `_source` nulls (issue #415): recorded as
    // `(doc_ord, col_ix)` so decode can distinguish them from absent fields
    // (both encode to a NULL column slot). Must match the set discovered by
    // `encode_stored_v2_from_values_inner` for the same docs — `wrap_stored_v3`
    // sorts, so discovery order is irrelevant to the flush-parity contract.
    let mut present_nulls: Vec<(u32, u32)> = Vec::new();
    for (doc_idx, doc) in docs.iter().enumerate() {
        // __id and __seq_no
        columns[0].push(doc.get("_id").unwrap_or(&NULL));
        columns[1].push(doc.get("_seq_no").unwrap_or(&NULL));

        let src_obj = doc.get("_source").and_then(|s| s.as_object());
        for (cix, cname) in col_order.iter().enumerate().skip(2) {
            let looked = src_obj.and_then(|m| m.get(cname));
            if looked.is_some_and(serde_json::Value::is_null) {
                present_nulls.push((doc_idx as u32, cix as u32));
            }
            columns[cix].push(looked.unwrap_or(&NULL));
        }
    }

    wrap_stored_v3(
        encode_v2_columns(
            num_docs,
            &col_order,
            &columns,
            Some(stored_docs_json),
            level,
            long_effort_level,
        ),
        present_nulls,
    )
}

/// P2.2 — columnar V2 encoder fed directly from already-parsed values.
///
/// `encode_stored_v2` re-parses the (potentially multi-MB) JSON array the
/// flush path just serialised and clones every field into columns — ~10s
/// of background-flush CPU per 1M docs.  When the flush already holds the
/// parsed `_source` trees (the HTTP `_bulk` turbo path), this entry point
/// builds the columns straight from them.
///
/// Contract: `stored_docs_json` MUST be the canonical serialisation of
/// `docs` (`[{"_id":…,"_seq_no":…,"_source":…}, …]`, as built by
/// `IndexStore::finalize_flush_with_publisher`).  It is used for the v1
/// (LZ4) fallback on tiny segments and the final "never make things
/// worse" size comparison, so the output is byte-identical to
/// `encode_stored_v2(stored_docs_json)` — asserted by unit tests here and
/// by the `XERJ_FLUSH_PARITY=1` runtime gate in the flush path.
pub fn encode_stored_v2_from_values(
    stored_docs_json: &[u8],
    docs: &[(&str, u64, &serde_json::Value)],
) -> Vec<u8> {
    encode_stored_v2_from_values_inner(Some(stored_docs_json), docs)
}

/// Flush fast path: encode straight from parsed Values with NO canonical
/// JSON-array serialisation at all.  Skips the v1-LZ4 "never make things
/// worse" size net (the columnar form wins on every real segment above a
/// few thousand docs; serialising a ~10 MB JSON array per flush purely to
/// run that comparison was ~3 s of background CPU per 1M ingested docs).
/// On sub-`V2_MIN_DOCS` inputs the canonical JSON array is built here so
/// the v1 fallback output stays byte-identical to the legacy path.
pub fn encode_stored_v2_from_values_nojson(docs: &[(&str, u64, &serde_json::Value)]) -> Vec<u8> {
    encode_stored_v2_from_values_inner(None, docs)
}

/// Serialise the canonical `[{"_id":…,"_seq_no":…,"_source":…}, …]` array
/// exactly as `IndexStore::finalize_flush_with_publisher` builds it.
fn serialize_canonical_stored_json(docs: &[(&str, u64, &serde_json::Value)]) -> Vec<u8> {
    let mut stored_bytes: Vec<u8> = Vec::with_capacity(docs.len() * 512);
    stored_bytes.push(b'[');
    let mut first = true;
    for (id, seq_no, src) in docs {
        if !first {
            stored_bytes.push(b',');
        }
        first = false;
        stored_bytes.extend_from_slice(br#"{"_id":"#);
        let _ = serde_json::to_writer(&mut stored_bytes, id);
        stored_bytes.extend_from_slice(br#","_seq_no":"#);
        let _ = write!(stored_bytes, "{}", seq_no);
        stored_bytes.extend_from_slice(br#","_source":"#);
        let _ = serde_json::to_writer(&mut stored_bytes, src);
        stored_bytes.push(b'}');
    }
    stored_bytes.push(b']');
    stored_bytes
}

fn encode_stored_v2_from_values_inner(
    stored_docs_json: Option<&[u8]>,
    docs: &[(&str, u64, &serde_json::Value)],
) -> Vec<u8> {
    if docs.len() < V2_MIN_DOCS {
        return match stored_docs_json {
            Some(json) => encode_stored_lz4(json),
            None => encode_stored_lz4(&serialize_canonical_stored_json(docs)),
        };
    }
    let num_docs = docs.len();
    let prof = std::env::var_os("XERJ_PROF").is_some();
    let t_build = std::time::Instant::now();

    // #1122/#2433: drop regenerable semantic_text vectors (see
    // `derived_vectors`); identical to the JSON entry point's pass.
    let stripped: Vec<Option<serde_json::Value>> = {
        use rayon::prelude::*;
        docs.par_iter()
            .map(|(_, _, src)| derived_vectors::strip_source(src))
            .collect()
    };
    let stripped_docs: Vec<(&str, u64, &serde_json::Value)> = docs
        .iter()
        .zip(&stripped)
        .map(|((id, seq, src), stripped)| (*id, *seq, stripped.as_ref().unwrap_or(src)))
        .collect();
    let docs: &[(&str, u64, &serde_json::Value)] = &stripped_docs;

    // Synthetic __id / __seq_no columns need owned Values to borrow from.
    let ids: Vec<serde_json::Value> = docs
        .iter()
        .map(|(id, _, _)| serde_json::Value::String((*id).to_string()))
        .collect();
    let seqs: Vec<serde_json::Value> = docs
        .iter()
        .map(|(_, seq, _)| serde_json::Value::from(*seq))
        .collect();

    let mut col_order: Vec<String> = vec!["__id".into(), "__seq_no".into()];
    let mut col_seen: rustc_hash::FxHashMap<&str, usize> = rustc_hash::FxHashMap::default();
    col_seen.insert("__id", 0);
    col_seen.insert("__seq_no", 1);

    static NULL: serde_json::Value = serde_json::Value::Null;

    // Single pass over the docs: discover columns on first sight
    // (backfilling NULLs for rows already consumed) and route each
    // field value straight to its column.  The previous two-pass build
    // (discover, then `obj.get(cname)` per column per doc) performed
    // ~2× the map lookups — measured at ~115 ms per 31k-doc flush.
    let mut columns: Vec<Vec<&serde_json::Value>> =
        vec![Vec::with_capacity(num_docs), Vec::with_capacity(num_docs)];
    // Present explicit `_source` nulls (issue #415) — see the sibling
    // collection in `encode_stored_v2_at_level`. `wrap_stored_v3` sorts, so
    // this path's per-doc key iteration order need not match that path's.
    let mut present_nulls: Vec<(u32, u32)> = Vec::new();
    for (i, (_, _, src)) in docs.iter().enumerate() {
        columns[0].push(&ids[i]);
        columns[1].push(&seqs[i]);
        if let Some(obj) = src.as_object() {
            for (key, val) in obj {
                let cix = match col_seen.get(key.as_str()) {
                    // A source field literally named `__id` / `__seq_no`
                    // must NOT route into the synthetic columns (the
                    // legacy fill loop skipped them too).
                    Some(&cix) if cix < 2 => continue,
                    Some(&cix) => cix,
                    None => {
                        let cix = col_order.len();
                        // `col_seen` borrows the key from the doc's
                        // source object (outlives this fn's locals);
                        // `col_order` owns an independent clone.
                        col_seen.insert(key.as_str(), cix);
                        col_order.push(key.clone());
                        let mut fresh: Vec<&serde_json::Value> = Vec::with_capacity(num_docs);
                        fresh.resize(i, &NULL); // rows before this doc lack the field
                        columns.push(fresh);
                        cix
                    }
                };
                if val.is_null() {
                    present_nulls.push((i as u32, cix as u32));
                }
                let col = &mut columns[cix];
                // A duplicate key inside one object is impossible
                // (serde Map), so len == i here means every earlier pad
                // is in place — pad any gap, then push this doc's value.
                col.resize(i, &NULL);
                col.push(val);
            }
        }
        // Columns absent from this doc get padded lazily by the resize
        // above on their next occurrence, and by the final pass below.
    }
    for col in columns.iter_mut() {
        col.resize(num_docs, &NULL);
    }

    if prof {
        eprintln!(
            "XERJ_PROF encode-build docs={} build_us={}",
            num_docs,
            t_build.elapsed().as_micros()
        );
    }

    // Flush-only entry point — pinned to the flush level, never the
    // operator's (#318): raising the level here is the ingest regression
    // documented on `STORED_ZSTD_LEVEL`.
    wrap_stored_v3(
        encode_v2_columns(
            num_docs,
            &col_order,
            &columns,
            stored_docs_json,
            STORED_ZSTD_LEVEL,
            None,
        ),
        present_nulls,
    )
}

/// Shared tail of the two V2 entry points: per-column codec selection +
/// payload assembly + the v1-LZ4 "never make things worse" size net.
///
/// `stored_docs_json` is the canonical JSON-array serialisation used for
/// the LZ4 size net; pass `None` to skip the net (used by the flush
/// fast path on large segments where the columnar form always wins and
/// serialising a multi-MB JSON array per flush is measurable CPU).
///
/// `long_effort_level` adds a second, higher-effort zstd candidate (LDM +
/// explicit window) at that level for each JSON fallback column (see
/// [`RAW_LONG_LEVEL`]) — force-merge only.
fn encode_v2_columns(
    num_docs: usize,
    col_order: &[String],
    columns: &[Vec<&serde_json::Value>],
    stored_docs_json: Option<&[u8]>,
    level: i32,
    long_effort_level: Option<i32>,
) -> Vec<u8> {
    encode_v2_columns_with_json(
        num_docs,
        col_order,
        columns,
        &[],
        stored_docs_json,
        level,
        long_effort_level,
    )
}

/// [`encode_v2_columns`] where some columns arrive as canonical JSON text
/// per row instead of parsed values (#2917, see [`lazy_columns`]).
///
/// `json_columns[cix]` is `Some` for such a column, and `columns[cix]` is
/// then an empty placeholder. A JSON column has at least one array or
/// object row (its other rows may be scalars, #2427), so it would take
/// neither the dictionary, cross-dep nor typed-int codec; it goes straight
/// to CONSTANT, COPY_OF or the JSON
/// fallback, whose input is the same `[row,row,…]` bytes `serde_json`
/// writes for the parsed column. `json_columns` may be shorter than
/// `columns` (missing = parsed column).
fn encode_v2_columns_with_json(
    num_docs: usize,
    col_order: &[String],
    columns: &[Vec<&serde_json::Value>],
    json_columns: &[Option<lazy_columns::JsonColumn<'_>>],
    stored_docs_json: Option<&[u8]>,
    level: i32,
    long_effort_level: Option<i32>,
) -> Vec<u8> {
    let json_column = |cix: usize| json_columns.get(cix).and_then(Option::as_ref);
    // THROWAWAY prof (XERJ_PROF): encode-phase breakdown.
    let prof = std::env::var_os("XERJ_PROF").is_some();
    let t_dict = std::time::Instant::now();

    // Build dict-encoded form for each column as a stable side representation.
    // `dict_encode(col)` returns Some((dict_entries, ids)) where ids[i] is the
    // 1-based id (0 reserved for null, we add 1 here).  Returns None when
    // the column has non-scalar values or unique-count exceeds DICT_MAX_CARDINALITY.
    let dict_encoded: Vec<Option<(Vec<serde_json::Value>, Vec<u32>)>> = columns
        .iter()
        .enumerate()
        .map(|(cix, c)| {
            if json_column(cix).is_some() {
                None
            } else {
                dict_encode_column(c)
            }
        })
        .collect();
    let dict_us = t_dict.elapsed().as_micros();
    let t_cross = std::time::Instant::now();

    // For each numeric column, try to find a dict-encoded keyword-like
    // source column that determines it.  First match wins.
    let cross_dep_src: Vec<Option<usize>> = columns
        .iter()
        .enumerate()
        .map(|(cix, col)| {
            if json_column(cix).is_some() {
                return None;
            }
            // Only integer columns may use the lossy i64 cross-dep path;
            // float columns fall through to the lossless dict / raw path so
            // fractional values (e.g. `0.010127`) survive intact.
            if !col_is_all_integer(col) {
                return None;
            }
            // Provable upper bound: with a source of ≤S dict entries, the
            // mode table yields at most one hit-value per source id, so
            // misses ≥ distinct(target) − S and det ≤ 1 − (D − S)/N.
            // If D > N/10 + S the 0.90 determinism gate CANNOT pass for
            // any admissible source — skip the whole O(sources × rows)
            // probe.  This is what stops per-row-unique columns like
            // `__seq_no` from paying a full cross-dep scan every flush.
            let target_distinct = dict_encoded[cix]
                .as_ref()
                .map(|(e, _)| e.len())
                .unwrap_or(DICT_MAX_CARDINALITY + 1);
            if target_distinct > num_docs / 10 + CROSS_DEP_MAX_SRC_CARDINALITY {
                return None;
            }
            best_cross_dep_source(&dict_encoded, cix, col)
        })
        .collect();

    // CYCLE BREAKER (2026-07, S1 root cause): `best_cross_dep_source`
    // admits ANY dict-encodable column as a source — including integer
    // columns that are themselves about to be CrossDep-encoded.  Two
    // mutually-deterministic low-cardinality integer columns (e.g.
    // `a = i%5`, `b = (i%5)*7`) each picked the other as source, writing
    // a dependency CYCLE to disk that `decode_stored_v2` can never
    // resolve ("cross_dep src not resolved") — the whole stored section
    // became undecodable and the merge loss-amplifier destroyed every
    // doc in the segment.  Fix: any column chosen as a CrossDep SOURCE
    // must materialise in decode pass 1, so clear its OWN cross_dep_src
    // (it falls back to DictBitpack — it is dict-encodable and
    // ≤ CROSS_DEP_MAX_SRC_CARDINALITY ≤ DICT_MAX_CARDINALITY by
    // admission, so the compression give-up is negligible).  This
    // structurally rules out cycles AND multi-hop forward chains: every
    // surviving CrossDep target's source is a pass-1 codec.
    let cross_dep_src: Vec<Option<usize>> = {
        let chosen_sources: rustc_hash::FxHashSet<usize> =
            cross_dep_src.iter().flatten().copied().collect();
        cross_dep_src
            .iter()
            .enumerate()
            .map(|(cix, src)| {
                if chosen_sources.contains(&cix) {
                    None
                } else {
                    *src
                }
            })
            .collect()
    };
    let cross_us = t_cross.elapsed().as_micros();
    let t_cols = std::time::Instant::now();

    // COPY_OF candidates (#1038): a later column byte-identical to an
    // earlier one stores a 4-byte reference instead of its own payload —
    // on the size harness `_id` and the `doc_id` `_source` field echo the
    // same strings, costing 2 × 54 KB where one suffices.  Digest first,
    // then FULLY verify the pair before trusting it (a hash collision that
    // slipped through would corrupt decode).  Only columns NOT already
    // claimed as cross-dep sources may become the copy target — a COPY_OF
    // column materialises by reference and must not be anyone's dependency
    // root.
    let column_digests: Vec<u64> = columns
        .iter()
        .enumerate()
        .map(|(cix, c)| match json_column(cix) {
            Some(json) => json.digest(),
            None => column_digest(c),
        })
        .collect();
    let cross_dep_sources: rustc_hash::FxHashSet<usize> =
        cross_dep_src.iter().flatten().copied().collect();
    let mut copy_of_src: Vec<Option<usize>> = vec![None; columns.len()];
    'outer: for dst in 0..columns.len() {
        if cross_dep_sources.contains(&dst) || column_digests[dst] == 0 {
            continue;
        }
        for src in 0..dst {
            if column_digests[src] != column_digests[dst]
                || cross_dep_src[src].is_some()
                || copy_of_src[src].is_some()
            {
                continue;
            }
            let same = match (json_column(src), json_column(dst)) {
                (Some(a), Some(b)) => a == b,
                (None, None) => columns[src] == columns[dst],
                _ => false,
            };
            if same {
                copy_of_src[dst] = Some(src);
                continue 'outer;
            }
        }
    }

    // Pick a codec per column and build its payload.
    // Assemble the V2 payload as the columns are encoded (#2917): each
    // column's payload is appended and freed before the next column is
    // encoded, so the blob never sits beside every column's payload at
    // once. ZBS4 magic only when something in it needs a ZBS2 reader's
    // parser to behave differently; otherwise the bytes are exactly what
    // an older build would have written. The magic is patched in once the
    // last column has been encoded.
    let mut out: Vec<u8> = Vec::with_capacity(4 + 8);
    out.extend_from_slice(STORED_V2_MAGIC);
    out.write_u32::<LittleEndian>(num_docs as u32).unwrap();
    out.write_u32::<LittleEndian>(col_order.len() as u32)
        .unwrap();
    let mut appended_columns = 0usize;
    let mut append_payloads = |out: &mut Vec<u8>, payloads: &mut Vec<(String, u8, Vec<u8>)>| {
        for (name, codec_id, payload) in payloads.drain(..) {
            out.reserve(2 + name.len() + 5 + payload.len());
            out.write_u16::<LittleEndian>(name.len() as u16).unwrap();
            out.extend_from_slice(name.as_bytes());
            out.push(codec_id);
            out.write_u32::<LittleEndian>(payload.len() as u32).unwrap();
            out.extend_from_slice(&payload);
            appended_columns += 1;
        }
    };
    let mut col_payloads: Vec<(String, u8, Vec<u8>)> = Vec::with_capacity(1);
    let mut used_v4_feature = false;
    for (cix, cname) in col_order.iter().enumerate() {
        // Every iteration pushes exactly one payload; append the previous one.
        append_payloads(&mut out, &mut col_payloads);
        let col = &columns[cix];

        // CONSTANT → COPY_OF → CROSS_DEP → DICT_BITPACK (raced against
        // TYPED_INT by measured size) → TYPED_INT vs the JSON fallbacks →
        // LZ4_JSON/RAW_JSON (with the merge-path effort chooser).
        if let Some(json) = json_column(cix) {
            // #2917: an array/object column held as row text. Same codec
            // order as below, minus the codecs no such column can take.
            if let Some(payload) = json.constant() {
                col_payloads.push((cname.clone(), ColCodec::Constant as u8, payload));
                continue;
            }
            if let Some(src_ix) = copy_of_src[cix] {
                let mut payload = Vec::with_capacity(4);
                payload.write_u32::<LittleEndian>(src_ix as u32).unwrap();
                col_payloads.push((cname.clone(), ColCodec::CopyOf as u8, payload));
                used_v4_feature = true;
                continue;
            }
            let (codec, payload, long_form) = encode_json_column_fallback(
                json,
                level,
                long_effort_level,
                JSON_COLUMN_STREAM_MIN_BYTES,
            );
            used_v4_feature |= long_form;
            col_payloads.push((cname.clone(), codec as u8, payload));
            continue;
        }
        if let Some(payload) = try_encode_constant(col) {
            col_payloads.push((cname.clone(), ColCodec::Constant as u8, payload));
            continue;
        }
        if let Some(src_ix) = copy_of_src[cix] {
            let mut payload = Vec::with_capacity(4);
            payload.write_u32::<LittleEndian>(src_ix as u32).unwrap();
            col_payloads.push((cname.clone(), ColCodec::CopyOf as u8, payload));
            used_v4_feature = true;
            continue;
        }
        if let Some(src_ix) = cross_dep_src[cix] {
            let (payload, ok) = encode_cross_dep(col, src_ix, &dict_encoded, level);
            if ok {
                col_payloads.push((cname.clone(), ColCodec::CrossDep as u8, payload));
                continue;
            }
        }
        if let Some((entries, ids)) = &dict_encoded[cix] {
            if entries.len() <= DICT_MAX_CARDINALITY && all_scalar_dict_entries(entries) {
                let dict_payload = encode_dict_bitpack(entries, ids, level);
                // A dict-eligible integer column races TYPED_INT against the
                // dict payload and keeps the smaller (#1038): a few hundred
                // distinct monotone values pay full JSON text for their dict
                // entries but ~1 bit/value as packed lanes — the same
                // measured-chooser rule the `.dv` ZNV2 codec uses.  TYPED_INT
                // materialises in decode pass 1, so a column serving as a
                // CrossDep source may take it freely.
                if let Some(typed) = encode_typed_int(col) {
                    if typed.len() + 8 < dict_payload.len() {
                        col_payloads.push((cname.clone(), ColCodec::TypedInt as u8, typed));
                        used_v4_feature = true;
                        continue;
                    }
                }
                col_payloads.push((cname.clone(), ColCodec::DictBitpack as u8, dict_payload));
                continue;
            }
        }
        // Fallback candidates, computed once and shared with the TYPED_INT
        // size check below: zstd over a JSON-array of the column's values
        // (plus, on the merge path, the long-effort form) vs LZ4 over the
        // same bytes.
        let col_json = serde_json::to_vec(col).unwrap_or_default();
        let zstd_payload =
            zstd::encode_all(Cursor::new(&col_json), level).unwrap_or_else(|_| col_json.clone());
        let (zstd_payload, zstd_form) = if let Some(long_level) = long_effort_level {
            try_long_effort_zstd_at(
                &col_json,
                zstd_payload,
                long_effort_level_for_len(col_json.len(), long_level),
            )
        } else {
            (zstd_payload, 0u8)
        };
        let lz4_payload = lz4_flex::compress_prepend_size(&col_json);

        if let Some(payload) = encode_typed_int(col) {
            // All-integer column: FOR bit-packed blocks beat textual JSON
            // whenever the values do not repeat enough for DICT (monotone
            // ids, counters, timestamps).  The dict path above already had
            // its chance, so a smaller typed payload is a genuine win —
            // verify by size rather than trust, same rule as the .dv ZNV2
            // chooser.
            let best_json_len = zstd_payload.len().min(lz4_payload.len() + 1);
            if payload.len() + 8 < best_json_len {
                col_payloads.push((cname.clone(), ColCodec::TypedInt as u8, payload));
                used_v4_feature = true;
                continue;
            }
        }
        if lz4_payload.len() + 1 < zstd_payload.len() {
            col_payloads.push((cname.clone(), ColCodec::Lz4Json as u8, lz4_payload));
        } else {
            if zstd_form != 0 {
                used_v4_feature = true;
            }
            col_payloads.push((cname.clone(), ColCodec::RawJson as u8, zstd_payload));
        }
    }

    append_payloads(&mut out, &mut col_payloads);
    assert_eq!(
        appended_columns,
        col_order.len(),
        "the stored header's column count must match the columns written"
    );
    if used_v4_feature {
        out[..4].copy_from_slice(STORED_V4_MAGIC);
    }
    out.shrink_to_fit();

    if prof {
        eprintln!(
            "XERJ_PROF encode-cols docs={} cols={} dict_us={} cross_us={} colpay_us={}",
            num_docs,
            col_order.len(),
            dict_us,
            cross_us,
            t_cols.elapsed().as_micros()
        );
    }

    // If v1 LZ4 would have been smaller, use it instead.  This is the
    // "never make things worse" safety net that mirrors cz's per-column
    // best-of-codec picker.  #2917: a large input is first sized chunk by
    // chunk (`v1_lz4_may_be_smaller`), so the whole v1 blob is only built
    // when it could win; on a 723 MB force-merge input it was a ~420 MB
    // allocation beside a 230 MB columnar blob, every time, to be dropped.
    if let Some(json) = stored_docs_json {
        if v1_lz4_may_be_smaller(json, out.len()) {
            let v1 = encode_stored_lz4(json);
            if v1.len() < out.len() {
                return v1;
            }
        }
    }
    out
}

/// Input chunk the v1 "never worse" check sizes LZ4 in (#2917). LZ4's match
/// window is 64 KiB, so a 4 MiB chunk loses at most a few percent of the
/// matches a single block finds, and the check holds one ~4 MiB output
/// buffer instead of a copy of the whole compressed input.
const V1_LZ4_CHECK_CHUNK: usize = 4 * 1024 * 1024;

/// Whether the v1 LZ4 blob of `json` (`encode_stored_lz4`) could be smaller
/// than a `columnar_len`-byte columnar blob (#2917).
///
/// `true` means "build it and compare exactly", as before. `false` only when
/// chunked LZ4 sizes show it cannot win: the summed chunk sizes, less a
/// generous allowance for the matches chunking loses (128 KiB per chunk,
/// twice the LZ4 window, plus 1/16 of the total), still reach
/// `columnar_len`. Inputs of one chunk or less always compare exactly, so
/// flush-sized sections keep the old check byte for byte. Stops as soon as
/// the running sum settles it.
fn v1_lz4_may_be_smaller(json: &[u8], columnar_len: usize) -> bool {
    if json.len() <= V1_LZ4_CHECK_CHUNK {
        return true;
    }
    const PER_CHUNK_SLACK: u64 = 128 * 1024;
    let chunks = json.len().div_ceil(V1_LZ4_CHECK_CHUNK) as u64;
    let fixed_slack = chunks.saturating_mul(PER_CHUNK_SLACK);
    let target = columnar_len as u64;
    let mut buf = vec![0u8; lz4_flex::block::get_maximum_output_size(V1_LZ4_CHECK_CHUNK)];
    // 8 = the v1 header (`encode_stored_lz4`).
    let mut sized: u64 = 8;
    for chunk in json.chunks(V1_LZ4_CHECK_CHUNK) {
        let Ok(written) = lz4_flex::block::compress_into(chunk, &mut buf) else {
            return true;
        };
        sized = sized.saturating_add(written as u64);
        let lower_bound = (sized - sized / 16).saturating_sub(fixed_slack);
        if lower_bound >= target {
            return false;
        }
    }
    true
}

/// Wrap a freshly-encoded ZBS2 blob with a sparse present-null sidecar
/// (issue #415), producing a ZBS3 blob. Returns `zbs2` **unchanged** when
/// there are no present explicit nulls, or when the blob is not ZBS2 — the
/// LZ4/v1 fallback (`encode_v2_columns`'s "never make things worse" net)
/// stores `_source` verbatim and therefore never drops nulls. This keeps
/// every null-free segment byte-identical ZBS2 (flush-parity contract).
///
/// Layout: `[b"ZBS3"][u32 count][ (u32 doc_ord, u32 col_ix) × count ][ ZBS2 blob ]`.
/// `present_nulls` is sorted here so the two V2 encoders — which discover
/// nulls in different orders — emit byte-identical bytes.
fn wrap_stored_v3(zbs2: Vec<u8>, mut present_nulls: Vec<(u32, u32)>) -> Vec<u8> {
    if present_nulls.is_empty() || !is_columnar_stored_magic(&zbs2) {
        return zbs2;
    }
    present_nulls.sort_unstable();
    let mut out = Vec::with_capacity(zbs2.len() + 8 + present_nulls.len() * 8);
    out.extend_from_slice(STORED_V3_MAGIC);
    out.extend_from_slice(&(present_nulls.len() as u32).to_le_bytes());
    for (doc, col) in &present_nulls {
        out.extend_from_slice(&doc.to_le_bytes());
        out.extend_from_slice(&col.to_le_bytes());
    }
    out.extend_from_slice(&zbs2);
    out
}

/// Parse a ZBS3 wrapper into its `(present_nulls, inner_zbs2_blob)`. The
/// caller must have verified `bytes[..4] == STORED_V3_MAGIC`. The returned
/// inner slice still carries its own `ZBS2` magic.
fn split_stored_v3(bytes: &[u8]) -> Result<StoredV3Parts<'_>> {
    let count = bytes
        .get(4..8)
        .ok_or_else(|| StorageError::Other(anyhow::anyhow!("v3 present-null count truncated")))
        .map(|b| u32::from_le_bytes(b.try_into().unwrap()) as usize)?;
    let entries_start = 8usize;
    let entries_len = count
        .checked_mul(8)
        .ok_or_else(|| StorageError::Other(anyhow::anyhow!("v3 present-null count overflow")))?;
    let inner_start = entries_start
        .checked_add(entries_len)
        .ok_or_else(|| StorageError::Other(anyhow::anyhow!("v3 present-null section overflow")))?;
    let entries = bytes
        .get(entries_start..inner_start)
        .ok_or_else(|| StorageError::Other(anyhow::anyhow!("v3 present-null section truncated")))?;
    let mut present_nulls = Vec::with_capacity(count);
    // `entries` is exactly `count * 8` bytes, so `as_chunks::<8>()` yields
    // `count` chunks with an empty remainder (clippy 1.98 `chunks_exact_to_as_chunks`).
    for pair in entries.as_chunks::<8>().0 {
        let doc = u32::from_le_bytes(pair[0..4].try_into().unwrap());
        let col = u32::from_le_bytes(pair[4..8].try_into().unwrap());
        present_nulls.push((doc, col));
    }
    let inner = bytes
        .get(inner_start..)
        .ok_or_else(|| StorageError::Other(anyhow::anyhow!("v3 inner blob missing")))?;
    if !is_columnar_stored_magic(inner) {
        return Err(StorageError::Other(anyhow::anyhow!(
            "v3 inner blob is not ZBS2"
        )));
    }
    Ok((present_nulls, inner))
}

/// Decode a stored section written by any supported codec version.
///
/// Returns the canonical JSON-array payload that every upstream caller
/// expects (`[{"_id", "_seq_no", "_source": {...}}, ...]`).
pub fn decode_stored(bytes: &[u8]) -> Result<Vec<u8>> {
    decode_stored_inner(bytes, true)
}

/// [`decode_stored`] without rebuilding derived `semantic_text` vectors
/// (#1122/#2433): stripped rows keep their marker and stay vector-less.
/// For a rewrite that re-encodes the documents (merge), so a stripped row
/// is not regenerated only to be verified and dropped again. Never hand
/// this output to a reader.
pub fn decode_stored_preserving_derived(bytes: &[u8]) -> Result<Vec<u8>> {
    decode_stored_inner(bytes, false)
}

/// Decode for a merge that re-encodes the documents (#1122/#2433).
///
/// By default stripped rows stay stripped ([`decode_stored_preserving_derived`]).
/// With `XERJ_STORE_SEMANTIC_VECTORS` set the rows are rehydrated instead, so
/// the merged segment stores full vectors: that is how `force_merge` restores
/// vectors written before the opt-out was turned on.
pub fn decode_stored_for_rewrite(bytes: &[u8]) -> Result<Vec<u8>> {
    decode_stored_inner(bytes, derived_vectors::store_vectors_opt_out())
}

/// Whether a stored section holds rows whose derived `semantic_text`
/// vectors were stripped (#1122/#2433). `force_merge` under
/// `XERJ_STORE_SEMANTIC_VECTORS` rewrites such a segment even when the
/// index is already at its target segment count.
pub fn stored_has_derived_rows(bytes: &[u8]) -> Result<bool> {
    Ok(derived_vectors::contains_marker(
        &decode_stored_preserving_derived(bytes)?,
    ))
}

fn decode_stored_inner(bytes: &[u8], rehydrate: bool) -> Result<Vec<u8>> {
    if bytes.len() >= 4 && &bytes[..4] == STORED_V3_MAGIC {
        let (present_nulls, inner) = split_stored_v3(bytes)?;
        return decode_stored_v2_filtered(&inner[4..], &present_nulls, None, rehydrate);
    }
    if is_columnar_stored_magic(bytes) {
        return decode_stored_v2_filtered(&bytes[4..], &[], None, rehydrate);
    }
    let raw = if bytes.len() >= 4 && &bytes[..4] == STORED_LZ4_MAGIC {
        lz4_flex::decompress_size_prepended(&bytes[4..])
            .map_err(|e| StorageError::Other(anyhow::anyhow!("LZ4 decompress failed: {e}")))?
    } else {
        bytes.to_vec()
    };
    // A merge can write marker-bearing rows through the LZ4 fallback.
    if rehydrate {
        derived_vectors::rehydrate_canonical(raw)
    } else {
        Ok(raw)
    }
}

/// Column-projected decode over any supported stored payload (#950).
///
/// Same dispatch as `decode_stored` (V3-wrapped or bare V2), but decodes
/// ONLY the requested columns instead of materialising the whole segment.
/// The engine's id-position map needs one string per row; running the full
/// decoder for it cost a transient `serde_json::Value` universe per segment
/// (~10-20x the JSON text).  Legacy LZ4/raw sections return `NotV2` so the
/// caller can fall back to the compatibility decoder.
pub fn decode_stored_projection(
    bytes: &[u8],
    requested: &[&str],
) -> Result<StoredV2ProjectionResult> {
    if bytes.len() >= 4 && &bytes[..4] == STORED_V3_MAGIC {
        let (_present_nulls, inner) = split_stored_v3(bytes)?;
        return decode_stored_v2_projection(inner, requested);
    }
    decode_stored_v2_projection(bytes, requested)
}

/// Conservative retained-size bound for the canonical stored bytes plus the
/// `(start, end)` row-offset table used by the engine's `StoredSlices`.
///
/// This reads only framing metadata. It never decompresses a column or
/// materialises a `serde_json::Value`, so publish-time cache admission can
/// fail closed *before* paying the full ZBS2 expansion. `Ok(None)` means a
/// zstd frame omitted its content-size field and therefore has no trustworthy
/// finite bound in the current format.
pub fn stored_slices_retained_upper_bound(bytes: &[u8], expected_docs: u64) -> Result<Option<u64>> {
    const STORED_SLICES_STRUCT_OVERHEAD: u64 = 64;
    const OFFSET_BYTES: u64 = 8;

    let expected_offsets = expected_docs
        .checked_mul(OFFSET_BYTES)
        .and_then(|size| size.checked_add(STORED_SLICES_STRUCT_OVERHEAD))
        .ok_or_else(|| StorageError::Other(anyhow::anyhow!("stored retained bound overflow")))?;

    // ZBS3 (#538): a present-null sidecar wrapping an unchanged ZBS2 blob.
    // Route it through the columnar estimator on the inner ZBS2 blob rather than
    // the compressed-bytes fallback below (which would badly UNDER-estimate the
    // re-inflated JSON). The inner ZBS2 bound already over-counts every row's
    // key name (`rows × (name+2)`) and a >=4-byte value per row, so the sparse
    // `"<name>":null` cells that ZBS3 decode re-inserts are already within it.
    if bytes.len() >= 4 && &bytes[..4] == STORED_V3_MAGIC {
        let (_present_nulls, inner) = split_stored_v3(bytes)?;
        return stored_slices_retained_upper_bound(inner, expected_docs);
    }

    let (decoded_bound, offsets_bound) = if bytes.len() >= 4 && &bytes[..4] == STORED_LZ4_MAGIC {
        let payload = bytes
            .get(4..8)
            .ok_or_else(|| StorageError::Other(anyhow::anyhow!("LZ4 stored size truncated")))?;
        let decoded = u32::from_le_bytes(payload.try_into().unwrap()) as u64;
        let offsets = decoded
            .checked_mul(OFFSET_BYTES)
            .and_then(|size| size.checked_add(STORED_SLICES_STRUCT_OVERHEAD))
            .ok_or_else(|| {
                StorageError::Other(anyhow::anyhow!("LZ4 stored offset bound overflow"))
            })?;
        (decoded, offsets)
    } else if is_columnar_stored_magic(bytes) {
        let directory = parse_v2_directory(&bytes[4..])?;
        if directory.num_docs as u64 != expected_docs {
            return Err(StorageError::Other(anyhow::anyhow!(
                "v2 num_docs {} != expected {expected_docs}",
                directory.num_docs
            )));
        }
        let rows = expected_docs;
        // Canonical wrapper punctuation, `_id`, `_seq_no`, `_source`, commas,
        // colons and braces fit well below 64 bytes per row. This deliberately
        // over-counts empty/null fields.
        let mut bound = rows
            .checked_mul(64)
            .and_then(|size| size.checked_add(2))
            .ok_or_else(|| {
                StorageError::Other(anyhow::anyhow!("v2 decoded-size bound overflow"))
            })?;
        // Per-column value bounds in directory order, so COPY_OF can reuse its
        // source's bound (the writer only references earlier columns; anything
        // else fails closed instead of under-counting).
        let mut column_value_bounds: Vec<u64> = Vec::with_capacity(directory.columns.len());
        for column in &directory.columns {
            let value_bound = match column.codec {
                ColCodec::RawJson => {
                    let frame = decode_raw_payload(column.payload)?;
                    let Some(size) = zstd_frame_content_size(frame, "raw json")? else {
                        return Ok(None);
                    };
                    size
                }
                ColCodec::Lz4Json => lz4_uncompressed_size(column.payload, "lz4 json")?,
                ColCodec::Constant => {
                    (column.payload.len() as u64)
                        .checked_mul(rows)
                        .ok_or_else(|| {
                            StorageError::Other(anyhow::anyhow!(
                                "constant decoded-size bound overflow"
                            ))
                        })?
                }
                ColCodec::DictBitpack => {
                    let Some(dictionary_bytes) =
                        dict_json_content_size(column.payload, directory.num_docs)?
                    else {
                        return Ok(None);
                    };
                    // Every row is either null (4 bytes) or one dictionary
                    // entry. No entry can be longer than the complete
                    // dictionary JSON payload.
                    dictionary_bytes.max(4).checked_mul(rows).ok_or_else(|| {
                        StorageError::Other(anyhow::anyhow!("dict decoded-size bound overflow"))
                    })?
                }
                // CROSS_DEP materialises only JSON i64 or null cells. The
                // longest i64 decimal representation is 20 bytes.
                ColCodec::CrossDep => rows.checked_mul(20).ok_or_else(|| {
                    StorageError::Other(anyhow::anyhow!("cross-dep decoded-size bound overflow"))
                })?,
                // TYPED_INT materialises the same i64-or-null cells.
                ColCodec::TypedInt => rows.checked_mul(20).ok_or_else(|| {
                    StorageError::Other(anyhow::anyhow!("typed-int decoded-size bound overflow"))
                })?,
                // COPY_OF materialises exactly its source column's values, so
                // its bound IS the source's — already computed above (the
                // writer only references earlier pass-1 columns).  A
                // self/forward reference is not encoder-producible; the
                // estimator fails closed on one rather than under-count.
                ColCodec::CopyOf => {
                    let src_ix = copy_of_source_index(column.payload)?;
                    *column_value_bounds.get(src_ix).ok_or_else(|| {
                        StorageError::Other(anyhow::anyhow!(
                            "copy_of estimator requires an earlier source column"
                        ))
                    })?
                }
            };
            column_value_bounds.push(value_bound);
            bound = bound.checked_add(value_bound).ok_or_else(|| {
                StorageError::Other(anyhow::anyhow!("v2 decoded-size bound overflow"))
            })?;
            if column.name != "__id" && column.name != "__seq_no" {
                let encoded_name_len = serde_json::to_vec(column.name)
                    .map_err(|error| {
                        StorageError::Other(anyhow::anyhow!(
                            "v2 column-name size estimate: {error}"
                        ))
                    })?
                    .len() as u64;
                let key_overhead = rows
                    .checked_mul(encoded_name_len.saturating_add(2))
                    .ok_or_else(|| {
                        StorageError::Other(anyhow::anyhow!("v2 key-size bound overflow"))
                    })?;
                bound = bound.checked_add(key_overhead).ok_or_else(|| {
                    StorageError::Other(anyhow::anyhow!("v2 decoded-size bound overflow"))
                })?;
            }
        }
        (bound, expected_offsets)
    } else {
        let decoded = bytes.len() as u64;
        let offsets = decoded
            .checked_mul(OFFSET_BYTES)
            .and_then(|size| size.checked_add(STORED_SLICES_STRUCT_OVERHEAD))
            .ok_or_else(|| {
                StorageError::Other(anyhow::anyhow!("plain stored offset bound overflow"))
            })?;
        (decoded, offsets)
    };
    decoded_bound
        .checked_add(offsets_bound)
        .map(Some)
        .ok_or_else(|| StorageError::Other(anyhow::anyhow!("stored retained bound overflow")))
}

fn zstd_frame_content_size(payload: &[u8], context: &str) -> Result<Option<u64>> {
    let frame_size = zstd::zstd_safe::find_frame_compressed_size(payload).map_err(|_| {
        StorageError::Other(anyhow::anyhow!("{context} zstd frame header is invalid"))
    })?;
    if frame_size != payload.len() {
        return Err(StorageError::Other(anyhow::anyhow!(
            "{context} contains concatenated/trailing zstd data"
        )));
    }
    zstd::zstd_safe::get_frame_content_size(payload)
        .map_err(|_| StorageError::Other(anyhow::anyhow!("{context} zstd frame header is invalid")))
}

/// Largest output `zstd_decode_presized` reserves up front from a frame
/// header. A header is untrusted input; above this the decode falls back to
/// growing the buffer as data actually arrives.
const ZSTD_PRESIZE_CAP: u64 = 1 << 30;

/// Decode a zstd column payload into a buffer sized from the frame header
/// (#2422). `zstd::decode_all` has no size hint, so a 50 MB embedding column
/// grew its buffer by repeated reallocation and copying (13.75% of a cold
/// search's CPU was `rallocx`). Payloads that are not exactly one frame with
/// a declared size, or that declare more than `ZSTD_PRESIZE_CAP`, keep the
/// `decode_all` path, as does any frame the one-shot decode rejects, so the
/// output and the errors are those of `decode_all`.
fn zstd_decode_presized(frame: &[u8]) -> std::io::Result<Vec<u8>> {
    let single_frame =
        zstd::zstd_safe::find_frame_compressed_size(frame).is_ok_and(|size| size == frame.len());
    let declared = zstd::zstd_safe::get_frame_content_size(frame)
        .ok()
        .flatten();
    if let (true, Some(size)) = (single_frame, declared) {
        if size <= ZSTD_PRESIZE_CAP {
            let mut out = Vec::new();
            if out.try_reserve_exact(size as usize).is_ok() {
                let decoded = zstd::bulk::Decompressor::new().and_then(|mut decompressor| {
                    decompressor.decompress_to_buffer(frame, &mut out)
                });
                if decoded.is_ok() && out.len() as u64 == size {
                    return Ok(out);
                }
            }
        }
    }
    zstd::decode_all(frame)
}

fn decode_zstd_exact(payload: &[u8], expected: usize, context: &str) -> Result<Vec<u8>> {
    if zstd_frame_content_size(payload, context)?.is_some_and(|size| size != expected as u64) {
        return Err(StorageError::Other(anyhow::anyhow!(
            "{context} content size does not match expected length"
        )));
    }
    let decoder = zstd::stream::read::Decoder::new(payload)
        .map_err(|error| StorageError::Other(anyhow::anyhow!("{context}: {error}")))?;
    let mut bounded = decoder.take(expected as u64 + 1);
    let mut decoded = Vec::with_capacity(expected);
    bounded
        .read_to_end(&mut decoded)
        .map_err(|error| StorageError::Other(anyhow::anyhow!("{context}: {error}")))?;
    if decoded.len() != expected {
        return Err(StorageError::Other(anyhow::anyhow!(
            "{context} decoded length {} != expected {expected}",
            decoded.len()
        )));
    }
    Ok(decoded)
}

fn lz4_uncompressed_size(payload: &[u8], context: &str) -> Result<u64> {
    let size = payload
        .get(..4)
        .ok_or_else(|| StorageError::Other(anyhow::anyhow!("{context} size is truncated")))?;
    Ok(u32::from_le_bytes(size.try_into().unwrap()) as u64)
}

fn dict_json_content_size(payload: &[u8], num_docs: usize) -> Result<Option<u64>> {
    let mut cursor = Cursor::new(payload);
    let _dict_count = cursor
        .read_u32::<LittleEndian>()
        .map_err(|error| StorageError::Other(anyhow::anyhow!("dict_count: {error}")))?;
    let bit_width = cursor
        .read_u8()
        .map_err(|error| StorageError::Other(anyhow::anyhow!("bit_width: {error}")))?;
    if !(1..=32).contains(&bit_width) {
        return Err(StorageError::Other(anyhow::anyhow!(
            "dict invalid bit_width {bit_width}"
        )));
    }
    let dict_len = cursor
        .read_u32::<LittleEndian>()
        .map_err(|error| StorageError::Other(anyhow::anyhow!("dict_zstd_len: {error}")))?
        as usize;
    let dict_start = cursor.position() as usize;
    let dict_end = dict_start
        .checked_add(dict_len)
        .filter(|end| *end <= payload.len())
        .ok_or_else(|| StorageError::Other(anyhow::anyhow!("dict payload truncated")))?;
    let content_size = zstd_frame_content_size(&payload[dict_start..dict_end], "dict json")?;
    cursor.set_position(dict_end as u64);
    let ids_len = cursor
        .read_u32::<LittleEndian>()
        .map_err(|error| StorageError::Other(anyhow::anyhow!("ids_len: {error}")))?
        as usize;
    if ids_len != num_docs {
        return Err(StorageError::Other(anyhow::anyhow!(
            "dict ids_len {ids_len} != num_docs {num_docs}"
        )));
    }
    let packed_len = cursor
        .read_u32::<LittleEndian>()
        .map_err(|error| StorageError::Other(anyhow::anyhow!("packed_zstd_len: {error}")))?
        as usize;
    let packed_start = cursor.position() as usize;
    let packed_end = packed_start
        .checked_add(packed_len)
        .filter(|end| *end == payload.len())
        .ok_or_else(|| {
            StorageError::Other(anyhow::anyhow!("dict packed payload truncated/trailing"))
        })?;
    let packed_size = zstd_frame_content_size(&payload[packed_start..packed_end], "dict ids")?;
    let expected_packed_size = num_docs
        .checked_mul(bit_width as usize)
        .ok_or_else(|| StorageError::Other(anyhow::anyhow!("dict packed-size overflow")))?
        .div_ceil(8) as u64;
    if packed_size.is_some_and(|size| size != expected_packed_size) {
        return Err(StorageError::Other(anyhow::anyhow!(
            "dict packed content size does not match ids_len"
        )));
    }
    if packed_size.is_none() {
        return Ok(None);
    }
    Ok(content_size)
}

/// Values decoded from a requested subset of a ZBS2 stored section.
///
/// Column names use their on-disk names: `_id` and `_seq_no` are `__id` and
/// `__seq_no`; source fields retain their original top-level names.
#[derive(Debug, PartialEq)]
pub struct StoredV2Projection {
    pub num_docs: usize,
    pub columns: HashMap<String, Vec<serde_json::Value>>,
}

/// Result of attempting a selective V2 decode.
#[derive(Debug, PartialEq)]
pub enum StoredV2ProjectionResult {
    /// The section is a valid legacy/non-V2 shape. Callers may use the full
    /// compatibility decoder.
    NotV2,
    /// The requested columns were decoded. Requested names absent from the
    /// segment are absent from `columns`.
    Projected(StoredV2Projection),
}

struct V2ColumnRef<'a> {
    name: &'a str,
    codec: ColCodec,
    payload: &'a [u8],
}

struct V2Directory<'a> {
    num_docs: usize,
    columns: Vec<V2ColumnRef<'a>>,
}

/// Typed columns needed by an exact kNN scan.
pub type StoredVectorRows = Vec<Option<Vec<f32>>>;
pub type StoredVectorChunkRows = Vec<Option<Vec<Vec<f32>>>>;

#[derive(Debug, PartialEq)]
pub struct StoredV2KnnProjection {
    pub num_docs: usize,
    /// Invalid or missing identity cells are represented as `None`; the
    /// engine's version/tombstone rules decide whether to skip those rows.
    pub ids: Vec<Option<String>>,
    pub seq_nos: Vec<Option<u64>>,
    pub vectors: StoredVectorRows,
    /// `None` means the optional chunks role was not requested or its named
    /// column is absent. It is not a corruption signal.
    pub vector_chunks: Option<StoredVectorChunkRows>,
}

/// Result of attempting the typed kNN projection.
#[derive(Debug, PartialEq)]
pub enum StoredV2KnnProjectionResult {
    /// Legacy LZ4 or headerless JSON. The caller must use the compatibility
    /// decoder.
    NotV2,
    /// A valid V2 section does not contain the requested vector column.
    MissingVectorColumn,
    /// The requested column exists but is not a finite numeric vector shape.
    /// Callers may preserve compatibility by using the generic decoder.
    UnsupportedVectorShape,
    Projected(StoredV2KnnProjection),
}

/// Parse and validate the complete ZBS2 directory without decoding payloads.
///
/// Keeping framing validation separate from payload decoding allows callers
/// to skip large unrelated columns while retaining the full decoder's
/// truncation, UTF-8 and codec-id checks.
fn parse_v2_directory(body: &[u8]) -> Result<V2Directory<'_>> {
    let mut cur = Cursor::new(body);
    let num_docs = cur
        .read_u32::<LittleEndian>()
        .map_err(|e| StorageError::Other(anyhow::anyhow!("v2 num_docs: {e}")))?
        as usize;
    let num_cols = cur
        .read_u32::<LittleEndian>()
        .map_err(|e| StorageError::Other(anyhow::anyhow!("v2 num_cols: {e}")))?
        as usize;
    const MIN_COLUMN_FRAMING_BYTES: usize =
        std::mem::size_of::<u16>() + std::mem::size_of::<u8>() + std::mem::size_of::<u32>();
    let remaining = body.len().saturating_sub(cur.position() as usize);
    if num_cols > remaining / MIN_COLUMN_FRAMING_BYTES {
        return Err(StorageError::Other(anyhow::anyhow!(
            "v2 num_cols {num_cols} exceeds the remaining directory framing"
        )));
    }
    let mut columns = Vec::new();
    columns.try_reserve_exact(num_cols).map_err(|error| {
        StorageError::Other(anyhow::anyhow!(
            "v2 cannot reserve directory for {num_cols} columns: {error}"
        ))
    })?;
    let mut seen = std::collections::HashSet::new();
    seen.try_reserve(num_cols).map_err(|error| {
        StorageError::Other(anyhow::anyhow!(
            "v2 cannot reserve duplicate-name set for {num_cols} columns: {error}"
        ))
    })?;
    for _ in 0..num_cols {
        let name_len = cur
            .read_u16::<LittleEndian>()
            .map_err(|e| StorageError::Other(anyhow::anyhow!("v2 name_len: {e}")))?
            as usize;
        let name_start = cur.position() as usize;
        let name_end = name_start
            .checked_add(name_len)
            .filter(|end| *end <= body.len())
            .ok_or_else(|| StorageError::Other(anyhow::anyhow!("v2 truncated name")))?;
        let name = std::str::from_utf8(&body[name_start..name_end])
            .map_err(|e| StorageError::Other(anyhow::anyhow!("v2 bad name utf8: {e}")))?;
        if !seen.insert(name) {
            return Err(StorageError::Other(anyhow::anyhow!(
                "v2 duplicate column name: {name}"
            )));
        }
        cur.set_position(name_end as u64);
        let codec_id = cur
            .read_u8()
            .map_err(|e| StorageError::Other(anyhow::anyhow!("v2 codec_id: {e}")))?;
        let codec = ColCodec::from_u8(codec_id)
            .ok_or_else(|| StorageError::Other(anyhow::anyhow!("v2 unknown codec {codec_id}")))?;
        let payload_len = cur
            .read_u32::<LittleEndian>()
            .map_err(|e| StorageError::Other(anyhow::anyhow!("v2 payload_len: {e}")))?
            as usize;
        let payload_start = cur.position() as usize;
        let payload_end = payload_start
            .checked_add(payload_len)
            .filter(|end| *end <= body.len())
            .ok_or_else(|| StorageError::Other(anyhow::anyhow!("v2 truncated payload")))?;
        columns.push(V2ColumnRef {
            name,
            codec,
            payload: &body[payload_start..payload_end],
        });
        cur.set_position(payload_end as u64);
    }
    if cur.position() as usize != body.len() {
        return Err(StorageError::Other(anyhow::anyhow!(
            "v2 trailing bytes after column payloads"
        )));
    }
    Ok(V2Directory { num_docs, columns })
}

/// The `_source` column names of a columnar stored section (ZBS2, ZBS3 or
/// ZBS4), in directory order, without decoding any payload; `None` for a
/// legacy section. The identity columns `__id` and `__seq_no` are not
/// `_source` fields and are left out. A caller that wants every field but a
/// few can turn this into the include list
/// [`decode_stored_v2_rows_projected`] takes.
pub fn stored_v2_source_column_names(bytes: &[u8]) -> Result<Option<Vec<String>>> {
    let bytes = if bytes.len() >= 4 && &bytes[..4] == STORED_V3_MAGIC {
        split_stored_v3(bytes)?.1
    } else {
        bytes
    };
    if !is_columnar_stored_magic(bytes) {
        return Ok(None);
    }
    let directory = parse_v2_directory(&bytes[4..])?;
    let mut names: Vec<String> = directory
        .columns
        .iter()
        .filter(|column| column.name != "__id" && column.name != "__seq_no")
        .map(|column| column.name.to_string())
        .collect();
    // #1122/#2433: derived semantic vectors may be stripped from every row
    // and so have no column; they are still `_source` fields a projection
    // can ask for (the row decoders rebuild them).
    let targets: Vec<String> = names
        .iter()
        .filter_map(|name| derived_vectors::metadata_target(name))
        .map(str::to_string)
        .collect();
    for target in targets {
        for name in [derived_vectors::chunks_name(&target), target] {
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    Ok(Some(names))
}

/// Decode only named columns from a V2 stored section.
///
/// This API does not change `decode_stored` or any engine behavior. It is the
/// storage primitive for consumers that can operate on selected columns
/// without reconstructing every `_source` object.
pub fn decode_stored_v2_projection(
    bytes: &[u8],
    requested: &[&str],
) -> Result<StoredV2ProjectionResult> {
    if !is_columnar_stored_magic(bytes) {
        return Ok(StoredV2ProjectionResult::NotV2);
    }
    let directory = parse_v2_directory(&bytes[4..])?;
    let requested: std::collections::HashSet<&str> = requested.iter().copied().collect();
    let mut decoded = vec![None; directory.columns.len()];
    let mut visiting = vec![false; directory.columns.len()];
    let mut columns = HashMap::with_capacity(requested.len());
    for index in 0..directory.columns.len() {
        let column = &directory.columns[index];
        if requested.contains(column.name) {
            let values =
                decode_projected_column(index, &directory, &mut decoded, &mut visiting, 0)?.clone();
            columns.insert(column.name.to_string(), values);
        }
    }
    Ok(StoredV2ProjectionResult::Projected(StoredV2Projection {
        num_docs: directory.num_docs,
        columns,
    }))
}

fn decode_cross_dep_body(payload: &[u8], num_docs: usize) -> Result<Vec<u8>> {
    if payload.is_empty() {
        return Err(StorageError::Other(anyhow::anyhow!("cross_dep empty")));
    }
    // A source dictionary cannot contain more entries than source rows.
    // Each mode costs 8 bytes and each row contributes at most one
    // (u32-delta, i64-zigzag) exception of at most 15 bytes.
    let max_body = num_docs
        .checked_mul(23)
        .and_then(|row_bytes| 12usize.checked_add(row_bytes))
        .ok_or_else(|| StorageError::Other(anyhow::anyhow!("cross_dep size overflow")))?;
    let body = if payload[0] == 1 {
        if zstd_frame_content_size(&payload[1..], "cross_dep")?
            .is_some_and(|size| size > max_body as u64)
        {
            return Err(StorageError::Other(anyhow::anyhow!(
                "cross_dep frame exceeds maximum decoded size"
            )));
        }
        let decoder = zstd::stream::read::Decoder::new(&payload[1..])
            .map_err(|e| StorageError::Other(anyhow::anyhow!("cross_dep zstd decode: {e}")))?;
        let mut bounded = decoder.take(max_body as u64 + 1);
        let mut body = Vec::new();
        bounded
            .read_to_end(&mut body)
            .map_err(|e| StorageError::Other(anyhow::anyhow!("cross_dep zstd decode: {e}")))?;
        if body.len() > max_body {
            return Err(StorageError::Other(anyhow::anyhow!(
                "cross_dep decoded body exceeds limit"
            )));
        }
        body
    } else if payload[0] == 0 {
        if payload.len() - 1 > max_body {
            return Err(StorageError::Other(anyhow::anyhow!(
                "cross_dep raw body exceeds limit"
            )));
        }
        payload[1..].to_vec()
    } else {
        Err(StorageError::Other(anyhow::anyhow!(
            "cross_dep invalid compression flag {}",
            payload[0]
        )))?
    };
    Ok(body)
}

/// Read a COPY_OF payload's referenced column index.
fn copy_of_source_index(payload: &[u8]) -> Result<usize> {
    Cursor::new(payload)
        .read_u32::<LittleEndian>()
        .map(|value| value as usize)
        .map_err(|e| StorageError::Other(anyhow::anyhow!("copy_of src_ix: {e}")))
}

fn cross_dep_source_index(payload: &[u8], num_docs: usize) -> Result<usize> {
    let body = decode_cross_dep_body(payload, num_docs)?;
    Cursor::new(body)
        .read_u32::<LittleEndian>()
        .map(|value| value as usize)
        .map_err(|e| StorageError::Other(anyhow::anyhow!("cross_dep src_ix: {e}")))
}

fn decode_projected_column<'a>(
    index: usize,
    directory: &'a V2Directory<'a>,
    decoded: &'a mut [Option<Vec<serde_json::Value>>],
    visiting: &mut [bool],
    depth: usize,
) -> Result<&'a Vec<serde_json::Value>> {
    const MAX_CROSS_DEP_DEPTH: usize = 256;
    if depth > MAX_CROSS_DEP_DEPTH {
        return Err(StorageError::Other(anyhow::anyhow!(
            "cross_dep dependency depth exceeds {MAX_CROSS_DEP_DEPTH}"
        )));
    }
    if decoded.get(index).and_then(Option::as_ref).is_some() {
        return Ok(decoded[index].as_ref().unwrap());
    }
    if index >= directory.columns.len() || index >= visiting.len() {
        return Err(StorageError::Other(anyhow::anyhow!(
            "cross_dep source index {index} out of range"
        )));
    }
    if visiting[index] {
        return Err(StorageError::Other(anyhow::anyhow!(
            "cross_dep dependency cycle at column {index}"
        )));
    }
    visiting[index] = true;
    let column = &directory.columns[index];
    let values = match column.codec {
        ColCodec::RawJson => decode_raw_json(column.payload)?,
        ColCodec::Lz4Json => decode_lz4_json(column.payload)?,
        ColCodec::Constant => decode_constant(column.payload, directory.num_docs)?,
        ColCodec::DictBitpack => decode_dict_bitpack(column.payload, directory.num_docs)?,
        ColCodec::TypedInt => decode_typed_int(column.payload, directory.num_docs)?,
        // COPY_OF references an earlier column; the recursion (guarded by
        // `visiting`/`depth` exactly like CrossDep's) materialises it and
        // the clone IS this column's value vector.
        ColCodec::CopyOf => {
            let src_ix = copy_of_source_index(column.payload)?;
            decode_projected_column(src_ix, directory, decoded, visiting, depth + 1)?.clone()
        }
        ColCodec::CrossDep => {
            let source_index = cross_dep_source_index(column.payload, directory.num_docs)?;
            let source =
                decode_projected_column(source_index, directory, decoded, visiting, depth + 1)?
                    .clone();
            let mut dependencies = vec![Vec::new(); directory.columns.len()];
            dependencies[source_index] = source;
            decode_cross_dep(
                column.payload,
                directory.num_docs,
                &dependencies,
                &HashMap::new(),
            )?
            .ok_or_else(|| {
                StorageError::Other(anyhow::anyhow!(
                    "cross_dep source column {source_index} was not resolved"
                ))
            })?
        }
    };
    visiting[index] = false;
    if values.len() != directory.num_docs {
        return Err(StorageError::Other(anyhow::anyhow!(
            "v2 column {} row count {} != header {}",
            column.name,
            values.len(),
            directory.num_docs
        )));
    }
    decoded[index] = Some(values);
    Ok(decoded[index].as_ref().unwrap())
}

struct TypedVectorRowsVisitor<'a> {
    expected_rows: usize,
    column_index: usize,
    checkpoint: &'a mut dyn FnMut(StoredDecodeCheckpoint) -> std::ops::ControlFlow<()>,
    cancelled: &'a std::cell::Cell<bool>,
}

impl<'de> serde::de::Visitor<'de> for TypedVectorRowsVisitor<'_> {
    type Value = Option<StoredVectorRows>;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a vector column JSON array")
    }

    fn visit_seq<A>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error>
    where
        A: serde::de::SeqAccess<'de>,
    {
        let mut out = Vec::new();
        out.try_reserve_exact(self.expected_rows)
            .map_err(serde::de::Error::custom)?;
        let mut supported = true;
        for row in 0..self.expected_rows {
            let Some(value) = seq.next_element::<serde_json::Value>()? else {
                return Err(serde::de::Error::custom("vector column ended early"));
            };
            // Null is a supported absence. A packed `xerj:f32:` string is the
            // retained embedding form (#1940); a number array is the form
            // segments wrote before that. Anything else cannot be scored as
            // a vector and drops the whole column to the stored-document scan.
            let typed = if value.is_null() {
                None
            } else {
                match xerj_common::packed_f32::json_to_f32_vector(&value) {
                    Some(values) => Some(values),
                    None => {
                        supported = false;
                        None
                    }
                }
            };
            out.push(typed);
            if checkpoint_decoded_row(row, self.column_index, self.checkpoint, self.cancelled) {
                return Err(serde::de::Error::custom("stored decode cancelled"));
            }
        }
        if seq.next_element::<serde::de::IgnoredAny>()?.is_some() {
            return Err(serde::de::Error::custom("vector column has extra rows"));
        }
        Ok(supported.then_some(out))
    }
}

fn checkpoint_decoded_row(
    zero_based_row: usize,
    column_index: usize,
    checkpoint: &mut dyn FnMut(StoredDecodeCheckpoint) -> std::ops::ControlFlow<()>,
    cancelled: &std::cell::Cell<bool>,
) -> bool {
    let processed = zero_based_row + 1;
    if processed.is_multiple_of(STORED_DECODE_CHECK_INTERVAL)
        && checkpoint(StoredDecodeCheckpoint {
            phase: StoredDecodePhase::Rows,
            column_index,
            rows_processed: processed,
        })
        .is_break()
    {
        cancelled.set(true);
        return true;
    }
    false
}

fn repeat_constant_rows_controlled<T: Clone>(
    row: T,
    num_docs: usize,
    column_index: usize,
    checkpoint: &mut dyn FnMut(StoredDecodeCheckpoint) -> std::ops::ControlFlow<()>,
) -> Result<std::result::Result<Vec<T>, ()>> {
    let mut out = Vec::new();
    out.try_reserve_exact(num_docs).map_err(|error| {
        StorageError::Other(anyhow::anyhow!(
            "cannot reserve {num_docs} constant stored rows: {error}"
        ))
    })?;
    for zero_based_row in 0..num_docs {
        out.push(row.clone());
        let processed = zero_based_row + 1;
        if processed.is_multiple_of(STORED_DECODE_CHECK_INTERVAL)
            && checkpoint(StoredDecodeCheckpoint {
                phase: StoredDecodePhase::Rows,
                column_index,
                rows_processed: processed,
            })
            .is_break()
        {
            return Ok(Err(()));
        }
    }
    Ok(Ok(out))
}

fn decode_typed_vector_rows_controlled(
    column: &V2ColumnRef<'_>,
    num_docs: usize,
    column_index: usize,
    checkpoint: &mut dyn FnMut(StoredDecodeCheckpoint) -> std::ops::ControlFlow<()>,
) -> Result<std::result::Result<Option<StoredVectorRows>, ()>> {
    if column.codec == ColCodec::Constant {
        let row = match serde_json::from_slice::<serde_json::Value>(column.payload)
            .map_err(|error| StorageError::Other(anyhow::anyhow!("constant decode: {error}")))?
        {
            serde_json::Value::Null => None,
            other => match xerj_common::packed_f32::json_to_f32_vector(&other) {
                Some(values) => Some(values),
                None => return Ok(Ok(None)),
            },
        };
        return repeat_constant_rows_controlled(row, num_docs, column_index, checkpoint)
            .map(|result| result.map(Some));
    }
    match column.codec {
        ColCodec::RawJson => {
            let frame = decode_raw_payload(column.payload)?;
            let decoder = zstd::stream::read::Decoder::new(frame).map_err(|error| {
                StorageError::Other(anyhow::anyhow!("raw zstd decode: {error}"))
            })?;
            parse_typed_vector_reader(decoder, num_docs, column_index, checkpoint)
        }
        ColCodec::Lz4Json => {
            let raw = lz4_flex::decompress_size_prepended(column.payload)
                .map_err(|error| StorageError::Other(anyhow::anyhow!("lz4 decode: {error}")))?;
            parse_typed_vector_reader(raw.as_slice(), num_docs, column_index, checkpoint)
        }
        // The writer dictionary-encodes a vector column whose packed values
        // repeat (identical sections, re-indexed copies). Refusing it sent
        // every such segment to the whole-section stored decode: on a
        // passage-chunked autoindex segment, gigabytes of parsed documents
        // to read one vector per row.
        ColCodec::DictBitpack => dict_typed_rows_controlled(
            column.payload,
            num_docs,
            column_index,
            checkpoint,
            xerj_common::packed_f32::json_to_f32_vector,
        ),
        _ => Ok(Ok(None)),
    }
}

fn parse_typed_vector_reader<R: std::io::Read>(
    reader: R,
    num_docs: usize,
    column_index: usize,
    checkpoint: &mut dyn FnMut(StoredDecodeCheckpoint) -> std::ops::ControlFlow<()>,
) -> Result<std::result::Result<Option<StoredVectorRows>, ()>> {
    use serde::de::Deserializer as _;
    let cancelled = std::cell::Cell::new(false);
    let mut deserializer = serde_json::Deserializer::from_reader(buffered_json_stream(reader));
    let value = match deserializer.deserialize_seq(TypedVectorRowsVisitor {
        expected_rows: num_docs,
        column_index,
        checkpoint,
        cancelled: &cancelled,
    }) {
        Ok(value) => value,
        Err(_) if cancelled.get() => return Ok(Err(())),
        Err(error) => {
            return Err(StorageError::Other(anyhow::anyhow!(
                "vector json decode: {error}"
            )));
        }
    };
    if value.is_some() {
        deserializer
            .end()
            .map_err(|error| StorageError::Other(anyhow::anyhow!("vector json decode: {error}")))?;
    }
    Ok(Ok(value))
}

fn decode_typed_vector_chunk_rows_controlled(
    column: &V2ColumnRef<'_>,
    num_docs: usize,
    column_index: usize,
    checkpoint: &mut dyn FnMut(StoredDecodeCheckpoint) -> std::ops::ControlFlow<()>,
) -> Result<std::result::Result<Option<StoredVectorChunkRows>, ()>> {
    if column.codec == ColCodec::Constant {
        let row = match serde_json::from_slice::<serde_json::Value>(column.payload)
            .map_err(|error| StorageError::Other(anyhow::anyhow!("constant decode: {error}")))?
        {
            serde_json::Value::Null => None,
            serde_json::Value::Array(chunks) => {
                let mut typed = Vec::new();
                typed.try_reserve_exact(chunks.len()).map_err(|error| {
                    StorageError::Other(anyhow::anyhow!(
                        "cannot reserve {} constant vector chunks: {error}",
                        chunks.len()
                    ))
                })?;
                for chunk in chunks {
                    let Some(vector) = xerj_common::packed_f32::json_to_f32_vector(&chunk) else {
                        return Ok(Ok(None));
                    };
                    typed.push(vector);
                }
                Some(typed)
            }
            _ => return Ok(Ok(None)),
        };
        return repeat_constant_rows_controlled(row, num_docs, column_index, checkpoint)
            .map(|result| result.map(Some));
    }
    match column.codec {
        ColCodec::RawJson => {
            let frame = decode_raw_payload(column.payload)?;
            let decoder = zstd::stream::read::Decoder::new(frame).map_err(|error| {
                StorageError::Other(anyhow::anyhow!("raw zstd decode: {error}"))
            })?;
            parse_typed_chunk_reader(decoder, num_docs, column_index, checkpoint)
        }
        ColCodec::Lz4Json => {
            let raw = lz4_flex::decompress_size_prepended(column.payload)
                .map_err(|error| StorageError::Other(anyhow::anyhow!("lz4 decode: {error}")))?;
            parse_typed_chunk_reader(raw.as_slice(), num_docs, column_index, checkpoint)
        }
        ColCodec::DictBitpack => dict_typed_rows_controlled(
            column.payload,
            num_docs,
            column_index,
            checkpoint,
            json_to_f32_chunks,
        ),
        _ => Ok(Ok(None)),
    }
}

fn parse_typed_chunk_reader<R: std::io::Read>(
    reader: R,
    num_docs: usize,
    column_index: usize,
    checkpoint: &mut dyn FnMut(StoredDecodeCheckpoint) -> std::ops::ControlFlow<()>,
) -> Result<std::result::Result<Option<StoredVectorChunkRows>, ()>> {
    use serde::de::Deserializer as _;
    struct Visitor<'a> {
        rows: usize,
        column: usize,
        checkpoint: &'a mut dyn FnMut(StoredDecodeCheckpoint) -> std::ops::ControlFlow<()>,
        cancelled: &'a std::cell::Cell<bool>,
    }
    impl<'de> serde::de::Visitor<'de> for Visitor<'_> {
        type Value = Option<StoredVectorChunkRows>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a vector chunks column JSON array")
        }
        fn visit_seq<A>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error>
        where
            A: serde::de::SeqAccess<'de>,
        {
            let mut out = Vec::new();
            out.try_reserve_exact(self.rows)
                .map_err(serde::de::Error::custom)?;
            let mut supported = true;
            for row in 0..self.rows {
                let Some(value) = seq.next_element::<serde_json::Value>()? else {
                    return Err(serde::de::Error::custom("vector chunks ended early"));
                };
                let typed = match value {
                    serde_json::Value::Null => None,
                    serde_json::Value::Array(chunks) => {
                        let mut result = Vec::with_capacity(chunks.len());
                        for chunk in chunks {
                            let Some(vector) = xerj_common::packed_f32::json_to_f32_vector(&chunk)
                            else {
                                supported = false;
                                continue;
                            };
                            result.push(vector);
                        }
                        Some(result)
                    }
                    _ => {
                        supported = false;
                        None
                    }
                };
                out.push(typed);
                let processed = row + 1;
                if processed.is_multiple_of(STORED_DECODE_CHECK_INTERVAL)
                    && (self.checkpoint)(StoredDecodeCheckpoint {
                        phase: StoredDecodePhase::Rows,
                        column_index: self.column,
                        rows_processed: processed,
                    })
                    .is_break()
                {
                    self.cancelled.set(true);
                    return Err(serde::de::Error::custom("stored decode cancelled"));
                }
            }
            if seq.next_element::<serde::de::IgnoredAny>()?.is_some() {
                return Err(serde::de::Error::custom("vector chunks has extra rows"));
            }
            Ok(supported.then_some(out))
        }
    }
    let cancelled = std::cell::Cell::new(false);
    let mut deserializer = serde_json::Deserializer::from_reader(buffered_json_stream(reader));
    let value = match deserializer.deserialize_seq(Visitor {
        rows: num_docs,
        column: column_index,
        checkpoint,
        cancelled: &cancelled,
    }) {
        Ok(value) => value,
        Err(_) if cancelled.get() => return Ok(Err(())),
        Err(error) => {
            return Err(StorageError::Other(anyhow::anyhow!(
                "vector chunks json decode: {error}"
            )));
        }
    };
    if value.is_some() {
        deserializer.end().map_err(|error| {
            StorageError::Other(anyhow::anyhow!("vector chunks json decode: {error}"))
        })?;
    }
    Ok(Ok(value))
}

/// Decode the identity and vector columns needed by exact kNN without
/// reconstructing complete source documents.
pub fn decode_stored_v2_knn_projection(
    bytes: &[u8],
    vector_field: &str,
    vector_chunks_field: Option<&str>,
) -> Result<StoredV2KnnProjectionResult> {
    match decode_stored_v2_knn_projection_controlled(
        bytes,
        vector_field,
        vector_chunks_field,
        |_| std::ops::ControlFlow::Continue(()),
    )? {
        StoredDecodeRun::Complete(result) => Ok(result),
        StoredDecodeRun::Cancelled => unreachable!("non-cancelling compatibility wrapper"),
    }
}

pub fn decode_stored_v2_knn_projection_controlled<F>(
    bytes: &[u8],
    vector_field: &str,
    vector_chunks_field: Option<&str>,
    mut checkpoint: F,
) -> Result<StoredDecodeRun<StoredV2KnnProjectionResult>>
where
    F: FnMut(StoredDecodeCheckpoint) -> std::ops::ControlFlow<()>,
{
    if !is_columnar_stored_magic(bytes) {
        return Ok(StoredDecodeRun::Complete(
            StoredV2KnnProjectionResult::NotV2,
        ));
    }
    if matches!(vector_field, "__id" | "__seq_no")
        || vector_chunks_field
            .is_some_and(|field| matches!(field, "__id" | "__seq_no") || field == vector_field)
    {
        return Ok(StoredDecodeRun::Complete(
            StoredV2KnnProjectionResult::UnsupportedVectorShape,
        ));
    }
    let directory = parse_v2_directory(&bytes[4..])?;
    // #1122/#2433: stripped rows rebuild their vectors from the text.
    let metadata_column = format!("{}{vector_field}", derived_vectors::PASSAGE_METADATA_PREFIX);
    let has_metadata = directory
        .columns
        .iter()
        .any(|column| column.name == metadata_column);
    let Some(vector_column) = directory
        .columns
        .iter()
        .find(|column| column.name == vector_field)
    else {
        if !has_metadata {
            return Ok(StoredDecodeRun::Complete(
                StoredV2KnnProjectionResult::MissingVectorColumn,
            ));
        }
        if decode_cancelled(&mut checkpoint, StoredDecodePhase::BeforeColumn, 0, 0) {
            return Ok(StoredDecodeRun::Cancelled);
        }
        let mut vectors: StoredVectorRows = vec![None; directory.num_docs];
        let mut vector_chunks: Option<StoredVectorChunkRows> = None;
        if !fill_derived_knn_rows(
            bytes,
            &metadata_column,
            vector_chunks_field.is_some(),
            &mut vectors,
            &mut vector_chunks,
        )? {
            return Ok(StoredDecodeRun::Complete(
                StoredV2KnnProjectionResult::UnsupportedVectorShape,
            ));
        }
        return knn_projection_with_identity(bytes, vectors, vector_chunks, &mut checkpoint);
    };
    let vector_index = directory
        .columns
        .iter()
        .position(|column| std::ptr::eq(column, vector_column))
        .unwrap();
    if decode_cancelled(
        &mut checkpoint,
        StoredDecodePhase::BeforeColumn,
        vector_index,
        0,
    ) {
        return Ok(StoredDecodeRun::Cancelled);
    }
    let Some(vectors) = (match decode_typed_vector_rows_controlled(
        vector_column,
        directory.num_docs,
        vector_index,
        &mut checkpoint,
    )? {
        Ok(value) => value,
        Err(()) => return Ok(StoredDecodeRun::Cancelled),
    }) else {
        return Ok(StoredDecodeRun::Complete(
            StoredV2KnnProjectionResult::UnsupportedVectorShape,
        ));
    };
    if decode_cancelled(
        &mut checkpoint,
        StoredDecodePhase::AfterColumn,
        vector_index,
        directory.num_docs,
    ) {
        return Ok(StoredDecodeRun::Cancelled);
    }
    let vector_chunks = match vector_chunks_field {
        Some(field) => match directory.columns.iter().find(|column| column.name == field) {
            Some(column) => {
                let index = directory
                    .columns
                    .iter()
                    .position(|candidate| std::ptr::eq(candidate, column))
                    .unwrap();
                if decode_cancelled(&mut checkpoint, StoredDecodePhase::BeforeColumn, index, 0) {
                    return Ok(StoredDecodeRun::Cancelled);
                }
                let Some(chunks) = (match decode_typed_vector_chunk_rows_controlled(
                    column,
                    directory.num_docs,
                    index,
                    &mut checkpoint,
                )? {
                    Ok(value) => value,
                    Err(()) => return Ok(StoredDecodeRun::Cancelled),
                }) else {
                    return Ok(StoredDecodeRun::Complete(
                        StoredV2KnnProjectionResult::UnsupportedVectorShape,
                    ));
                };
                if decode_cancelled(
                    &mut checkpoint,
                    StoredDecodePhase::AfterColumn,
                    index,
                    directory.num_docs,
                ) {
                    return Ok(StoredDecodeRun::Cancelled);
                }
                Some(chunks)
            }
            None => None,
        },
        None => None,
    };
    let mut vectors = vectors;
    let mut vector_chunks = vector_chunks;
    if has_metadata
        && vectors.iter().any(Option::is_none)
        && !fill_derived_knn_rows(
            bytes,
            &metadata_column,
            vector_chunks_field.is_some(),
            &mut vectors,
            &mut vector_chunks,
        )?
    {
        return Ok(StoredDecodeRun::Complete(
            StoredV2KnnProjectionResult::UnsupportedVectorShape,
        ));
    }
    knn_projection_with_identity(bytes, vectors, vector_chunks, &mut checkpoint)
}

/// Rebuild the typed vectors of every stripped row (`vectors[row] == None`
/// with a lexical marker in its passage metadata) from its text.
/// `Ok(false)` when the rows cannot be read selectively.
fn fill_derived_knn_rows(
    bytes: &[u8],
    metadata_column: &str,
    want_chunks: bool,
    vectors: &mut StoredVectorRows,
    vector_chunks: &mut Option<StoredVectorChunkRows>,
) -> Result<bool> {
    let ordinals: Vec<usize> = (0..vectors.len())
        .filter(|&row| vectors[row].is_none())
        .collect();
    if ordinals.is_empty() {
        return Ok(true);
    }
    let StoredV2RowHydrationResult::Hydrated {
        rows: meta_rows, ..
    } = decode_stored_v2_rows_projected(bytes, &ordinals, &[metadata_column])?
    else {
        return Ok(false);
    };
    let mut fields: Vec<String> = Vec::new();
    for row in &meta_rows {
        if let Some(field) = row
            .source
            .get(metadata_column)
            .filter(|meta| derived_vectors::is_stripped(meta))
            .and_then(derived_vectors::metadata_field)
        {
            if !fields.iter().any(|known| known == field) {
                fields.push(field.to_string());
            }
        }
    }
    if fields.is_empty() {
        return Ok(true);
    }
    let field_refs: Vec<&str> = fields.iter().map(String::as_str).collect();
    let StoredV2RowHydrationResult::Hydrated {
        rows: text_rows, ..
    } = decode_stored_v2_rows_projected(bytes, &ordinals, &field_refs)?
    else {
        return Ok(false);
    };
    let texts: HashMap<usize, serde_json::Map<String, serde_json::Value>> = text_rows
        .into_iter()
        .map(|row| (row.ordinal, row.source))
        .collect();
    let rebuilt: Vec<(usize, Option<derived_vectors::LexicalSemanticVectors>)> = {
        use rayon::prelude::*;
        meta_rows
            .par_iter()
            .map(|row| {
                let rebuilt = row.source.get(metadata_column).and_then(|meta| {
                    let text = derived_vectors::metadata_field(meta)
                        .and_then(|field| texts.get(&row.ordinal)?.get(field))
                        .and_then(serde_json::Value::as_str);
                    derived_vectors::regenerate(meta, text)
                });
                (row.ordinal, rebuilt)
            })
            .collect()
    };
    for (ordinal, rebuilt) in rebuilt {
        let Some((pooled, chunks)) = rebuilt else {
            continue;
        };
        vectors[ordinal] = Some(pooled);
        if let (true, Some(chunks)) = (want_chunks, chunks) {
            vector_chunks.get_or_insert_with(|| vec![None; vectors.len()])[ordinal] = Some(chunks);
        }
    }
    Ok(true)
}

fn knn_projection_with_identity(
    bytes: &[u8],
    vectors: StoredVectorRows,
    vector_chunks: Option<StoredVectorChunkRows>,
    checkpoint: &mut dyn FnMut(StoredDecodeCheckpoint) -> std::ops::ControlFlow<()>,
) -> Result<StoredDecodeRun<StoredV2KnnProjectionResult>> {
    let (identity_num_docs, id_values, seq_values) =
        match row_hydration::decode_v2_identity_columns_controlled(bytes, checkpoint)? {
            StoredDecodeRun::Complete(Some(values)) => values,
            StoredDecodeRun::Complete(None) => {
                return Ok(StoredDecodeRun::Complete(
                    StoredV2KnnProjectionResult::UnsupportedVectorShape,
                ));
            }
            StoredDecodeRun::Cancelled => return Ok(StoredDecodeRun::Cancelled),
        };
    let ids = id_values
        .into_iter()
        .map(|value| value.as_str().map(ToOwned::to_owned))
        .collect();
    let seq_nos = seq_values.into_iter().map(|value| value.as_u64()).collect();
    Ok(StoredDecodeRun::Complete(
        StoredV2KnnProjectionResult::Projected(StoredV2KnnProjection {
            num_docs: identity_num_docs,
            ids,
            seq_nos,
            vectors,
            vector_chunks,
        }),
    ))
}

/// Decode a stored section like [`decode_stored`], but emit only the
/// `_source` columns `keep` accepts (`_id` and `_seq_no` are always
/// emitted). Same canonical `[{"_id","_seq_no","_source":{…}}, …]` framing,
/// with the dropped fields absent from every `_source` — byte-identical to
/// running `decode_stored` and deleting those keys.
///
/// A column that is not kept is not decompressed at all, unless a kept
/// `COPY_OF` / `CROSS_DEP` column is derived from it, in which case it is
/// decoded as a dependency and still left out of the output.
///
/// #2427: a brute stored scan decoded EVERY column of a cold segment to
/// evaluate a lexical query, and on a semantic_text corpus the generated
/// embedding companions (`*_vector`, `*_vector_chunks`, passage metadata)
/// are ~85% of the decoded bytes and of the transient peak (a 20k-doc
/// segment: 342 MB decoded, ~720 MB peak, ~600 MB of it vectors).
///
/// `Ok(None)` for a legacy (non-columnar) section; the caller falls back to
/// [`decode_stored`].
pub fn decode_stored_keeping(bytes: &[u8], keep: &dyn Fn(&str) -> bool) -> Result<Option<Vec<u8>>> {
    if bytes.len() >= 4 && &bytes[..4] == STORED_V3_MAGIC {
        let (present_nulls, inner) = split_stored_v3(bytes)?;
        return decode_stored_v2_filtered(&inner[4..], &present_nulls, Some(keep), true).map(Some);
    }
    if is_columnar_stored_magic(bytes) {
        return decode_stored_v2_filtered(&bytes[4..], &[], Some(keep), true).map(Some);
    }
    Ok(None)
}

fn decode_stored_v2_filtered(
    body: &[u8],
    present_nulls: &[(u32, u32)],
    keep: Option<&dyn Fn(&str) -> bool>,
    rehydrate: bool,
) -> Result<Vec<u8>> {
    // Positions that were a *present* explicit `_source` null (issue #415).
    // Empty for plain ZBS2 segments; populated by `split_stored_v3` for ZBS3.
    let present_null_set: std::collections::HashSet<(u32, u32)> =
        present_nulls.iter().copied().collect();
    let mut cur = Cursor::new(body);
    let num_docs = cur
        .read_u32::<LittleEndian>()
        .map_err(|e| StorageError::Other(anyhow::anyhow!("v2 num_docs: {e}")))?
        as usize;
    let num_cols = cur
        .read_u32::<LittleEndian>()
        .map_err(|e| StorageError::Other(anyhow::anyhow!("v2 num_cols: {e}")))?
        as usize;

    // First pass: walk the column directory, then decode each column into
    // Vec<Value>.  Store the name alongside so we can re-assemble the docs.
    let mut entries: Vec<(String, ColCodec, &[u8])> = Vec::with_capacity(num_cols.min(4096));
    for _ in 0..num_cols {
        let name_len = cur
            .read_u16::<LittleEndian>()
            .map_err(|e| StorageError::Other(anyhow::anyhow!("v2 name_len: {e}")))?
            as usize;
        let pos = cur.position() as usize;
        if body.len() < pos + name_len {
            return Err(StorageError::Other(anyhow::anyhow!("v2 truncated name")));
        }
        let name = std::str::from_utf8(&body[pos..pos + name_len])
            .map_err(|e| StorageError::Other(anyhow::anyhow!("v2 bad name utf8: {e}")))?
            .to_string();
        cur.set_position((pos + name_len) as u64);

        let codec_id = cur
            .read_u8()
            .map_err(|e| StorageError::Other(anyhow::anyhow!("v2 codec_id: {e}")))?;
        let codec = ColCodec::from_u8(codec_id)
            .ok_or_else(|| StorageError::Other(anyhow::anyhow!("v2 unknown codec {}", codec_id)))?;
        let payload_len = cur
            .read_u32::<LittleEndian>()
            .map_err(|e| StorageError::Other(anyhow::anyhow!("v2 payload_len: {e}")))?
            as usize;
        let pos = cur.position() as usize;
        if body.len() < pos + payload_len {
            return Err(StorageError::Other(anyhow::anyhow!("v2 truncated payload")));
        }
        let payload = &body[pos..pos + payload_len];
        cur.set_position((pos + payload_len) as u64);
        entries.push((name, codec, payload));
    }

    // #2422: the columns are independent zstd/JSON streams, so decode them
    // in parallel. One embedding column (`*_vector_chunks`) is ~30% of a
    // 100 MB autoindex section's decode; serially every other column queued
    // behind it on the first (cold) search of a segment. Errors surface in
    // column order, as the serial loop reported them.
    // #2427: which columns are emitted, and which must be decoded (the
    // emitted ones plus whatever a kept COPY_OF / CROSS_DEP derives from).
    // #1122/#2433: rows whose derived semantic vectors were stripped get
    // them rebuilt from the text. A reader that keeps those vectors needs
    // every column decoded (the text and metadata they derive from); the
    // `allowed` set then trims the rebuilt row back to what `keep` asked.
    let has_metadata = rehydrate
        && entries
            .iter()
            .any(|(name, _, _)| derived_vectors::metadata_target(name).is_some());
    let wants_derived = has_metadata
        && keep.is_none_or(|keep| {
            derived_vectors::keep_wants_derived(entries.iter().map(|(n, _, _)| n.as_str()), keep)
        });
    let allowed: Option<std::collections::HashSet<String>> = match keep {
        Some(keep) if wants_derived => {
            let mut names: std::collections::HashSet<String> = entries
                .iter()
                .map(|(name, _, _)| name.clone())
                .filter(|name| keep(name))
                .collect();
            for target in entries
                .iter()
                .filter_map(|(name, _, _)| derived_vectors::metadata_target(name))
            {
                for name in [target.to_string(), derived_vectors::chunks_name(target)] {
                    if keep(&name) {
                        names.insert(name);
                    }
                }
            }
            Some(names)
        }
        _ => None,
    };
    let keep = if wants_derived { None } else { keep };
    let emit: Vec<bool> = entries
        .iter()
        .map(|(name, _, _)| {
            keep.is_none_or(|keep| name == "__id" || name == "__seq_no" || keep(name))
        })
        .collect();
    let mut needed = emit.clone();
    if keep.is_some() {
        loop {
            let mut grew = false;
            for ix in 0..entries.len() {
                if !needed[ix] {
                    continue;
                }
                let (_, codec, payload) = &entries[ix];
                let source = match codec {
                    ColCodec::CopyOf => Some(copy_of_source_index(payload)?),
                    ColCodec::CrossDep => Some(cross_dep_source_index(payload, num_docs)?),
                    _ => None,
                };
                if let Some(source) = source {
                    if source < needed.len() && !needed[source] {
                        needed[source] = true;
                        grew = true;
                    }
                }
            }
            if !grew {
                break;
            }
        }
    }
    // #2917: without derived-vector rehydration, a JSON column is written
    // back out row by row exactly as it was stored, so it is split into row
    // slices of its decompressed text instead of being parsed into one
    // `Value` per row (a 1024-d vector row is 1024 `Value`s).
    let rows_as_text = !wants_derived && !force_value_decode();
    let decoded: Vec<Result<DecodedColumn>> = {
        use rayon::prelude::*;
        entries
            .par_iter()
            .zip(needed.par_iter())
            .map(|((_, codec, payload), needed)| {
                if !*needed {
                    return Ok(DecodedColumn::Values(Vec::new()));
                }
                let payload = *payload;
                Ok(DecodedColumn::Values(match codec {
                    ColCodec::RawJson if rows_as_text => {
                        return Ok(DecodedColumn::Text(std::sync::Arc::new(
                            JsonRows::from_text(decode_raw_json_text(payload)?)?,
                        )))
                    }
                    ColCodec::Lz4Json if rows_as_text => {
                        return Ok(DecodedColumn::Text(std::sync::Arc::new(
                            JsonRows::from_text(decode_lz4_json_text(payload)?)?,
                        )))
                    }
                    ColCodec::RawJson => decode_raw_json(payload)?,
                    ColCodec::Lz4Json => decode_lz4_json(payload)?,
                    ColCodec::Constant => decode_constant(payload, num_docs)?,
                    ColCodec::DictBitpack => decode_dict_bitpack(payload, num_docs)?,
                    ColCodec::TypedInt => decode_typed_int(payload, num_docs)?,
                    // CROSS_DEP and COPY_OF both require their source column
                    // to be materialised first.  We emit a placeholder here
                    // and revisit both in the deferred fixpoint below —
                    // COPY_OF is written with an earlier pass-1 source by
                    // construction, but decode treats a crafted segment's
                    // references the same way instead of trusting that.
                    ColCodec::CopyOf | ColCodec::CrossDep => {
                        let (key, value) = match codec {
                            ColCodec::CopyOf => (
                                "__deferred_copy_of__",
                                serde_json::Value::Number(
                                    (copy_of_source_index(payload)? as u64).into(),
                                ),
                            ),
                            _ => (
                                "__deferred_cross_dep__",
                                serde_json::Value::Array(
                                    payload
                                        .iter()
                                        .map(|b| serde_json::Value::Number((*b).into()))
                                        .collect(),
                                ),
                            ),
                        };
                        let mut m = serde_json::Map::new();
                        m.insert(key.into(), value);
                        vec![serde_json::Value::Object(m)]
                    }
                }))
            })
            .collect()
    };
    let mut col_names: Vec<String> = Vec::with_capacity(entries.len());
    let mut col_data: Vec<Vec<serde_json::Value>> = Vec::with_capacity(entries.len());
    // `Some` for a column kept as row text; its `col_data` slot is empty.
    let mut col_text: Vec<Option<std::sync::Arc<JsonRows>>> = Vec::with_capacity(entries.len());
    let mut cross_dep_sources: Vec<usize> = Vec::new();
    for (((name, codec, payload), values), needed) in
        entries.into_iter().zip(decoded).zip(needed.iter().copied())
    {
        col_names.push(name);
        match values? {
            DecodedColumn::Values(values) => {
                col_data.push(values);
                col_text.push(None);
            }
            DecodedColumn::Text(rows) => {
                col_data.push(Vec::new());
                col_text.push(Some(rows));
            }
        }
        if needed && codec == ColCodec::CrossDep {
            cross_dep_sources.push(cross_dep_source_index(payload, num_docs)?);
        }
    }
    // A CROSS_DEP source is a dictionary column by construction; a crafted
    // segment naming a text column gets that column parsed, as before.
    for source in cross_dep_sources {
        if let Some(rows) = col_text.get_mut(source).and_then(Option::take) {
            col_data[source] = rows.to_values()?;
        }
    }

    // Second pass: resolve deferred CROSS_DEP columns now that the pass-1
    // source columns are materialised.
    //
    // FIXPOINT (2026-07, S1 decode hardening): the old resolver was a
    // SINGLE sweep in column-index order — a CrossDep column whose source
    // was a LATER CrossDep column (forward reference) failed with
    // "cross_dep src not resolved" and the entire stored section became
    // undecodable, which the merge path then amplified into wholesale doc
    // loss.  Now we sweep repeatedly, resolving every column whose source
    // has materialised, until either all are resolved or a sweep makes no
    // progress.  No-progress means a true dependency CYCLE on disk
    // (mathematically unrecoverable — the mode tables of both columns
    // reference each other's values); we return a hard error so callers
    // (e.g. the merge loss-firewall) PRESERVE the segment instead of
    // dropping its docs.  The encode-side cycle breaker stops new cycles
    // from being written; this loop recovers forward-chain segments
    // already on disk.
    let col_name_to_ix: HashMap<String, usize> = col_names
        .iter()
        .enumerate()
        .map(|(i, n)| (n.clone(), i))
        .collect();
    enum DeferredColumn {
        CrossDep(Vec<u8>),
        CopyOf(usize),
    }
    let is_deferred = |col: &Vec<serde_json::Value>| -> Option<DeferredColumn> {
        if col.len() == 1 {
            if let serde_json::Value::Object(ref m) = col[0] {
                if let Some(serde_json::Value::Array(bytes_arr)) = m.get("__deferred_cross_dep__") {
                    return Some(DeferredColumn::CrossDep(
                        bytes_arr
                            .iter()
                            .filter_map(|v| v.as_u64().map(|u| u as u8))
                            .collect(),
                    ));
                }
                if let Some(src) = m.get("__deferred_copy_of__").and_then(|v| v.as_u64()) {
                    return Some(DeferredColumn::CopyOf(src as usize));
                }
            }
        }
        None
    };
    loop {
        let mut progressed = false;
        let mut still_deferred = 0usize;
        for cix in 0..col_data.len() {
            let deferred = match is_deferred(&col_data[cix]) {
                Some(d) => d,
                None => continue,
            };
            let resolved = match deferred {
                DeferredColumn::CrossDep(payload) => {
                    match decode_cross_dep(&payload, num_docs, &col_data, &col_name_to_ix)? {
                        Some(resolved) => resolved,
                        None => {
                            still_deferred += 1;
                            continue;
                        }
                    }
                }
                DeferredColumn::CopyOf(src_ix) => {
                    if src_ix >= col_data.len() || src_ix == cix {
                        return Err(StorageError::Other(anyhow::anyhow!(
                            "copy_of invalid source index {src_ix}"
                        )));
                    }
                    if is_deferred(&col_data[src_ix]).is_some() {
                        still_deferred += 1;
                        continue;
                    }
                    col_text[cix] = col_text[src_ix].clone();
                    col_data[src_ix].clone()
                }
            };
            col_data[cix] = resolved;
            progressed = true;
        }
        if still_deferred == 0 {
            break;
        }
        if !progressed {
            return Err(StorageError::Other(anyhow::anyhow!(
                "stored dependency cycle: {still_deferred} column(s) unresolvable"
            )));
        }
    }

    // Re-assemble the JSON-array payload.  col_data[0] = __id, col_data[1] = __seq_no.
    let id_col_ix = col_name_to_ix.get("__id").copied().unwrap_or(0);
    let seq_col_ix = col_name_to_ix.get("__seq_no").copied().unwrap_or(1);

    // #950: serialise one document at a time straight into the output
    // buffer.  The previous shape accumulated ALL rows as a second full
    // `Value` universe (`out_docs: Vec<Value>` built by `.cloned()` out of
    // `col_data`) only to hand it to `serde_json::to_vec` and drop it — a
    // transient the size of the whole column materialisation AGAIN, sitting
    // on every stored warm/fetch path (heap-profiled at 6.1 GiB live on the
    // #950 corpus server).  Per-row serialisation keeps the peak at
    // `col_data` + one document and is byte-identical: same compact
    // formatter, same `[doc,doc,...]` array framing as `to_vec(&Vec<Value>)`.
    // The reserve is a floor, not the final size — it exists so a corrupt
    // `num_docs` fails as an error instead of an abort, like the row reserve
    // it replaces.
    let mut out: Vec<u8> = Vec::new();
    out.try_reserve_exact(num_docs.saturating_mul(16).saturating_add(2))
        .map_err(|error| {
            StorageError::Other(anyhow::anyhow!(
                "cannot reserve {num_docs} decoded stored rows: {error}"
            ))
        })?;
    out.push(b'[');
    // #2422: rows are independent, so serialise them in parallel row chunks
    // and append the chunks in order — byte-identical to the serial loop.
    // Each cell is moved out of `col_data` (it is used exactly once) instead
    // of cloned: the clone of every embedding array was half the reassembly
    // cost, and moving lets each row's memory go as soon as it is written.
    // Chunks are produced in bounded waves so the transient buffers stay a
    // small fraction of the output rather than a second full copy (#950).
    const ROWS_PER_CHUNK: usize = 256;
    let n_chunks = num_docs.div_ceil(ROWS_PER_CHUNK);
    let mut per_chunk: Vec<Vec<&mut [serde_json::Value]>> = (0..n_chunks)
        .map(|_| Vec::with_capacity(col_data.len()))
        .collect();
    for column in col_data.iter_mut() {
        let mut rest: &mut [serde_json::Value] = column.as_mut_slice();
        for chunk_cols in per_chunk.iter_mut() {
            let take = ROWS_PER_CHUNK.min(rest.len());
            let (head, tail) = std::mem::take(&mut rest).split_at_mut(take);
            chunk_cols.push(head);
            rest = tail;
        }
    }
    let wave = rayon::current_num_threads().max(1) * 2;
    let mut chunks = per_chunk.into_iter().enumerate();
    let mut done_chunks = 0usize;
    loop {
        let batch: Vec<(usize, Vec<&mut [serde_json::Value]>)> =
            chunks.by_ref().take(wave).collect();
        if batch.is_empty() {
            break;
        }
        let bufs: Vec<Result<Vec<u8>>> = {
            use rayon::prelude::*;
            batch
                .into_par_iter()
                .map(|(chunk_ix, mut cols)| {
                    let start = chunk_ix * ROWS_PER_CHUNK;
                    let end = (start + ROWS_PER_CHUNK).min(num_docs);
                    let mut buf = Vec::new();
                    for d in start..end {
                        let local = d - start;
                        if d > 0 {
                            buf.push(b',');
                        }
                        if rows_as_text {
                            // #2917: write the row directly — the same bytes
                            // `to_writer` gives for the map built below
                            // (compact, `_id`/`_seq_no`/`_source`, source
                            // keys in column order), without the per-row
                            // `Value` tree. `allowed` is only set with
                            // `wants_derived`, which takes the map path.
                            let mut write_cell = |buf: &mut Vec<u8>, cix: usize, force: bool| {
                                if let Some(rows) = col_text[cix].as_ref() {
                                    let text = rows.row(d).filter(|t| *t != b"null");
                                    if text.is_none() && !force {
                                        return Ok(false);
                                    }
                                    buf.extend_from_slice(text.unwrap_or(b"null"));
                                    return Ok(true);
                                }
                                let v = cols[cix]
                                    .get_mut(local)
                                    .map(std::mem::take)
                                    .unwrap_or(serde_json::Value::Null);
                                if v.is_null() && !force {
                                    return Ok(false);
                                }
                                serde_json::to_writer(&mut *buf, &v).map_err(|e| {
                                    StorageError::Other(anyhow::anyhow!("v2 reassemble: {e}"))
                                })?;
                                Ok::<bool, StorageError>(true)
                            };
                            buf.extend_from_slice(b"{\"_id\":");
                            write_cell(&mut buf, id_col_ix, true)?;
                            buf.extend_from_slice(b",\"_seq_no\":");
                            write_cell(&mut buf, seq_col_ix, true)?;
                            buf.extend_from_slice(b",\"_source\":{");
                            let mut first = true;
                            for (cix, name) in col_names.iter().enumerate() {
                                if cix == id_col_ix || cix == seq_col_ix || !emit[cix] {
                                    continue;
                                }
                                let mark = buf.len();
                                if !first {
                                    buf.push(b',');
                                }
                                serde_json::to_writer(&mut buf, name).map_err(|e| {
                                    StorageError::Other(anyhow::anyhow!("v2 reassemble: {e}"))
                                })?;
                                buf.push(b':');
                                // Present explicit null (#415) is written;
                                // an absent field is dropped.
                                let force = present_null_set.contains(&(d as u32, cix as u32));
                                if write_cell(&mut buf, cix, force)? {
                                    first = false;
                                } else {
                                    buf.truncate(mark);
                                }
                            }
                            buf.extend_from_slice(b"}}");
                            continue;
                        }
                        let mut cell = |cix: usize| {
                            cols[cix]
                                .get_mut(local)
                                .map(std::mem::take)
                                .unwrap_or(serde_json::Value::Null)
                        };
                        let mut source_map = serde_json::Map::new();
                        for (cix, name) in col_names.iter().enumerate() {
                            if cix == id_col_ix || cix == seq_col_ix || !emit[cix] {
                                continue;
                            }
                            let v = cell(cix);
                            if !v.is_null() {
                                source_map.insert(name.clone(), v);
                            } else if present_null_set.contains(&(d as u32, cix as u32)) {
                                // Present explicit null (#415): re-insert in
                                // column order, as opposed to an absent
                                // field, which stays dropped.
                                source_map.insert(name.clone(), serde_json::Value::Null);
                            }
                        }
                        if wants_derived {
                            derived_vectors::rehydrate_source_map(&mut source_map);
                        }
                        if let Some(allowed) = allowed.as_ref() {
                            source_map.retain(|name, _| allowed.contains(name));
                        }
                        let mut doc = serde_json::Map::new();
                        doc.insert("_id".into(), cell(id_col_ix));
                        doc.insert("_seq_no".into(), cell(seq_col_ix));
                        doc.insert("_source".into(), serde_json::Value::Object(source_map));
                        serde_json::to_writer(&mut buf, &serde_json::Value::Object(doc)).map_err(
                            |e| StorageError::Other(anyhow::anyhow!("v2 reassemble: {e}")),
                        )?;
                    }
                    Ok(buf)
                })
                .collect()
        };
        for buf in bufs {
            out.extend_from_slice(&buf?);
        }
        // After the first wave, size the output from the bytes actually
        // produced so far instead of doubling (and copying) up to ~100 MB.
        if done_chunks == 0 && n_chunks > wave {
            let estimate = out.len() / wave.min(n_chunks) * n_chunks;
            let estimate = estimate + estimate / 16;
            if estimate > out.capacity() {
                let _ = out.try_reserve_exact(estimate - out.len());
            }
        }
        done_chunks += wave;
    }
    out.push(b']');
    Ok(out)
}

// ── Column-level helpers ─────────────────────────────────────────────────

/// True iff every non-null value in the column is a numeric *integer*
/// (`as_i64`/`as_u64`), i.e. nothing would be lost by routing it through
/// the i64 mode-table / cross-dependency path.
///
/// The cross-dep codec models the column as `i64` mode values plus i64
/// exceptions, so any value carrying a fractional component (`0.010127`)
/// would be truncated to its integer part and silently corrupt the stored
/// `_source`.  A column that contains even one non-integer float must skip
/// the numeric optimization entirely and fall back to the lossless dict /
/// raw-JSON path, which preserves the exact `serde_json::Value`.
fn col_is_all_integer<B: std::borrow::Borrow<serde_json::Value>>(col: &[B]) -> bool {
    let mut saw_num = false;
    for v in col {
        let v = v.borrow();
        if v.is_null() {
            continue;
        }
        // Only true JSON integers qualify; floats (even integer-valued
        // ones like `10.0`) are left for the lossless path so their exact
        // representation round-trips.
        if v.as_i64().is_none() && v.as_u64().is_none() {
            return false;
        }
        saw_num = true;
    }
    saw_num
}

fn all_scalar_dict_entries(entries: &[serde_json::Value]) -> bool {
    entries
        .iter()
        .all(|v| v.is_null() || v.is_string() || v.is_number() || v.is_boolean())
}

/// Build a dictionary representation `(entries, ids)` where:
/// * `entries[0..entries.len()]` are unique values in first-seen order
/// * `ids[i] = index_of_value(col[i])`; `null` values get id = `entries.len()` (reserved)
///
/// Returns `None` if the column contains any non-scalar (object/array) value
/// or if the unique-count explodes beyond the cap.
/// Typed dictionary key — replaces the old `v.to_string()` keying, which
/// allocated a fresh String per CELL (13 columns × 31k rows ≈ 400k allocs
/// per flush segment).  Strings are borrowed straight from the column;
/// numbers are keyed by their exact serde variant so `1`, `1.0` and
/// `"1"` stay distinct exactly as their serialized forms did.
#[derive(PartialEq, Eq, Hash)]
enum DictKey<'a> {
    Str(&'a str),
    PosInt(u64),
    NegInt(i64),
    Float(u64), // f64 bit pattern
    Bool(bool),
}

fn dict_key(v: &serde_json::Value) -> Option<DictKey<'_>> {
    match v {
        serde_json::Value::String(s) => Some(DictKey::Str(s.as_str())),
        serde_json::Value::Bool(b) => Some(DictKey::Bool(*b)),
        serde_json::Value::Number(n) => {
            if let Some(u) = n.as_u64() {
                Some(DictKey::PosInt(u))
            } else if let Some(i) = n.as_i64() {
                Some(DictKey::NegInt(i))
            } else {
                n.as_f64().map(|f| DictKey::Float(f.to_bits()))
            }
        }
        _ => None,
    }
}

fn dict_encode_column<'a, B: std::borrow::Borrow<serde_json::Value>>(
    col: &'a [B],
) -> Option<(Vec<serde_json::Value>, Vec<u32>)> {
    // FxHashMap: this map sees one lookup per row per column at flush
    // time (~400k per 31k-doc segment); SipHash was measurable there and
    // the keys are the tenant's own field values (no HashDoS surface).
    let mut map: rustc_hash::FxHashMap<DictKey<'a>, u32> = rustc_hash::FxHashMap::default();
    let mut entries: Vec<serde_json::Value> = Vec::new();
    let mut ids: Vec<u32> = Vec::with_capacity(col.len());
    // Early abort for id-like columns: if the first `UNIQUE_PREFIX_ABORT`
    // non-null values are ALL distinct (`__id` on auto-id bulk, UUIDs…),
    // no dictionary ≤ DICT_MAX_CARDINALITY can emerge from ≤ 65k rows
    // worth scanning — bail before cloning thousands of entries.  A
    // column that merely starts diverse (e.g. timestamps) repeats within
    // this window and is unaffected.
    const UNIQUE_PREFIX_ABORT: usize = 8_192;
    let mut non_null = 0usize;
    for v in col {
        let v = v.borrow();
        if v.is_null() {
            ids.push(u32::MAX); // resolved to "null id" later
            continue;
        }
        non_null += 1;
        let k = dict_key(v)?; // object / array
        if let Some(&id) = map.get(&k) {
            ids.push(id);
        } else {
            let id = entries.len() as u32;
            entries.push(v.clone());
            map.insert(k, id);
            ids.push(id);
        }
        if entries.len() >= UNIQUE_PREFIX_ABORT && entries.len() == non_null {
            return None;
        }
        if entries.len() > DICT_MAX_CARDINALITY {
            // Above the payload cap: both the DICT_BITPACK pick in
            // `encode_v2_columns` and the cross-dep source filter reject
            // dictionaries larger than DICT_MAX_CARDINALITY, so building
            // one bigger than that (the old cap was 4×) was pure wasted
            // work — e.g. the per-doc-unique `__id` column cloned ~31k
            // Values per flush segment only to be discarded.
            return None;
        }
    }
    // Replace u32::MAX with the reserved-null id.
    let null_id = entries.len() as u32;
    for id in ids.iter_mut() {
        if *id == u32::MAX {
            *id = null_id;
        }
    }
    Some((entries, ids))
}

/// For a numeric target column, find the index of an earlier dict-encoded
/// column (if any) whose dict ids deterministically predict the target at
/// ≥ `CROSS_DEP_MIN_DETERMINISM` fraction of rows.
fn best_cross_dep_source<B: std::borrow::Borrow<serde_json::Value>>(
    dict_encoded: &[Option<(Vec<serde_json::Value>, Vec<u32>)>],
    target_ix: usize,
    target_col: &[B],
) -> Option<usize> {
    for (src_ix, de) in dict_encoded.iter().enumerate() {
        if src_ix == target_ix {
            continue;
        }
        let (entries, ids) = match de {
            Some(e) => e,
            None => continue,
        };
        if !all_scalar_dict_entries(entries) {
            continue;
        }
        if entries.len() < 2 {
            continue;
        } // constant source: useless
        if entries.len() > CROSS_DEP_MAX_SRC_CARDINALITY {
            continue;
        }

        // Sampled prefilter: tally only the first `SAMPLE` rows first.
        // Cross-dep is a codec CHOICE — a false negative here just means
        // the column keeps its dict/zstd codec (identical decode), so a
        // cheap sample with a slightly relaxed threshold is safe.  The
        // full O(rows) tally (below) runs only for sources that pass,
        // which cuts the per-flush cross-dep probe from ~110 ms to ~5 ms
        // on non-deterministic corpora (the common case).
        const SAMPLE: usize = 2048;
        const SAMPLE_SLACK: f64 = 0.05;
        if target_col.len() > SAMPLE * 2 {
            if let Some(det) = cross_dep_determinism(&target_col[..SAMPLE], ids) {
                if det < CROSS_DEP_MIN_DETERMINISM - SAMPLE_SLACK {
                    continue;
                }
            } else {
                continue;
            }
        }

        // Full single-pass tally.  The number of rows matching their
        // source-id's mode equals Σ_sid max_count(tally[sid]) — no second
        // row scan needed (the old two-pass version re-walked every row
        // against `mode_pick`, doubling the cost for an identical result).
        match cross_dep_determinism(target_col, ids) {
            Some(det) if det >= CROSS_DEP_MIN_DETERMINISM => return Some(src_ix),
            _ => {}
        }
    }
    None
}

/// Fraction of numeric rows whose value equals the mode of their source
/// dict id (`None` when no numeric rows).  Shared by the sampled
/// prefilter and the full pass in [`best_cross_dep_source`].
fn cross_dep_determinism<B: std::borrow::Borrow<serde_json::Value>>(
    target_col: &[B],
    ids: &[u32],
) -> Option<f64> {
    let mut mode_tally: HashMap<u32, HashMap<i64, usize>> = HashMap::new();
    let mut total_numeric = 0usize;
    for (row, t_val) in target_col.iter().enumerate() {
        let t_val = t_val.borrow();
        let Some(t) = t_val.as_i64().or_else(|| t_val.as_f64().map(|f| f as i64)) else {
            continue;
        };
        total_numeric += 1;
        let sid = ids[row];
        *mode_tally.entry(sid).or_default().entry(t).or_insert(0) += 1;
    }
    if total_numeric == 0 {
        return None;
    }
    let hits: usize = mode_tally
        .values()
        .map(|tally| tally.values().copied().max().unwrap_or(0))
        .sum();
    Some(hits as f64 / total_numeric as f64)
}

fn try_encode_constant<B: std::borrow::Borrow<serde_json::Value>>(col: &[B]) -> Option<Vec<u8>> {
    let first = col.iter().map(|v| v.borrow()).find(|v| !v.is_null())?;
    if col.iter().all(|v| {
        let v = v.borrow();
        v == first || v.is_null()
    }) && !col.iter().any(|v| v.borrow().is_null())
    {
        // Only encode as constant when there are no nulls (keep the codec simple).
        return serde_json::to_vec(first).ok();
    }
    None
}

fn decode_constant(payload: &[u8], num_docs: usize) -> Result<Vec<serde_json::Value>> {
    let v: serde_json::Value = serde_json::from_slice(payload)
        .map_err(|e| StorageError::Other(anyhow::anyhow!("constant decode: {e}")))?;
    let mut values = Vec::new();
    values.try_reserve_exact(num_docs).map_err(|error| {
        StorageError::Other(anyhow::anyhow!(
            "cannot reserve {num_docs} constant stored rows: {error}"
        ))
    })?;
    values.resize(num_docs, v);
    Ok(values)
}

// ── ZBS4 codecs: TYPED_INT, COPY_OF, long-effort zstd (#1038) ───────────────

/// Rows per TYPED_INT block — matches the `.post`/`.dv` block size, and
/// `bitpacking::BitPacker4x::BLOCK_LEN`.
const TYPED_INT_BLOCK: usize = 128;

/// Order-sensitive digest of a column's values, used to find COPY_OF
/// candidates cheaply.  Full equality is verified before a reference is
/// written, so any hash quality is safe.
fn column_digest<B: std::borrow::Borrow<serde_json::Value>>(col: &[B]) -> u64 {
    use std::hash::{Hash, Hasher};
    fn value_digest(v: &serde_json::Value, h: &mut std::collections::hash_map::DefaultHasher) {
        match v {
            serde_json::Value::Null => 0u8.hash(h),
            serde_json::Value::Bool(b) => {
                1u8.hash(h);
                b.hash(h);
            }
            serde_json::Value::Number(n) => {
                2u8.hash(h);
                if let Some(i) = n.as_i64() {
                    i.hash(h);
                } else if let Some(u) = n.as_u64() {
                    u.hash(h);
                } else if let Some(f) = n.as_f64() {
                    f.to_bits().hash(h);
                }
            }
            serde_json::Value::String(s) => {
                3u8.hash(h);
                s.hash(h);
            }
            serde_json::Value::Array(a) => {
                4u8.hash(h);
                (a.len() as u64).hash(h);
                for x in a {
                    value_digest(x, h);
                }
            }
            serde_json::Value::Object(o) => {
                5u8.hash(h);
                (o.len() as u64).hash(h);
                for (k, x) in o {
                    k.hash(h);
                    value_digest(x, h);
                }
            }
        }
    }
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (col.len() as u64).hash(&mut h);
    for v in col {
        value_digest(v.borrow(), &mut h);
    }
    h.finish()
}

/// Encode an all-integer (or null) column as TYPED_INT: a presence bitmap
/// for nulls, then the non-null values as 128-value frame-of-reference
/// bit-packed blocks — `[width][zigzag-varint min][payload 128×w/8]`, width
/// 0 meaning a constant block with no payload (the ZPS2 `.post` framing;
/// see #1041) — plus a zigzag-varint delta residual.
///
/// `None` when the column holds anything but integers/nulls, or when the
/// value spread does not fit 32 bits after subtracting the frame minimum
/// (such columns keep the JSON fallback — no width-64 lanes in v1).
fn encode_typed_int<B: std::borrow::Borrow<serde_json::Value>>(col: &[B]) -> Option<Vec<u8>> {
    let mut values: Vec<i64> = Vec::with_capacity(col.len());
    let mut bitmap = vec![0u8; col.len().div_ceil(8)];
    let mut has_nulls = false;
    for (i, v) in col.iter().enumerate() {
        let v = v.borrow();
        if v.is_null() {
            has_nulls = true;
            continue;
        }
        // Floats, bools, strings, u64-only magnitudes: not this codec.
        values.push(v.as_i64()?);
        bitmap[i / 8] |= 1 << (i % 8);
    }

    use bitpacking::BitPacker;
    let mut out = Vec::with_capacity(values.len() / 4 + 8);
    out.push(u8::from(has_nulls));
    if has_nulls {
        out.extend_from_slice(&bitmap);
    }

    let mut i = 0usize;
    let n = values.len();
    while i + TYPED_INT_BLOCK <= n {
        let block = &values[i..i + TYPED_INT_BLOCK];
        let min = *block.iter().min().unwrap();
        let max = *block.iter().max().unwrap();
        let spread = max.checked_sub(min)? as u64;
        if spread > u32::MAX as u64 {
            // Lanes are u32; wider columns keep the JSON fallback.
            return None;
        }
        let width = u8::try_from(64 - spread.leading_zeros()).ok()?;
        out.push(width);
        zigzag_varint_encode(min, &mut out);
        if width > 0 {
            let mut lanes = [0u32; TYPED_INT_BLOCK];
            for (lane, &v) in lanes.iter_mut().zip(block.iter()) {
                *lane = v.checked_sub(min).unwrap() as u32;
            }
            let mut packed = vec![0u8; TYPED_INT_BLOCK * width as usize / 8];
            bitpacking::BitPacker4x::new().compress(&lanes, &mut packed, width);
            out.extend_from_slice(&packed);
        }
        i += TYPED_INT_BLOCK;
    }

    // Residual: zigzag-varint deltas, chained from 0 like the CROSS_DEP
    // exceptions (fewer than 128 values, so the chain cannot overflow i64
    // for any realistic column — checked_sub guards the block path above).
    let mut prev = 0i64;
    for &v in &values[i..] {
        let delta = v.checked_sub(prev)?;
        zigzag_varint_encode(delta, &mut out);
        prev = v;
    }
    Some(out)
}

/// Decode a TYPED_INT payload back into `num_docs` JSON values.
fn decode_typed_int(payload: &[u8], num_docs: usize) -> Result<Vec<serde_json::Value>> {
    use bitpacking::BitPacker;
    let mut cur = Cursor::new(payload);
    let has_nulls = cur
        .read_u8()
        .map_err(|e| StorageError::Other(anyhow::anyhow!("typed_int flags: {e}")))?
        != 0;
    let bitmap_len = if has_nulls { num_docs.div_ceil(8) } else { 0 };
    let pos = cur.position() as usize;
    let bitmap = payload
        .get(pos..pos + bitmap_len)
        .ok_or_else(|| StorageError::Other(anyhow::anyhow!("typed_int bitmap truncated")))?;
    cur.set_position((pos + bitmap_len) as u64);

    let is_set = |row: usize| -> bool { !has_nulls || (bitmap[row / 8] >> (row % 8) & 1) == 1 };
    let value_count = if has_nulls {
        (0..num_docs).filter(|&r| is_set(r)).count()
    } else {
        num_docs
    };

    let mut values = Vec::with_capacity(value_count);
    let mut read = 0usize;
    while read + TYPED_INT_BLOCK <= value_count {
        let width = cur
            .read_u8()
            .map_err(|e| StorageError::Other(anyhow::anyhow!("typed_int width: {e}")))?;
        if width > 32 {
            return Err(StorageError::Other(anyhow::anyhow!(
                "typed_int invalid width {width}"
            )));
        }
        let min = zigzag_varint_decode(&mut cur)?;
        let mut block = [min; TYPED_INT_BLOCK];
        if width > 0 {
            let byte_len = TYPED_INT_BLOCK * width as usize / 8;
            let start = cur.position() as usize;
            let end = start
                .checked_add(byte_len)
                .filter(|end| *end <= payload.len())
                .ok_or_else(|| StorageError::Other(anyhow::anyhow!("typed_int block truncated")))?;
            let mut lanes = [0u32; TYPED_INT_BLOCK];
            bitpacking::BitPacker4x::new().decompress(&payload[start..end], &mut lanes, width);
            for (slot, lane) in block.iter_mut().zip(lanes.iter()) {
                *slot = min.wrapping_add(*lane as i64);
            }
            cur.set_position(end as u64);
        }
        values.extend_from_slice(&block);
        read += TYPED_INT_BLOCK;
    }

    let mut prev = 0i64;
    while read < value_count {
        let delta = zigzag_varint_decode(&mut cur)?;
        prev = prev.wrapping_add(delta);
        values.push(prev);
        read += 1;
    }
    if values.len() != value_count {
        return Err(StorageError::Other(anyhow::anyhow!(
            "typed_int decoded {} values, expected {value_count}",
            values.len()
        )));
    }

    let mut it = values.into_iter();
    let mut rows = Vec::with_capacity(num_docs);
    for row in 0..num_docs {
        if is_set(row) {
            let value = it.next().ok_or_else(|| {
                StorageError::Other(anyhow::anyhow!("typed_int ran out of values"))
            })?;
            rows.push(serde_json::Value::Number(value.into()));
        } else {
            rows.push(serde_json::Value::Null);
        }
    }
    Ok(rows)
}

/// Zigzag-encode a signed value as a LEB128 varint (shared by TYPED_INT's
/// frame minimums and residual deltas).
fn zigzag_varint_encode(v: i64, out: &mut Vec<u8>) {
    let mut v = ((v << 1) ^ (v >> 63)) as u64;
    loop {
        let byte = (v & 0x7F) as u8;
        v >>= 7;
        if v == 0 {
            out.push(byte | 0x80);
            break;
        }
        out.push(byte);
    }
}

/// Decode a LEB128 varint previously written by [`zigzag_varint_encode`]
/// (the caller applies/restores the zigzag interpretation).
fn zigzag_varint_decode(cur: &mut Cursor<&[u8]>) -> Result<i64> {
    let mut result = 0u64;
    let mut shift = 0u32;
    loop {
        let byte = cur
            .read_u8()
            .map_err(|e| StorageError::Other(anyhow::anyhow!("typed_int varint: {e}")))?;
        result |= ((byte & 0x7F) as u64) << shift;
        if byte & 0x80 != 0 {
            break;
        }
        shift += 7;
        if shift >= 64 {
            return Err(StorageError::Other(anyhow::anyhow!(
                "typed_int varint overflow"
            )));
        }
    }
    // Un-zigzag: (n >> 1) ^ -(n & 1), in wrapping arithmetic.
    Ok(((result >> 1) as i64) ^ -((result & 1) as i64))
}

/// Fast SIMD-assisted brace-walk over a canonical stored JSON array
/// (`[{"_id":...}, {"_id":...}, ...]`), returning `(start, end)` byte offsets
/// for each top-level document object. Uses `memchr` (ARM64 NEON / x86_64
/// SSE2/AVX2) to skip over strings and non-brace runs (such as long float
/// arrays) at memory-bandwidth speed.
pub fn brace_walk_json_array_offsets_simd(bytes: &[u8]) -> Vec<(u32, u32)> {
    let n = bytes.len();
    let mut out: Vec<(u32, u32)> = Vec::new();
    let mut i = 0usize;
    while i < n && (bytes[i].is_ascii_whitespace() || bytes[i] == b'[') {
        i += 1;
    }
    loop {
        while i < n && (bytes[i].is_ascii_whitespace() || bytes[i] == b',') {
            i += 1;
        }
        if i >= n || bytes[i] == b']' || bytes[i] != b'{' {
            break;
        }
        let start = i;
        let Some(end) = skip_json_delimited(bytes, start, b'{', b'}') else {
            break;
        };
        out.push((start as u32, end as u32));
        i = end;
    }
    out
}

/// Fast zero-copy projected parser for a single canonical stored document JSON
/// slice (`{"_id": "...", "_seq_no": ..., "_source": { ... }}`).
///
/// Keeps ONLY the top-level `_source` fields for which `keep_field(name)`
/// returns `true`. Unrequested fields (such as 128–1536-float `dense_vector`
/// arrays) are skipped in byte-scan time via SIMD `memchr` without parsing
/// numbers or allocating intermediate `serde_json::Value`s.
///
/// Returns `Some((id, Value::Object(source)))` on a valid canonical stored
/// document, or `None` on legacy pre-`_source` shapes, non-object `_source`,
/// or malformed JSON so callers can fall back to `serde_json::from_slice`.
pub fn parse_stored_doc_source_projected<F>(
    slice: &[u8],
    keep_field: F,
) -> Option<(String, serde_json::Value)>
where
    F: Fn(&str) -> bool,
{
    let n = slice.len();
    let mut pos = skip_json_ws(slice, 0);
    if slice.get(pos) != Some(&b'{') {
        return None;
    }
    pos = skip_json_ws(slice, pos + 1);

    let mut id: Option<String> = None;
    let mut source: Option<serde_json::Map<String, serde_json::Value>> = None;

    if slice.get(pos) == Some(&b'}') {
        return None;
    }

    loop {
        let (key, next) = parse_json_string_cow(slice, pos)?;
        pos = skip_json_ws(slice, next);
        if slice.get(pos) != Some(&b':') {
            return None;
        }
        pos = skip_json_ws(slice, pos + 1);

        match key.as_ref() {
            "_id" => {
                let (id_str, after) = parse_json_string_cow(slice, pos)?;
                id = Some(id_str.into_owned());
                pos = after;
            }
            "_source" => {
                let (map, after) = parse_projected_object(slice, pos, &keep_field)?;
                source = Some(map);
                pos = after;
            }
            _ => {
                pos = skip_json_value(slice, pos)?;
            }
        }

        pos = skip_json_ws(slice, pos);
        match slice.get(pos) {
            Some(&b',') => {
                pos = skip_json_ws(slice, pos + 1);
            }
            Some(&b'}') => {
                pos = skip_json_ws(slice, pos + 1);
                break;
            }
            _ => return None,
        }
    }

    if pos != n {
        return None;
    }
    Some((id?, serde_json::Value::Object(source?)))
}

#[inline]
fn skip_json_ws(bytes: &[u8], mut pos: usize) -> usize {
    let n = bytes.len();
    while pos < n && matches!(bytes[pos], b' ' | b'\t' | b'\r' | b'\n') {
        pos += 1;
    }
    pos
}

/// Scan a JSON string starting at the opening `"` at `start`, returning
/// `(end_exclusive, has_backslash_escape)`.
#[inline]
fn scan_json_string(bytes: &[u8], start: usize) -> Option<(usize, bool)> {
    if bytes.get(start) != Some(&b'"') {
        return None;
    }
    let mut pos = start + 1;
    let mut has_escape = false;
    loop {
        let rel = memchr::memchr2(b'"', b'\\', &bytes[pos..])?;
        pos += rel;
        if bytes[pos] == b'"' {
            return Some((pos + 1, has_escape));
        }
        has_escape = true;
        pos += 2;
        if pos > bytes.len() {
            return None;
        }
    }
}

#[inline]
fn parse_json_string_cow(bytes: &[u8], start: usize) -> Option<(std::borrow::Cow<'_, str>, usize)> {
    let (end, has_escape) = scan_json_string(bytes, start)?;
    if !has_escape {
        let inner = &bytes[start + 1..end - 1];
        if inner.iter().any(|&b| b < 0x20) {
            return None;
        }
        let s = std::str::from_utf8(inner).ok()?;
        Some((std::borrow::Cow::Borrowed(s), end))
    } else {
        let s: String = serde_json::from_slice(&bytes[start..end]).ok()?;
        Some((std::borrow::Cow::Owned(s), end))
    }
}

#[inline]
fn skip_json_delimited(bytes: &[u8], start: usize, open: u8, close: u8) -> Option<usize> {
    if bytes.get(start) != Some(&open) {
        return None;
    }
    let mut depth = 1usize;
    let mut pos = start + 1;
    loop {
        let rel = memchr::memchr3(b'"', open, close, &bytes[pos..])?;
        pos += rel;
        let b = bytes[pos];
        if b == b'"' {
            pos = scan_json_string(bytes, pos)?.0;
        } else if b == open {
            depth += 1;
            pos += 1;
        } else {
            depth -= 1;
            pos += 1;
            if depth == 0 {
                return Some(pos);
            }
        }
    }
}

#[inline]
fn skip_json_value(bytes: &[u8], start: usize) -> Option<usize> {
    match *bytes.get(start)? {
        b'"' => Some(scan_json_string(bytes, start)?.0),
        b'[' => skip_json_delimited(bytes, start, b'[', b']'),
        b'{' => skip_json_delimited(bytes, start, b'{', b'}'),
        b't' => (bytes.get(start..start + 4) == Some(b"true")).then_some(start + 4),
        b'f' => (bytes.get(start..start + 5) == Some(b"false")).then_some(start + 5),
        b'n' => (bytes.get(start..start + 4) == Some(b"null")).then_some(start + 4),
        b'-' | b'0'..=b'9' => {
            let mut pos = start + 1;
            while pos < bytes.len()
                && !matches!(
                    bytes[pos],
                    b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n'
                )
            {
                pos += 1;
            }
            Some(pos)
        }
        _ => None,
    }
}

#[inline]
fn parse_kept_json_value(bytes: &[u8], start: usize) -> Option<(serde_json::Value, usize)> {
    match *bytes.get(start)? {
        b'"' => {
            let (s, end) = parse_json_string_cow(bytes, start)?;
            Some((serde_json::Value::String(s.into_owned()), end))
        }
        b't' if bytes.get(start..start + 4) == Some(b"true") => {
            Some((serde_json::Value::Bool(true), start + 4))
        }
        b'f' if bytes.get(start..start + 5) == Some(b"false") => {
            Some((serde_json::Value::Bool(false), start + 5))
        }
        b'n' if bytes.get(start..start + 4) == Some(b"null") => {
            Some((serde_json::Value::Null, start + 4))
        }
        _ => {
            let end = skip_json_value(bytes, start)?;
            let value = serde_json::from_slice::<serde_json::Value>(&bytes[start..end]).ok()?;
            Some((value, end))
        }
    }
}

fn parse_projected_object<F>(
    slice: &[u8],
    start: usize,
    keep_field: &F,
) -> Option<(serde_json::Map<String, serde_json::Value>, usize)>
where
    F: Fn(&str) -> bool,
{
    if slice.get(start) != Some(&b'{') {
        return None;
    }
    let mut pos = skip_json_ws(slice, start + 1);
    let mut map = serde_json::Map::new();
    if slice.get(pos) == Some(&b'}') {
        return Some((map, pos + 1));
    }
    loop {
        let (key, next) = parse_json_string_cow(slice, pos)?;
        pos = skip_json_ws(slice, next);
        if slice.get(pos) != Some(&b':') {
            return None;
        }
        pos = skip_json_ws(slice, pos + 1);
        if keep_field(key.as_ref()) {
            let (value, after) = parse_kept_json_value(slice, pos)?;
            map.insert(key.into_owned(), value);
            pos = after;
        } else {
            pos = skip_json_value(slice, pos)?;
        }
        pos = skip_json_ws(slice, pos);
        match slice.get(pos) {
            Some(&b',') => {
                pos = skip_json_ws(slice, pos + 1);
            }
            Some(&b'}') => {
                return Some((map, pos + 1));
            }
            _ => return None,
        }
    }
}

/// The merge-path long-effort zstd candidate (see [`RAW_LONG_LEVEL`]):
/// level 19, long-distance matching on, window log capped at both
/// [`RAW_LONG_WINDOW_LOG_MAX`] and the input's own size (a window larger
/// than the payload cannot match anything and only inflates the decode
/// buffer).
#[cfg(test)]
fn compress_long_effort(input: &[u8]) -> Option<(Vec<u8>, u32)> {
    compress_long_effort_at(input, RAW_LONG_LEVEL)
}

/// [`compress_long_effort`] at a caller-chosen zstd level.
fn compress_long_effort_at(input: &[u8], long_level: i32) -> Option<(Vec<u8>, u32)> {
    let size_log = 64 - (input.len() as u64).saturating_sub(1).leading_zeros();
    let window_log = RAW_LONG_WINDOW_LOG_MAX.min(size_log);
    let mut compressor = zstd::bulk::Compressor::new(long_level).ok()?;
    use zstd::zstd_safe::CParameter;
    compressor
        .set_parameter(CParameter::WindowLog(window_log))
        .ok()?;
    compressor
        .set_parameter(CParameter::EnableLongDistanceMatching(true))
        .ok()?;
    let compressed = compressor.compress(input).ok()?;
    Some((compressed, window_log))
}

/// Try the long-effort zstd form for one fallback column and keep whichever
/// payload is smaller.  Form 1 carries the 3-byte `[1][level][window_log]`
/// prefix; when the plain form wins, the caller's original payload is
/// returned untouched so the segment can stay byte-identical ZBS2.
#[cfg(test)]
fn try_long_effort_zstd(col_json: &[u8], plain: Vec<u8>) -> (Vec<u8>, u8) {
    try_long_effort_zstd_at(col_json, plain, RAW_LONG_LEVEL)
}

/// [`try_long_effort_zstd`] at a caller-chosen level; the level byte of
/// the form-1 prefix records it (informational — decode ignores it).
fn try_long_effort_zstd_at(col_json: &[u8], plain: Vec<u8>, long_level: i32) -> (Vec<u8>, u8) {
    match compress_long_effort_at(col_json, long_level) {
        Some((long, window_log)) if long.len() + 3 < plain.len() => {
            let mut payload = Vec::with_capacity(3 + long.len());
            payload.push(1u8);
            payload.push(long_level.clamp(0, u8::MAX as i32) as u8);
            payload.push(window_log as u8);
            payload.extend_from_slice(&long);
            (payload, 1u8)
        }
        _ => (plain, 0u8),
    }
}

fn encode_dict_bitpack(entries: &[serde_json::Value], ids: &[u32], level: i32) -> Vec<u8> {
    let dict_count = entries.len();
    // Reserve one extra id for null → dict_count (which might be past the
    // packed range, so we allocate `bit_width` large enough for dict_count
    // inclusive).
    let max_id = dict_count as u32;
    let bit_width = if max_id == 0 {
        1
    } else {
        32 - max_id.leading_zeros() as u8
    };

    let mut out = Vec::new();
    out.write_u32::<LittleEndian>(dict_count as u32).unwrap();
    out.push(bit_width);

    // Dict entries as zstd(json array).
    let dict_json = serde_json::to_vec(entries).unwrap_or_default();
    let dict_zstd = zstd::encode_all(Cursor::new(&dict_json), level).unwrap_or(dict_json.clone());
    out.write_u32::<LittleEndian>(dict_zstd.len() as u32)
        .unwrap();
    out.extend_from_slice(&dict_zstd);

    // Bit-packed ids.
    let packed = bitpack_u32(ids, bit_width);
    // zstd over the bit-packed stream — gives another 20-40 % on log
    // data because repeated ids cluster.
    let packed_zstd = zstd::encode_all(Cursor::new(&packed), level).unwrap_or(packed.clone());
    out.write_u32::<LittleEndian>(ids.len() as u32).unwrap();
    out.write_u32::<LittleEndian>(packed_zstd.len() as u32)
        .unwrap();
    out.extend_from_slice(&packed_zstd);
    out
}

fn decode_dict_bitpack(payload: &[u8], num_docs: usize) -> Result<Vec<serde_json::Value>> {
    let DictBitpackParts {
        entries,
        ids,
        null_id,
    } = decode_dict_bitpack_parts(payload, num_docs)?;
    let values: Vec<serde_json::Value> = ids
        .into_iter()
        .map(|id| {
            if id == null_id {
                serde_json::Value::Null
            } else {
                entries
                    .get(id as usize)
                    .cloned()
                    .unwrap_or(serde_json::Value::Null)
            }
        })
        .collect();
    Ok(values)
}

/// A `DictBitpack` column as its dictionary and per-row entry ids, before
/// any row is materialised. `null_id` (the dictionary length) marks a null
/// row; an id past the dictionary reads as null, as in
/// [`decode_dict_bitpack`].
struct DictBitpackParts {
    entries: Vec<serde_json::Value>,
    ids: Vec<u32>,
    null_id: u32,
}

fn decode_dict_bitpack_parts(payload: &[u8], num_docs: usize) -> Result<DictBitpackParts> {
    let mut cur = Cursor::new(payload);
    let dict_count =
        cur.read_u32::<LittleEndian>()
            .map_err(|e| StorageError::Other(anyhow::anyhow!("dict_count: {e}")))? as usize;
    if dict_count > num_docs {
        return Err(StorageError::Other(anyhow::anyhow!(
            "dict_count {dict_count} exceeds num_docs {num_docs}"
        )));
    }
    let bit_width = cur
        .read_u8()
        .map_err(|e| StorageError::Other(anyhow::anyhow!("bit_width: {e}")))?;
    if !(1..=32).contains(&bit_width) {
        return Err(StorageError::Other(anyhow::anyhow!(
            "dict invalid bit_width {bit_width}"
        )));
    }

    let dict_zstd_len = cur
        .read_u32::<LittleEndian>()
        .map_err(|e| StorageError::Other(anyhow::anyhow!("dict_zstd_len: {e}")))?
        as usize;
    let pos = cur.position() as usize;
    if payload.len() < pos + dict_zstd_len {
        return Err(StorageError::Other(anyhow::anyhow!(
            "dict bitpack truncated"
        )));
    }
    let dict_json = zstd_decode_presized(&payload[pos..pos + dict_zstd_len])
        .map_err(|e| StorageError::Other(anyhow::anyhow!("dict zstd decode: {e}")))?;
    let entries: Vec<serde_json::Value> = serde_json::from_slice(&dict_json)
        .map_err(|e| StorageError::Other(anyhow::anyhow!("dict json decode: {e}")))?;
    cur.set_position((pos + dict_zstd_len) as u64);

    let ids_len =
        cur.read_u32::<LittleEndian>()
            .map_err(|e| StorageError::Other(anyhow::anyhow!("ids_len: {e}")))? as usize;
    if ids_len != num_docs {
        return Err(StorageError::Other(anyhow::anyhow!(
            "dict bitpack ids_len {} != num_docs {}",
            ids_len,
            num_docs
        )));
    }
    let packed_zstd_len = cur
        .read_u32::<LittleEndian>()
        .map_err(|e| StorageError::Other(anyhow::anyhow!("packed_zstd_len: {e}")))?
        as usize;
    let pos = cur.position() as usize;
    let packed_end = pos
        .checked_add(packed_zstd_len)
        .filter(|end| *end == payload.len())
        .ok_or_else(|| {
            StorageError::Other(anyhow::anyhow!("dict bitpack packed truncated/trailing"))
        })?;
    let expected_packed_len = num_docs
        .checked_mul(bit_width as usize)
        .ok_or_else(|| StorageError::Other(anyhow::anyhow!("dict packed length overflow")))?
        .div_ceil(8);
    let packed = decode_zstd_exact(
        &payload[pos..packed_end],
        expected_packed_len,
        "packed zstd decode",
    )?;

    let ids = bitunpack_u32(&packed, bit_width, num_docs);
    Ok(DictBitpackParts {
        entries,
        ids,
        null_id: dict_count as u32,
    })
}

/// Typed kNN rows of a `DictBitpack` vector column: each dictionary entry
/// is converted once by `convert`, and each row clones its entry. A null
/// row (or a null entry) is `None`. `Ok(Ok(None))` when an entry has a
/// shape `convert` refuses, exactly like a JSON column with such a row.
fn dict_typed_rows_controlled<T: Clone>(
    payload: &[u8],
    num_docs: usize,
    column_index: usize,
    checkpoint: &mut dyn FnMut(StoredDecodeCheckpoint) -> std::ops::ControlFlow<()>,
    convert: impl Fn(&serde_json::Value) -> Option<T>,
) -> Result<std::result::Result<Option<Vec<Option<T>>>, ()>> {
    let DictBitpackParts {
        entries,
        ids,
        null_id,
    } = decode_dict_bitpack_parts(payload, num_docs)?;
    let mut typed: Vec<Option<T>> = Vec::with_capacity(entries.len());
    for entry in &entries {
        if entry.is_null() {
            typed.push(None);
            continue;
        }
        match convert(entry) {
            Some(value) => typed.push(Some(value)),
            None => return Ok(Ok(None)),
        }
    }
    drop(entries);
    let mut out = Vec::new();
    out.try_reserve_exact(num_docs).map_err(|error| {
        StorageError::Other(anyhow::anyhow!(
            "cannot reserve {num_docs} dictionary vector rows: {error}"
        ))
    })?;
    for (zero_based_row, id) in ids.into_iter().enumerate() {
        out.push(if id == null_id {
            None
        } else {
            typed.get(id as usize).cloned().flatten()
        });
        let processed = zero_based_row + 1;
        if processed.is_multiple_of(STORED_DECODE_CHECK_INTERVAL)
            && checkpoint(StoredDecodeCheckpoint {
                phase: StoredDecodePhase::Rows,
                column_index,
                rows_processed: processed,
            })
            .is_break()
        {
            return Ok(Err(()));
        }
    }
    Ok(Ok(Some(out)))
}

/// One stored chunk-vector cell (an array of vectors) as typed vectors.
fn json_to_f32_chunks(value: &serde_json::Value) -> Option<Vec<Vec<f32>>> {
    value
        .as_array()?
        .iter()
        .map(xerj_common::packed_f32::json_to_f32_vector)
        .collect()
}

fn encode_cross_dep<B: std::borrow::Borrow<serde_json::Value>>(
    target_col: &[B],
    src_ix: usize,
    dict_encoded: &[Option<(Vec<serde_json::Value>, Vec<u32>)>],
    level: i32,
) -> (Vec<u8>, bool) {
    let (_src_entries, src_ids) = match &dict_encoded[src_ix] {
        Some(e) => e,
        None => return (Vec::new(), false),
    };

    // Recompute the mode table for just the subset.  We need:
    //   mode[src_id] = most frequent target i64
    //   exceptions  = list of (doc_ord, target_i64) where row deviates
    let dict_count = match &dict_encoded[src_ix] {
        Some((e, _)) => e.len(),
        None => return (Vec::new(), false),
    };
    let mut tally: Vec<HashMap<i64, u32>> = vec![HashMap::new(); dict_count + 1];
    for (row, t) in target_col.iter().enumerate() {
        let t = t.borrow();
        let Some(tv) = t.as_i64().or_else(|| t.as_f64().map(|f| f as i64)) else {
            continue;
        };
        let sid = src_ids[row] as usize;
        *tally[sid.min(dict_count)].entry(tv).or_insert(0) += 1;
    }
    let mut mode_values: Vec<i64> = vec![i64::MIN; dict_count];
    for (sid, t) in tally.iter().enumerate().take(dict_count) {
        if let Some((v, _)) = t.iter().max_by_key(|(_, c)| *c) {
            mode_values[sid] = *v;
        }
    }

    let mut exceptions: Vec<(u32, i64)> = Vec::new();
    for (row, t) in target_col.iter().enumerate() {
        let t = t.borrow();
        let Some(tv) = t.as_i64().or_else(|| t.as_f64().map(|f| f as i64)) else {
            // Null / non-numeric — emit as exception with sentinel i64::MIN+1 ? No,
            // simpler: mark with i64::MIN via sentinel tuple, but we cannot
            // distinguish, so encode using i64::MIN+1 meaning "null" in the decoder.
            exceptions.push((row as u32, i64::MIN + 1));
            continue;
        };
        let sid = src_ids[row] as usize;
        let expected = if sid < dict_count {
            mode_values[sid]
        } else {
            i64::MIN
        };
        if expected != tv {
            exceptions.push((row as u32, tv));
        }
    }

    // Serialise.
    let mut out = Vec::new();
    out.write_u32::<LittleEndian>(src_ix as u32).unwrap();
    out.write_u32::<LittleEndian>(dict_count as u32).unwrap();
    for &v in &mode_values {
        out.write_i64::<LittleEndian>(v).unwrap();
    }
    out.write_u32::<LittleEndian>(exceptions.len() as u32)
        .unwrap();
    // delta-encode doc_ords
    let mut prev_ord = 0u32;
    for (ord, val) in &exceptions {
        let d = ord.wrapping_sub(prev_ord);
        write_varint(&mut out, d as u64);
        write_zigzag_i64(&mut out, *val);
        prev_ord = *ord;
    }
    // zstd the whole thing.
    let compressed = zstd::encode_all(Cursor::new(&out), level).unwrap_or(out.clone());
    // Save the smaller of raw vs zstd.
    let mut final_out = Vec::with_capacity(1 + compressed.len().max(out.len()));
    if compressed.len() + 1 < out.len() {
        final_out.push(1);
        final_out.extend_from_slice(&compressed);
    } else {
        final_out.push(0);
        final_out.extend_from_slice(&out);
    }
    (final_out, true)
}

/// Decode one deferred CROSS_DEP column.
///
/// Returns `Ok(None)` when the SOURCE column is itself a still-deferred
/// CROSS_DEP placeholder — the fixpoint loop in `decode_stored_v2` retries
/// it on the next round once the source has materialised.  (Pre-2026-07
/// this case was a hard error inside a single-pass resolver: any forward
/// reference or cycle made the whole stored section undecodable.)
fn decode_cross_dep(
    payload: &[u8],
    num_docs: usize,
    col_data: &[Vec<serde_json::Value>],
    col_name_to_ix: &HashMap<String, usize>,
) -> Result<Option<Vec<serde_json::Value>>> {
    if payload.is_empty() {
        return Err(StorageError::Other(anyhow::anyhow!("cross_dep empty")));
    }
    let body = decode_cross_dep_body(payload, num_docs)?;
    let mut cur = Cursor::new(&body[..]);
    let src_ix = cur
        .read_u32::<LittleEndian>()
        .map_err(|e| StorageError::Other(anyhow::anyhow!("cross_dep src_ix: {e}")))?
        as usize;
    let _ = col_name_to_ix; // not strictly needed yet
    let dict_count = cur
        .read_u32::<LittleEndian>()
        .map_err(|e| StorageError::Other(anyhow::anyhow!("cross_dep dict_count: {e}")))?
        as usize;
    if dict_count > num_docs {
        return Err(StorageError::Other(anyhow::anyhow!(
            "cross_dep dict_count {dict_count} exceeds num_docs {num_docs}"
        )));
    }
    let mut mode_values: Vec<i64> = Vec::with_capacity(dict_count);
    for _ in 0..dict_count {
        mode_values.push(
            cur.read_i64::<LittleEndian>()
                .map_err(|e| StorageError::Other(anyhow::anyhow!("cross_dep mode: {e}")))?,
        );
    }
    let exc_count = cur
        .read_u32::<LittleEndian>()
        .map_err(|e| StorageError::Other(anyhow::anyhow!("cross_dep exc_count: {e}")))?
        as usize;
    if exc_count > num_docs {
        return Err(StorageError::Other(anyhow::anyhow!(
            "cross_dep exc_count {exc_count} exceeds num_docs {num_docs}"
        )));
    }

    // Rebuild the source column's dict ids by re-running `dict_encode_column`
    // on the already-decoded source column.
    let src_col = col_data
        .get(src_ix)
        .ok_or_else(|| StorageError::Other(anyhow::anyhow!("cross_dep src missing")))?;
    if src_col.len() != num_docs {
        // Source column is itself a CROSS_DEP that has not been resolved
        // yet — tell the fixpoint loop to retry this column next round.
        return Ok(None);
    }
    let (_src_entries, src_ids) = dict_encode_column(src_col)
        .ok_or_else(|| StorageError::Other(anyhow::anyhow!("cross_dep re-dict src failed")))?;

    // Exceptions.
    let mut exc: Vec<(u32, i64)> = Vec::new();
    exc.try_reserve_exact(exc_count).map_err(|error| {
        StorageError::Other(anyhow::anyhow!(
            "cannot reserve {exc_count} cross-dependency exceptions: {error}"
        ))
    })?;
    let mut pos = cur.position() as usize;
    let mut prev_ord = 0u32;
    for _ in 0..exc_count {
        let delta = u32::try_from(read_varint(&body, &mut pos)?)
            .map_err(|_| StorageError::Other(anyhow::anyhow!("cross_dep ordinal overflow")))?;
        let val = read_zigzag_i64(&body, &mut pos)?;
        let ord = prev_ord
            .checked_add(delta)
            .ok_or_else(|| StorageError::Other(anyhow::anyhow!("cross_dep ordinal overflow")))?;
        if ord as usize >= num_docs || (!exc.is_empty() && ord <= prev_ord) {
            return Err(StorageError::Other(anyhow::anyhow!(
                "cross_dep invalid exception ordinal {ord}"
            )));
        }
        exc.push((ord, val));
        prev_ord = ord;
    }
    if pos != body.len() {
        return Err(StorageError::Other(anyhow::anyhow!(
            "cross_dep trailing exception bytes"
        )));
    }

    // Materialise.
    let mut result: Vec<serde_json::Value> = Vec::new();
    result.try_reserve_exact(num_docs).map_err(|error| {
        StorageError::Other(anyhow::anyhow!(
            "cannot reserve {num_docs} cross-dependency rows: {error}"
        ))
    })?;
    let mut exc_ix = 0;
    for row in 0..num_docs {
        if exc_ix < exc.len() && exc[exc_ix].0 as usize == row {
            let v = exc[exc_ix].1;
            exc_ix += 1;
            if v == i64::MIN + 1 {
                result.push(serde_json::Value::Null);
            } else {
                result.push(serde_json::Value::Number(v.into()));
            }
            continue;
        }
        let sid = src_ids.get(row).copied().unwrap_or(0) as usize;
        let v = if sid < dict_count {
            mode_values[sid]
        } else {
            i64::MIN
        };
        if v == i64::MIN {
            result.push(serde_json::Value::Null);
        } else {
            result.push(serde_json::Value::Number(v.into()));
        }
    }
    Ok(Some(result))
}

fn decode_raw_json(payload: &[u8]) -> Result<Vec<serde_json::Value>> {
    let frame = decode_raw_payload(payload)?;
    let raw = zstd_decode_presized(frame)
        .map_err(|e| StorageError::Other(anyhow::anyhow!("raw zstd decode: {e}")))?;
    serde_json::from_slice(&raw)
        .map_err(|e| StorageError::Other(anyhow::anyhow!("raw json decode: {e}")))
}

/// Locate the zstd frame inside a `RAW_JSON` payload in either form (see
/// the module docs): form 0 is the frame itself; form 1 is
/// `[1][level][window_log][frame]`.
fn decode_raw_payload(payload: &[u8]) -> Result<&[u8]> {
    if payload.first() == Some(&1) {
        payload
            .get(3..)
            .ok_or_else(|| StorageError::Other(anyhow::anyhow!("raw long-form header truncated")))
    } else {
        Ok(payload)
    }
}

#[cfg(test)]
thread_local! {
    /// Tests: decode every column into `Value`s, the pre-#2917 path, to
    /// compare its bytes with the row-text path.
    static FORCE_VALUE_DECODE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
fn force_value_decode() -> bool {
    FORCE_VALUE_DECODE.with(std::cell::Cell::get)
}

#[cfg(not(test))]
fn force_value_decode() -> bool {
    false
}

/// [`decode_stored`] through the pre-#2917 `Value` path, for tests.
#[cfg(test)]
fn decode_stored_via_values(bytes: &[u8]) -> Result<Vec<u8>> {
    FORCE_VALUE_DECODE.with(|f| f.set(true));
    let out = decode_stored(bytes);
    FORCE_VALUE_DECODE.with(|f| f.set(false));
    out
}

/// `RAW_JSON` column text (`[row,row,…]`) without parsing it (#2917).
fn decode_raw_json_text(payload: &[u8]) -> Result<Vec<u8>> {
    let frame = decode_raw_payload(payload)?;
    zstd_decode_presized(frame)
        .map_err(|e| StorageError::Other(anyhow::anyhow!("raw zstd decode: {e}")))
}

/// `LZ4_JSON` column text without parsing it (#2917).
fn decode_lz4_json_text(payload: &[u8]) -> Result<Vec<u8>> {
    lz4_flex::decompress_size_prepended(payload)
        .map_err(|e| StorageError::Other(anyhow::anyhow!("lz4 decode: {e}")))
}

/// One decoded stored column: parsed values, or a JSON column kept as the
/// text of its rows (#2917).
enum DecodedColumn {
    Values(Vec<serde_json::Value>),
    Text(std::sync::Arc<JsonRows>),
}

/// A JSON column's decompressed `[row,row,…]` text and each row's byte
/// range in it (#2917). The encoder writes every row as `serde_json`'s
/// compact serialisation of its value, so copying a row's bytes into the
/// reassembled document gives the same bytes as parsing it and writing the
/// `Value` back — without the `Value`, which for a 1024-d vector row is
/// 1024 numbers on the heap.
struct JsonRows {
    text: Vec<u8>,
    rows: Vec<(usize, usize)>,
}

impl JsonRows {
    fn from_text(text: Vec<u8>) -> Result<Self> {
        let rows = {
            let raws: Vec<&serde_json::value::RawValue> = serde_json::from_slice(&text)
                .map_err(|e| StorageError::Other(anyhow::anyhow!("raw json decode: {e}")))?;
            let base = text.as_ptr() as usize;
            raws.iter()
                .map(|raw| {
                    let start = raw.get().as_ptr() as usize - base;
                    (start, start + raw.get().len())
                })
                .collect()
        };
        Ok(Self { text, rows })
    }

    /// Row `doc`'s JSON text; `None` past the end (read as null, like a
    /// short parsed column).
    fn row(&self, doc: usize) -> Option<&[u8]> {
        self.rows
            .get(doc)
            .map(|&(start, end)| &self.text[start..end])
    }

    fn to_values(&self) -> Result<Vec<serde_json::Value>> {
        serde_json::from_slice(&self.text)
            .map_err(|e| StorageError::Other(anyhow::anyhow!("raw json decode: {e}")))
    }
}

fn decode_lz4_json(payload: &[u8]) -> Result<Vec<serde_json::Value>> {
    let raw = lz4_flex::decompress_size_prepended(payload)
        .map_err(|e| StorageError::Other(anyhow::anyhow!("lz4 decode: {e}")))?;
    serde_json::from_slice(&raw)
        .map_err(|e| StorageError::Other(anyhow::anyhow!("lz4 json decode: {e}")))
}

// ── Bit-pack helpers ──────────────────────────────────────────────────────

fn bitpack_u32(ids: &[u32], bit_width: u8) -> Vec<u8> {
    if bit_width == 0 {
        return Vec::new();
    }
    let bw = bit_width as usize;
    let total_bits = ids.len() * bw;
    let total_bytes = total_bits.div_ceil(8);
    let mut out = vec![0u8; total_bytes];
    let mut bit_pos = 0usize;
    for &id in ids {
        let val = id as u64 & ((1u64 << bw) - 1);
        let byte_ix = bit_pos / 8;
        let shift = bit_pos % 8;
        let combined = val << shift;
        // Write up to 64 bits starting at byte_ix.
        let n_bytes = (bw + shift).div_ceil(8).min(total_bytes - byte_ix);
        for i in 0..n_bytes {
            out[byte_ix + i] |= ((combined >> (i * 8)) & 0xFF) as u8;
        }
        bit_pos += bw;
    }
    out
}

fn bitunpack_u32(packed: &[u8], bit_width: u8, count: usize) -> Vec<u32> {
    if bit_width == 0 {
        return vec![0; count];
    }
    let bw = bit_width as usize;
    let mask = (1u64 << bw) - 1;
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let bit_pos = i * bw;
        let byte_ix = bit_pos / 8;
        let shift = bit_pos % 8;
        let mut combined: u64 = 0;
        let n_bytes = (bw + shift).div_ceil(8).min(packed.len() - byte_ix);
        for j in 0..n_bytes {
            combined |= (packed[byte_ix + j] as u64) << (j * 8);
        }
        let val = (combined >> shift) & mask;
        out.push(val as u32);
    }
    out
}

// ── Varint / zigzag helpers ───────────────────────────────────────────────

fn write_varint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let b = (v & 0x7F) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            break;
        }
        out.push(b | 0x80);
    }
}

fn read_varint(data: &[u8], pos: &mut usize) -> Result<u64> {
    let mut v = 0u64;
    let mut shift = 0u32;
    while *pos < data.len() && shift < 64 {
        let b = data[*pos];
        *pos += 1;
        if shift == 63 && b & 0x7e != 0 {
            return Err(StorageError::Other(anyhow::anyhow!("varint overflow")));
        }
        v |= ((b & 0x7F) as u64) << shift;
        if b & 0x80 == 0 {
            return Ok(v);
        }
        shift += 7;
    }
    Err(StorageError::Other(anyhow::anyhow!(
        "truncated or overlong varint"
    )))
}

fn write_zigzag_i64(out: &mut Vec<u8>, v: i64) {
    let z = ((v << 1) ^ (v >> 63)) as u64;
    write_varint(out, z);
}

fn read_zigzag_i64(data: &[u8], pos: &mut usize) -> Result<i64> {
    let z = read_varint(data, pos)?;
    Ok(((z >> 1) as i64) ^ -((z & 1) as i64))
}

// ── Tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// #2917: the chunked sizing of the v1 "never worse" check only skips
    /// the full LZ4 build when the exact comparison would have kept the
    /// columnar blob too, and always compares exactly at one chunk or less.
    #[test]
    fn v1_lz4_check_skips_only_when_v1_cannot_win_2917() {
        // Poorly compressible JSON-ish bytes (vector-row shape): LZ4 output
        // is a large fraction of the input.
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut input = Vec::with_capacity(12 * 1024 * 1024);
        input.push(b'[');
        while input.len() < 12 * 1024 * 1024 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            input.extend_from_slice(
                format!("{:.6},", (state % 2_000_000) as f64 / 1e6 - 1.0).as_bytes(),
            );
        }
        input.push(b']');
        let exact = encode_stored_lz4(&input).len();
        // A columnar blob far smaller than v1: skipped, and exact agrees.
        let small = exact / 2;
        assert!(!v1_lz4_may_be_smaller(&input, small));
        assert!(exact >= small);
        // A columnar blob larger than v1: must compare exactly.
        assert!(v1_lz4_may_be_smaller(&input, exact + 1));
        assert!(v1_lz4_may_be_smaller(&input, exact * 2));
        // Within the allowance of v1's size: compares exactly.
        assert!(v1_lz4_may_be_smaller(&input, exact - exact / 64));
        // One chunk or less: always exact, whatever the sizes.
        let one_chunk = &input[..V1_LZ4_CHECK_CHUNK];
        assert!(v1_lz4_may_be_smaller(one_chunk, 1));
        // Highly compressible input: v1 is tiny, so it is always compared.
        let repetitive = b"{\"a\":1},".repeat(2 * 1024 * 1024);
        let exact = encode_stored_lz4(&repetitive).len();
        assert!(v1_lz4_may_be_smaller(&repetitive, exact + 1));
    }

    /// #2917: the in-place v1 encode writes the same bytes as the magic
    /// followed by `lz4_flex::compress_prepend_size`, the form it replaced.
    #[test]
    fn in_place_lz4_encode_matches_the_prepend_size_form_2917() {
        let mut inputs: Vec<Vec<u8>> = vec![Vec::new(), b"x".to_vec(), b"[]".to_vec()];
        inputs.push(
            serde_json::to_vec(
                &(0..3000)
                    .map(|i| json!({"_id": format!("d{i}"), "_seq_no": i, "_source": {"v": [i, i % 7]}}))
                    .collect::<Vec<_>>(),
            )
            .unwrap(),
        );
        inputs.push(
            (0..200_000u32)
                .map(|i| (i.wrapping_mul(2654435761) >> 13) as u8)
                .collect(),
        );
        for input in inputs {
            let mut expected = STORED_LZ4_MAGIC.to_vec();
            expected.extend_from_slice(&lz4_flex::compress_prepend_size(&input));
            let encoded = encode_stored_lz4(&input);
            assert_eq!(encoded, expected, "input of {} bytes", input.len());
            assert_eq!(encoded.capacity(), encoded.len());
        }
    }

    // ── #1122/#2433: derived semantic vectors are not persisted ──────────

    fn semantic_docs(n: usize) -> Vec<serde_json::Value> {
        (0..n)
            .map(|i| {
                let text = if i.is_multiple_of(9) {
                    format!("doc {i} {}", "storage vectors merge segment ".repeat(40))
                } else {
                    format!("doc {i} quarterly liquidity ledger {}", i * 31)
                };
                let mut source = derived_vectors::tests::ingested(&text, 16);
                source["n"] = json!(i);
                json!({"_id": i.to_string(), "_seq_no": i, "_source": source})
            })
            .collect()
    }

    fn sources(json_bytes: &[u8]) -> Vec<serde_json::Value> {
        let docs: Vec<serde_json::Value> = serde_json::from_slice(json_bytes).unwrap();
        docs.into_iter().map(|d| d["_source"].clone()).collect()
    }

    #[test]
    fn derived_vectors_round_trip_through_both_encoders() {
        let docs = semantic_docs(300);
        let raw = serde_json::to_vec(&docs).unwrap();
        let refs: Vec<(String, u64)> = (0..docs.len()).map(|i| (i.to_string(), i as u64)).collect();
        let tuples: Vec<(&str, u64, &serde_json::Value)> = docs
            .iter()
            .zip(&refs)
            .map(|(d, (id, seq))| (id.as_str(), *seq, &d["_source"]))
            .collect();
        let from_json = encode_stored_v2(&raw);
        let from_values = encode_stored_v2_from_values_nojson(&tuples);
        let unstripped_len = raw.len();
        for encoded in [&from_json, &from_values] {
            assert!(is_columnar_stored_magic(encoded));
            let names = stored_v2_source_column_names(encoded).unwrap().unwrap();
            assert!(names.iter().any(|n| n == "body_vector"));
            assert!(names.iter().any(|n| n == "body_vector_chunks"));
            assert_eq!(sources(&decode_stored(encoded).unwrap()), sources(&raw));
            let preserved = decode_stored_preserving_derived(encoded).unwrap();
            assert!(preserved.len() < unstripped_len);
            for source in sources(&preserved) {
                assert!(source.get("body_vector").is_none());
                assert!(source.get("body_vector_chunks").is_none());
                assert!(derived_vectors::is_stripped(
                    &source[&format!("{}body_vector", derived_vectors::PASSAGE_METADATA_PREFIX)]
                ));
            }
        }
        assert_eq!(
            decode_stored(&from_json).unwrap(),
            decode_stored(&from_values).unwrap()
        );
    }

    #[test]
    fn derived_vectors_keep_projection_rows_and_knn() {
        let docs = semantic_docs(200);
        let raw = serde_json::to_vec(&docs).unwrap();
        let encoded = encode_stored_v2(&raw);
        let originals = sources(&raw);

        let with_vec = decode_stored_keeping(&encoded, &|n| n == "body_vector" || n == "n")
            .unwrap()
            .unwrap();
        for (got, want) in sources(&with_vec).iter().zip(&originals) {
            assert_eq!(got.as_object().unwrap().len(), 2, "{got}");
            assert_eq!(got["body_vector"], want["body_vector"]);
        }
        let without = decode_stored_keeping(&encoded, &|n| n == "n")
            .unwrap()
            .unwrap();
        for got in sources(&without) {
            assert_eq!(got.as_object().unwrap().len(), 1, "{got}");
        }

        let ordinals = [0usize, 5, 9, 199];
        match row_hydration::decode_stored_v2_rows(&encoded, &ordinals).unwrap() {
            row_hydration::StoredV2RowHydrationResult::Hydrated { rows, .. } => {
                for row in rows {
                    assert_eq!(
                        serde_json::Value::Object(row.source),
                        originals[row.ordinal]
                    );
                }
            }
            other => panic!("unexpected {other:?}"),
        }
        match row_hydration::decode_stored_v2_rows_projected(
            &encoded,
            &ordinals,
            &["body_vector_chunks"],
        )
        .unwrap()
        {
            row_hydration::StoredV2RowHydrationResult::Hydrated { rows, .. } => {
                for row in rows {
                    let want = originals[row.ordinal].get("body_vector_chunks");
                    assert_eq!(row.source.get("body_vector_chunks"), want);
                    assert!(row.source.len() <= 1, "{:?}", row.source);
                }
            }
            other => panic!("unexpected {other:?}"),
        }

        match decode_stored_v2_knn_projection(&encoded, "body_vector", Some("body_vector_chunks"))
            .unwrap()
        {
            StoredV2KnnProjectionResult::Projected(projection) => {
                assert_eq!(projection.num_docs, 200);
                let chunks = projection.vector_chunks.unwrap();
                for (i, want) in originals.iter().enumerate() {
                    assert_eq!(projection.ids[i].as_deref(), Some(i.to_string().as_str()));
                    assert_eq!(
                        projection.vectors[i],
                        derived_vectors::vector_f32(&want["body_vector"])
                    );
                    let want_chunks = want.get("body_vector_chunks").map(|c| {
                        c.as_array()
                            .unwrap()
                            .iter()
                            .map(|v| derived_vectors::vector_f32(v).unwrap())
                            .collect::<Vec<_>>()
                    });
                    assert_eq!(chunks[i], want_chunks);
                }
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn derived_vectors_legacy_and_foreign_rows_are_untouched() {
        // A segment written before the strip (or with the opt-out) has the
        // vectors as ordinary columns and decodes unchanged.
        let mut docs = semantic_docs(150);
        // Foreign vector: not what the lexical embedder derives.
        docs[3]["_source"]["body_vector"] = json!([0.5, 0.5]);
        let raw = serde_json::to_vec(&docs).unwrap();
        let encoded = encode_stored_v2(&raw);
        let preserved = sources(&decode_stored_preserving_derived(&encoded).unwrap());
        assert_eq!(preserved[3]["body_vector"], json!([0.5, 0.5]));
        assert!(preserved[4].get("body_vector").is_none());
        assert_eq!(sources(&decode_stored(&encoded).unwrap()), sources(&raw));

        // Small (LZ4) sections keep vectors and pass through unchanged.
        let small = serde_json::to_vec(&semantic_docs(3)).unwrap();
        let lz4 = encode_stored_v2(&small);
        assert_eq!(decode_stored(&lz4).unwrap(), small);
        // A marked LZ4 section (merge output of stripped rows) rehydrates.
        let marked: Vec<serde_json::Value> =
            sources(&decode_stored_preserving_derived(&encoded).unwrap())
                .into_iter()
                .take(3)
                .enumerate()
                .map(|(i, s)| json!({"_id": i.to_string(), "_seq_no": i, "_source": s}))
                .collect();
        let marked_lz4 = encode_stored_lz4(&serde_json::to_vec(&marked).unwrap());
        let want: Vec<serde_json::Value> = sources(&raw).into_iter().take(3).collect();
        assert_eq!(sources(&decode_stored(&marked_lz4).unwrap()), want);
    }

    #[test]
    fn lz4_roundtrip() {
        let raw = br#"[{"_id":"a","_source":{"msg":"hello world"}}]"#;
        let encoded = encode_stored_lz4(raw);
        assert_eq!(&encoded[..4], STORED_LZ4_MAGIC);
        let decoded = decode_stored(&encoded).unwrap();
        assert_eq!(&decoded, raw);
    }

    #[test]
    fn uncompressed_passthrough() {
        let raw = br#"[{"_id":"a"}]"#;
        let decoded = decode_stored(raw).unwrap();
        assert_eq!(&decoded, raw);
    }

    /// #415: an explicit `null` in `_source` must survive the ZBS2 columnar
    /// round-trip, and an absent key must NOT be resurrected as null. The
    /// encoder collapses a present-null (`Some(&Null)`) and an absent field
    /// (`None`) to the same column NULL, and the decoder drops every null, so
    /// on a columnar/merged segment `{"a":..,"b":null}` silently loses `b`.
    #[test]
    fn v2_columnar_preserves_explicit_null_source_keys() {
        // Low-cardinality docs so the columnar codec wins over the LZ4 fallback
        // and we exercise the ZBS2 path where the loss happens. doc-0 carries a
        // *present* explicit null `b`; the rest omit `b` entirely.
        let mut docs: Vec<serde_json::Value> = Vec::new();
        docs.push(json!({ "_id": "0", "_seq_no": 0, "_source": { "a": "x", "b": null } }));
        for i in 1..400u64 {
            docs.push(json!({ "_id": i.to_string(), "_seq_no": i, "_source": { "a": "x" } }));
        }
        let raw = serde_json::to_vec(&docs).unwrap();
        let encoded = encode_stored_v2(&raw);
        assert_eq!(
            &encoded[..4],
            STORED_V3_MAGIC,
            "a segment with a present explicit null must be wrapped as ZBS3 (#415)"
        );

        let decoded = decode_stored(&encoded).unwrap();
        let got: Vec<serde_json::Value> = serde_json::from_slice(&decoded).unwrap();

        assert_eq!(
            got[0]["_source"].get("b"),
            Some(&serde_json::Value::Null),
            "explicit null key `b` must survive the columnar round-trip: {}",
            String::from_utf8_lossy(&decoded)
        );
        assert!(
            got[1]["_source"].get("b").is_none(),
            "an absent key must not be resurrected as null: {}",
            String::from_utf8_lossy(&decoded)
        );

        // Bounded-wrap contract: an otherwise-identical segment with NO present
        // nulls must stay byte-identical ZBS2 (no downgrade impact, flush parity).
        let null_free: Vec<serde_json::Value> = (0..400u64)
            .map(|i| json!({ "_id": i.to_string(), "_seq_no": i, "_source": { "a": "x" } }))
            .collect();
        let encoded_free = encode_stored_v2(&serde_json::to_vec(&null_free).unwrap());
        assert_ne!(
            &encoded_free[..4],
            STORED_V3_MAGIC,
            "a null-free segment must NOT be wrapped as ZBS3"
        );
        assert!(
            is_columnar_stored_magic(&encoded_free),
            "null-free segments stay columnar (ZBS2 or ZBS4)"
        );
    }

    #[test]
    fn v3_present_null_encoders_are_byte_identical() {
        // #415 flush-parity: the JSON re-parse path and the from-values path
        // must emit byte-identical ZBS3, including the sorted present-null
        // sidecar, even though they discover the nulls in different orders.
        let docs: Vec<serde_json::Value> = (0..400u64)
            .map(|i| {
                if i % 7 == 0 {
                    // Two present nulls whose source key order (`z` before `b`)
                    // differs from column order to exercise the sort.
                    json!({ "_id": i.to_string(), "_seq_no": i, "_source": { "a": "x", "z": null, "b": null } })
                } else {
                    json!({ "_id": i.to_string(), "_seq_no": i, "_source": { "a": "x" } })
                }
            })
            .collect();
        let raw = serde_json::to_vec(&docs).unwrap();
        let from_json = encode_stored_v2(&raw);
        assert_eq!(&from_json[..4], STORED_V3_MAGIC);

        let values: Vec<(&str, u64, serde_json::Value)> = docs
            .iter()
            .map(|d| {
                (
                    d["_id"].as_str().unwrap(),
                    d["_seq_no"].as_u64().unwrap(),
                    d["_source"].clone(),
                )
            })
            .collect();
        let refs: Vec<(&str, u64, &serde_json::Value)> = values
            .iter()
            .map(|(id, seq, src)| (*id, *seq, src))
            .collect();
        let from_values = encode_stored_v2_from_values(&raw, &refs);
        assert_eq!(
            from_json, from_values,
            "the two ZBS3 encoders must be byte-identical (flush parity)"
        );

        // And the present nulls round-trip through both.
        let got: Vec<serde_json::Value> =
            serde_json::from_slice(&decode_stored(&from_values).unwrap()).unwrap();
        assert_eq!(got[0]["_source"].get("z"), Some(&serde_json::Value::Null));
        assert_eq!(got[0]["_source"].get("b"), Some(&serde_json::Value::Null));
        assert!(got[1]["_source"].get("z").is_none());
    }

    /// #950 (fix part 2): the reassembly serialises one document at a time
    /// instead of accumulating a second full `Value` universe.  Downstream
    /// consumers (`brace_walk_offsets`, `extract_stored_id`) walk the output
    /// bytes blind, so the output must stay EXACTLY the canonical JSON array —
    /// framing intact and every document fully equal (not spot-checked),
    /// including escapes, unicode, control characters, nested structures,
    /// floats, and present-null keys.
    #[test]
    fn v2_decode_streaming_output_is_canonical_for_nasty_docs() {
        let mut docs: Vec<serde_json::Value> = Vec::new();
        for i in 0..64u64 {
            let mut source = json!({
                "quote": format!("said \"hi\" {}", i),
                "unicode": "héllo → 世界 ✓",
                "backslash": "C:\\path\\to",
                "control": "\u{0007}\n\t",
                "nested": { "deep": [1, 2, { "deeper": true }] },
                "float": 0.010127 + i as f64,
                "empty_str": "",
            });
            if i % 3 == 0 {
                source["opt"] = serde_json::Value::Null;
            }
            docs.push(json!({
                "_id": format!("id-\"{}\"", i),
                "_seq_no": i,
                "_source": source,
            }));
        }
        let raw = serde_json::to_vec(&docs).unwrap();
        let encoded = encode_stored_v2(&raw);
        let decoded = decode_stored(&encoded).unwrap();
        // Array framing: downstream walks these bytes blind.
        assert_eq!(decoded.first(), Some(&b'['), "output must open the array");
        assert_eq!(decoded.last(), Some(&b']'), "output must close the array");
        let got: Vec<serde_json::Value> = serde_json::from_slice(&decoded).unwrap();
        assert_eq!(got.len(), docs.len());
        for (g, w) in got.iter().zip(docs.iter()) {
            assert_eq!(
                g,
                w,
                "full-document mismatch in streamed output: {}",
                String::from_utf8_lossy(&decoded)
            );
        }
    }

    /// #950 (fix part 1): the column-projected decoder must serve `_id`
    /// from both ZBS2 and ZBS3 payloads, refuse legacy LZ4/v1 sections with
    /// `NotV2` (so callers fall back to the compatibility decoder), and
    /// never decode unrequested columns.
    #[test]
    fn stored_projection_serves_ids_from_v2_and_v3_and_refuses_legacy() {
        let docs: Vec<serde_json::Value> = (0..400u64)
            .map(|i| {
                if i % 5 == 0 {
                    json!({ "_id": format!("d{}", i), "_seq_no": i, "_source": { "opt": null, "path": "/x" } })
                } else {
                    json!({ "_id": format!("d{}", i), "_seq_no": i, "_source": { "path": "/x" } })
                }
            })
            .collect();
        let v3 = encode_stored_v2(&serde_json::to_vec(&docs).unwrap());
        assert_eq!(&v3[..4], STORED_V3_MAGIC, "present nulls must wrap as ZBS3");
        match decode_stored_projection(&v3, &["__id"]).unwrap() {
            StoredV2ProjectionResult::Projected(p) => {
                assert_eq!(p.num_docs, docs.len());
                let ids = p.columns.get("__id").expect("`__id` column must project");
                assert_eq!(ids.len(), docs.len());
                for (i, id) in ids.iter().enumerate() {
                    assert_eq!(id.as_str(), Some(format!("d{}", i).as_str()), "row {i}");
                }
                assert!(
                    !p.columns.contains_key("path"),
                    "unrequested columns must not be decoded"
                );
            }
            StoredV2ProjectionResult::NotV2 => panic!("ZBS3 payload must project"),
        }

        let null_free: Vec<serde_json::Value> = (0..400u64)
            .map(|i| json!({ "_id": format!("d{}", i), "_seq_no": i, "_source": { "path": "/x" } }))
            .collect();
        let v2 = encode_stored_v2(&serde_json::to_vec(&null_free).unwrap());
        assert_ne!(&v2[..4], STORED_V3_MAGIC, "null-free stays unwrapped");
        assert!(is_columnar_stored_magic(&v2));
        match decode_stored_projection(&v2, &["__id"]).unwrap() {
            StoredV2ProjectionResult::Projected(p) => {
                let ids = p.columns.get("__id").expect("`__id` column must project");
                assert_eq!(ids.len(), null_free.len());
                assert_eq!(ids[399].as_str(), Some("d399"));
            }
            StoredV2ProjectionResult::NotV2 => panic!("ZBS2 payload must project"),
        }

        // A legacy (non-columnar) section reports NotV2 so the engine falls
        // back to the full compatibility decoder instead of failing.
        let raw_legacy = br#"[{"_id":"a","_seq_no":1,"_source":{"m":"x"}}]"#;
        match decode_stored_projection(raw_legacy, &["__id"]).unwrap() {
            StoredV2ProjectionResult::NotV2 => {}
            StoredV2ProjectionResult::Projected(_) => {
                panic!("legacy section must not claim to project")
            }
        }
    }

    #[test]
    fn v3_retained_bound_routes_through_inner_zbs2_estimator() {
        // #538: a null-bearing segment is ZBS3. Its retained upper bound must be
        // computed via the columnar estimator on the inner ZBS2 blob — NOT the
        // compressed-bytes fallback (which would badly under-estimate the
        // re-inflated JSON). Assert the ZBS3 bound equals the inner ZBS2 bound;
        // this fails-before with the pre-#538 code, where a ZBS3 blob hit the
        // else branch and returned ~compressed bytes.len(). Robust whether the
        // estimator is finite or fails closed (Some==Some or None==None).
        let docs: Vec<serde_json::Value> = (0..400u64)
            .map(|i| {
                if i % 5 == 0 {
                    json!({ "_id": i.to_string(), "_seq_no": i, "_source": { "a": "x", "nullable_field": null } })
                } else {
                    json!({ "_id": i.to_string(), "_seq_no": i, "_source": { "a": "x" } })
                }
            })
            .collect();
        let encoded = encode_stored_v2(&serde_json::to_vec(&docs).unwrap());
        assert_eq!(
            &encoded[..4],
            STORED_V3_MAGIC,
            "must exercise the ZBS3 path"
        );

        let (_present_nulls, inner) = split_stored_v3(&encoded).unwrap();
        let zbs3_bound = stored_slices_retained_upper_bound(&encoded, docs.len() as u64).unwrap();
        let inner_bound = stored_slices_retained_upper_bound(inner, docs.len() as u64).unwrap();
        assert_eq!(
            zbs3_bound, inner_bound,
            "ZBS3 retained bound must route through the inner ZBS2 estimator (#538)"
        );

        // When the estimator is finite it must remain a true UPPER bound over the
        // re-inflated JSON that re-inserts the present-null keys.
        if let Some(bound) = zbs3_bound {
            let decoded = decode_stored(&encoded).unwrap();
            assert!(
                bound >= decoded.len() as u64,
                "retained bound {bound} must be >= actual decoded length {} (#538)",
                decoded.len()
            );
        }
    }

    fn projection_fixture() -> (Vec<serde_json::Value>, Vec<u8>) {
        let docs: Vec<_> = (0..256)
            .map(|i| {
                json!({
                    "_id": format!("doc-{i}"),
                    "_seq_no": i,
                    "_source": {
                        "category": if i % 2 == 0 { "even" } else { "odd" },
                        "embedding": [i as f64 / 10.0, 0.25, -0.5],
                        "embedding_chunks": [
                            [i as f64 / 10.0, 0.25, -0.5],
                            [-0.0, 1.25e-10, -2]
                        ],
                        "large_unrequested": "the same payload repeated to compress well"
                    }
                })
            })
            .collect();
        let encoded = encode_stored_v2(&serde_json::to_vec(&docs).unwrap());
        assert!(is_columnar_stored_magic(&encoded));
        (docs, encoded)
    }

    fn handcrafted_v2(num_docs: u32, columns: &[(&str, u8, Vec<u8>)]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(STORED_V2_MAGIC);
        out.write_u32::<LittleEndian>(num_docs).unwrap();
        out.write_u32::<LittleEndian>(columns.len() as u32).unwrap();
        for (name, codec, payload) in columns {
            out.write_u16::<LittleEndian>(name.len() as u16).unwrap();
            out.extend_from_slice(name.as_bytes());
            out.push(*codec);
            out.write_u32::<LittleEndian>(payload.len() as u32).unwrap();
            out.extend_from_slice(payload);
        }
        out
    }

    fn raw_cross_dep(source_index: u32) -> Vec<u8> {
        let mut payload = vec![0];
        payload.write_u32::<LittleEndian>(source_index).unwrap();
        payload
    }

    fn valid_cross_dep(source_index: u32, mode: i64) -> Vec<u8> {
        let mut payload = raw_cross_dep(source_index);
        payload.write_u32::<LittleEndian>(1).unwrap();
        payload.write_i64::<LittleEndian>(mode).unwrap();
        payload.write_u32::<LittleEndian>(0).unwrap();
        payload
    }

    fn lz4_json(value: &serde_json::Value) -> Vec<u8> {
        lz4_flex::compress_prepend_size(&serde_json::to_vec(value).unwrap())
    }

    fn dict_bitpack_with_content_sizes(entries: &[serde_json::Value], ids: &[u32]) -> Vec<u8> {
        let bit_width = if entries.is_empty() {
            1
        } else {
            32 - (entries.len() as u32).leading_zeros() as u8
        };
        let dict =
            zstd::bulk::compress(&serde_json::to_vec(entries).unwrap(), STORED_ZSTD_LEVEL).unwrap();
        let packed = zstd::bulk::compress(&bitpack_u32(ids, bit_width), STORED_ZSTD_LEVEL).unwrap();
        let mut out = Vec::new();
        out.write_u32::<LittleEndian>(entries.len() as u32).unwrap();
        out.push(bit_width);
        out.write_u32::<LittleEndian>(dict.len() as u32).unwrap();
        out.extend_from_slice(&dict);
        out.write_u32::<LittleEndian>(ids.len() as u32).unwrap();
        out.write_u32::<LittleEndian>(packed.len() as u32).unwrap();
        out.extend_from_slice(&packed);
        out
    }

    fn typed_fixture_with_columns(
        num_docs: usize,
        vector_codec: ColCodec,
        vector_payload: Vec<u8>,
        chunks: Option<(ColCodec, Vec<u8>)>,
    ) -> Vec<u8> {
        let ids = json!((0..num_docs).map(|i| format!("id-{i}")).collect::<Vec<_>>());
        let seq = json!((0..num_docs).collect::<Vec<_>>());
        let mut columns = vec![
            ("__id", ColCodec::Lz4Json as u8, lz4_json(&ids)),
            ("__seq_no", ColCodec::Lz4Json as u8, lz4_json(&seq)),
            ("embedding", vector_codec as u8, vector_payload),
        ];
        if let Some((codec, payload)) = chunks {
            columns.push(("embedding_chunks", codec as u8, payload));
        }
        handcrafted_v2(num_docs as u32, &columns)
    }

    #[test]
    fn retained_upper_bound_covers_real_decode_and_all_v2_codecs() {
        let num_docs = 4usize;
        let ids = json!(["a", "b", "a", "b"]);
        let raw_values = json!([
            {"nested": [1, 2]},
            null,
            {"nested": [3]},
            {"text": "longer"}
        ]);
        let raw_payload =
            zstd::bulk::compress(&serde_json::to_vec(&raw_values).unwrap(), STORED_ZSTD_LEVEL)
                .unwrap();
        let dict_payload =
            dict_bitpack_with_content_sizes(&[json!("east"), json!("west")], &[0, 1, 0, 1]);
        let encoded = handcrafted_v2(
            num_docs as u32,
            &[
                ("__id", ColCodec::Lz4Json as u8, lz4_json(&ids)),
                (
                    "__seq_no",
                    ColCodec::Constant as u8,
                    serde_json::to_vec(&json!(7)).unwrap(),
                ),
                ("raw", ColCodec::RawJson as u8, raw_payload),
                ("region", ColCodec::DictBitpack as u8, dict_payload),
                (
                    "amount",
                    ColCodec::CrossDep as u8,
                    valid_cross_dep(3, i64::MIN),
                ),
            ],
        );
        let decoded = decode_stored(&encoded).unwrap();
        let bound = stored_slices_retained_upper_bound(&encoded, num_docs as u64)
            .unwrap()
            .unwrap();
        let actual_retained = decoded.len() as u64 + num_docs as u64 * 8 + 64;
        assert!(
            bound >= actual_retained,
            "bound {bound} < actual retained {actual_retained}"
        );

        let legacy = encode_stored_lz4(&decoded);
        assert!(
            stored_slices_retained_upper_bound(&legacy, num_docs as u64)
                .unwrap()
                .unwrap()
                >= actual_retained
        );
        assert!(stored_slices_retained_upper_bound(&encoded, 5).is_err());
    }

    #[test]
    fn retained_upper_bound_fails_closed_for_unknown_zstd_content_size() {
        let values = serde_json::to_vec(&json!(["a", "b"])).unwrap();
        let mut encoder = zstd::stream::Encoder::new(Vec::new(), STORED_ZSTD_LEVEL).unwrap();
        encoder.include_contentsize(false).unwrap();
        encoder.write_all(&values).unwrap();
        let payload = encoder.finish().unwrap();
        assert_eq!(
            zstd::zstd_safe::get_frame_content_size(&payload).unwrap(),
            None
        );
        let encoded = handcrafted_v2(
            2,
            &[
                ("__id", ColCodec::RawJson as u8, payload),
                (
                    "__seq_no",
                    ColCodec::Constant as u8,
                    serde_json::to_vec(&json!(1)).unwrap(),
                ),
            ],
        );
        assert_eq!(
            stored_slices_retained_upper_bound(&encoded, 2).unwrap(),
            None
        );

        let first = zstd::bulk::compress(&values, STORED_ZSTD_LEVEL).unwrap();
        let second = zstd::bulk::compress(b"[]", STORED_ZSTD_LEVEL).unwrap();
        let concatenated = handcrafted_v2(
            2,
            &[
                ("__id", ColCodec::RawJson as u8, [first, second].concat()),
                (
                    "__seq_no",
                    ColCodec::Constant as u8,
                    serde_json::to_vec(&json!(1)).unwrap(),
                ),
            ],
        );
        assert!(stored_slices_retained_upper_bound(&concatenated, 2).is_err());
    }

    #[test]
    fn v2_projection_decodes_only_requested_columns_with_full_decode_parity() {
        let (docs, encoded) = projection_fixture();
        let StoredV2ProjectionResult::Projected(projected) =
            decode_stored_v2_projection(&encoded, &["__id", "embedding"]).unwrap()
        else {
            panic!("fixture should support projection");
        };
        assert_eq!(projected.num_docs, docs.len());
        assert_eq!(projected.columns.len(), 2);
        assert!(!projected.columns.contains_key("large_unrequested"));
        for (row, expected) in docs.iter().enumerate() {
            assert_eq!(projected.columns["__id"][row], expected["_id"]);
            assert_eq!(
                projected.columns["embedding"][row],
                expected["_source"]["embedding"]
            );
        }
        let StoredV2ProjectionResult::Projected(seq_projection) =
            decode_stored_v2_projection(&encoded, &["__seq_no"]).unwrap()
        else {
            panic!("CROSS_DEP sequence column should resolve");
        };
        for (row, expected) in docs.iter().enumerate() {
            assert_eq!(seq_projection.columns["__seq_no"][row], expected["_seq_no"]);
        }
    }

    #[test]
    fn source_column_names_list_the_directory_without_identity_columns() {
        let (_, encoded) = projection_fixture();
        assert_eq!(
            stored_v2_source_column_names(&encoded).unwrap(),
            Some(vec![
                "category".to_string(),
                "embedding".to_string(),
                "embedding_chunks".to_string(),
                "large_unrequested".to_string(),
            ])
        );
        let wrapped = wrap_stored_v3(encoded, vec![(0, 2)]);
        assert_eq!(&wrapped[..4], STORED_V3_MAGIC);
        assert_eq!(
            stored_v2_source_column_names(&wrapped)
                .unwrap()
                .map(|names| names.len()),
            Some(4)
        );
        let legacy = encode_stored_lz4(br#"[{"_id":"a","_seq_no":0,"_source":{}}]"#);
        assert_eq!(stored_v2_source_column_names(&legacy).unwrap(), None);
    }

    #[test]
    fn v2_projection_does_not_decode_unrequested_payload() {
        let (_, mut encoded) = projection_fixture();
        let (payload_offset, payload_len) = {
            let directory = parse_v2_directory(&encoded[4..]).unwrap();
            let column = directory
                .columns
                .iter()
                .find(|column| column.name == "large_unrequested")
                .unwrap();
            (
                column.payload.as_ptr() as usize - encoded.as_ptr() as usize,
                column.payload.len(),
            )
        };
        encoded[payload_offset + payload_len / 2] ^= 0xff;

        let StoredV2ProjectionResult::Projected(projected) =
            decode_stored_v2_projection(&encoded, &["__id"]).unwrap()
        else {
            panic!("an unrelated corrupt payload must not be decoded");
        };
        assert_eq!(projected.columns["__id"].len(), 256);
        assert!(
            decode_stored(&encoded).is_err(),
            "the full decoder must still observe corrupt unrequested payloads"
        );
    }

    #[test]
    fn v2_knn_projection_resolves_identity_and_typed_vectors() {
        let (docs, encoded) = projection_fixture();
        let StoredV2KnnProjectionResult::Projected(projected) =
            decode_stored_v2_knn_projection(&encoded, "embedding", Some("embedding_chunks"))
                .unwrap()
        else {
            panic!("fixture should support typed projection");
        };
        assert_eq!(projected.num_docs, 256);
        assert_eq!(projected.ids[42].as_deref(), Some("doc-42"));
        assert_eq!(projected.seq_nos[42], Some(42));
        for row in [0, 1, 42, 255] {
            let expected = docs[row]["_source"]["embedding"].as_array().unwrap();
            let actual = projected.vectors[row].as_ref().unwrap();
            for (actual, expected) in actual.iter().zip(expected) {
                assert_eq!(
                    actual.to_bits(),
                    (expected.as_f64().unwrap() as f32).to_bits()
                );
            }
        }
        let chunks = projected.vector_chunks.as_ref().unwrap()[7]
            .as_ref()
            .unwrap();
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[1][0].to_bits(), (-0.0f32).to_bits());
        assert_eq!(chunks[1][1].to_bits(), (1.25e-10f32).to_bits());
        assert_eq!(chunks[1][2], -2.0);
    }

    #[test]
    fn controlled_knn_projection_cancels_without_changing_compatibility_outcomes() {
        let (_, encoded) = projection_fixture();
        let mut observed = Vec::new();
        let run = decode_stored_v2_knn_projection_controlled(
            &encoded,
            "embedding",
            Some("embedding_chunks"),
            |point| {
                observed.push(point);
                if point.phase == StoredDecodePhase::Rows && point.rows_processed == 128 {
                    std::ops::ControlFlow::Break(())
                } else {
                    std::ops::ControlFlow::Continue(())
                }
            },
        )
        .unwrap();
        assert_eq!(run, StoredDecodeRun::Cancelled);
        assert!(observed.iter().any(|point| {
            point.phase == StoredDecodePhase::BeforeColumn && point.rows_processed == 0
        }));

        let controlled = decode_stored_v2_knn_projection_controlled(
            &encoded,
            "embedding",
            Some("embedding_chunks"),
            |_| std::ops::ControlFlow::Continue(()),
        )
        .unwrap();
        assert_eq!(
            controlled,
            StoredDecodeRun::Complete(
                decode_stored_v2_knn_projection(&encoded, "embedding", Some("embedding_chunks"))
                    .unwrap()
            )
        );

        assert_eq!(
            decode_stored_v2_knn_projection_controlled(
                &encode_stored_lz4(b"[]"),
                "embedding",
                None,
                |_| std::ops::ControlFlow::Continue(())
            )
            .unwrap(),
            StoredDecodeRun::Complete(StoredV2KnnProjectionResult::NotV2)
        );
    }

    #[test]
    fn controlled_knn_projection_stops_before_bad_row_129() {
        let rows_with_bad_129 = |chunks: bool| {
            let values: Vec<_> = (0..256)
                .map(|row| {
                    if row == 128 {
                        json!("row-129-must-not-be-consumed")
                    } else if chunks {
                        json!([[1.0, 0.0]])
                    } else {
                        json!([1.0, 0.0])
                    }
                })
                .collect();
            zstd::encode_all(
                Cursor::new(serde_json::to_vec(&values).unwrap()),
                STORED_ZSTD_LEVEL,
            )
            .unwrap()
        };
        let constant_id = serde_json::to_vec(&json!("id")).unwrap();
        let constant_seq = serde_json::to_vec(&json!(1)).unwrap();

        for bad_column in ["embedding", "embedding_chunks"] {
            let embedding = if bad_column == "embedding" {
                rows_with_bad_129(false)
            } else {
                let values = vec![json!([1.0, 0.0]); 256];
                zstd::encode_all(
                    Cursor::new(serde_json::to_vec(&values).unwrap()),
                    STORED_ZSTD_LEVEL,
                )
                .unwrap()
            };
            let chunks = if bad_column == "embedding_chunks" {
                rows_with_bad_129(true)
            } else {
                let values = vec![json!([[1.0, 0.0]]); 256];
                zstd::encode_all(
                    Cursor::new(serde_json::to_vec(&values).unwrap()),
                    STORED_ZSTD_LEVEL,
                )
                .unwrap()
            };
            let encoded = handcrafted_v2(
                256,
                &[
                    ("__id", ColCodec::Constant as u8, constant_id.clone()),
                    ("__seq_no", ColCodec::Constant as u8, constant_seq.clone()),
                    ("embedding", ColCodec::RawJson as u8, embedding),
                    ("embedding_chunks", ColCodec::RawJson as u8, chunks),
                ],
            );
            let cancel_column = if bad_column == "embedding" { 2 } else { 3 };
            assert_eq!(
                decode_stored_v2_knn_projection_controlled(
                    &encoded,
                    "embedding",
                    Some("embedding_chunks"),
                    |point| {
                        if point.column_index == cancel_column
                            && point.phase == StoredDecodePhase::Rows
                            && point.rows_processed == 128
                        {
                            std::ops::ControlFlow::Break(())
                        } else {
                            std::ops::ControlFlow::Continue(())
                        }
                    }
                )
                .unwrap(),
                StoredDecodeRun::Cancelled,
                "{bad_column} must cancel before consuming row 129"
            );
            assert_eq!(
                decode_stored_v2_knn_projection_controlled(
                    &encoded,
                    "embedding",
                    Some("embedding_chunks"),
                    |_| std::ops::ControlFlow::Continue(())
                )
                .unwrap(),
                StoredDecodeRun::Complete(StoredV2KnnProjectionResult::UnsupportedVectorShape),
                "without cancellation {bad_column} must consume bad row 129"
            );
        }
    }

    #[test]
    fn controlled_vector_decode_checkpoints_after_invalid_row_for_raw_and_lz4() {
        let values: Vec<_> = (0..256)
            .map(|row| {
                if row == 0 {
                    json!([1.0, "invalid"])
                } else {
                    json!([1.0, 0.0])
                }
            })
            .collect();
        let json = serde_json::to_vec(&values).unwrap();
        let payloads = [
            (
                ColCodec::RawJson,
                zstd::encode_all(Cursor::new(&json), STORED_ZSTD_LEVEL).unwrap(),
            ),
            (ColCodec::Lz4Json, lz4_flex::compress_prepend_size(&json)),
        ];
        for (codec, embedding) in payloads {
            let encoded = handcrafted_v2(
                256,
                &[
                    (
                        "__id",
                        ColCodec::Constant as u8,
                        serde_json::to_vec(&json!("id")).unwrap(),
                    ),
                    (
                        "__seq_no",
                        ColCodec::Constant as u8,
                        serde_json::to_vec(&json!(1)).unwrap(),
                    ),
                    ("embedding", codec as u8, embedding),
                ],
            );
            assert_eq!(
                decode_stored_v2_knn_projection_controlled(&encoded, "embedding", None, |point| {
                    if point.column_index == 2
                        && point.phase == StoredDecodePhase::Rows
                        && point.rows_processed == 128
                    {
                        std::ops::ControlFlow::Break(())
                    } else {
                        std::ops::ControlFlow::Continue(())
                    }
                })
                .unwrap(),
                StoredDecodeRun::Cancelled,
                "{codec:?} must checkpoint even after an invalid first row"
            );
        }
    }

    #[test]
    fn controlled_constant_vector_and_chunk_decode_cancel_at_row_checkpoint() {
        for cancel_column in [2, 3] {
            let non_constant_embedding = zstd::encode_all(
                Cursor::new(serde_json::to_vec(&vec![json!([1.0, 0.0]); 256]).unwrap()),
                STORED_ZSTD_LEVEL,
            )
            .unwrap();
            let encoded = handcrafted_v2(
                256,
                &[
                    (
                        "__id",
                        ColCodec::Constant as u8,
                        serde_json::to_vec(&json!("id")).unwrap(),
                    ),
                    (
                        "__seq_no",
                        ColCodec::Constant as u8,
                        serde_json::to_vec(&json!(1)).unwrap(),
                    ),
                    (
                        "embedding",
                        if cancel_column == 2 {
                            ColCodec::Constant as u8
                        } else {
                            ColCodec::RawJson as u8
                        },
                        if cancel_column == 2 {
                            serde_json::to_vec(&json!([1.0, 0.0])).unwrap()
                        } else {
                            non_constant_embedding
                        },
                    ),
                    (
                        "embedding_chunks",
                        ColCodec::Constant as u8,
                        serde_json::to_vec(&json!([[1.0, 0.0], [0.0, 1.0]])).unwrap(),
                    ),
                ],
            );
            assert_eq!(
                decode_stored_v2_knn_projection_controlled(
                    &encoded,
                    "embedding",
                    Some("embedding_chunks"),
                    |point| {
                        if point.column_index == cancel_column
                            && point.phase == StoredDecodePhase::Rows
                            && point.rows_processed == 128
                        {
                            std::ops::ControlFlow::Break(())
                        } else {
                            std::ops::ControlFlow::Continue(())
                        }
                    }
                )
                .unwrap(),
                StoredDecodeRun::Cancelled
            );
        }
    }

    #[test]
    fn v2_directory_rejects_impossible_column_count_before_allocation() {
        let mut body = Vec::new();
        body.extend_from_slice(&0_u32.to_le_bytes());
        body.extend_from_slice(&u32::MAX.to_le_bytes());
        let error = match parse_v2_directory(&body) {
            Ok(_) => panic!("impossible column count must be rejected"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("exceeds the remaining directory framing"));
    }

    #[test]
    fn v2_knn_projection_has_explicit_legacy_missing_and_shape_outcomes() {
        let legacy = encode_stored_lz4(br#"[{"_id":"legacy"}]"#);
        assert_eq!(
            decode_stored_v2_knn_projection(&legacy, "embedding", None).unwrap(),
            StoredV2KnnProjectionResult::NotV2
        );

        let (_, encoded) = projection_fixture();
        assert_eq!(
            decode_stored_v2_knn_projection(&encoded, "missing", None).unwrap(),
            StoredV2KnnProjectionResult::MissingVectorColumn
        );

        let malformed_docs: Vec<_> = (0..256)
            .map(|i| {
                json!({
                    "_id": format!("bad-{i}"),
                    "_seq_no": i,
                    "_source": {
                        "embedding": if i == 128 {
                            json!([1.0, "not-a-number", 3.0])
                        } else {
                            json!([1.0, 2.0, 3.0])
                        }
                    }
                })
            })
            .collect();
        let malformed = encode_stored_v2(&serde_json::to_vec(&malformed_docs).unwrap());
        assert!(is_columnar_stored_magic(&malformed));
        assert_eq!(
            decode_stored_v2_knn_projection(&malformed, "embedding", None).unwrap(),
            StoredV2KnnProjectionResult::UnsupportedVectorShape
        );
    }

    #[test]
    fn v2_projection_rejects_cross_dep_cycles_and_bad_source_indices() {
        let cycle = handcrafted_v2(
            1,
            &[
                ("a", ColCodec::CrossDep as u8, raw_cross_dep(1)),
                ("b", ColCodec::CrossDep as u8, raw_cross_dep(0)),
            ],
        );
        let error = decode_stored_v2_projection(&cycle, &["a"]).unwrap_err();
        assert!(error.to_string().contains("dependency cycle"), "{error}");

        let out_of_range = handcrafted_v2(1, &[("a", ColCodec::CrossDep as u8, raw_cross_dep(9))]);
        let error = decode_stored_v2_projection(&out_of_range, &["a"]).unwrap_err();
        assert!(error.to_string().contains("out of range"), "{error}");

        let bad_flag = handcrafted_v2(1, &[("a", ColCodec::CrossDep as u8, vec![7, 0, 0, 0, 0])]);
        let error = decode_stored_v2_projection(&bad_flag, &["a"]).unwrap_err();
        assert!(
            error.to_string().contains("invalid compression flag"),
            "{error}"
        );
        assert!(
            decode_stored(&bad_flag).is_err(),
            "full and selective decoders must reject the same bad flag"
        );
    }

    #[test]
    fn v2_projection_resolves_forward_multihop_and_shared_dependencies() {
        let id_payload = serde_json::to_vec(&vec!["doc"; 4]).unwrap();
        let seq_payload = serde_json::to_vec(&vec![0, 1, 2, 3]).unwrap();
        let encoded = handcrafted_v2(
            4,
            &[
                (
                    "__id",
                    ColCodec::Lz4Json as u8,
                    lz4_flex::compress_prepend_size(&id_payload),
                ),
                (
                    "__seq_no",
                    ColCodec::Lz4Json as u8,
                    lz4_flex::compress_prepend_size(&seq_payload),
                ),
                ("a", ColCodec::CrossDep as u8, valid_cross_dep(3, 10)),
                ("b", ColCodec::CrossDep as u8, valid_cross_dep(4, 5)),
                ("base", ColCodec::Constant as u8, br#""key""#.to_vec()),
                ("d", ColCodec::CrossDep as u8, valid_cross_dep(4, 20)),
            ],
        );
        let StoredV2ProjectionResult::Projected(projected) =
            decode_stored_v2_projection(&encoded, &["a", "d"]).unwrap()
        else {
            panic!("valid recursive dependencies should project");
        };
        assert_eq!(
            projected
                .columns
                .keys()
                .cloned()
                .collect::<std::collections::HashSet<_>>(),
            ["a".to_string(), "d".to_string()].into_iter().collect()
        );
        assert_eq!(projected.columns["a"], vec![json!(10); 4]);
        assert_eq!(projected.columns["d"], vec![json!(20); 4]);

        let full: Vec<serde_json::Value> =
            serde_json::from_slice(&decode_stored(&encoded).unwrap()).unwrap();
        for row in full {
            assert_eq!(row["_source"]["a"], 10);
            assert_eq!(row["_source"]["d"], 20);
        }
    }

    #[test]
    fn cross_dep_checked_exceptions_reject_truncation_overflow_and_trailing_bytes() {
        let dependencies = vec![Vec::new(), vec![json!("key"); 4]];
        let make = |exception_bytes: &[u8]| {
            let mut payload = valid_cross_dep(1, 7);
            let len = payload.len();
            payload[len - 4..].copy_from_slice(&1u32.to_le_bytes());
            payload.extend_from_slice(exception_bytes);
            payload
        };

        let truncated = make(&[0x80]);
        assert!(decode_cross_dep(&truncated, 4, &dependencies, &HashMap::new()).is_err());

        let overlong = make(&[0x80; 11]);
        assert!(decode_cross_dep(&overlong, 4, &dependencies, &HashMap::new()).is_err());

        let out_of_range = make(&[4, 0]);
        assert!(decode_cross_dep(&out_of_range, 4, &dependencies, &HashMap::new()).is_err());

        let mut trailing = valid_cross_dep(1, 7);
        trailing.push(0);
        assert!(decode_cross_dep(&trailing, 4, &dependencies, &HashMap::new()).is_err());
    }

    #[test]
    fn malformed_cardinality_and_cross_dep_expansion_are_bounded() {
        let oversized_dict = ((DICT_MAX_CARDINALITY + 1) as u32).to_le_bytes().to_vec();
        assert!(decode_dict_bitpack(&oversized_dict, 1).is_err());

        let dependencies = vec![vec![json!("key")]];
        let mut oversized_cross = vec![0];
        oversized_cross.extend_from_slice(&0u32.to_le_bytes());
        oversized_cross.extend_from_slice(&((DICT_MAX_CARDINALITY + 1) as u32).to_le_bytes());
        assert!(decode_cross_dep(&oversized_cross, 1, &dependencies, &HashMap::new()).is_err());

        let mut too_many_exceptions = valid_cross_dep(0, 7);
        let count_offset = 1 + 4 + 4 + 8;
        too_many_exceptions[count_offset..count_offset + 4].copy_from_slice(&2u32.to_le_bytes());
        assert!(decode_cross_dep(&too_many_exceptions, 1, &dependencies, &HashMap::new()).is_err());

        let decoded_limit = 12 + 23;
        let compressed =
            zstd::bulk::compress(&vec![0; decoded_limit + 1], STORED_ZSTD_LEVEL).unwrap();
        let mut bomb = vec![1];
        bomb.extend_from_slice(&compressed);
        assert!(decode_cross_dep(&bomb, 1, &dependencies, &HashMap::new()).is_err());
    }

    #[test]
    fn v2_knn_projection_preserves_384d_f32_bits_and_rejects_overflow() {
        let docs: Vec<_> = (0..256)
            .map(|row| {
                let vector: Vec<f64> = (0..384)
                    .map(|dim| (row as f64 - dim as f64) / 997.0)
                    .collect();
                json!({
                    "_id": format!("wide-{row}"),
                    "_seq_no": row,
                    "_source": {"embedding": vector}
                })
            })
            .collect();
        let encoded = encode_stored_v2(&serde_json::to_vec(&docs).unwrap());
        assert!(is_columnar_stored_magic(&encoded));
        let StoredV2KnnProjectionResult::Projected(projected) =
            decode_stored_v2_knn_projection(&encoded, "embedding", None).unwrap()
        else {
            panic!("384d vectors should project");
        };
        for row in [0, 127, 255] {
            let actual = projected.vectors[row].as_ref().unwrap();
            assert_eq!(actual.len(), 384);
            for dim in [0, 1, 191, 383] {
                let expected = docs[row]["_source"]["embedding"][dim].as_f64().unwrap() as f32;
                assert_eq!(actual[dim].to_bits(), expected.to_bits());
            }
        }

        let overflow_docs: Vec<_> = (0..256)
            .map(|row| {
                json!({
                    "_id": format!("overflow-{row}"),
                    "_seq_no": row,
                    "_source": {"embedding": [1e39, 0.0]}
                })
            })
            .collect();
        let overflow = encode_stored_v2(&serde_json::to_vec(&overflow_docs).unwrap());
        assert_eq!(
            decode_stored_v2_knn_projection(&overflow, "embedding", None).unwrap(),
            StoredV2KnnProjectionResult::UnsupportedVectorShape
        );
    }

    #[test]
    fn v2_knn_projection_forced_lz4_nulls_and_optional_missing_chunks() {
        let vectors = json!([[1.0, -0.0], null, [], [3, 4]]);
        let chunks = json!([[[1.0, 2.0]], null, [], [[3.0], [4.0, 5.0]]]);
        let encoded = typed_fixture_with_columns(
            4,
            ColCodec::Lz4Json,
            lz4_json(&vectors),
            Some((ColCodec::Lz4Json, lz4_json(&chunks))),
        );
        let StoredV2KnnProjectionResult::Projected(projected) =
            decode_stored_v2_knn_projection(&encoded, "embedding", Some("embedding_chunks"))
                .unwrap()
        else {
            panic!("forced LZ4 vectors should project");
        };
        assert_eq!(
            projected.vectors[0].as_ref().unwrap()[1].to_bits(),
            (-0.0f32).to_bits()
        );
        assert_eq!(projected.vectors[1], None);
        assert_eq!(projected.vectors[2], Some(Vec::new()));
        assert_eq!(projected.vector_chunks.as_ref().unwrap()[1], None);
        assert_eq!(
            projected.vector_chunks.as_ref().unwrap()[3],
            Some(vec![vec![3.0], vec![4.0, 5.0]])
        );

        let StoredV2KnnProjectionResult::Projected(missing_chunks) =
            decode_stored_v2_knn_projection(&encoded, "embedding", Some("different_chunks"))
                .unwrap()
        else {
            panic!("missing optional chunks must not block pooled vectors");
        };
        assert_eq!(missing_chunks.vector_chunks, None);
    }

    #[test]
    fn v2_knn_projection_constant_vectors_and_identity_cell_semantics() {
        let encoded = typed_fixture_with_columns(
            4,
            ColCodec::Constant,
            br#"[1.5,-0.0]"#.to_vec(),
            Some((ColCodec::Constant, b"null".to_vec())),
        );
        let StoredV2KnnProjectionResult::Projected(projected) =
            decode_stored_v2_knn_projection(&encoded, "embedding", Some("embedding_chunks"))
                .unwrap()
        else {
            panic!("constant vectors should project");
        };
        assert_eq!(projected.vectors, vec![Some(vec![1.5, -0.0]); 4]);
        assert_eq!(projected.vector_chunks, Some(vec![None; 4]));

        let wrong_identity = handcrafted_v2(
            2,
            &[
                ("__id", ColCodec::Lz4Json as u8, lz4_json(&json!(["ok", 7]))),
                (
                    "__seq_no",
                    ColCodec::Lz4Json as u8,
                    lz4_json(&json!([0, -1])),
                ),
                (
                    "embedding",
                    ColCodec::Lz4Json as u8,
                    lz4_json(&json!([[1.0], [2.0]])),
                ),
            ],
        );
        let StoredV2KnnProjectionResult::Projected(projected) =
            decode_stored_v2_knn_projection(&wrong_identity, "embedding", None).unwrap()
        else {
            panic!("wrong identity cells are explicit None rows");
        };
        assert_eq!(projected.ids, vec![Some("ok".into()), None]);
        assert_eq!(projected.seq_nos, vec![Some(0), None]);
    }

    /// A dictionary-encoded vector column (the writer picks `DictBitpack`
    /// when packed vectors repeat) projects like a JSON one. Before this it
    /// was `UnsupportedVectorShape`, and the exact kNN scan decoded the
    /// whole stored section of every such segment instead.
    #[test]
    fn v2_knn_projection_reads_dictionary_encoded_vectors_and_chunks() {
        use xerj_common::packed_f32::pack_f32_vector;
        let a = pack_f32_vector(&[1.0, -0.0]).unwrap();
        let b = pack_f32_vector(&[0.5, 2.0]).unwrap();
        let vector_dict = json!([a, b]);
        // Rows: a, b, null, a, b. Id 2 is the null id (dictionary length).
        let vector_ids = [0u32, 1, 2, 0, 1];
        let chunk_dict = json!([[a.clone(), b.clone()], [b], []]);
        let chunk_ids = [0u32, 1, 3, 0, 2];
        let encoded = typed_fixture_with_columns(
            5,
            ColCodec::DictBitpack,
            dict_bitpack_with_content_sizes(vector_dict.as_array().unwrap(), &vector_ids),
            Some((
                ColCodec::DictBitpack,
                dict_bitpack_with_content_sizes(chunk_dict.as_array().unwrap(), &chunk_ids),
            )),
        );
        let StoredV2KnnProjectionResult::Projected(projected) =
            decode_stored_v2_knn_projection(&encoded, "embedding", Some("embedding_chunks"))
                .unwrap()
        else {
            panic!("dictionary-encoded vectors should project");
        };
        let va = vec![1.0f32, -0.0];
        let vb = vec![0.5f32, 2.0];
        assert_eq!(
            projected.vectors,
            vec![
                Some(va.clone()),
                Some(vb.clone()),
                None,
                Some(va.clone()),
                Some(vb.clone())
            ]
        );
        assert_eq!(
            projected.vectors[0].as_ref().unwrap()[1].to_bits(),
            (-0.0f32).to_bits()
        );
        assert_eq!(
            projected.vector_chunks,
            Some(vec![
                Some(vec![va.clone(), vb.clone()]),
                Some(vec![vb.clone()]),
                None,
                Some(vec![va.clone(), vb]),
                Some(Vec::new()),
            ])
        );
        assert_eq!(projected.ids[4].as_deref(), Some("id-4"));

        // An entry that is not a vector is the same explicit outcome as a
        // JSON column holding it: the caller reads the stored documents.
        let bad = typed_fixture_with_columns(
            2,
            ColCodec::DictBitpack,
            dict_bitpack_with_content_sizes(&[json!("not a vector")], &[0, 0]),
            None,
        );
        assert!(matches!(
            decode_stored_v2_knn_projection(&bad, "embedding", None).unwrap(),
            StoredV2KnnProjectionResult::UnsupportedVectorShape
        ));
    }

    #[test]
    fn v2_knn_projection_rejects_reserved_or_colliding_role_names() {
        let (_, encoded) = projection_fixture();
        for (vector, chunks) in [
            ("__id", None),
            ("__seq_no", None),
            ("embedding", Some("__id")),
            ("embedding", Some("__seq_no")),
            ("embedding", Some("embedding")),
        ] {
            assert_eq!(
                decode_stored_v2_knn_projection(&encoded, vector, chunks).unwrap(),
                StoredV2KnnProjectionResult::UnsupportedVectorShape
            );
        }
    }

    #[test]
    fn v2_projection_enforces_dependency_depth_boundary() {
        let chain = |edges: usize| {
            let mut owned: Vec<(String, u8, Vec<u8>)> = (0..edges)
                .map(|index| {
                    (
                        format!("c{index}"),
                        ColCodec::CrossDep as u8,
                        valid_cross_dep((index + 1) as u32, index as i64),
                    )
                })
                .collect();
            owned.push((
                format!("c{edges}"),
                ColCodec::Constant as u8,
                br#""base""#.to_vec(),
            ));
            let borrowed: Vec<_> = owned
                .iter()
                .map(|(name, codec, payload)| (name.as_str(), *codec, payload.clone()))
                .collect();
            handcrafted_v2(1, &borrowed)
        };

        let at_limit = chain(256);
        assert!(
            decode_stored_v2_projection(&at_limit, &["c0"]).is_ok(),
            "256 dependency edges are supported"
        );
        let over_limit = chain(257);
        let error = decode_stored_v2_projection(&over_limit, &["c0"]).unwrap_err();
        assert!(error.to_string().contains("depth exceeds 256"), "{error}");
    }

    #[test]
    fn v2_projection_validates_framing_and_preserves_legacy_fallback() {
        let (_, encoded) = projection_fixture();
        let mut trailing = encoded.clone();
        trailing.push(0);
        assert!(decode_stored_v2_projection(&trailing, &["__id"]).is_err());

        let legacy = encode_stored_lz4(br#"[{"_id":"legacy"}]"#);
        assert_eq!(
            decode_stored_v2_projection(&legacy, &["__id"]).unwrap(),
            StoredV2ProjectionResult::NotV2
        );
    }

    #[test]
    fn v2_roundtrip_nginx_like() {
        // Synthesise 256 nginx-like docs with strong determinism: URL → status, URL → bytes.
        let mut docs = Vec::new();
        let urls = ["/a.png", "/b.png", "/c.js", "/d.html", "/api/x"];
        let statuses = [200, 200, 200, 404, 500];
        let sizes = [1024, 2048, 4096, 0, 12345];
        for i in 0..256 {
            let u = i % urls.len();
            docs.push(json!({
                "_id": format!("doc-{}", i),
                "_seq_no": i as u64,
                "_source": {
                    "path": urls[u],
                    "status": statuses[u],
                    "bytes": sizes[u],
                    "method": if i % 7 == 0 { "POST" } else { "GET" },
                    "ip": format!("10.0.{}.{}", i / 256, i % 256),
                    "ua": "Mozilla/5.0 Chrome/120.0",
                    "@timestamp": 1_700_000_000u64 + i as u64,
                }
            }));
        }
        let raw = serde_json::to_vec(&docs).unwrap();
        let encoded = encode_stored_v2(&raw);
        // V2 should have meaningfully reduced the payload.
        assert!(
            encoded.len() < raw.len() / 2,
            "v2 encoded {} not < half of raw {}",
            encoded.len(),
            raw.len()
        );

        let decoded = decode_stored(&encoded).unwrap();
        let round: Vec<serde_json::Value> = serde_json::from_slice(&decoded).unwrap();
        assert_eq!(round.len(), docs.len());
        // Spot-check a few docs.
        for i in [0, 1, 5, 42, 128, 255] {
            assert_eq!(round[i]["_id"], docs[i]["_id"], "id mismatch at {i}");
            assert_eq!(
                round[i]["_source"]["status"], docs[i]["_source"]["status"],
                "status mismatch at {i}"
            );
            assert_eq!(
                round[i]["_source"]["path"], docs[i]["_source"]["path"],
                "path mismatch at {i}"
            );
            assert_eq!(
                round[i]["_source"]["bytes"], docs[i]["_source"]["bytes"],
                "bytes mismatch at {i}"
            );
        }
    }

    #[test]
    fn v2_falls_back_on_tiny_input() {
        let raw = br#"[{"_id":"a","_seq_no":1,"_source":{"m":"x"}}]"#;
        let encoded = encode_stored_v2(raw);
        // Small input: should fall back to v1 LZ4 magic.
        assert_eq!(&encoded[..4], STORED_LZ4_MAGIC);
    }

    #[test]
    fn v2_preserves_float_column_at_scale() {
        // Regression for the silent-data-loss defect: a float column that is
        // strongly determined by a low-cardinality keyword column used to be
        // routed through the i64 cross-dep optimization, which truncated
        // every `f64` to its integer part (0.010127 -> 0) once the segment
        // was large enough for the optimization to kick in.  The float column
        // must now round-trip exactly while a sibling integer column stays a
        // genuine integer (cross-dep still allowed for integers).
        let categories = ["a", "b", "c", "d", "e"];
        let costs = [0.0017_f64, 0.019, 0.5, 0.010127, 12.3456];
        let counts = [1_i64, 2, 3, 4, 5];

        let mut docs = Vec::new();
        for i in 0..5000usize {
            let c = i % categories.len();
            docs.push(json!({
                "_id": format!("doc-{}", i),
                "_seq_no": i as u64,
                "_source": {
                    "category": categories[c],
                    "cost_usd": costs[c],
                    "count": counts[c],
                }
            }));
        }
        let raw = serde_json::to_vec(&docs).unwrap();
        let encoded = encode_stored_v2(&raw);
        let decoded = decode_stored(&encoded).unwrap();
        let round: Vec<serde_json::Value> = serde_json::from_slice(&decoded).unwrap();
        assert_eq!(round.len(), docs.len());

        for (i, doc) in round.iter().enumerate() {
            let c = i % categories.len();
            // Exact f64 fidelity — no truncation to integer.
            let got = doc["_source"]["cost_usd"].as_f64().unwrap();
            assert_eq!(got, costs[c], "cost_usd corrupted at row {i}");
            // The integer sibling stays a genuine integer (not promoted to float).
            let cnt = &doc["_source"]["count"];
            assert!(
                cnt.is_i64() || cnt.is_u64(),
                "count became non-integer at row {i}: {cnt}"
            );
            assert_eq!(
                cnt.as_i64().unwrap(),
                counts[c],
                "count value wrong at row {i}"
            );
        }
    }

    #[test]
    fn bitpack_roundtrip() {
        let ids = vec![0u32, 1, 2, 3, 4, 5, 6, 7, 0, 1, 2, 3];
        let packed = bitpack_u32(&ids, 3);
        let unpacked = bitunpack_u32(&packed, 3, ids.len());
        assert_eq!(unpacked, ids);
    }

    /// Serialise (id, seq_no, source) triples with the EXACT byte
    /// construction `IndexStore::finalize_flush_with_publisher` uses for
    /// parsed-source entries, so the parity assertion below covers the
    /// real flush input.
    fn stored_json_like_flush(docs: &[(String, u64, serde_json::Value)]) -> Vec<u8> {
        use std::io::Write;
        let mut stored_bytes: Vec<u8> = Vec::with_capacity(docs.len() * 512);
        stored_bytes.push(b'[');
        let mut first = true;
        for (id, seq, src) in docs {
            if !first {
                stored_bytes.push(b',');
            }
            first = false;
            stored_bytes.extend_from_slice(br#"{"_id":"#);
            serde_json::to_writer(&mut stored_bytes, id).unwrap();
            stored_bytes.extend_from_slice(br#","_seq_no":"#);
            write!(stored_bytes, "{}", seq).unwrap();
            stored_bytes.extend_from_slice(br#","_source":"#);
            serde_json::to_writer(&mut stored_bytes, src).unwrap();
            stored_bytes.push(b'}');
        }
        stored_bytes.push(b']');
        stored_bytes
    }

    /// P2.2 parity gate — `encode_stored_v2_from_values` must be
    /// byte-identical to the legacy parse-based `encode_stored_v2` for
    /// the same flush input, across mixed field types (strings, ints,
    /// floats, dates, bools, explicit nulls, nested objects, arrays)
    /// and ragged shapes (missing fields).
    #[test]
    fn v2_from_values_byte_identical_to_legacy() {
        let mut docs: Vec<(String, u64, serde_json::Value)> = Vec::new();
        for i in 0..2000usize {
            let mut src = json!({
                "name": format!("doc-{}", i % 37),
                "count": i as i64,
                "big": u64::MAX - (i as u64 % 3),
                "neg": -(i as i64) * 7,
                "score": (i as f64) * 0.25 + 0.010127,
                "when": format!("2026-07-{:02}T12:00:{:02}Z", (i % 28) + 1, i % 60),
                "flag": i % 2 == 0,
                "maybe": if i % 5 == 0 { serde_json::Value::Null } else { json!("x") },
                "nested": { "a": i % 3, "b": [1, "two", serde_json::Value::Null, 3.5] },
                "tags": ["alpha", "beta"],
                // echoes `_id` byte-for-byte → COPY_OF (#1038), so flush
                // parity covers the reference codec on both entry points.
                "doc_ref": format!("id-{}", i),
            });
            if i % 7 == 0 {
                src.as_object_mut().unwrap().remove("count");
            }
            if i % 11 == 0 {
                src.as_object_mut()
                    .unwrap()
                    .insert("rare".into(), json!({"deep": {"x": i}}));
            }
            docs.push((format!("id-{}", i), 1_000 + i as u64, src));
        }
        let stored = stored_json_like_flush(&docs);
        let refs: Vec<(&str, u64, &serde_json::Value)> = docs
            .iter()
            .map(|(id, seq, src)| (id.as_str(), *seq, src))
            .collect();

        let legacy = encode_stored_v2(&stored);
        let from_values = encode_stored_v2_from_values(&stored, &refs);
        assert_eq!(
            legacy, from_values,
            "from_values encoder diverged from legacy parse-based encoder"
        );

        // Decode round-trip sanity: every doc materialises with its id/seq.
        let decoded = decode_stored(&from_values).unwrap();
        let round: Vec<serde_json::Value> = serde_json::from_slice(&decoded).unwrap();
        assert_eq!(round.len(), docs.len());
        for i in [0usize, 1, 6, 42, 1024, 1999] {
            assert_eq!(round[i]["_id"].as_str().unwrap(), format!("id-{}", i));
            assert_eq!(round[i]["_seq_no"].as_u64().unwrap(), 1_000 + i as u64);
            assert_eq!(round[i]["_source"]["score"], docs[i].2["score"]);
        }
    }

    /// The single-pass column build discovers columns lazily and must
    /// backfill NULLs for rows consumed before a field first appears —
    /// exercise a column whose first occurrence is deep into the batch,
    /// plus a source field named `__id` (must not clobber the synthetic
    /// id column), and assert byte parity with the legacy two-pass
    /// parse-based encoder.
    #[test]
    fn v2_from_values_late_discovered_column_parity() {
        let mut docs: Vec<(String, u64, serde_json::Value)> = Vec::new();
        for i in 0..1500usize {
            let mut src = json!({
                "kind": format!("k{}", i % 5),
                "n": i as i64,
            });
            if i >= 700 {
                // late-discovered column → backfill path
                src.as_object_mut()
                    .unwrap()
                    .insert("late".into(), json!(i % 9));
            }
            if i % 13 == 0 {
                // reserved-name source field → must be ignored
                src.as_object_mut()
                    .unwrap()
                    .insert("__id".into(), json!("evil"));
            }
            docs.push((format!("id-{}", i), 5_000 + i as u64, src));
        }
        let stored = stored_json_like_flush(&docs);
        let refs: Vec<(&str, u64, &serde_json::Value)> = docs
            .iter()
            .map(|(id, seq, src)| (id.as_str(), *seq, src))
            .collect();

        let legacy = encode_stored_v2(&stored);
        let from_values = encode_stored_v2_from_values(&stored, &refs);
        assert_eq!(
            legacy, from_values,
            "late-column build diverged from legacy"
        );

        // And the no-JSON fast path must produce the same v2 bytes when
        // v2 wins the size net (it does on this shape).
        let nojson = encode_stored_v2_from_values_nojson(&refs);
        assert_eq!(from_values, nojson, "nojson fast path diverged");

        let decoded = decode_stored(&from_values).unwrap();
        let round: Vec<serde_json::Value> = serde_json::from_slice(&decoded).unwrap();
        assert_eq!(round.len(), docs.len());
        assert!(round[0]["_source"]
            .get("late")
            .map(|v| v.is_null())
            .unwrap_or(true));
        assert_eq!(round[0]["_id"].as_str().unwrap(), "id-0");
        assert_eq!(round[750]["_source"]["late"], json!(750 % 9));
    }

    /// Below `V2_MIN_DOCS` both entry points must produce the identical
    /// v1 LZ4 fallback bytes.
    #[test]
    fn v2_from_values_tiny_input_matches_legacy_fallback() {
        let docs: Vec<(String, u64, serde_json::Value)> = (0..10usize)
            .map(|i| (format!("t-{}", i), i as u64, json!({"m": i, "s": "x"})))
            .collect();
        let stored = stored_json_like_flush(&docs);
        let refs: Vec<(&str, u64, &serde_json::Value)> = docs
            .iter()
            .map(|(id, seq, src)| (id.as_str(), *seq, src))
            .collect();
        let legacy = encode_stored_v2(&stored);
        let from_values = encode_stored_v2_from_values(&stored, &refs);
        assert_eq!(legacy, from_values);
        assert_eq!(&from_values[..4], STORED_LZ4_MAGIC);
    }

    // ── ZBS4 (#1038): TYPED_INT, COPY_OF, long-effort chooser ─────────────

    /// TYPED_INT at the payload level: nulls in every position class,
    /// negatives, a residual shorter than one block, and i64-extreme
    /// clusters (long zigzag frame minimums).
    #[test]
    fn typed_int_roundtrip_nulls_negatives_residual() {
        // 300 values in a ±2e9 band: negatives, positives, and a spread that
        // fits u32 lanes no matter how the null removal shifts the block
        // boundaries. Nulls hit every position class (before/inside/after
        // blocks).
        let band: Vec<i64> = (0..300)
            .map(|i| ((i % 37) as i64 - 18) * 100_000_000 + (i as i64 % 7))
            .collect();
        let values: Vec<serde_json::Value> = band
            .iter()
            .enumerate()
            .map(|(i, &n)| {
                if i % 11 == 5 {
                    serde_json::Value::Null
                } else {
                    serde_json::Value::Number(n.into())
                }
            })
            .collect();
        let borrowed: Vec<&serde_json::Value> = values.iter().collect();
        let payload = encode_typed_int(&borrowed).expect("int/null column must encode");
        assert_eq!(decode_typed_int(&payload, values.len()).unwrap(), values);

        // Clusters hugging the i64 extremes exercise multi-byte zigzag
        // frame minimums in both directions.
        for cluster in [
            (i64::MAX - 300..=i64::MAX).collect::<Vec<_>>(),
            (i64::MIN..=i64::MIN + 300).collect::<Vec<_>>(),
        ] {
            let values: Vec<serde_json::Value> = cluster
                .into_iter()
                .map(|n| serde_json::Value::Number(n.into()))
                .collect();
            let borrowed: Vec<&serde_json::Value> = values.iter().collect();
            let payload = encode_typed_int(&borrowed).expect("extreme cluster must encode");
            assert_eq!(decode_typed_int(&payload, values.len()).unwrap(), values);
        }
    }

    /// A spread wider than the u32 lanes must refuse to encode (the JSON
    /// fallback keeps the column lossless).
    #[test]
    fn typed_int_rejects_wide_spread_and_non_integers() {
        let wide = [
            serde_json::Value::Number(i64::MIN.into()),
            serde_json::Value::Number(i64::MAX.into()),
        ];
        let borrowed: Vec<&serde_json::Value> = wide.iter().collect();
        assert!(encode_typed_int(&borrowed).is_none());

        let mixed = [json!(1), json!("two")];
        let borrowed: Vec<&serde_json::Value> = mixed.iter().collect();
        assert!(encode_typed_int(&borrowed).is_none());

        let floats = [json!(1.5)];
        let borrowed: Vec<&serde_json::Value> = floats.iter().collect();
        assert!(encode_typed_int(&borrowed).is_none());
    }

    #[test]
    fn v4_typed_int_rejects_malformed_payloads() {
        // width beyond the u32 lane cap
        let mut wide = vec![0u8, 33];
        wide.extend_from_slice(&[0x80]);
        let error = decode_typed_int(&wide, 128).unwrap_err();
        assert!(error.to_string().contains("invalid width"), "{error}");

        // packed block shorter than 128 × width / 8
        let trunc = vec![0u8, 7, 0x80];
        let error = decode_typed_int(&trunc, 128).unwrap_err();
        assert!(error.to_string().contains("truncated"), "{error}");

        // presence bitmap declared but missing
        let error = decode_typed_int(&[1u8], 64).unwrap_err();
        assert!(error.to_string().contains("bitmap"), "{error}");

        // overlong varint in the residual
        let mut varint = vec![0u8];
        varint.extend(std::iter::repeat_n(0x00u8, 11));
        let error = decode_typed_int(&varint, 1).unwrap_err();
        assert!(error.to_string().contains("varint"), "{error}");
    }

    /// The `__seq_no` shape: a per-doc-unique monotone counter must pick
    /// TYPED_INT (raced against DICT by size), stamp ZBS4, and round-trip.
    #[test]
    fn v4_seq_column_encodes_typed_int_and_roundtrips() {
        let docs: Vec<serde_json::Value> = (0..500u64)
            .map(|i| {
                json!({ "_id": format!("s{}", i), "_seq_no": 100 + i, "_source": { "tag": "t" } })
            })
            .collect();
        let encoded = encode_stored_v2(&serde_json::to_vec(&docs).unwrap());
        assert_eq!(
            &encoded[..4],
            STORED_V4_MAGIC,
            "a segment using a v4 codec must be stamped ZBS4"
        );
        let directory = parse_v2_directory(&encoded[4..]).unwrap();
        let seq = directory
            .columns
            .iter()
            .find(|column| column.name == "__seq_no")
            .unwrap();
        assert_eq!(seq.codec, ColCodec::TypedInt);
        assert!(
            seq.payload.len() < 700,
            "500 monotone ints must pack tightly, got {}",
            seq.payload.len()
        );

        let round: Vec<serde_json::Value> =
            serde_json::from_slice(&decode_stored(&encoded).unwrap()).unwrap();
        for (i, doc) in round.iter().enumerate() {
            assert_eq!(doc["_seq_no"].as_u64(), Some(100 + i as u64), "row {i}");
            assert_eq!(doc["_id"].as_str(), Some(format!("s{}", i).as_str()));
        }
    }

    /// #2427: the kept-column decode equals the full decode with the dropped
    /// fields deleted — including a kept COPY_OF whose source is dropped
    /// (decoded as a dependency, not emitted) and explicit nulls (ZBS3/V3
    /// present-null set) on both kept and dropped columns.
    #[test]
    fn decode_stored_keeping_matches_filtered_full_decode() {
        let docs: Vec<serde_json::Value> = (0..300u64)
            .map(|i| {
                let long = format!("source-text-{i}-padded-so-copy-of-wins-over-dict");
                let mut source = json!({
                    "title": format!("title {}", i % 7),
                    "long_a": long.clone(),
                    "long_b": long,
                    "body_vector": [i as f64 * 0.5, 1.25, -2.0],
                    "body_vector_chunks": [{ "text": "chunk", "vector": [0.1, 0.2] }],
                    "__xerj_passage_meta__body_vector": { "n": i },
                    "line": i,
                });
                if i % 5 == 0 {
                    source["title"] = serde_json::Value::Null;
                    source["body_vector"] = serde_json::Value::Null;
                }
                json!({ "_id": format!("d{i}"), "_seq_no": i, "_source": source })
            })
            .collect();
        let encoded = encode_stored_v2(&serde_json::to_vec(&docs).unwrap());
        let full: Vec<serde_json::Value> =
            serde_json::from_slice(&decode_stored(&encoded).unwrap()).unwrap();
        assert_eq!(full.len(), docs.len());

        let kept = ["title", "long_b", "line"];
        let keep = |name: &str| kept.contains(&name);
        let projected_bytes = decode_stored_keeping(&encoded, &keep)
            .unwrap()
            .expect("columnar section");
        let projected: Vec<serde_json::Value> = serde_json::from_slice(&projected_bytes).unwrap();
        assert_eq!(projected.len(), full.len());
        for (i, (got, mut want)) in projected.into_iter().zip(full).enumerate() {
            want["_source"]
                .as_object_mut()
                .unwrap()
                .retain(|key, _| kept.contains(&key.as_str()));
            assert_eq!(got, want, "row {i}");
            assert!(got["_source"].get("long_a").is_none(), "row {i}");
            assert!(got["_source"].get("body_vector").is_none(), "row {i}");
        }
        assert!(
            projected_bytes.len() * 2 < decode_stored(&encoded).unwrap().len(),
            "dropping the vector columns must shrink the decode"
        );

        // A legacy LZ4 section is not columnar: the caller falls back.
        let legacy = encode_stored_lz4(&serde_json::to_vec(&docs).unwrap());
        assert!(decode_stored_keeping(&legacy, &keep).unwrap().is_none());
    }

    /// The `_id` ↔ `doc_id` echo: the later column stores a 4-byte reference
    /// to the earlier one and decode materialises both.
    #[test]
    fn v4_copy_of_dedups_identical_columns() {
        let docs: Vec<serde_json::Value> = (0..400u64)
            .map(|i| {
                let id = format!("doc-{i}-with-a-rather-long-identifier-suffix");
                json!({ "_id": id.clone(), "_seq_no": i, "_source": { "doc_id": id, "tag": "x" } })
            })
            .collect();
        let encoded = encode_stored_v2(&serde_json::to_vec(&docs).unwrap());
        assert_eq!(&encoded[..4], STORED_V4_MAGIC);
        let directory = parse_v2_directory(&encoded[4..]).unwrap();
        let doc_id = directory
            .columns
            .iter()
            .find(|column| column.name == "doc_id")
            .unwrap();
        assert_eq!(doc_id.codec, ColCodec::CopyOf);
        assert_eq!(doc_id.payload.len(), 4, "copy-of payload is one u32");
        assert_eq!(
            copy_of_source_index(doc_id.payload).unwrap(),
            0,
            "references the __id column"
        );

        let round: Vec<serde_json::Value> =
            serde_json::from_slice(&decode_stored(&encoded).unwrap()).unwrap();
        for (i, doc) in round.iter().enumerate() {
            assert_eq!(doc["_id"], doc["_source"]["doc_id"], "row {i}");
            assert_eq!(
                doc["_id"].as_str(),
                Some(format!("doc-{i}-with-a-rather-long-identifier-suffix").as_str())
            );
        }
    }

    /// A segment expressible entirely with ZBS2 codecs must stay
    /// byte-identical ZBS2, and the merge entry at the flush level must
    /// agree byte-for-byte (the chooser found nothing to beat).
    #[test]
    fn v4_magic_written_only_when_a_v4_codec_or_form_is_used() {
        let docs: Vec<serde_json::Value> = (0..300u64)
            .map(|i| {
                json!({
                    "_id": i.to_string(),
                    "_seq_no": 7,
                    "_source": { "tag": if i % 2 == 0 { "a" } else { "b" } }
                })
            })
            .collect();
        let raw = serde_json::to_vec(&docs).unwrap();
        let flush = encode_stored_v2(&raw);
        assert_eq!(&flush[..4], STORED_V2_MAGIC, "no v4 feature → legacy bytes");
        let merge = encode_stored_v2_merge_at_level(&raw, STORED_ZSTD_LEVEL);
        assert_eq!(
            flush, merge,
            "the chooser with nothing to win must be byte-identical"
        );
    }

    /// ZBS4 features under a ZBS3 present-null wrapper: the wrap must not
    /// disturb TYPED_INT/COPY_OF, the explicit null must survive, and the
    /// column-projection and row-hydration paths must decode the new codecs
    /// selectively.
    #[test]
    fn v4_features_survive_zbs3_wrap_and_projection() {
        let docs: Vec<serde_json::Value> = (0..300u64)
            .map(|i| {
                let mut src = json!({ "doc_id": format!("z-{i}"), "n": (i as i64) * 3 - 450 });
                if i % 9 == 0 {
                    src["opt"] = serde_json::Value::Null;
                }
                json!({ "_id": format!("z-{i}"), "_seq_no": i, "_source": src })
            })
            .collect();
        let encoded = encode_stored_v2(&serde_json::to_vec(&docs).unwrap());
        assert_eq!(&encoded[..4], STORED_V3_MAGIC, "present nulls wrap as ZBS3");
        let (_present_nulls, inner) = split_stored_v3(&encoded).unwrap();
        assert_eq!(
            &inner[..4],
            STORED_V4_MAGIC,
            "inner blob carries the v4 codecs"
        );

        let round: Vec<serde_json::Value> =
            serde_json::from_slice(&decode_stored(&encoded).unwrap()).unwrap();
        assert_eq!(
            round[9]["_source"].get("opt"),
            Some(&serde_json::Value::Null),
            "present explicit null must survive"
        );
        assert!(round[10]["_source"].get("opt").is_none());
        assert_eq!(round[250]["_source"]["n"].as_i64(), Some(250 * 3 - 450));
        assert_eq!(round[123]["_source"]["doc_id"].as_str(), Some("z-123"));

        // Column projection over the new codecs.
        let StoredV2ProjectionResult::Projected(projected) =
            decode_stored_projection(&encoded, &["doc_id", "n"]).unwrap()
        else {
            panic!("ZBS4 columns must project");
        };
        assert_eq!(projected.columns["doc_id"][123].as_str(), Some("z-123"));
        assert_eq!(projected.columns["n"][123].as_i64(), Some(123 * 3 - 450));

        // Row hydration (fetch path) — selected rows only.
        match decode_stored_v2_rows(&encoded, &[7, 120]).unwrap() {
            StoredV2RowHydrationResult::Hydrated { rows, .. } => {
                assert_eq!(rows.len(), 2);
                assert_eq!(rows[0].ordinal, 7);
                assert_eq!(rows[0].id.as_str(), Some("z-7"));
                assert_eq!(rows[0].seq_no.as_u64(), Some(7));
                assert_eq!(
                    rows[0].source.get("doc_id").and_then(|v| v.as_str()),
                    Some("z-7")
                );
                assert_eq!(
                    rows[1].source.get("n").and_then(|v| v.as_i64()),
                    Some(120 * 3 - 450)
                );
            }
            other => panic!("rows must hydrate from the ZBS4 codecs: {other:?}"),
        }

        // Projected row hydration with a source-field subset.
        match decode_stored_v2_rows_projected(&encoded, &[7, 120], &["doc_id"]).unwrap() {
            StoredV2RowHydrationResult::Hydrated { rows, .. } => {
                assert!(rows[0].source.contains_key("doc_id"));
                assert!(!rows[0].source.contains_key("n"));
            }
            other => panic!("projected hydration must work over ZBS4: {other:?}"),
        }

        // Retained bound stays a true upper bound with the new codecs —
        // robust whether the frames carry content sizes (Some) or the
        // estimator fails open to `None`, the same contract as the #538 test.
        if let Some(bound) =
            stored_slices_retained_upper_bound(&encoded, docs.len() as u64).unwrap()
        {
            let actual = decode_stored(&encoded).unwrap().len() as u64;
            assert!(bound >= actual, "bound {bound} < actual {actual}");
        }
    }

    /// The fixpoint resolves a crafted COPY_OF → CROSS_DEP forward chain
    /// (the writer never emits one; decode recovers it) and hard-errors on
    /// genuine cycles, self- and out-of-range references.
    #[test]
    fn v4_copy_of_fixpoint_resolves_forward_chains_and_rejects_cycles() {
        let id_payload = serde_json::to_vec(&vec!["k"; 4]).unwrap();
        let seq_payload = serde_json::to_vec(&vec![0, 1, 2, 3]).unwrap();
        let chained = handcrafted_v2(
            4,
            &[
                (
                    "__id",
                    ColCodec::Lz4Json as u8,
                    lz4_flex::compress_prepend_size(&id_payload),
                ),
                (
                    "__seq_no",
                    ColCodec::Lz4Json as u8,
                    lz4_flex::compress_prepend_size(&seq_payload),
                ),
                ("a", ColCodec::CopyOf as u8, 3u32.to_le_bytes().to_vec()),
                ("b", ColCodec::CrossDep as u8, valid_cross_dep(1, 77)),
            ],
        );
        let round: Vec<serde_json::Value> =
            serde_json::from_slice(&decode_stored(&chained).unwrap()).unwrap();
        assert_eq!(round[0]["_source"]["a"], json!(77));
        assert!(round[1]["_source"].get("a").is_none(), "null cells drop");

        let self_ref = handcrafted_v2(
            1,
            &[("a", ColCodec::CopyOf as u8, 0u32.to_le_bytes().to_vec())],
        );
        let error = decode_stored(&self_ref).unwrap_err();
        assert!(
            error.to_string().contains("invalid source index"),
            "{error}"
        );
        let error = decode_stored_v2_projection(&self_ref, &["a"]).unwrap_err();
        assert!(error.to_string().contains("dependency cycle"), "{error}");

        let out_of_range = handcrafted_v2(
            1,
            &[("a", ColCodec::CopyOf as u8, 9u32.to_le_bytes().to_vec())],
        );
        assert!(decode_stored(&out_of_range).is_err());
        assert!(decode_stored_v2_projection(&out_of_range, &["a"]).is_err());

        let cycle = handcrafted_v2(
            1,
            &[
                ("a", ColCodec::CopyOf as u8, 1u32.to_le_bytes().to_vec()),
                ("b", ColCodec::CopyOf as u8, 0u32.to_le_bytes().to_vec()),
            ],
        );
        let error = decode_stored(&cycle).unwrap_err();
        assert!(error.to_string().contains("dependency cycle"), "{error}");

        // Row hydration declines a copy-of→copy-of chain (caller falls back
        // to the compatibility decoder) instead of following it blindly.
        let chain = handcrafted_v2(
            4,
            &[
                ("__id", ColCodec::Constant as u8, br#""k""#.to_vec()),
                ("__seq_no", ColCodec::Constant as u8, br#"0"#.to_vec()),
                ("dup", ColCodec::CopyOf as u8, 3u32.to_le_bytes().to_vec()),
                ("src", ColCodec::CopyOf as u8, 0u32.to_le_bytes().to_vec()),
            ],
        );
        match decode_stored_v2_rows(&chain, &[0]).unwrap() {
            StoredV2RowHydrationResult::UnsupportedDependencyShape { column } => {
                assert_eq!(column, "dup");
            }
            other => panic!("copy-of chain must decline selective hydration: {other:?}"),
        }
    }

    /// The estimator must count COPY_OF as its source's bound (already
    /// computed — sources are earlier) and fail closed on a crafted forward
    /// reference rather than under-count.
    #[test]
    fn v4_retained_bound_resolves_copy_of_and_fails_closed_on_forward_refs() {
        let ids = json!((0..256).map(|i| format!("id-{i}")).collect::<Vec<_>>());
        let encoded = handcrafted_v2(
            256,
            &[
                ("__id", ColCodec::Lz4Json as u8, lz4_json(&ids)),
                (
                    "__seq_no",
                    ColCodec::Constant as u8,
                    serde_json::to_vec(&json!(0)).unwrap(),
                ),
                ("echo", ColCodec::CopyOf as u8, 0u32.to_le_bytes().to_vec()),
            ],
        );
        let bound = stored_slices_retained_upper_bound(&encoded, 256)
            .unwrap()
            .unwrap();
        let actual = decode_stored(&encoded).unwrap().len() as u64;
        assert!(bound >= actual, "bound {bound} < actual {actual}");

        let forward = handcrafted_v2(
            256,
            &[
                ("__id", ColCodec::Constant as u8, br#""k""#.to_vec()),
                (
                    "__seq_no",
                    ColCodec::Constant as u8,
                    serde_json::to_vec(&json!(0)).unwrap(),
                ),
                (
                    "late_echo",
                    ColCodec::CopyOf as u8,
                    3u32.to_le_bytes().to_vec(),
                ),
                (
                    "real",
                    ColCodec::Constant as u8,
                    serde_json::to_vec(&json!("value")).unwrap(),
                ),
            ],
        );
        assert!(
            stored_slices_retained_upper_bound(&forward, 256).is_err(),
            "a forward copy-of reference must fail the estimator closed"
        );
    }

    /// Long-effort chooser mechanics: the compressor round-trips with a
    /// bounded window, the form-1 prefix layout is exact, and selection
    /// accounting keeps the incumbent bytes when the long form cannot win.
    #[test]
    fn v4_long_effort_form_roundtrip_and_selection_accounting() {
        let corpus: Vec<u8> = "the quick brown fox jumps over the lazy dog. "
            .repeat(5000)
            .into_bytes();
        let (long, window_log) = compress_long_effort(&corpus).unwrap();
        assert!(window_log <= RAW_LONG_WINDOW_LOG_MAX);
        assert_eq!(zstd::decode_all(long.as_slice()).unwrap(), corpus);

        // Selection accounting: with an artificially weak incumbent the long
        // form wins and carries exactly [1][level][window_log][frame].
        let (payload, form) = try_long_effort_zstd(&corpus, corpus.clone());
        assert_eq!(form, 1);
        assert_eq!(payload[0], 1);
        assert_eq!(payload[1], RAW_LONG_LEVEL as u8);
        assert_eq!(payload[2], window_log as u8);
        assert_eq!(&payload[3..], &long[..]);
        assert!(payload.len() < corpus.len());

        // A corpus where no effort level can move the size: the chooser must
        // return the incumbent untouched (form 0, same bytes).
        let tiny = b"x".to_vec();
        let incumbent = zstd::encode_all(Cursor::new(&tiny), STORED_ZSTD_LEVEL).unwrap();
        let (kept, form) = try_long_effort_zstd(&tiny, incumbent.clone());
        assert_eq!(form, 0);
        assert_eq!(kept, incumbent);
    }

    /// Ingest-regression fix: a background merge encodes at the operator's
    /// level with no long-effort candidate (byte-identical to the plain
    /// encode), an explicit force-merge runs the level-19 candidate (form-1
    /// level byte 19 and a smaller section on LDM-friendly text), and both
    /// decode to exactly the documents the flush encoding holds.
    #[test]
    fn background_merge_skips_long_effort_forcemerge_keeps_level_19() {
        let corpus: Vec<u8> = "the quick brown fox jumps over the lazy dog. "
            .repeat(5000)
            .into_bytes();
        let (fm, form) = try_long_effort_zstd_at(&corpus, corpus.clone(), RAW_LONG_LEVEL);
        assert_eq!(form, 1);
        assert_eq!(fm[1], RAW_LONG_LEVEL as u8);
        assert_eq!(zstd::decode_all(&fm[3..]).unwrap(), corpus);

        // A free-text column whose sentences repeat at long distance (what
        // the LDM candidate exists for).
        let pool: Vec<String> = (0..400u64)
            .map(|i| {
                format!(
                    "sentence {i} about shard {} replica {} and segment merge {} with payload {}",
                    i * 7919 % 1013,
                    i * 104_729 % 997,
                    i * 31 % 89,
                    i.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 20
                )
            })
            .collect();
        // More distinct bodies than DICT_MAX_CARDINALITY, so `body` is a
        // JSON fallback column rather than a dict.
        let docs: Vec<serde_json::Value> = (0..(DICT_MAX_CARDINALITY as u64 + 2000))
            .map(|i| {
                let a = &pool[(i * 37 % 400) as usize];
                let b = &pool[(i * 101 % 400) as usize];
                let c = &pool[(i * 211 % 400) as usize];
                json!({
                    "_id": format!("doc-{i}"),
                    "_seq_no": i,
                    "_source": { "body": format!("{a} {b} {c} doc {i}"), "n": i }
                })
            })
            .collect();
        let raw = serde_json::to_vec(&docs).unwrap();
        let level = 6;
        let plain = encode_stored_v2_at_level(&raw, level);
        let background = encode_stored_v2_merge_at_level(&raw, level);
        let forcemerge = encode_stored_v2_forcemerge_at_level(&raw, level);
        assert_eq!(
            background, plain,
            "a background merge must not run the long-effort candidate"
        );
        assert!(
            forcemerge.len() < background.len(),
            "force-merge keeps the max-effort encode ({} vs {})",
            forcemerge.len(),
            background.len()
        );
        let want: serde_json::Value =
            serde_json::from_slice(&decode_stored(&encode_stored_v2(&raw)).unwrap()).unwrap();
        for (name, enc) in [("background", &background), ("forcemerge", &forcemerge)] {
            let got: serde_json::Value =
                serde_json::from_slice(&decode_stored(enc).unwrap()).unwrap();
            assert_eq!(got, want, "{name} merge encode must round-trip");
        }
    }

    /// A handcrafted form-1 `RAW_JSON` column (what the merge-path chooser
    /// writes) must decode everywhere a form-0 column does: full decode,
    /// column projection, the kNN typed-vector path, and the estimator.
    #[test]
    fn v4_form1_raw_payload_decodes_across_all_paths() {
        let vectors = json!([[1.0, 2.0], [3.0, 4.0]]);
        let frame =
            zstd::bulk::compress(&serde_json::to_vec(&vectors).unwrap(), RAW_LONG_LEVEL).unwrap();
        let mut payload = vec![1u8, RAW_LONG_LEVEL as u8, 23];
        payload.extend_from_slice(&frame);
        let encoded = handcrafted_v2(
            2,
            &[
                ("__id", ColCodec::Constant as u8, br#""a""#.to_vec()),
                ("__seq_no", ColCodec::Constant as u8, br#"0"#.to_vec()),
                ("embedding", ColCodec::RawJson as u8, payload),
            ],
        );

        let full: Vec<serde_json::Value> =
            serde_json::from_slice(&decode_stored(&encoded).unwrap()).unwrap();
        assert_eq!(full[1]["_source"]["embedding"], json!([3.0, 4.0]));

        let StoredV2ProjectionResult::Projected(projected) =
            decode_stored_v2_projection(&encoded, &["embedding"]).unwrap()
        else {
            panic!("form-1 columns must project");
        };
        assert_eq!(projected.columns["embedding"][0], json!([1.0, 2.0]));

        let StoredV2KnnProjectionResult::Projected(knn) =
            decode_stored_v2_knn_projection(&encoded, "embedding", None).unwrap()
        else {
            panic!("form-1 columns must serve the kNN path");
        };
        assert_eq!(knn.vectors[1].as_ref().unwrap(), &vec![3.0f32, 4.0]);

        let bound = stored_slices_retained_upper_bound(&encoded, 2)
            .unwrap()
            .unwrap();
        let actual = decode_stored(&encoded).unwrap().len() as u64;
        assert!(bound >= actual, "bound {bound} < actual {actual}");
    }

    /// #2422: the columnar decode runs its columns and its row chunks in
    /// parallel. The result must stay byte-identical to the input across
    /// several row chunks and waves, with present nulls (#415), absent
    /// fields, embedding arrays and strings that need escaping.
    #[test]
    fn v2_parallel_decode_is_byte_identical_across_row_chunks() {
        let mut docs: Vec<serde_json::Value> = Vec::new();
        for i in 0..9000u64 {
            let mut source = serde_json::Map::new();
            source.insert("a".into(), json!(["x", "y", "z"][(i % 3) as usize]));
            // Doc 0 carries every field, so the decoder's first-seen column
            // order matches each document's key order.
            if i % 7 == 3 {
                source.insert("b".into(), serde_json::Value::Null);
            } else if i % 5 != 4 {
                source.insert("b".into(), json!(i * 3));
            }
            if i % 11 != 10 {
                source.insert("c".into(), json!(format!("line \"{i}\"\n\ttab")));
            }
            source.insert(
                "vec".into(),
                // Eighths are exact in f32, which the stored vector path keeps.
                json!((0..8).map(|k| (i * 8 + k) as f64 / 8.0).collect::<Vec<_>>()),
            );
            docs.push(json!({ "_id": i.to_string(), "_seq_no": i, "_source": source }));
        }
        let raw = serde_json::to_vec(&docs).unwrap();
        let encoded = encode_stored_v2(&raw);
        assert!(
            is_columnar_stored_magic(&encoded) || &encoded[..4] == STORED_V3_MAGIC,
            "fixture must take the columnar codec"
        );
        let decoded = decode_stored(&encoded).unwrap();
        assert!(decoded == raw, "parallel columnar decode changed the bytes");
    }

    /// #2422: `zstd_decode_presized` must return exactly what
    /// `zstd::decode_all` does, including for frames without a declared
    /// size and for concatenated frames, which keep the `decode_all` path.
    #[test]
    fn presized_zstd_decode_matches_decode_all() {
        let data: Vec<u8> = (0..200_000u32)
            .flat_map(|i| (i % 251).to_le_bytes())
            .collect();
        let sized = zstd::bulk::compress(&data, 3).unwrap();
        assert!(zstd::zstd_safe::get_frame_content_size(&sized)
            .unwrap()
            .is_some());
        let mut unsized_frame = Vec::new();
        {
            let mut encoder = zstd::stream::write::Encoder::new(&mut unsized_frame, 3).unwrap();
            encoder.include_contentsize(false).unwrap();
            std::io::Write::write_all(&mut encoder, &data).unwrap();
            encoder.finish().unwrap();
        }
        assert!(zstd::zstd_safe::get_frame_content_size(&unsized_frame)
            .unwrap()
            .is_none());
        let mut concatenated = sized.clone();
        concatenated.extend_from_slice(&sized);
        for frame in [&sized, &unsized_frame, &concatenated] {
            assert_eq!(
                zstd_decode_presized(frame).unwrap(),
                zstd::decode_all(frame.as_slice()).unwrap()
            );
        }
        let mut corrupt = sized.clone();
        let mid = corrupt.len() / 2;
        corrupt.truncate(mid);
        assert!(zstd_decode_presized(&corrupt).is_err());
    }

    #[test]
    fn parse_stored_doc_source_projected_matches_serde_and_skips_vectors() {
        let vec128: Vec<f32> = (0..128).map(|i| (i as f32 * 0.137).sin()).collect();
        let doc = serde_json::json!({
            "_id": "doc-42",
            "_seq_no": 42,
            "_source": {
                "category": "electronics",
                "title": "hello \"world\"\nline2 \\ slash",
                "vec": vec128,
                "nested": {"a": [1, {"b": "}]\"["}], "flag": true},
                "count": 12345,
                "active": false,
                "empty_val": null
            }
        });
        let raw = serde_json::to_vec(&doc).unwrap();

        // Keep only `category` — skips 128-float `vec` and `nested`.
        let (id, src) =
            parse_stored_doc_source_projected(&raw, |k| k == "category").expect("canonical doc");
        assert_eq!(id, "doc-42");
        assert_eq!(src, serde_json::json!({"category": "electronics"}));

        // Keep escaped string, number, bool, null, nested object; skip `vec`.
        let (id, src) = parse_stored_doc_source_projected(&raw, |k| k != "vec").unwrap();
        assert_eq!(id, "doc-42");
        let mut expected = doc["_source"].as_object().unwrap().clone();
        expected.remove("vec");
        assert_eq!(src, serde_json::Value::Object(expected));

        // Keep nothing (`_source: false` case).
        let (id, src) = parse_stored_doc_source_projected(&raw, |_| false).unwrap();
        assert_eq!(id, "doc-42");
        assert_eq!(src, serde_json::json!({}));

        // Legacy doc without `_source` returns None so caller falls back.
        let legacy = br#"{"_id":"old","category":"x"}"#;
        assert!(parse_stored_doc_source_projected(legacy, |_| true).is_none());

        // Malformed / trailing bytes return None.
        let mut bad = raw.clone();
        bad.extend_from_slice(b" trailing");
        assert!(parse_stored_doc_source_projected(&bad, |_| true).is_none());
    }

    #[test]
    fn brace_walk_json_array_offsets_simd_handles_strings_and_nested_objects() {
        let docs = serde_json::json!([
            {"_id": "1", "_source": {"text": "braces } { \" inside", "vec": [1.0, 2.0, 3.0]}},
            {"_id": "2", "_source": {"nested": {"a": {"b": [1, 2]}}, "k": "v"}},
            {"_id": "3", "_source": {}}
        ]);
        let raw = serde_json::to_vec(&docs).unwrap();
        let offsets = brace_walk_json_array_offsets_simd(&raw);
        assert_eq!(offsets.len(), 3);
        for (i, &(s, e)) in offsets.iter().enumerate() {
            let parsed: serde_json::Value =
                serde_json::from_slice(&raw[s as usize..e as usize]).unwrap();
            assert_eq!(parsed, docs[i]);
        }
    }
}

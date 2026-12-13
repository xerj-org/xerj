//! Immutable time-partitioned on-disk columnar segments, atomic manifest,
//! late-arrival routing, compaction, and retention expiry.
//!
//! ## On-disk layout
//! ```text
//! <base_dir>/<index>/
//!   manifest.json               (atomic temp + fsync + rename)
//!   <partition_id>/             (e.g. 2026-12-13T17 for 1h granularity)
//!     seg-00000001.xlog         (immutable columnar blocks + metadata footer)
//!     seg-00000002.xlog
//! ```
//!
//! ## Concurrency model
//! Readers grab a copy-on-write snapshot (`Arc<StoreSnapshot>`) plus any
//! active/frozen memtable batches under microsecond locks, then read column
//! byte ranges lock-free via positional `read_exact_at` across rayon workers.
//! Flushing, compaction, and retention never block concurrent readers.

use byteorder::{LittleEndian, ReadBytesExt, WriteBytesExt};
use chrono::{DateTime, Datelike, Timelike, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use tracing::{debug, info, warn};
use xerj_common::XerjError;
use xerj_compress::codec::{get_codec, CompressionLevel};

use crate::columnar::{
    BlockMeta, Column, ColumnBlockMeta, ColumnReader, ColumnType, ColumnValue, ColumnWriter,
};
use crate::ingest::{extract_template, LogRecord};
use crate::retention::RetentionPolicy;

/// Result alias.
pub type Result<T> = std::result::Result<T, XerjError>;

const SEGMENT_MAGIC: &[u8; 8] = b"XLOG0001";
const TRAILER_MAGIC: &[u8; 4] = b"XEND";
const HEADER_LEN: usize = 12;
const TRAILER_LEN: usize = 24;
const MANIFEST_VERSION: u32 = 1;
const MAX_BLOOM_STR_LEN: usize = 256;

/// Default rows per columnar block inside an `.xlog` segment.
pub const DEFAULT_BLOCK_SIZE_ROWS: usize = 4_096;

/// Default rows per partition memtable before triggering an automatic flush.
pub const DEFAULT_MEMTABLE_FLUSH_ROWS: usize = 32_768;

// ─────────────────────────────────────────────────────────────────────────────
// Partition granularity
// ─────────────────────────────────────────────────────────────────────────────

/// Time-partition bucket width matching `LogsConfig::time_partition`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PartitionGranularity {
    #[serde(rename = "1m")]
    Minute1,
    #[serde(rename = "5m")]
    Minute5,
    #[serde(rename = "15m")]
    Minute15,
    #[default]
    #[serde(rename = "1h")]
    Hour1,
    #[serde(rename = "6h")]
    Hour6,
    #[serde(rename = "1d")]
    Day1,
}

impl PartitionGranularity {
    /// Parse a config string such as `"1m"`, `"5m"`, `"15m"`, `"1h"`, `"6h"`, `"1d"`.
    pub fn from_spec(spec: &str) -> Option<Self> {
        match spec.trim().to_ascii_lowercase().as_str() {
            "1m" => Some(Self::Minute1),
            "5m" => Some(Self::Minute5),
            "15m" => Some(Self::Minute15),
            "1h" => Some(Self::Hour1),
            "6h" => Some(Self::Hour6),
            "1d" => Some(Self::Day1),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Minute1 => "1m",
            Self::Minute5 => "5m",
            Self::Minute15 => "15m",
            Self::Hour1 => "1h",
            Self::Hour6 => "6h",
            Self::Day1 => "1d",
        }
    }

    pub fn duration_secs(&self) -> i64 {
        match self {
            Self::Minute1 => 60,
            Self::Minute5 => 300,
            Self::Minute15 => 900,
            Self::Hour1 => 3_600,
            Self::Hour6 => 21_600,
            Self::Day1 => 86_400,
        }
    }

    /// Compute the partition ID and inclusive `[start_ts_ns, end_ts_ns]` bounds
    /// for a timestamp in Unix nanoseconds.
    pub fn partition_for_ts(&self, ts_ns: i64) -> PartitionBounds {
        let dur_secs = self.duration_secs();
        let ts_secs = ts_ns.div_euclid(1_000_000_000);
        let start_secs = ts_secs.div_euclid(dur_secs).saturating_mul(dur_secs);
        let end_secs_excl = start_secs.saturating_add(dur_secs);
        let start_ts_ns = start_secs.saturating_mul(1_000_000_000);
        let end_ts_ns = end_secs_excl
            .saturating_mul(1_000_000_000)
            .saturating_sub(1);

        let dt = DateTime::from_timestamp(start_secs, 0).unwrap_or_default();
        let id = match self {
            Self::Day1 => format!("{:04}-{:02}-{:02}", dt.year(), dt.month(), dt.day()),
            Self::Hour1 | Self::Hour6 => format!(
                "{:04}-{:02}-{:02}T{:02}",
                dt.year(),
                dt.month(),
                dt.day(),
                dt.hour()
            ),
            Self::Minute1 | Self::Minute5 | Self::Minute15 => format!(
                "{:04}-{:02}-{:02}T{:02}-{:02}",
                dt.year(),
                dt.month(),
                dt.day(),
                dt.hour(),
                dt.minute()
            ),
        };
        PartitionBounds {
            id,
            start_ts_ns,
            end_ts_ns,
        }
    }
}

/// Canonical identifier and inclusive nanosecond range of a time partition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartitionBounds {
    pub id: String,
    pub start_ts_ns: i64,
    pub end_ts_ns: i64,
}

// ─────────────────────────────────────────────────────────────────────────────
// Store configuration
// ─────────────────────────────────────────────────────────────────────────────

/// Runtime configuration for a [`ColumnarLogStore`].
#[derive(Debug, Clone)]
pub struct LogStoreConfig {
    /// Target rows per columnar block inside `.xlog` segments.
    pub block_size_rows: usize,
    /// Rows per partition memtable before automatic flush to an immutable segment.
    pub memtable_flush_rows: usize,
    /// Block compression codec level.
    pub compression: CompressionLevel,
    /// Build per-block Bloom filters on string/keyword columns.
    pub enable_bloom: bool,
    /// Bloom filter bits per distinct key (default 10 ≈ 1% FPR).
    pub bloom_bits_per_key: usize,
    /// Time partition width.
    pub partition_granularity: PartitionGranularity,
    /// Data retention policy.
    pub retention_policy: RetentionPolicy,
}

impl Default for LogStoreConfig {
    fn default() -> Self {
        Self {
            block_size_rows: DEFAULT_BLOCK_SIZE_ROWS,
            memtable_flush_rows: DEFAULT_MEMTABLE_FLUSH_ROWS,
            compression: CompressionLevel::Balanced,
            enable_bloom: true,
            bloom_bits_per_key: 10,
            partition_granularity: PartitionGranularity::Hour1,
            retention_policy: RetentionPolicy::default(),
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Segment footer & reader/writer
// ─────────────────────────────────────────────────────────────────────────────

/// Footer stored at the end of every `.xlog` segment file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SegmentFooter {
    pub segment_id: u64,
    pub partition_id: String,
    pub row_count: u64,
    pub min_ts: i64,
    pub max_ts: i64,
    pub raw_json_bytes: u64,
    pub blocks: Vec<BlockMeta>,
}

fn compression_to_tag(level: CompressionLevel) -> u8 {
    match level {
        CompressionLevel::None => 0,
        CompressionLevel::Fast => 1,
        CompressionLevel::Balanced => 2,
        CompressionLevel::Best => 3,
    }
}

fn tag_to_compression(tag: u8) -> Result<CompressionLevel> {
    match tag {
        0 => Ok(CompressionLevel::None),
        1 => Ok(CompressionLevel::Fast),
        2 => Ok(CompressionLevel::Balanced),
        3 => Ok(CompressionLevel::Best),
        other => Err(XerjError::storage(format!(
            "unsupported xlog compression tag: {other}"
        ))),
    }
}

/// Estimate raw JSON byte size of a batch of records (for compression ratio metrics).
fn estimate_raw_json_bytes(records: &[LogRecord]) -> u64 {
    records
        .iter()
        .map(|r| serde_json::to_vec(r).map(|v| v.len() as u64).unwrap_or(0))
        .sum()
}

/// Write a sorted batch of records into an immutable `.xlog` segment file atomically.
pub fn write_segment(
    path: &Path,
    segment_id: u64,
    partition_id: &str,
    mut records: Vec<LogRecord>,
    config: &LogStoreConfig,
) -> Result<(SegmentFooter, u64)> {
    if records.is_empty() {
        return Err(XerjError::internal("cannot write empty columnar segment"));
    }

    // Sort by timestamp ascending so delta-of-delta encoding is optimal and
    // each block has tight, non-overlapping [min_ts, max_ts] bounds.
    records.sort_by_key(|r| r.timestamp);

    let raw_json_bytes = estimate_raw_json_bytes(&records);
    let total_rows = records.len() as u64;
    let seg_min_ts = records.first().map(|r| r.timestamp).unwrap_or(0);
    let seg_max_ts = records.last().map(|r| r.timestamp).unwrap_or(0);

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| XerjError::storage_io("create segment partition dir", e))?;
    }

    let tmp_path = path.with_extension("xlog.tmp");
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&tmp_path)
        .map_err(|e| XerjError::storage_io("create temp segment", e))?;

    // Header: magic (8) + compression tag (1) + reserved (3)
    let mut header = [0u8; HEADER_LEN];
    header[0..8].copy_from_slice(SEGMENT_MAGIC);
    header[8] = compression_to_tag(config.compression);
    file.write_all(&header)
        .map_err(|e| XerjError::storage_io("write segment header", e))?;
    let mut cursor_offset = HEADER_LEN as u64;

    let block_size = config.block_size_rows.max(1);
    let mut blocks = Vec::with_capacity(records.len().div_ceil(block_size));

    for (block_idx, chunk) in records.chunks(block_size).enumerate() {
        let block_meta = write_block(
            &mut file,
            &mut cursor_offset,
            block_idx as u32,
            chunk,
            config,
        )?;
        blocks.push(block_meta);
    }

    let footer = SegmentFooter {
        segment_id,
        partition_id: partition_id.to_owned(),
        row_count: total_rows,
        min_ts: seg_min_ts,
        max_ts: seg_max_ts,
        raw_json_bytes,
        blocks,
    };

    let footer_json = serde_json::to_vec(&footer)
        .map_err(|e| XerjError::serialization(format!("segment footer serialize: {e}")))?;
    let footer_uncompressed_len = footer_json.len() as u32;
    let footer_compressed = get_codec(CompressionLevel::Fast).compress(&footer_json)?;
    let footer_compressed_len = footer_compressed.len() as u32;
    let footer_crc = crc32fast::hash(&footer_compressed);
    let footer_offset = cursor_offset;

    file.write_all(&footer_compressed)
        .map_err(|e| XerjError::storage_io("write segment footer", e))?;

    let mut trailer = Vec::with_capacity(TRAILER_LEN);
    trailer
        .write_u64::<LittleEndian>(footer_offset)
        .map_err(|e| XerjError::internal(e.to_string()))?;
    trailer
        .write_u32::<LittleEndian>(footer_compressed_len)
        .map_err(|e| XerjError::internal(e.to_string()))?;
    trailer
        .write_u32::<LittleEndian>(footer_uncompressed_len)
        .map_err(|e| XerjError::internal(e.to_string()))?;
    trailer
        .write_u32::<LittleEndian>(footer_crc)
        .map_err(|e| XerjError::internal(e.to_string()))?;
    trailer.extend_from_slice(TRAILER_MAGIC);

    file.write_all(&trailer)
        .map_err(|e| XerjError::storage_io("write segment trailer", e))?;
    file.flush()
        .map_err(|e| XerjError::storage_io("flush segment", e))?;
    file.sync_all()
        .map_err(|e| XerjError::storage_io("fsync segment", e))?;

    let disk_bytes = cursor_offset + footer_compressed.len() as u64 + TRAILER_LEN as u64;
    drop(file);

    fs::rename(&tmp_path, path).map_err(|e| XerjError::storage_io("rename segment", e))?;
    sync_parent_dir(path);

    Ok((footer, disk_bytes))
}

fn write_block(
    file: &mut File,
    cursor_offset: &mut u64,
    block_id: u32,
    records: &[LogRecord],
    config: &LogStoreConfig,
) -> Result<BlockMeta> {
    let row_count = records.len();
    let min_ts = records.first().map(|r| r.timestamp).unwrap_or(0);
    let max_ts = records.last().map(|r| r.timestamp).unwrap_or(0);

    let mut ts_col = Column::with_capacity("timestamp", ColumnType::Timestamp, row_count);
    let mut level_col = Column::with_capacity("level", ColumnType::String, row_count);
    let mut msg_col = Column::with_capacity("message", ColumnType::String, row_count);
    let mut tmpl_col = Column::with_capacity("_template", ColumnType::String, row_count);

    // Discover all dynamic field names across this block and infer column types.
    let mut extra_types: BTreeMap<String, Option<ColumnType>> = BTreeMap::new();
    for r in records {
        for (k, v) in &r.fields {
            if matches!(k.as_str(), "timestamp" | "level" | "message" | "_template") {
                continue;
            }
            let entry = extra_types.entry(k.clone()).or_insert(None);
            let inferred = infer_value_type(v);
            *entry = merge_column_type(*entry, inferred);
        }
    }

    let mut extra_cols: BTreeMap<String, Column> = extra_types
        .into_iter()
        .map(|(k, ty)| {
            let col_type = ty.unwrap_or(ColumnType::String);
            (k.clone(), Column::with_capacity(k, col_type, row_count))
        })
        .collect();

    for r in records {
        ts_col.push(ColumnValue::Timestamp(r.timestamp));
        match &r.level {
            Some(l) => level_col.push(ColumnValue::String(l.clone())),
            None => level_col.push(ColumnValue::Null),
        }
        match &r.message {
            Some(m) => {
                tmpl_col.push(ColumnValue::String(extract_template(m)));
                msg_col.push(ColumnValue::String(m.clone()));
            }
            None => {
                tmpl_col.push(ColumnValue::Null);
                msg_col.push(ColumnValue::Null);
            }
        }
        for (name, col) in &mut extra_cols {
            let val = match r.fields.get(name) {
                Some(v) => json_to_column_value(v, col.column_type),
                None => ColumnValue::Null,
            };
            col.push(val);
        }
    }

    let mut columns_meta = BTreeMap::new();
    let all_cols = [ts_col, level_col, msg_col, tmpl_col]
        .into_iter()
        .chain(extra_cols.into_values());

    for col in all_cols {
        let name = col.name.clone();
        let column_type = col.column_type;
        let stats = col.stats.clone();
        let bloom = if config.enable_bloom && column_type == ColumnType::String {
            let max_len = col
                .values
                .iter()
                .filter_map(|v| match v {
                    ColumnValue::String(s) => Some(s.len()),
                    _ => None,
                })
                .max()
                .unwrap_or(0);
            if max_len <= MAX_BLOOM_STR_LEN {
                let case_insensitive = name == "level";
                col.build_bloom_filter(config.bloom_bits_per_key, case_insensitive)
            } else {
                None
            }
        } else {
            None
        };

        let (compressed, uncompressed_len) =
            ColumnWriter::new(col, config.compression).encode_nullable()?;
        let offset = *cursor_offset;
        file.write_all(&compressed)
            .map_err(|e| XerjError::storage_io("write column chunk", e))?;
        *cursor_offset += compressed.len() as u64;

        columns_meta.insert(
            name,
            ColumnBlockMeta {
                column_type,
                offset,
                compressed_len: compressed.len() as u32,
                uncompressed_len: uncompressed_len as u32,
                stats,
                bloom,
            },
        );
    }

    Ok(BlockMeta {
        block_id,
        row_count: row_count as u32,
        min_ts,
        max_ts,
        columns: columns_meta,
    })
}

fn infer_value_type(v: &Value) -> Option<ColumnType> {
    match v {
        Value::Null => None,
        Value::Bool(_) => Some(ColumnType::Bool),
        Value::Number(n) => {
            if n.is_i64() {
                Some(ColumnType::I64)
            } else {
                Some(ColumnType::F64)
            }
        }
        Value::String(_) | Value::Array(_) | Value::Object(_) => Some(ColumnType::String),
    }
}

fn merge_column_type(cur: Option<ColumnType>, next: Option<ColumnType>) -> Option<ColumnType> {
    match (cur, next) {
        (None, x) | (x, None) => x,
        (Some(a), Some(b)) if a == b => Some(a),
        (Some(ColumnType::I64), Some(ColumnType::F64))
        | (Some(ColumnType::F64), Some(ColumnType::I64)) => Some(ColumnType::F64),
        _ => Some(ColumnType::String),
    }
}

fn json_to_column_value(v: &Value, col_type: ColumnType) -> ColumnValue {
    if v.is_null() {
        return ColumnValue::Null;
    }
    match col_type {
        ColumnType::Bool => v.as_bool().map_or(ColumnValue::Null, ColumnValue::Bool),
        ColumnType::I64 => v
            .as_i64()
            .or_else(|| v.as_f64().map(|f| f as i64))
            .map_or(ColumnValue::Null, ColumnValue::I64),
        ColumnType::F64 => v.as_f64().map_or(ColumnValue::Null, ColumnValue::F64),
        ColumnType::Timestamp => v.as_i64().map_or(ColumnValue::Null, ColumnValue::Timestamp),
        ColumnType::String => match v {
            Value::String(s) => ColumnValue::String(s.clone()),
            other => ColumnValue::String(other.to_string()),
        },
        ColumnType::Binary => match v {
            Value::String(s) => ColumnValue::Binary(s.as_bytes().to_vec()),
            other => ColumnValue::Binary(other.to_string().into_bytes()),
        },
    }
}

pub(crate) fn column_value_to_json(v: &ColumnValue) -> Value {
    match v {
        ColumnValue::Timestamp(t) => Value::from(*t),
        ColumnValue::I64(n) => Value::from(*n),
        ColumnValue::F64(f) => serde_json::Number::from_f64(*f)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        ColumnValue::String(s) => Value::String(s.clone()),
        ColumnValue::Bool(b) => Value::Bool(*b),
        ColumnValue::Binary(b) => Value::String(String::from_utf8_lossy(b).into_owned()),
        ColumnValue::Null => Value::Null,
    }
}

/// Immutable reader for a single `.xlog` columnar segment file.
///
/// Opening a segment reads ONLY the header and compressed metadata footer —
/// column data blocks are read lazily on demand via lock-free positional I/O.
#[derive(Debug)]
pub struct SegmentReader {
    path: PathBuf,
    file: File,
    compression: CompressionLevel,
    footer: SegmentFooter,
    disk_bytes: u64,
}

impl SegmentReader {
    /// Open an existing `.xlog` file and validate its header, trailer, and CRC32.
    pub fn open(path: PathBuf) -> Result<Self> {
        let mut file =
            File::open(&path).map_err(|e| XerjError::storage_io("open xlog segment", e))?;
        let disk_bytes = file
            .metadata()
            .map_err(|e| XerjError::storage_io("stat xlog segment", e))?
            .len();

        if disk_bytes < (HEADER_LEN + TRAILER_LEN) as u64 {
            return Err(XerjError::storage(format!(
                "corrupt xlog segment {:?}: file too small ({disk_bytes} bytes)",
                path
            )));
        }

        let mut header = [0u8; HEADER_LEN];
        file.read_exact(&mut header)
            .map_err(|e| XerjError::storage_io("read xlog header", e))?;
        if &header[0..8] != SEGMENT_MAGIC {
            return Err(XerjError::storage(format!(
                "invalid xlog magic in {:?}",
                path
            )));
        }
        let compression = tag_to_compression(header[8])?;

        file.seek(SeekFrom::End(-(TRAILER_LEN as i64)))
            .map_err(|e| XerjError::storage_io("seek xlog trailer", e))?;
        let mut trailer = [0u8; TRAILER_LEN];
        file.read_exact(&mut trailer)
            .map_err(|e| XerjError::storage_io("read xlog trailer", e))?;
        if &trailer[20..24] != TRAILER_MAGIC {
            return Err(XerjError::storage(format!(
                "invalid xlog trailer magic in {:?}",
                path
            )));
        }

        let mut cur = Cursor::new(&trailer[0..20]);
        let footer_offset = cur
            .read_u64::<LittleEndian>()
            .map_err(|e| XerjError::internal(e.to_string()))?;
        let footer_compressed_len =
            cur.read_u32::<LittleEndian>()
                .map_err(|e| XerjError::internal(e.to_string()))? as usize;
        let footer_uncompressed_len =
            cur.read_u32::<LittleEndian>()
                .map_err(|e| XerjError::internal(e.to_string()))? as usize;
        let expected_crc = cur
            .read_u32::<LittleEndian>()
            .map_err(|e| XerjError::internal(e.to_string()))?;

        if footer_offset
            .checked_add(footer_compressed_len as u64)
            .is_none_or(|end| end > disk_bytes - TRAILER_LEN as u64)
        {
            return Err(XerjError::storage(format!(
                "corrupt xlog footer bounds in {:?}",
                path
            )));
        }

        file.seek(SeekFrom::Start(footer_offset))
            .map_err(|e| XerjError::storage_io("seek xlog footer", e))?;
        let mut footer_compressed = vec![0u8; footer_compressed_len];
        file.read_exact(&mut footer_compressed)
            .map_err(|e| XerjError::storage_io("read xlog footer", e))?;

        let actual_crc = crc32fast::hash(&footer_compressed);
        if actual_crc != expected_crc {
            return Err(XerjError::storage(format!(
                "xlog footer CRC mismatch in {:?}: expected {expected_crc:#x}, got {actual_crc:#x}",
                path
            )));
        }

        let footer_json = get_codec(CompressionLevel::Fast)
            .decompress(&footer_compressed, footer_uncompressed_len)?;
        let footer: SegmentFooter = serde_json::from_slice(&footer_json)
            .map_err(|e| XerjError::serialization(format!("parse xlog footer: {e}")))?;

        Ok(Self {
            path,
            file,
            compression,
            footer,
            disk_bytes,
        })
    }

    pub fn footer(&self) -> &SegmentFooter {
        &self.footer
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn disk_bytes(&self) -> u64 {
        self.disk_bytes
    }

    pub fn compression(&self) -> CompressionLevel {
        self.compression
    }

    /// Read and decode a single column from `block_idx` without touching any
    /// other column in the block (projection pushdown).
    pub fn read_column(
        &self,
        block_idx: usize,
        col_name: &str,
    ) -> Result<Option<Vec<ColumnValue>>> {
        let Some(block) = self.footer.blocks.get(block_idx) else {
            return Ok(None);
        };
        let Some(meta) = block.columns.get(col_name) else {
            return Ok(None);
        };
        let mut buf = vec![0u8; meta.compressed_len as usize];
        read_exact_at_compat(&self.file, &mut buf, meta.offset)?;
        let reader = ColumnReader::new(
            col_name,
            meta.column_type,
            buf,
            meta.uncompressed_len as usize,
        );
        let vals = reader.decode_nullable(self.compression)?;
        Ok(Some(vals))
    }

    /// Reconstruct all records in this segment (used during compaction).
    pub fn read_all_records(&self) -> Result<Vec<LogRecord>> {
        let mut out = Vec::with_capacity(self.footer.row_count as usize);
        for (block_idx, block) in self.footer.blocks.iter().enumerate() {
            let row_count = block.row_count as usize;
            let ts_vals = self
                .read_column(block_idx, "timestamp")?
                .unwrap_or_else(|| vec![ColumnValue::Timestamp(0); row_count]);
            let level_vals = self.read_column(block_idx, "level")?;
            let msg_vals = self.read_column(block_idx, "message")?;

            let mut extra_decoded: Vec<(String, Vec<ColumnValue>)> = Vec::new();
            for col_name in block.columns.keys() {
                if matches!(
                    col_name.as_str(),
                    "timestamp" | "level" | "message" | "_template"
                ) {
                    continue;
                }
                if let Some(vals) = self.read_column(block_idx, col_name)? {
                    extra_decoded.push((col_name.clone(), vals));
                }
            }

            for i in 0..row_count {
                let timestamp = match ts_vals.get(i) {
                    Some(ColumnValue::Timestamp(t)) => *t,
                    _ => 0,
                };
                let level = level_vals.as_ref().and_then(|v| match v.get(i) {
                    Some(ColumnValue::String(s)) => Some(s.clone()),
                    _ => None,
                });
                let message = msg_vals.as_ref().and_then(|v| match v.get(i) {
                    Some(ColumnValue::String(s)) => Some(s.clone()),
                    _ => None,
                });
                let mut fields = HashMap::new();
                for (name, vals) in &extra_decoded {
                    if let Some(val) = vals.get(i) {
                        if !matches!(val, ColumnValue::Null) {
                            fields.insert(name.clone(), column_value_to_json(val));
                        }
                    }
                }
                out.push(LogRecord {
                    timestamp,
                    level,
                    message,
                    fields,
                });
            }
        }
        Ok(out)
    }
}

#[cfg(unix)]
fn read_exact_at_compat(file: &File, buf: &mut [u8], offset: u64) -> Result<()> {
    use std::os::unix::fs::FileExt;
    file.read_exact_at(buf, offset)
        .map_err(|e| XerjError::storage_io("read_exact_at xlog column", e))
}

#[cfg(not(unix))]
fn read_exact_at_compat(file: &File, buf: &mut [u8], offset: u64) -> Result<()> {
    let mut cloned = file
        .try_clone()
        .map_err(|e| XerjError::storage_io("clone xlog file", e))?;
    cloned
        .seek(SeekFrom::Start(offset))
        .map_err(|e| XerjError::storage_io("seek xlog column", e))?;
    cloned
        .read_exact(buf)
        .map_err(|e| XerjError::storage_io("read xlog column", e))
}

fn sync_parent_dir(path: &Path) {
    if let Some(parent) = path.parent() {
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Manifest & Store Snapshot
// ─────────────────────────────────────────────────────────────────────────────

/// Persisted metadata for a single immutable segment.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SegmentManifestEntry {
    pub segment_id: u64,
    pub file_name: String,
    pub row_count: u64,
    pub block_count: usize,
    pub min_ts: i64,
    pub max_ts: i64,
    pub disk_bytes: u64,
    pub raw_json_bytes: u64,
}

/// Persisted metadata for one time partition.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PartitionManifest {
    pub partition_id: String,
    pub start_ts_ns: i64,
    pub end_ts_ns: i64,
    pub segments: Vec<SegmentManifestEntry>,
}

/// Atomic on-disk manifest for a single index's columnar log store.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoreManifest {
    pub version: u32,
    pub index: String,
    pub next_segment_id: u64,
    pub partition_granularity: PartitionGranularity,
    pub retention_policy: RetentionPolicy,
    pub partitions: BTreeMap<String, PartitionManifest>,
}

/// Immutable point-in-time snapshot of flushed segments for lock-free readers.
#[derive(Debug, Clone)]
pub struct StoreSnapshot {
    pub manifest: StoreManifest,
    /// `partition_id -> list of open immutable SegmentReaders`
    pub segments: BTreeMap<String, Vec<Arc<SegmentReader>>>,
}

#[derive(Debug)]
struct PartitionMemtable {
    bounds: PartitionBounds,
    records: Vec<LogRecord>,
}

#[derive(Debug, Clone)]
pub(crate) struct FrozenBatch {
    pub(crate) partition_id: String,
    pub(crate) bounds: PartitionBounds,
    pub(crate) records: Arc<Vec<LogRecord>>,
}

struct VisibleState {
    snapshot: Arc<StoreSnapshot>,
    /// In-flight memtable batches currently being flushed to `.xlog` segments.
    /// Removed atomically in the same lock acquisition that publishes the new
    /// `StoreSnapshot` so readers never observe gaps or duplicates.
    frozen: BTreeMap<u64, FrozenBatch>,
}

// ─────────────────────────────────────────────────────────────────────────────
// Operation reports & stats
// ─────────────────────────────────────────────────────────────────────────────

/// Result of ingesting a batch of records into [`ColumnarLogStore`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IngestBatchResult {
    pub ingested: usize,
    pub partitions_touched: usize,
    pub auto_flushed_segments: usize,
}

/// Compaction result for a single partition.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PartitionCompactionResult {
    pub partition_id: String,
    pub input_segments: usize,
    pub output_segment_id: u64,
    pub row_count: u64,
    pub bytes_before: u64,
    pub bytes_after: u64,
}

/// Aggregate result of compacting one or more partitions.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CompactionReport {
    pub partitions_compacted: usize,
    pub segments_merged: usize,
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub details: Vec<PartitionCompactionResult>,
}

/// Result of enforcing retention on a [`ColumnarLogStore`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RetentionEnforcementReport {
    pub expired_partitions: Vec<String>,
    pub removed_segments: usize,
    pub reclaimed_bytes: u64,
}

/// Per-partition statistics returned inside [`StoreStats`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PartitionStats {
    pub partition_id: String,
    pub start_ts_ns: i64,
    pub end_ts_ns: i64,
    pub segment_count: usize,
    pub block_count: usize,
    pub flushed_rows: u64,
    pub memtable_rows: u64,
    pub disk_bytes: u64,
    pub raw_json_bytes: u64,
}

/// Summary statistics for a [`ColumnarLogStore`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoreStats {
    pub index: String,
    pub partition_granularity: String,
    pub retention_days: Option<u32>,
    pub partition_count: usize,
    pub segment_count: usize,
    pub block_count: usize,
    pub flushed_rows: u64,
    pub memtable_rows: u64,
    pub total_rows: u64,
    pub disk_bytes: u64,
    pub raw_json_bytes: u64,
    pub compression_ratio: f64,
    pub min_ts: Option<i64>,
    pub max_ts: Option<i64>,
    pub partitions: Vec<PartitionStats>,
}

// ─────────────────────────────────────────────────────────────────────────────
// ColumnarLogStore
// ─────────────────────────────────────────────────────────────────────────────

/// Persistent time-partitioned columnar store for one log/time-series index.
///
/// Layout: `<base_dir>/<index>/<partition_id>/seg-<id>.xlog` + `manifest.json`.
pub struct ColumnarLogStore {
    index: String,
    index_dir: PathBuf,
    config: LogStoreConfig,
    memtables: RwLock<BTreeMap<String, PartitionMemtable>>,
    visible: RwLock<VisibleState>,
    write_lock: Mutex<()>,
    next_freeze_id: Mutex<u64>,
}

impl ColumnarLogStore {
    /// Open or initialize a columnar log store at `<base_dir>/<index>/`.
    ///
    /// If `manifest.json` already exists on disk, all committed immutable
    /// segments are reopened (reading only their metadata footers) and the
    /// persisted partition granularity & retention policy are restored.
    pub fn open(
        base_dir: impl AsRef<Path>,
        index: impl Into<String>,
        mut config: LogStoreConfig,
    ) -> Result<Self> {
        let index = index.into();
        let index_dir = base_dir.as_ref().join(&index);
        fs::create_dir_all(&index_dir)
            .map_err(|e| XerjError::storage_io("create columnar log index dir", e))?;

        let manifest_path = index_dir.join("manifest.json");
        let (manifest, segments) = if manifest_path.exists() {
            let bytes = fs::read(&manifest_path)
                .map_err(|e| XerjError::storage_io("read logs manifest", e))?;
            let manifest: StoreManifest = serde_json::from_slice(&bytes)
                .map_err(|e| XerjError::serialization(format!("parse logs manifest: {e}")))?;
            if manifest.version != MANIFEST_VERSION {
                return Err(XerjError::storage(format!(
                    "unsupported logs manifest version {} for index '{}'",
                    manifest.version, index
                )));
            }
            config.partition_granularity = manifest.partition_granularity;
            config.retention_policy = manifest.retention_policy.clone();

            let mut seg_map: BTreeMap<String, Vec<Arc<SegmentReader>>> = BTreeMap::new();
            for (pid, pmanifest) in &manifest.partitions {
                let mut readers = Vec::with_capacity(pmanifest.segments.len());
                for entry in &pmanifest.segments {
                    let seg_path = index_dir.join(pid).join(&entry.file_name);
                    let reader = SegmentReader::open(seg_path)?;
                    readers.push(Arc::new(reader));
                }
                seg_map.insert(pid.clone(), readers);
            }
            cleanup_temp_files(&index_dir);
            (manifest, seg_map)
        } else {
            let manifest = StoreManifest {
                version: MANIFEST_VERSION,
                index: index.clone(),
                next_segment_id: 1,
                partition_granularity: config.partition_granularity,
                retention_policy: config.retention_policy.clone(),
                partitions: BTreeMap::new(),
            };
            write_manifest_atomic(&index_dir, &manifest)?;
            (manifest, BTreeMap::new())
        };

        let snapshot = Arc::new(StoreSnapshot { manifest, segments });

        Ok(Self {
            index,
            index_dir,
            config,
            memtables: RwLock::new(BTreeMap::new()),
            visible: RwLock::new(VisibleState {
                snapshot,
                frozen: BTreeMap::new(),
            }),
            write_lock: Mutex::new(()),
            next_freeze_id: Mutex::new(1),
        })
    }

    pub fn index(&self) -> &str {
        &self.index
    }

    pub fn index_dir(&self) -> &Path {
        &self.index_dir
    }

    pub fn config(&self) -> &LogStoreConfig {
        &self.config
    }

    /// Ingest a single log record, routing out-of-order or late-arriving
    /// timestamps into their corresponding time partition.
    pub fn ingest(&self, record: LogRecord) -> Result<()> {
        let _ = self.ingest_batch(vec![record])?;
        Ok(())
    }

    /// Ingest a batch of structured log records.
    ///
    /// Out-of-order and late-arriving records are cleanly routed into the
    /// time partition matching each record's timestamp. Any partition memtable
    /// exceeding `memtable_flush_rows` is flushed to an immutable `.xlog` segment.
    pub fn ingest_batch(&self, records: Vec<LogRecord>) -> Result<IngestBatchResult> {
        if records.is_empty() {
            return Ok(IngestBatchResult {
                ingested: 0,
                partitions_touched: 0,
                auto_flushed_segments: 0,
            });
        }

        let ingested = records.len();
        let gran = self.config.partition_granularity;
        let threshold = self.config.memtable_flush_rows.max(1);

        let mut partitions_to_flush: Vec<String> = Vec::new();
        let mut touched: HashSet<String> = HashSet::new();

        {
            let mut tables = self
                .memtables
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for record in records {
                let bounds = gran.partition_for_ts(record.timestamp);
                touched.insert(bounds.id.clone());
                let entry = tables
                    .entry(bounds.id.clone())
                    .or_insert_with(|| PartitionMemtable {
                        bounds,
                        records: Vec::new(),
                    });
                entry.records.push(record);
            }
            for (pid, table) in tables.iter() {
                if table.records.len() >= threshold {
                    partitions_to_flush.push(pid.clone());
                }
            }
        }

        let mut auto_flushed_segments = 0;
        for pid in partitions_to_flush {
            if self.flush_partition(&pid)?.is_some() {
                auto_flushed_segments += 1;
            }
        }

        Ok(IngestBatchResult {
            ingested,
            partitions_touched: touched.len(),
            auto_flushed_segments,
        })
    }

    /// Flush all active partition memtables into immutable on-disk `.xlog` segments.
    pub fn flush_all(&self) -> Result<Vec<SegmentManifestEntry>> {
        let pids: Vec<String> = {
            let tables = self
                .memtables
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            tables.keys().cloned().collect()
        };
        let mut flushed = Vec::new();
        for pid in pids {
            if let Some(entry) = self.flush_partition(&pid)? {
                flushed.push(entry);
            }
        }
        Ok(flushed)
    }

    /// Flush a single partition's memtable to an immutable `.xlog` segment.
    ///
    /// Uses atomic frozen-batch publication so concurrent readers never observe
    /// missing or duplicate rows.
    pub fn flush_partition(&self, partition_id: &str) -> Result<Option<SegmentManifestEntry>> {
        let _write_guard = self
            .write_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        // Step 1: Atomically move active memtable -> visible.frozen
        let (freeze_id, bounds, records_arc) = {
            let mut tables = self
                .memtables
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(table) = tables.remove(partition_id) else {
                return Ok(None);
            };
            if table.records.is_empty() {
                return Ok(None);
            }
            let freeze_id = {
                let mut id = self
                    .next_freeze_id
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let cur = *id;
                *id += 1;
                cur
            };
            let arc_records = Arc::new(table.records);
            let mut vis = self
                .visible
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            vis.frozen.insert(
                freeze_id,
                FrozenBatch {
                    partition_id: partition_id.to_owned(),
                    bounds: table.bounds.clone(),
                    records: Arc::clone(&arc_records),
                },
            );
            (freeze_id, table.bounds, arc_records)
        };

        // Step 2: Write immutable segment file outside reader locks
        let next_seg_id = {
            let vis = self
                .visible
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            vis.snapshot.manifest.next_segment_id
        };

        let file_name = format!("seg-{next_seg_id:08}.xlog");
        let seg_path = self.index_dir.join(partition_id).join(&file_name);

        let write_res = write_segment(
            &seg_path,
            next_seg_id,
            partition_id,
            (*records_arc).clone(),
            &self.config,
        );

        let (footer, disk_bytes) = match write_res {
            Ok(v) => v,
            Err(err) => {
                // Roll back: restore frozen rows back into memtable so no data is lost.
                let mut tables = self
                    .memtables
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let mut vis = self
                    .visible
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                vis.frozen.remove(&freeze_id);
                let entry =
                    tables
                        .entry(partition_id.to_owned())
                        .or_insert_with(|| PartitionMemtable {
                            bounds,
                            records: Vec::new(),
                        });
                entry.records.extend((*records_arc).iter().cloned());
                return Err(err);
            }
        };

        let reader = Arc::new(SegmentReader::open(seg_path)?);
        let entry = SegmentManifestEntry {
            segment_id: next_seg_id,
            file_name,
            row_count: footer.row_count,
            block_count: footer.blocks.len(),
            min_ts: footer.min_ts,
            max_ts: footer.max_ts,
            disk_bytes,
            raw_json_bytes: footer.raw_json_bytes,
        };

        // Step 3: Build updated manifest, persist atomically, then atomically swap visible state.
        let new_snapshot = {
            let vis = self
                .visible
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut manifest = vis.snapshot.manifest.clone();
            manifest.next_segment_id = next_seg_id + 1;
            let pmanifest = manifest
                .partitions
                .entry(partition_id.to_owned())
                .or_insert_with(|| PartitionManifest {
                    partition_id: partition_id.to_owned(),
                    start_ts_ns: bounds.start_ts_ns,
                    end_ts_ns: bounds.end_ts_ns,
                    segments: Vec::new(),
                });
            pmanifest.segments.push(entry.clone());

            write_manifest_atomic(&self.index_dir, &manifest)?;

            let mut segments = vis.snapshot.segments.clone();
            segments
                .entry(partition_id.to_owned())
                .or_default()
                .push(reader);
            Arc::new(StoreSnapshot { manifest, segments })
        };

        {
            let mut vis = self
                .visible
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            vis.snapshot = new_snapshot;
            vis.frozen.remove(&freeze_id);
        }

        debug!(
            index = self.index.as_str(),
            partition = partition_id,
            segment_id = next_seg_id,
            rows = entry.row_count,
            bytes = entry.disk_bytes,
            "flushed columnar log segment"
        );

        Ok(Some(entry))
    }

    /// Safely merge multiple immutable segments inside `partition_id` into one
    /// consolidated, time-sorted `.xlog` segment without blocking concurrent readers.
    pub fn compact_partition(
        &self,
        partition_id: &str,
    ) -> Result<Option<PartitionCompactionResult>> {
        // Snapshot the current segments to compact WITHOUT blocking readers or writers.
        let (input_readers, source_ids, bytes_before) = {
            let vis = self
                .visible
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(readers) = vis.snapshot.segments.get(partition_id) else {
                return Ok(None);
            };
            if readers.len() < 2 {
                return Ok(None);
            }
            let ids: HashSet<u64> = readers.iter().map(|r| r.footer().segment_id).collect();
            let bytes: u64 = readers.iter().map(|r| r.disk_bytes()).sum();
            (readers.clone(), ids, bytes)
        };

        // Read & merge all records outside any lock.
        let mut merged_records = Vec::new();
        for reader in &input_readers {
            let recs = reader.read_all_records()?;
            merged_records.extend(recs);
        }
        if merged_records.is_empty() {
            return Ok(None);
        }

        // Acquire write_lock only to allocate the new segment ID, write the compacted
        // file, update the manifest atomically, and swap the snapshot.
        let _write_guard = self
            .write_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let (new_seg_id, current_snapshot) = {
            let vis = self
                .visible
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                vis.snapshot.manifest.next_segment_id,
                Arc::clone(&vis.snapshot),
            )
        };

        // Verify partition still contains all source_ids (in case retention expired it).
        let Some(pmanifest_cur) = current_snapshot.manifest.partitions.get(partition_id) else {
            return Ok(None);
        };
        if !source_ids
            .iter()
            .all(|id| pmanifest_cur.segments.iter().any(|s| s.segment_id == *id))
        {
            return Ok(None);
        }

        let file_name = format!("seg-{new_seg_id:08}.xlog");
        let seg_path = self.index_dir.join(partition_id).join(&file_name);
        let (footer, disk_bytes) = write_segment(
            &seg_path,
            new_seg_id,
            partition_id,
            merged_records,
            &self.config,
        )?;
        let new_reader = Arc::new(SegmentReader::open(seg_path)?);
        let new_entry = SegmentManifestEntry {
            segment_id: new_seg_id,
            file_name,
            row_count: footer.row_count,
            block_count: footer.blocks.len(),
            min_ts: footer.min_ts,
            max_ts: footer.max_ts,
            disk_bytes,
            raw_json_bytes: footer.raw_json_bytes,
        };

        // Replace only `source_ids`, preserving any newer segments flushed concurrently.
        let mut new_manifest = current_snapshot.manifest.clone();
        new_manifest.next_segment_id = new_seg_id + 1;

        let mut old_paths: Vec<PathBuf> = Vec::new();
        if let Some(pm) = new_manifest.partitions.get_mut(partition_id) {
            for seg in &pm.segments {
                if source_ids.contains(&seg.segment_id) {
                    old_paths.push(self.index_dir.join(partition_id).join(&seg.file_name));
                }
            }
            pm.segments.retain(|s| !source_ids.contains(&s.segment_id));
            pm.segments.push(new_entry.clone());
        }

        write_manifest_atomic(&self.index_dir, &new_manifest)?;

        let mut new_segments = current_snapshot.segments.clone();
        if let Some(list) = new_segments.get_mut(partition_id) {
            list.retain(|r| !source_ids.contains(&r.footer().segment_id));
            list.push(new_reader);
        }

        let new_snapshot = Arc::new(StoreSnapshot {
            manifest: new_manifest,
            segments: new_segments,
        });

        {
            let mut vis = self
                .visible
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            vis.snapshot = new_snapshot;
        }

        // Safe to unlink superseded files now: concurrent readers holding an
        // `Arc<SegmentReader>` keep their open fd alive until dropped.
        for path in old_paths {
            if let Err(e) = fs::remove_file(&path) {
                warn!(path = ?path, error = %e, "failed to remove compacted xlog segment");
            }
        }

        info!(
            index = self.index.as_str(),
            partition = partition_id,
            input_segments = input_readers.len(),
            output_segment_id = new_seg_id,
            rows = new_entry.row_count,
            bytes_before,
            bytes_after = disk_bytes,
            "compacted columnar log partition"
        );

        Ok(Some(PartitionCompactionResult {
            partition_id: partition_id.to_owned(),
            input_segments: input_readers.len(),
            output_segment_id: new_seg_id,
            row_count: new_entry.row_count,
            bytes_before,
            bytes_after: disk_bytes,
        }))
    }

    /// Compact all partitions having at least `min_segments` immutable segments.
    pub fn compact_all(&self, min_segments: usize) -> Result<CompactionReport> {
        let min_segs = min_segments.max(2);
        let candidates: Vec<String> = {
            let vis = self
                .visible
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            vis.snapshot
                .segments
                .iter()
                .filter(|(_, segs)| segs.len() >= min_segs)
                .map(|(pid, _)| pid.clone())
                .collect()
        };

        let mut report = CompactionReport::default();
        for pid in candidates {
            if let Some(detail) = self.compact_partition(&pid)? {
                report.partitions_compacted += 1;
                report.segments_merged += detail.input_segments;
                report.bytes_before += detail.bytes_before;
                report.bytes_after += detail.bytes_after;
                report.details.push(detail);
            }
        }
        Ok(report)
    }

    /// Update and persist the retention policy for this store.
    pub fn set_retention_policy(&self, policy: RetentionPolicy) -> Result<()> {
        let _write_guard = self
            .write_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let new_snapshot = {
            let vis = self
                .visible
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut manifest = vis.snapshot.manifest.clone();
            manifest.retention_policy = policy;
            write_manifest_atomic(&self.index_dir, &manifest)?;
            Arc::new(StoreSnapshot {
                manifest,
                segments: vis.snapshot.segments.clone(),
            })
        };

        let mut vis = self
            .visible
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        vis.snapshot = new_snapshot;
        Ok(())
    }

    /// Reclaim all partitions expired under the current [`RetentionPolicy`] as of `Utc::now()`.
    pub fn enforce_retention(&self) -> Result<RetentionEnforcementReport> {
        self.enforce_retention_at(Utc::now())
    }

    /// Reclaim all partitions expired under the current [`RetentionPolicy`] as of `now`
    /// without blocking concurrent readers.
    pub fn enforce_retention_at(&self, now: DateTime<Utc>) -> Result<RetentionEnforcementReport> {
        let _write_guard = self
            .write_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let policy = {
            let vis = self
                .visible
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            vis.snapshot.manifest.retention_policy.clone()
        };

        if policy.retention_days.is_none() {
            return Ok(RetentionEnforcementReport::default());
        }

        let mut expired_pids: HashSet<String> = HashSet::new();
        let mut removed_segments = 0usize;
        let mut reclaimed_bytes = 0u64;

        // 1. Identify expired partitions in committed manifest
        let (new_snapshot, dirs_to_remove) = {
            let vis = self
                .visible
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut manifest = vis.snapshot.manifest.clone();
            let mut segments = vis.snapshot.segments.clone();
            let mut dirs = Vec::new();

            let pids: Vec<(String, i64)> = manifest
                .partitions
                .iter()
                .map(|(pid, pm)| (pid.clone(), pm.end_ts_ns))
                .collect();

            for (pid, end_ts) in pids {
                if policy.is_timestamp_expired_at(end_ts, now) {
                    expired_pids.insert(pid.clone());
                    if let Some(pm) = manifest.partitions.remove(&pid) {
                        removed_segments += pm.segments.len();
                        reclaimed_bytes += pm.segments.iter().map(|s| s.disk_bytes).sum::<u64>();
                    }
                    segments.remove(&pid);
                    dirs.push(self.index_dir.join(&pid));
                }
            }

            if !dirs.is_empty() {
                write_manifest_atomic(&self.index_dir, &manifest)?;
            }

            (Arc::new(StoreSnapshot { manifest, segments }), dirs)
        };

        // 2. Also drop any expired unflushed memtable partitions
        {
            let mut tables = self
                .memtables
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mem_expired: Vec<String> = tables
                .iter()
                .filter(|(_, m)| policy.is_timestamp_expired_at(m.bounds.end_ts_ns, now))
                .map(|(pid, _)| pid.clone())
                .collect();
            for pid in mem_expired {
                expired_pids.insert(pid.clone());
                tables.remove(&pid);
            }
        }

        // 3. Swap snapshot atomically before removing on-disk directories
        if !dirs_to_remove.is_empty() {
            let mut vis = self
                .visible
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            vis.snapshot = new_snapshot;
        }

        // 4. Delete expired partition directories from disk.
        // Any in-flight reader holding an `Arc<SegmentReader>` retains its open
        // file descriptor until its query completes.
        for dir in dirs_to_remove {
            if dir.exists() {
                if let Err(e) = fs::remove_dir_all(&dir) {
                    warn!(dir = ?dir, error = %e, "failed to remove expired log partition dir");
                }
            }
        }

        let mut expired_list: Vec<String> = expired_pids.into_iter().collect();
        expired_list.sort();

        if !expired_list.is_empty() {
            info!(
                index = self.index.as_str(),
                expired_partitions = expired_list.len(),
                removed_segments,
                reclaimed_bytes,
                "enforced columnar log retention"
            );
        }

        Ok(RetentionEnforcementReport {
            expired_partitions: expired_list,
            removed_segments,
            reclaimed_bytes,
        })
    }

    /// Capture a consistent point-in-time read view of both flushed segments
    /// and unflushed/frozen memtable records overlapping `[from, to]`.
    pub(crate) fn read_view_for_range(
        &self,
        from: i64,
        to: i64,
    ) -> (Arc<StoreSnapshot>, Vec<Arc<Vec<LogRecord>>>) {
        // Take `memtables` read lock, then `visible` read lock — exact same
        // lock order as `flush_partition` Step 1, guaranteeing zero deadlock
        // and atomic handoff between memtable -> frozen -> snapshot.
        let tables = self
            .memtables
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let vis = self
            .visible
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let snapshot = Arc::clone(&vis.snapshot);
        let mut extra_batches: Vec<Arc<Vec<LogRecord>>> = Vec::new();

        for batch in vis.frozen.values() {
            if batch.bounds.end_ts_ns >= from && batch.bounds.start_ts_ns <= to {
                extra_batches.push(Arc::clone(&batch.records));
            }
        }
        for table in tables.values() {
            if !table.records.is_empty()
                && table.bounds.end_ts_ns >= from
                && table.bounds.start_ts_ns <= to
            {
                extra_batches.push(Arc::new(table.records.clone()));
            }
        }

        (snapshot, extra_batches)
    }

    /// Return current statistics for this store.
    pub fn stats(&self) -> StoreStats {
        let tables = self
            .memtables
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let vis = self
            .visible
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let manifest = &vis.snapshot.manifest;
        let mut part_map: BTreeMap<String, PartitionStats> = BTreeMap::new();

        let mut total_segments = 0usize;
        let mut total_blocks = 0usize;
        let mut total_flushed_rows = 0u64;
        let mut total_disk_bytes = 0u64;
        let mut total_raw_bytes = 0u64;
        let mut min_ts: Option<i64> = None;
        let mut max_ts: Option<i64> = None;

        for (pid, pm) in &manifest.partitions {
            let seg_count = pm.segments.len();
            let blk_count: usize = pm.segments.iter().map(|s| s.block_count).sum();
            let rows: u64 = pm.segments.iter().map(|s| s.row_count).sum();
            let disk: u64 = pm.segments.iter().map(|s| s.disk_bytes).sum();
            let raw: u64 = pm.segments.iter().map(|s| s.raw_json_bytes).sum();

            for seg in &pm.segments {
                min_ts = Some(min_ts.map_or(seg.min_ts, |m| m.min(seg.min_ts)));
                max_ts = Some(max_ts.map_or(seg.max_ts, |m| m.max(seg.max_ts)));
            }

            total_segments += seg_count;
            total_blocks += blk_count;
            total_flushed_rows += rows;
            total_disk_bytes += disk;
            total_raw_bytes += raw;

            part_map.insert(
                pid.clone(),
                PartitionStats {
                    partition_id: pid.clone(),
                    start_ts_ns: pm.start_ts_ns,
                    end_ts_ns: pm.end_ts_ns,
                    segment_count: seg_count,
                    block_count: blk_count,
                    flushed_rows: rows,
                    memtable_rows: 0,
                    disk_bytes: disk,
                    raw_json_bytes: raw,
                },
            );
        }

        let mut total_memtable_rows = 0u64;
        for (pid, table) in tables.iter() {
            let mrows = table.records.len() as u64;
            total_memtable_rows += mrows;
            for r in &table.records {
                min_ts = Some(min_ts.map_or(r.timestamp, |m| m.min(r.timestamp)));
                max_ts = Some(max_ts.map_or(r.timestamp, |m| m.max(r.timestamp)));
            }
            part_map
                .entry(pid.clone())
                .and_modify(|p| p.memtable_rows += mrows)
                .or_insert_with(|| PartitionStats {
                    partition_id: pid.clone(),
                    start_ts_ns: table.bounds.start_ts_ns,
                    end_ts_ns: table.bounds.end_ts_ns,
                    segment_count: 0,
                    block_count: 0,
                    flushed_rows: 0,
                    memtable_rows: mrows,
                    disk_bytes: 0,
                    raw_json_bytes: 0,
                });
        }
        for batch in vis.frozen.values() {
            let mrows = batch.records.len() as u64;
            total_memtable_rows += mrows;
            part_map
                .entry(batch.partition_id.clone())
                .and_modify(|p| p.memtable_rows += mrows)
                .or_insert_with(|| PartitionStats {
                    partition_id: batch.partition_id.clone(),
                    start_ts_ns: batch.bounds.start_ts_ns,
                    end_ts_ns: batch.bounds.end_ts_ns,
                    segment_count: 0,
                    block_count: 0,
                    flushed_rows: 0,
                    memtable_rows: mrows,
                    disk_bytes: 0,
                    raw_json_bytes: 0,
                });
        }

        let compression_ratio = if total_disk_bytes > 0 {
            total_raw_bytes as f64 / total_disk_bytes as f64
        } else {
            0.0
        };

        let partitions: Vec<PartitionStats> = part_map.into_values().collect();
        StoreStats {
            index: self.index.clone(),
            partition_granularity: manifest.partition_granularity.as_str().to_owned(),
            retention_days: manifest.retention_policy.retention_days,
            partition_count: partitions.len(),
            segment_count: total_segments,
            block_count: total_blocks,
            flushed_rows: total_flushed_rows,
            memtable_rows: total_memtable_rows,
            total_rows: total_flushed_rows + total_memtable_rows,
            disk_bytes: total_disk_bytes,
            raw_json_bytes: total_raw_bytes,
            compression_ratio,
            min_ts,
            max_ts,
            partitions,
        }
    }
}

fn write_manifest_atomic(index_dir: &Path, manifest: &StoreManifest) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(manifest)
        .map_err(|e| XerjError::serialization(format!("serialize logs manifest: {e}")))?;
    let tmp = index_dir.join("manifest.json.tmp");
    let dst = index_dir.join("manifest.json");
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&tmp)
        .map_err(|e| XerjError::storage_io("create temp logs manifest", e))?;
    file.write_all(&bytes)
        .map_err(|e| XerjError::storage_io("write temp logs manifest", e))?;
    file.flush()
        .map_err(|e| XerjError::storage_io("flush temp logs manifest", e))?;
    file.sync_all()
        .map_err(|e| XerjError::storage_io("fsync temp logs manifest", e))?;
    drop(file);
    fs::rename(&tmp, &dst).map_err(|e| XerjError::storage_io("rename logs manifest", e))?;
    sync_parent_dir(&dst);
    Ok(())
}

fn cleanup_temp_files(index_dir: &Path) {
    let manifest_tmp = index_dir.join("manifest.json.tmp");
    if manifest_tmp.exists() {
        let _ = fs::remove_file(manifest_tmp);
    }
    if let Ok(entries) = fs::read_dir(index_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if let Ok(sub) = fs::read_dir(&path) {
                    for f in sub.flatten() {
                        let fp = f.path();
                        if fp.extension().and_then(|e| e.to_str()) == Some("tmp") {
                            let _ = fs::remove_file(fp);
                        }
                    }
                }
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn make_rec(ts_secs: i64, level: &str, service: &str, latency: f64) -> LogRecord {
        let mut fields = HashMap::new();
        fields.insert("service".to_owned(), Value::String(service.to_owned()));
        fields.insert("latency_ms".to_owned(), Value::from(latency));
        LogRecord {
            timestamp: ts_secs * 1_000_000_000,
            level: Some(level.to_owned()),
            message: Some(format!("request handled by {service} in {latency}ms")),
            fields,
        }
    }

    #[test]
    fn late_arrival_and_out_of_order_routing_persists_across_reopen() {
        let dir = TempDir::new().unwrap();
        let base_secs = 1_700_000_000i64; // 2023-11-14T22:13:20Z

        let cfg = LogStoreConfig {
            block_size_rows: 4,
            memtable_flush_rows: 100,
            ..Default::default()
        };

        {
            let store = ColumnarLogStore::open(dir.path(), "app-logs", cfg.clone()).unwrap();
            // Ingest out-of-order across 3 separate hourly partitions: hour+2, hour+0, hour+1
            let records = vec![
                make_rec(base_secs + 7200 + 30, "INFO", "auth", 12.0),
                make_rec(base_secs + 10, "ERROR", "billing", 450.0),
                make_rec(base_secs + 3600 + 5, "WARN", "search", 85.0),
                make_rec(base_secs + 7200 + 5, "INFO", "auth", 10.0),
                make_rec(base_secs + 2, "DEBUG", "billing", 5.0),
            ];
            store.ingest_batch(records).unwrap();
            let flushed = store.flush_all().unwrap();
            assert_eq!(flushed.len(), 3);

            // Late-arriving record targeting the earliest partition creates a 2nd segment there
            store
                .ingest(make_rec(base_secs + 1, "ERROR", "payments", 999.0))
                .unwrap();
            let late_flushed = store.flush_all().unwrap();
            assert_eq!(late_flushed.len(), 1);

            let stats = store.stats();
            assert_eq!(stats.partition_count, 3);
            assert_eq!(stats.segment_count, 4);
            assert_eq!(stats.total_rows, 6);
        }

        // Reopen from disk and verify durable manifest + segments
        let reopened = ColumnarLogStore::open(dir.path(), "app-logs", cfg).unwrap();
        let stats = reopened.stats();
        assert_eq!(stats.partition_count, 3);
        assert_eq!(stats.segment_count, 4);
        assert_eq!(stats.flushed_rows, 6);
        assert!(stats.disk_bytes > 0);
        assert!(stats.raw_json_bytes > 0);
    }

    #[test]
    fn compaction_merges_segments_and_preserves_all_rows() {
        let dir = TempDir::new().unwrap();
        let base_secs = 1_700_000_000i64;
        let cfg = LogStoreConfig {
            block_size_rows: 16,
            memtable_flush_rows: 1000,
            ..Default::default()
        };
        let store = ColumnarLogStore::open(dir.path(), "metrics", cfg.clone()).unwrap();

        // Create 3 separate immutable segments in the same hour partition
        for batch in 0..3 {
            let recs: Vec<LogRecord> = (0..25)
                .map(|i| {
                    make_rec(
                        base_secs + (batch * 25 + (24 - i)) as i64,
                        if i % 5 == 0 { "ERROR" } else { "INFO" },
                        "api",
                        (i as f64) * 1.5,
                    )
                })
                .collect();
            store.ingest_batch(recs).unwrap();
            store.flush_all().unwrap();
        }

        assert_eq!(store.stats().segment_count, 3);
        assert_eq!(store.stats().flushed_rows, 75);

        let report = store.compact_all(2).unwrap();
        assert_eq!(report.partitions_compacted, 1);
        assert_eq!(report.segments_merged, 3);

        let stats = store.stats();
        assert_eq!(stats.segment_count, 1);
        assert_eq!(stats.flushed_rows, 75);

        // Verify reload after compaction
        let reopened = ColumnarLogStore::open(dir.path(), "metrics", cfg).unwrap();
        assert_eq!(reopened.stats().segment_count, 1);
        assert_eq!(reopened.stats().flushed_rows, 75);
    }

    #[test]
    fn retention_reclaims_expired_partitions_atomically() {
        let dir = TempDir::new().unwrap();
        let now = DateTime::from_timestamp(1_700_000_000 + 60 * 86_400, 0).unwrap();
        let old_ts = 1_700_000_000i64; // 60 days before `now`
        let recent_ts = (1_700_000_000 + 55 * 86_400) as i64; // 5 days before `now`

        let cfg = LogStoreConfig {
            retention_policy: RetentionPolicy::retain_days(30),
            ..Default::default()
        };
        let store = ColumnarLogStore::open(dir.path(), "audit-logs", cfg.clone()).unwrap();

        store
            .ingest_batch(vec![
                make_rec(old_ts, "INFO", "legacy", 10.0),
                make_rec(old_ts + 3600, "WARN", "legacy", 20.0),
                make_rec(recent_ts, "INFO", "current", 5.0),
            ])
            .unwrap();
        store.flush_all().unwrap();
        assert_eq!(store.stats().partition_count, 2 + 1);

        let report = store.enforce_retention_at(now).unwrap();
        assert_eq!(report.expired_partitions.len(), 2);
        assert_eq!(report.removed_segments, 2);
        assert!(report.reclaimed_bytes > 0);

        let stats = store.stats();
        assert_eq!(stats.partition_count, 1);
        assert_eq!(stats.flushed_rows, 1);

        // Reopen confirms expired partitions remain deleted
        let reopened = ColumnarLogStore::open(dir.path(), "audit-logs", cfg).unwrap();
        assert_eq!(reopened.stats().partition_count, 1);
        assert_eq!(reopened.stats().flushed_rows, 1);
    }
}

//! Column-oriented storage for log data.
//!
//! Each field of a log record is stored in its own typed column. This allows:
//! - Selective decompression (projection pushdown — only load the columns you need)
//! - Type-specific encoding (delta-of-delta for timestamps, dictionary for low-cardinality strings)
//! - Block-level min/max statistics and optional Bloom filters for predicate pushdown

use byteorder::{LittleEndian, ReadBytesExt, WriteBytesExt};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::io::{Cursor, Read};
use xerj_common::XerjError;
use xerj_compress::{
    codec::{get_codec, CompressionLevel},
    dictionary::{DictionaryDecoder, DictionaryEncoder},
};
use xxhash_rust::xxh3::xxh3_64_with_seed;

/// Result alias.
pub type Result<T> = std::result::Result<T, XerjError>;

/// Maximum string length tracked in min/max block statistics (prevents huge log
/// messages from inflating segment footers while remaining sound).
const MAX_STAT_STRING_LEN: usize = 128;

/// Secondary seed for double-hashing inside [`BloomFilter`].
const BLOOM_SEED_2: u64 = 0x9e37_79b9_7f4a_7c15;

// ─────────────────────────────────────────────────────────────────────────────
// ColumnType
// ─────────────────────────────────────────────────────────────────────────────

/// The data type of a column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ColumnType {
    /// Unix epoch in nanoseconds, stored with delta-of-delta encoding.
    Timestamp,
    /// 64-bit signed integer.
    I64,
    /// 64-bit float.
    F64,
    /// UTF-8 string — dictionary encoded if cardinality is low.
    String,
    /// Boolean.
    Bool,
    /// Raw binary.
    Binary,
}

// ─────────────────────────────────────────────────────────────────────────────
// Column value
// ─────────────────────────────────────────────────────────────────────────────

/// A typed value that can be stored in a column.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ColumnValue {
    Timestamp(i64),
    I64(i64),
    F64(f64),
    String(String),
    Bool(bool),
    Binary(Vec<u8>),
    Null,
}

// ─────────────────────────────────────────────────────────────────────────────
// BloomFilter
// ─────────────────────────────────────────────────────────────────────────────

/// Compact double-hashed Bloom filter stored per string/keyword column block.
///
/// Used at query time to skip decompressing and reading entire column blocks
/// when a point-lookup predicate (`Filter::FieldEquals`, `Filter::Level`) can
/// be proven absent before touching disk bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BloomFilter {
    pub num_bits: u32,
    pub num_hashes: u8,
    /// Bit array encoded as compact hex when serialized to JSON metadata.
    #[serde(with = "hex_bytes")]
    pub bits: Vec<u8>,
    /// True when values were lowercased before insertion (e.g. `level`).
    #[serde(default)]
    pub case_insensitive: bool,
}

impl BloomFilter {
    /// Construct an empty Bloom filter sized for `expected_items` distinct keys.
    ///
    /// Clamps total size between 8 bytes (64 bits) and 8 KiB (65,536 bits) per
    /// column block so metadata stays small even on high-cardinality columns.
    pub fn with_capacity(
        expected_items: usize,
        bits_per_key: usize,
        case_insensitive: bool,
    ) -> Self {
        let bpk = bits_per_key.clamp(4, 20);
        let raw_bits = expected_items.max(1).saturating_mul(bpk);
        let num_bits = raw_bits.clamp(64, 65_536) as u32;
        let byte_len = (num_bits as usize).div_ceil(8);
        let num_hashes = ((bpk as f64) * std::f64::consts::LN_2)
            .round()
            .clamp(2.0, 10.0) as u8;
        Self {
            num_bits,
            num_hashes,
            bits: vec![0u8; byte_len],
            case_insensitive,
        }
    }

    /// Insert a raw byte slice into the filter.
    pub fn insert_bytes(&mut self, data: &[u8]) {
        if self.num_bits == 0 || self.bits.is_empty() {
            return;
        }
        let h1 = xxh3_64_with_seed(data, 0);
        let h2 = xxh3_64_with_seed(data, BLOOM_SEED_2) | 1;
        let m = self.num_bits as u64;
        for i in 0..self.num_hashes {
            let bit = (h1.wrapping_add((i as u64).wrapping_mul(h2)) % m) as usize;
            self.bits[bit / 8] |= 1u8 << (bit % 8);
        }
    }

    /// Insert a string value (lowercasing if `case_insensitive` is enabled).
    pub fn insert_str(&mut self, value: &str) {
        if self.case_insensitive {
            let lowered = value.to_ascii_lowercase();
            self.insert_bytes(lowered.as_bytes());
        } else {
            self.insert_bytes(value.as_bytes());
        }
    }

    /// Test whether `data` might be present in the block (`false` = definitely absent).
    pub fn might_contain_bytes(&self, data: &[u8]) -> bool {
        if self.num_bits == 0 || self.bits.is_empty() {
            return true;
        }
        let h1 = xxh3_64_with_seed(data, 0);
        let h2 = xxh3_64_with_seed(data, BLOOM_SEED_2) | 1;
        let m = self.num_bits as u64;
        for i in 0..self.num_hashes {
            let bit = (h1.wrapping_add((i as u64).wrapping_mul(h2)) % m) as usize;
            if (self.bits[bit / 8] & (1u8 << (bit % 8))) == 0 {
                return false;
            }
        }
        true
    }

    /// Test whether `value` might be present in the block (`false` = definitely absent).
    pub fn might_contain_str(&self, value: &str) -> bool {
        if self.case_insensitive {
            let lowered = value.to_ascii_lowercase();
            self.might_contain_bytes(lowered.as_bytes())
        } else {
            self.might_contain_bytes(value.as_bytes())
        }
    }

    /// Serialized bit-vector size in bytes.
    pub fn byte_len(&self) -> usize {
        self.bits.len()
    }
}

mod hex_bytes {
    use serde::{de::Error, Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], s: S) -> std::result::Result<S::Ok, S::Error> {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(bytes.len() * 2);
        for &b in bytes {
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
        s.serialize_str(&out)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<Vec<u8>, D::Error> {
        let s = String::deserialize(d)?;
        if !s.len().is_multiple_of(2) {
            return Err(D::Error::custom("odd-length hex string in bloom filter"));
        }
        let bytes = s.as_bytes();
        let mut out = Vec::with_capacity(bytes.len() / 2);
        let (pairs, _) = bytes.as_chunks::<2>();
        for chunk in pairs {
            let hi = from_hex(chunk[0]).ok_or_else(|| D::Error::custom("invalid hex digit"))?;
            let lo = from_hex(chunk[1]).ok_or_else(|| D::Error::custom("invalid hex digit"))?;
            out.push((hi << 4) | lo);
        }
        Ok(out)
    }

    fn from_hex(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Column & Block metadata
// ─────────────────────────────────────────────────────────────────────────────

/// Metadata about a column's contents (used for block skipping).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ColumnStats {
    pub row_count: u64,
    pub null_count: u64,
    pub min_i64: Option<i64>,
    pub max_i64: Option<i64>,
    pub min_f64: Option<f64>,
    pub max_f64: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_str: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_str: Option<String>,
    /// Set if any string exceeded [`MAX_STAT_STRING_LEN`], disabling string
    /// min/max pruning for this block so range checks stay 100% sound.
    #[serde(default, skip_serializing_if = "is_false")]
    pub str_stats_truncated: bool,
}

fn is_false(v: &bool) -> bool {
    !*v
}

impl ColumnStats {
    pub fn new() -> Self {
        Self {
            row_count: 0,
            null_count: 0,
            min_i64: None,
            max_i64: None,
            min_f64: None,
            max_f64: None,
            min_str: None,
            max_str: None,
            str_stats_truncated: false,
        }
    }

    pub fn update(&mut self, value: &ColumnValue) {
        self.row_count += 1;
        match value {
            ColumnValue::Null => self.null_count += 1,
            ColumnValue::Timestamp(v) | ColumnValue::I64(v) => {
                self.min_i64 = Some(self.min_i64.map_or(*v, |m| m.min(*v)));
                self.max_i64 = Some(self.max_i64.map_or(*v, |m| m.max(*v)));
            }
            ColumnValue::F64(v) if !v.is_nan() => {
                self.min_f64 = Some(self.min_f64.map_or(*v, |m| m.min(*v)));
                self.max_f64 = Some(self.max_f64.map_or(*v, |m| m.max(*v)));
            }
            ColumnValue::String(s) if !self.str_stats_truncated => {
                if s.len() > MAX_STAT_STRING_LEN {
                    self.min_str = None;
                    self.max_str = None;
                    self.str_stats_truncated = true;
                } else {
                    match &self.min_str {
                        None => self.min_str = Some(s.clone()),
                        Some(cur) if s < cur => self.min_str = Some(s.clone()),
                        _ => {}
                    }
                    match &self.max_str {
                        None => self.max_str = Some(s.clone()),
                        Some(cur) if s > cur => self.max_str = Some(s.clone()),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    /// Numeric lower bound as `f64` (covers both `I64`/`Timestamp` and `F64` columns).
    pub fn numeric_min(&self) -> Option<f64> {
        self.min_f64.or_else(|| self.min_i64.map(|v| v as f64))
    }

    /// Numeric upper bound as `f64` (covers both `I64`/`Timestamp` and `F64` columns).
    pub fn numeric_max(&self) -> Option<f64> {
        self.max_f64.or_else(|| self.max_i64.map(|v| v as f64))
    }

    /// True when every row in this column block is `Null`.
    pub fn all_null(&self) -> bool {
        self.row_count > 0 && self.null_count >= self.row_count
    }
}

impl Default for ColumnStats {
    fn default() -> Self {
        Self::new()
    }
}

/// On-disk location and pruning metadata for a single column inside a block.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ColumnBlockMeta {
    pub column_type: ColumnType,
    /// Byte offset inside the `.xlog` segment file.
    pub offset: u64,
    /// Compressed byte length on disk.
    pub compressed_len: u32,
    /// Uncompressed payload byte length (required by Zstd/None codecs).
    pub uncompressed_len: u32,
    /// Per-block column statistics for min/max & null pruning.
    pub stats: ColumnStats,
    /// Optional Bloom filter for string/keyword columns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bloom: Option<BloomFilter>,
}

/// Metadata index for one row-group block inside an immutable `.xlog` segment.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlockMeta {
    pub block_id: u32,
    pub row_count: u32,
    pub min_ts: i64,
    pub max_ts: i64,
    pub columns: BTreeMap<String, ColumnBlockMeta>,
}

// ─────────────────────────────────────────────────────────────────────────────
// Column
// ─────────────────────────────────────────────────────────────────────────────

/// An in-memory column holding typed values.
#[derive(Debug, Clone)]
pub struct Column {
    pub name: String,
    pub column_type: ColumnType,
    pub values: Vec<ColumnValue>,
    pub stats: ColumnStats,
}

impl Column {
    pub fn new(name: impl Into<String>, column_type: ColumnType) -> Self {
        Self {
            name: name.into(),
            column_type,
            values: Vec::new(),
            stats: ColumnStats::new(),
        }
    }

    pub fn with_capacity(name: impl Into<String>, column_type: ColumnType, cap: usize) -> Self {
        Self {
            name: name.into(),
            column_type,
            values: Vec::with_capacity(cap),
            stats: ColumnStats::new(),
        }
    }

    pub fn push(&mut self, value: ColumnValue) {
        self.stats.update(&value);
        self.values.push(value);
    }

    pub fn len(&self) -> usize {
        self.values.len()
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// Build a [`BloomFilter`] for string values in this column block.
    ///
    /// Returns `None` for non-string columns or all-null blocks.
    pub fn build_bloom_filter(
        &self,
        bits_per_key: usize,
        case_insensitive: bool,
    ) -> Option<BloomFilter> {
        if self.column_type != ColumnType::String || self.stats.all_null() || self.is_empty() {
            return None;
        }
        let mut distinct: HashSet<&str> = HashSet::new();
        for v in &self.values {
            if let ColumnValue::String(s) = v {
                distinct.insert(s.as_str());
            }
        }
        if distinct.is_empty() {
            return None;
        }
        let mut bloom = BloomFilter::with_capacity(distinct.len(), bits_per_key, case_insensitive);
        for s in distinct {
            bloom.insert_str(s);
        }
        Some(bloom)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// ColumnWriter
// ─────────────────────────────────────────────────────────────────────────────

/// Encodes and compresses a column for on-disk storage.
///
/// Encoding strategies by type:
/// - Timestamp: delta-of-delta (exploits monotonic increase in sorted log timestamps)
/// - I64: delta encoding
/// - F64: raw IEEE-754 little-endian bytes compressed by block codec
/// - String: dictionary encoding if ≤ 256 distinct values, else length-prefixed raw
/// - Bool: bit-packed
/// - Binary: raw, length-prefixed
pub struct ColumnWriter {
    column: Column,
    compression: CompressionLevel,
}

impl ColumnWriter {
    pub fn new(column: Column, compression: CompressionLevel) -> Self {
        Self {
            column,
            compression,
        }
    }

    /// Serialize and compress the column, returning the encoded bytes (legacy format).
    pub fn encode(&self) -> Result<Vec<u8>> {
        let raw = self.encode_raw_payload()?;
        get_codec(self.compression).compress(&raw)
    }

    /// Serialize and compress the column with a compact null-validity bitmap
    /// (zero bitmap bytes when `null_count == 0`), returning
    /// `(compressed_bytes, uncompressed_len)`.
    pub fn encode_nullable(&self) -> Result<(Vec<u8>, usize)> {
        let payload = self.encode_raw_payload()?;
        let has_nulls = self.column.stats.null_count > 0;

        let mut buf = Vec::with_capacity(
            1 + if has_nulls {
                4 + self.column.values.len().div_ceil(8)
            } else {
                0
            } + payload.len(),
        );
        buf.push(if has_nulls { 1u8 } else { 0u8 });
        if has_nulls {
            let count = self.column.values.len();
            buf.write_u32::<LittleEndian>(count as u32)
                .map_err(|e| XerjError::internal(e.to_string()))?;
            let byte_count = count.div_ceil(8);
            let mut validity = vec![0u8; byte_count];
            for (i, v) in self.column.values.iter().enumerate() {
                if !matches!(v, ColumnValue::Null) {
                    validity[i / 8] |= 1u8 << (i % 8);
                }
            }
            buf.extend_from_slice(&validity);
        }
        buf.extend_from_slice(&payload);

        let uncompressed_len = buf.len();
        let compressed = get_codec(self.compression).compress(&buf)?;
        Ok((compressed, uncompressed_len))
    }

    fn encode_raw_payload(&self) -> Result<Vec<u8>> {
        match self.column.column_type {
            ColumnType::Timestamp => self.encode_timestamps_raw(),
            ColumnType::I64 => self.encode_i64s_raw(),
            ColumnType::F64 => self.encode_f64s_raw(),
            ColumnType::String => self.encode_strings_raw(),
            ColumnType::Bool => self.encode_bools_raw(),
            ColumnType::Binary => self.encode_binary_raw(),
        }
    }

    fn encode_timestamps_raw(&self) -> Result<Vec<u8>> {
        let vals: Vec<i64> = self
            .column
            .values
            .iter()
            .map(|v| match v {
                ColumnValue::Timestamp(t) => *t,
                _ => 0,
            })
            .collect();

        let first = vals.first().copied().unwrap_or(0);

        // Delta-of-delta encoding — skip the first element (stored verbatim)
        let mut deltas = Vec::with_capacity(vals.len().saturating_sub(1));
        let mut prev_delta = 0i64;
        let mut prev = first;
        for &v in vals.iter().skip(1) {
            let delta = v.wrapping_sub(prev);
            deltas.push(delta.wrapping_sub(prev_delta));
            prev_delta = delta;
            prev = v;
        }

        let mut buf = Vec::with_capacity(vals.len() * 8 + 12);
        buf.write_u64::<LittleEndian>(first as u64)
            .map_err(|e| XerjError::internal(e.to_string()))?;
        buf.write_u32::<LittleEndian>(vals.len() as u32)
            .map_err(|e| XerjError::internal(e.to_string()))?;
        for d in &deltas {
            buf.write_i64::<LittleEndian>(*d)
                .map_err(|e| XerjError::internal(e.to_string()))?;
        }
        Ok(buf)
    }

    fn encode_i64s_raw(&self) -> Result<Vec<u8>> {
        let vals: Vec<i64> = self
            .column
            .values
            .iter()
            .map(|v| match v {
                ColumnValue::I64(n) => *n,
                _ => 0,
            })
            .collect();

        let mut buf = Vec::with_capacity(vals.len() * 8 + 4);
        buf.write_u32::<LittleEndian>(vals.len() as u32)
            .map_err(|e| XerjError::internal(e.to_string()))?;

        let mut prev = 0i64;
        for &v in &vals {
            let delta = v.wrapping_sub(prev);
            buf.write_i64::<LittleEndian>(delta)
                .map_err(|e| XerjError::internal(e.to_string()))?;
            prev = v;
        }
        Ok(buf)
    }

    fn encode_f64s_raw(&self) -> Result<Vec<u8>> {
        let vals: Vec<f64> = self
            .column
            .values
            .iter()
            .map(|v| match v {
                ColumnValue::F64(f) => *f,
                _ => 0.0,
            })
            .collect();

        let mut buf = Vec::with_capacity(vals.len() * 8 + 4);
        buf.write_u32::<LittleEndian>(vals.len() as u32)
            .map_err(|e| XerjError::internal(e.to_string()))?;
        for &v in &vals {
            buf.write_f64::<LittleEndian>(v)
                .map_err(|e| XerjError::internal(e.to_string()))?;
        }
        Ok(buf)
    }

    fn encode_strings_raw(&self) -> Result<Vec<u8>> {
        let strs: Vec<&str> = self
            .column
            .values
            .iter()
            .map(|v| match v {
                ColumnValue::String(s) => s.as_str(),
                _ => "",
            })
            .collect();

        // Use dictionary encoding if cardinality is low
        let distinct: HashSet<&str> = strs.iter().copied().collect();
        let use_dict = distinct.len() <= 256;

        let mut buf = Vec::new();
        buf.push(if use_dict { 1u8 } else { 0u8 });

        if use_dict {
            let mut encoder = DictionaryEncoder::new();
            encoder.build_from_sample(strs.iter().copied());
            let dict_bytes = encoder.serialize();

            buf.write_u32::<LittleEndian>(dict_bytes.len() as u32)
                .map_err(|e| XerjError::internal(e.to_string()))?;
            buf.extend_from_slice(&dict_bytes);
            buf.write_u32::<LittleEndian>(strs.len() as u32)
                .map_err(|e| XerjError::internal(e.to_string()))?;

            for s in &strs {
                let id = encoder.encode(s).unwrap_or(0);
                buf.write_u16::<LittleEndian>(id)
                    .map_err(|e| XerjError::internal(e.to_string()))?;
            }
        } else {
            buf.write_u32::<LittleEndian>(strs.len() as u32)
                .map_err(|e| XerjError::internal(e.to_string()))?;
            for s in &strs {
                let bytes = s.as_bytes();
                buf.write_u32::<LittleEndian>(bytes.len() as u32)
                    .map_err(|e| XerjError::internal(e.to_string()))?;
                buf.extend_from_slice(bytes);
            }
        }
        Ok(buf)
    }

    fn encode_bools_raw(&self) -> Result<Vec<u8>> {
        let vals: Vec<bool> = self
            .column
            .values
            .iter()
            .map(|v| match v {
                ColumnValue::Bool(b) => *b,
                _ => false,
            })
            .collect();

        let byte_count = vals.len().div_ceil(8);
        let mut packed = vec![0u8; byte_count];
        for (i, &b) in vals.iter().enumerate() {
            if b {
                packed[i / 8] |= 1 << (i % 8);
            }
        }

        let mut buf = Vec::with_capacity(4 + packed.len());
        buf.write_u32::<LittleEndian>(vals.len() as u32)
            .map_err(|e| XerjError::internal(e.to_string()))?;
        buf.extend_from_slice(&packed);
        Ok(buf)
    }

    fn encode_binary_raw(&self) -> Result<Vec<u8>> {
        let mut buf = Vec::new();
        let count = self.column.values.len();
        buf.write_u32::<LittleEndian>(count as u32)
            .map_err(|e| XerjError::internal(e.to_string()))?;
        for v in &self.column.values {
            let bytes = match v {
                ColumnValue::Binary(b) => b.as_slice(),
                _ => &[],
            };
            buf.write_u32::<LittleEndian>(bytes.len() as u32)
                .map_err(|e| XerjError::internal(e.to_string()))?;
            buf.extend_from_slice(bytes);
        }
        Ok(buf)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// ColumnReader
// ─────────────────────────────────────────────────────────────────────────────

/// Decompresses and decodes columns on demand.
pub struct ColumnReader {
    pub name: String,
    pub column_type: ColumnType,
    /// Compressed column bytes.
    encoded: Vec<u8>,
    /// Uncompressed length hint (for decompressors that need it).
    uncompressed_len: usize,
}

impl ColumnReader {
    pub fn new(
        name: impl Into<String>,
        column_type: ColumnType,
        encoded: Vec<u8>,
        uncompressed_len: usize,
    ) -> Self {
        Self {
            name: name.into(),
            column_type,
            encoded,
            uncompressed_len,
        }
    }

    /// Decompress and decode all values in the column (legacy format).
    pub fn decode(&self, compression: CompressionLevel) -> Result<Vec<ColumnValue>> {
        let raw = get_codec(compression).decompress(&self.encoded, self.uncompressed_len)?;
        self.decode_raw_payload(&raw)
    }

    /// Decompress and decode a column encoded with [`ColumnWriter::encode_nullable`].
    pub fn decode_nullable(&self, compression: CompressionLevel) -> Result<Vec<ColumnValue>> {
        let raw = get_codec(compression).decompress(&self.encoded, self.uncompressed_len)?;
        if raw.is_empty() {
            return Err(XerjError::internal("empty nullable column buffer"));
        }
        let has_nulls = (raw[0] & 1) != 0;
        if !has_nulls {
            return self.decode_raw_payload(&raw[1..]);
        }

        let mut cur = Cursor::new(&raw[1..]);
        let count = cur
            .read_u32::<LittleEndian>()
            .map_err(|e| XerjError::internal(e.to_string()))? as usize;
        let byte_count = count.div_ceil(8);
        let mut validity = vec![0u8; byte_count];
        cur.read_exact(&mut validity)
            .map_err(|e| XerjError::internal(e.to_string()))?;
        let payload_offset = 1 + cur.position() as usize;

        let mut values = self.decode_raw_payload(&raw[payload_offset..])?;
        for (i, val) in values.iter_mut().enumerate().take(count) {
            let valid = (validity[i / 8] >> (i % 8)) & 1 == 1;
            if !valid {
                *val = ColumnValue::Null;
            }
        }
        Ok(values)
    }

    fn decode_raw_payload(&self, raw: &[u8]) -> Result<Vec<ColumnValue>> {
        match self.column_type {
            ColumnType::Timestamp => self.decode_timestamps(raw),
            ColumnType::I64 => self.decode_i64s(raw),
            ColumnType::F64 => self.decode_f64s(raw),
            ColumnType::String => self.decode_strings(raw),
            ColumnType::Bool => self.decode_bools(raw),
            ColumnType::Binary => self.decode_binary(raw),
        }
    }

    fn decode_timestamps(&self, raw: &[u8]) -> Result<Vec<ColumnValue>> {
        let mut cur = Cursor::new(raw);
        let first = cur
            .read_u64::<LittleEndian>()
            .map_err(|e| XerjError::internal(e.to_string()))? as i64;
        let count = cur
            .read_u32::<LittleEndian>()
            .map_err(|e| XerjError::internal(e.to_string()))? as usize;

        let mut result = Vec::with_capacity(count);
        if count == 0 {
            return Ok(result);
        }
        let mut prev = first;
        let mut prev_delta = 0i64;

        result.push(ColumnValue::Timestamp(first));
        for _ in 1..count {
            let dod = cur
                .read_i64::<LittleEndian>()
                .map_err(|e| XerjError::internal(e.to_string()))?;
            let delta = prev_delta.wrapping_add(dod);
            let v = prev.wrapping_add(delta);
            result.push(ColumnValue::Timestamp(v));
            prev_delta = delta;
            prev = v;
        }
        Ok(result)
    }

    fn decode_i64s(&self, raw: &[u8]) -> Result<Vec<ColumnValue>> {
        let mut cur = Cursor::new(raw);
        let count = cur
            .read_u32::<LittleEndian>()
            .map_err(|e| XerjError::internal(e.to_string()))? as usize;
        let mut result = Vec::with_capacity(count);
        let mut prev = 0i64;
        for _ in 0..count {
            let delta = cur
                .read_i64::<LittleEndian>()
                .map_err(|e| XerjError::internal(e.to_string()))?;
            let v = prev.wrapping_add(delta);
            result.push(ColumnValue::I64(v));
            prev = v;
        }
        Ok(result)
    }

    fn decode_f64s(&self, raw: &[u8]) -> Result<Vec<ColumnValue>> {
        let mut cur = Cursor::new(raw);
        let count = cur
            .read_u32::<LittleEndian>()
            .map_err(|e| XerjError::internal(e.to_string()))? as usize;
        let mut result = Vec::with_capacity(count);
        for _ in 0..count {
            let v = cur
                .read_f64::<LittleEndian>()
                .map_err(|e| XerjError::internal(e.to_string()))?;
            result.push(ColumnValue::F64(v));
        }
        Ok(result)
    }

    fn decode_strings(&self, raw: &[u8]) -> Result<Vec<ColumnValue>> {
        if raw.is_empty() {
            return Err(XerjError::internal("empty string column payload"));
        }
        let use_dict = raw[0] == 1;
        let mut cur = Cursor::new(&raw[1..]);

        if use_dict {
            let dict_len =
                cur.read_u32::<LittleEndian>()
                    .map_err(|e| XerjError::internal(e.to_string()))? as usize;
            let mut dict_bytes = vec![0u8; dict_len];
            cur.read_exact(&mut dict_bytes)
                .map_err(|e| XerjError::internal(e.to_string()))?;
            let decoder = DictionaryDecoder::deserialize(&dict_bytes)?;

            let count = cur
                .read_u32::<LittleEndian>()
                .map_err(|e| XerjError::internal(e.to_string()))? as usize;
            let mut result = Vec::with_capacity(count);
            for _ in 0..count {
                let id = cur
                    .read_u16::<LittleEndian>()
                    .map_err(|e| XerjError::internal(e.to_string()))?;
                let s = decoder.decode(id).unwrap_or("").to_owned();
                result.push(ColumnValue::String(s));
            }
            Ok(result)
        } else {
            let count = cur
                .read_u32::<LittleEndian>()
                .map_err(|e| XerjError::internal(e.to_string()))? as usize;
            let mut result = Vec::with_capacity(count);
            for _ in 0..count {
                let slen = cur
                    .read_u32::<LittleEndian>()
                    .map_err(|e| XerjError::internal(e.to_string()))?
                    as usize;
                let mut sbytes = vec![0u8; slen];
                cur.read_exact(&mut sbytes)
                    .map_err(|e| XerjError::internal(e.to_string()))?;
                let s = String::from_utf8(sbytes)
                    .map_err(|e| XerjError::internal(format!("utf8: {e}")))?;
                result.push(ColumnValue::String(s));
            }
            Ok(result)
        }
    }

    fn decode_bools(&self, raw: &[u8]) -> Result<Vec<ColumnValue>> {
        let mut cur = Cursor::new(raw);
        let count = cur
            .read_u32::<LittleEndian>()
            .map_err(|e| XerjError::internal(e.to_string()))? as usize;
        let byte_count = count.div_ceil(8);
        let mut packed = vec![0u8; byte_count];
        cur.read_exact(&mut packed)
            .map_err(|e| XerjError::internal(e.to_string()))?;

        let mut result = Vec::with_capacity(count);
        for i in 0..count {
            let b = (packed[i / 8] >> (i % 8)) & 1 == 1;
            result.push(ColumnValue::Bool(b));
        }
        Ok(result)
    }

    fn decode_binary(&self, raw: &[u8]) -> Result<Vec<ColumnValue>> {
        let mut cur = Cursor::new(raw);
        let count = cur
            .read_u32::<LittleEndian>()
            .map_err(|e| XerjError::internal(e.to_string()))? as usize;
        let mut result = Vec::with_capacity(count);
        for _ in 0..count {
            let blen = cur
                .read_u32::<LittleEndian>()
                .map_err(|e| XerjError::internal(e.to_string()))? as usize;
            let mut bytes = vec![0u8; blen];
            cur.read_exact(&mut bytes)
                .map_err(|e| XerjError::internal(e.to_string()))?;
            result.push(ColumnValue::Binary(bytes));
        }
        Ok(result)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(column: Column) -> Vec<ColumnValue> {
        let compression = CompressionLevel::Fast;
        let encoded = ColumnWriter::new(column.clone(), compression)
            .encode()
            .unwrap();
        let reader = ColumnReader::new(&column.name, column.column_type, encoded, 65536);
        reader.decode(compression).unwrap()
    }

    fn roundtrip_nullable(column: Column, compression: CompressionLevel) -> Vec<ColumnValue> {
        let (encoded, raw_len) = ColumnWriter::new(column.clone(), compression)
            .encode_nullable()
            .unwrap();
        let reader = ColumnReader::new(&column.name, column.column_type, encoded, raw_len);
        reader.decode_nullable(compression).unwrap()
    }

    #[test]
    fn timestamp_roundtrip() {
        let mut col = Column::new("ts", ColumnType::Timestamp);
        let now = 1_700_000_000_000_000_000i64;
        for i in 0..10 {
            col.push(ColumnValue::Timestamp(now + i * 1_000_000)); // 1ms apart
        }
        let decoded = roundtrip(col.clone());
        assert_eq!(decoded.len(), col.values.len());
        for (a, b) in col.values.iter().zip(decoded.iter()) {
            assert_eq!(a, b);
        }
    }

    #[test]
    fn string_dict_roundtrip() {
        let mut col = Column::new("level", ColumnType::String);
        let levels = ["INFO", "ERROR", "WARN", "INFO", "INFO", "DEBUG"];
        for l in &levels {
            col.push(ColumnValue::String(l.to_string()));
        }
        let decoded = roundtrip(col);
        assert_eq!(decoded.len(), levels.len());
        for (i, l) in levels.iter().enumerate() {
            assert_eq!(decoded[i], ColumnValue::String(l.to_string()));
        }
    }

    #[test]
    fn bool_roundtrip() {
        let mut col = Column::new("active", ColumnType::Bool);
        let vals = [true, false, true, true, false];
        for v in &vals {
            col.push(ColumnValue::Bool(*v));
        }
        let decoded = roundtrip(col);
        for (i, v) in vals.iter().enumerate() {
            assert_eq!(decoded[i], ColumnValue::Bool(*v));
        }
    }

    #[test]
    fn i64_roundtrip() {
        let mut col = Column::new("count", ColumnType::I64);
        for i in [0i64, 100, -50, 1_000_000, -1] {
            col.push(ColumnValue::I64(i));
        }
        let decoded = roundtrip(col.clone());
        assert_eq!(decoded, col.values);
    }

    #[test]
    fn nullable_roundtrip_all_codecs() {
        for level in [
            CompressionLevel::None,
            CompressionLevel::Fast,
            CompressionLevel::Balanced,
            CompressionLevel::Best,
        ] {
            let mut col = Column::new("latency", ColumnType::F64);
            col.push(ColumnValue::F64(12.5));
            col.push(ColumnValue::Null);
            col.push(ColumnValue::F64(99.25));
            col.push(ColumnValue::Null);
            let decoded = roundtrip_nullable(col.clone(), level);
            assert_eq!(decoded, col.values, "failed for codec {level:?}");
        }
    }

    #[test]
    fn bloom_filter_zero_false_negatives_and_low_fpr() {
        let mut bloom = BloomFilter::with_capacity(500, 10, false);
        for i in 0..500 {
            bloom.insert_str(&format!("svc-{i}"));
        }
        for i in 0..500 {
            assert!(
                bloom.might_contain_str(&format!("svc-{i}")),
                "false negative for svc-{i}"
            );
        }
        let mut fp = 0usize;
        for i in 500..2500 {
            if bloom.might_contain_str(&format!("svc-{i}")) {
                fp += 1;
            }
        }
        assert!(fp < 80, "unexpectedly high false positive rate: {fp}/2000");

        // JSON serialization roundtrip
        let json = serde_json::to_string(&bloom).unwrap();
        let restored: BloomFilter = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, bloom);
        assert!(restored.might_contain_str("svc-42"));
    }

    #[test]
    fn bloom_filter_case_insensitive_level() {
        let mut bloom = BloomFilter::with_capacity(4, 10, true);
        bloom.insert_str("ERROR");
        bloom.insert_str("WARN");
        assert!(bloom.might_contain_str("error"));
        assert!(bloom.might_contain_str("Error"));
        assert!(bloom.might_contain_str("WARN"));
        assert!(!bloom.might_contain_str("DEBUG"));
    }
}

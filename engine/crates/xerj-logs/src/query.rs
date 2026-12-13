//! Log query engine.
//!
//! Supports time-range queries with field filters, aggregations, and:
//! - Partition & segment time-range pruning
//! - Block-level predicate pushdown using min/max stats and Bloom filters
//! - Projection pushdown & late materialization (decode only requested columns)
//! - Parallel block scanning via `rayon` (zero `std::thread::spawn`)

use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use xerj_common::XerjError;

use crate::columnar::{BlockMeta, ColumnValue};
use crate::ingest::{HourBucket, LogIngester, LogRecord};
use crate::segment::{column_value_to_json, ColumnarLogStore, SegmentReader};

/// Result alias.
pub type Result<T> = std::result::Result<T, XerjError>;

// ─────────────────────────────────────────────────────────────────────────────
// Query types
// ─────────────────────────────────────────────────────────────────────────────

/// A filter clause applied to log records.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Filter {
    /// Match records with this log level (case-insensitive).
    Level { value: String },
    /// Match records where a field equals a value.
    FieldEquals { field: String, value: Value },
    /// Match records where a field contains a substring.
    FieldContains { field: String, substring: String },
    /// Match records where a numeric field is in a range.
    FieldRange {
        field: String,
        min: Option<f64>,
        max: Option<f64>,
    },
}

impl Filter {
    fn field_name(&self) -> &str {
        match self {
            Filter::Level { .. } => "level",
            Filter::FieldEquals { field, .. }
            | Filter::FieldContains { field, .. }
            | Filter::FieldRange { field, .. } => field.as_str(),
        }
    }

    pub(crate) fn matches(&self, record: &LogRecord) -> bool {
        match self {
            Filter::Level { value } => record
                .level
                .as_deref()
                .is_some_and(|l| l.eq_ignore_ascii_case(value)),
            Filter::FieldEquals { field, value } => {
                if let Some(v) = record.fields.get(field) {
                    json_values_equal(v, value)
                } else if field == "level" {
                    match (&record.level, value) {
                        (Some(l), Value::String(s)) => l == s,
                        (None, Value::Null) => true,
                        _ => false,
                    }
                } else if field == "message" {
                    match (&record.message, value) {
                        (Some(m), Value::String(s)) => m == s,
                        (None, Value::Null) => true,
                        _ => false,
                    }
                } else {
                    value.is_null()
                }
            }
            Filter::FieldContains { field, substring } => {
                let candidate =
                    record
                        .fields
                        .get(field)
                        .and_then(|v| v.as_str())
                        .or(match field.as_str() {
                            "message" => record.message.as_deref(),
                            "level" => record.level.as_deref(),
                            _ => None,
                        });
                candidate.is_some_and(|s| s.contains(substring.as_str()))
            }
            Filter::FieldRange { field, min, max } => record
                .fields
                .get(field)
                .and_then(|v| v.as_f64())
                .is_some_and(|n| min.is_none_or(|m| n >= m) && max.is_none_or(|m| n <= m)),
        }
    }

    fn matches_column_value(&self, val: Option<&ColumnValue>) -> bool {
        match self {
            Filter::Level { value } => matches!(
                val,
                Some(ColumnValue::String(s)) if s.eq_ignore_ascii_case(value)
            ),
            Filter::FieldEquals { value, .. } => match (val, value) {
                (None | Some(ColumnValue::Null), Value::Null) => true,
                (Some(ColumnValue::String(s)), Value::String(target)) => s == target,
                (Some(ColumnValue::Bool(b)), Value::Bool(target)) => b == target,
                (Some(ColumnValue::I64(n)), Value::Number(num)) => num.as_i64().map_or_else(
                    || num.as_f64().is_some_and(|f| (*n as f64) == f),
                    |t| *n == t,
                ),
                (Some(ColumnValue::F64(f)), Value::Number(num)) => {
                    num.as_f64().is_some_and(|t| (*f - t).abs() <= f64::EPSILON)
                }
                (Some(ColumnValue::Timestamp(t)), Value::Number(num)) => {
                    num.as_i64().is_some_and(|target| *t == target)
                }
                _ => false,
            },
            Filter::FieldContains { substring, .. } => matches!(
                val,
                Some(ColumnValue::String(s)) if s.contains(substring.as_str())
            ),
            Filter::FieldRange { min, max, .. } => {
                let n = match val {
                    Some(ColumnValue::F64(f)) => Some(*f),
                    Some(ColumnValue::I64(i)) => Some(*i as f64),
                    Some(ColumnValue::Timestamp(t)) => Some(*t as f64),
                    _ => None,
                };
                n.is_some_and(|v| min.is_none_or(|m| v >= m) && max.is_none_or(|m| v <= m))
            }
        }
    }
}

fn json_values_equal(a: &Value, b: &Value) -> bool {
    if a == b {
        return true;
    }
    match (a.as_f64(), b.as_f64()) {
        (Some(fa), Some(fb)) => (fa - fb).abs() <= f64::EPSILON,
        _ => false,
    }
}

/// The aggregation to compute over matching records.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Aggregation {
    /// Count of matching records.
    Count,
    /// Sum of a numeric field.
    Sum { field: String },
    /// Average of a numeric field.
    Avg { field: String },
    /// Minimum of a numeric field.
    Min { field: String },
    /// Maximum of a numeric field.
    Max { field: String },
    /// Count by time bucket (size in seconds).
    DateHistogram { interval_secs: u64 },
    /// Count by field value.
    Terms { field: String, size: usize },
}

impl Aggregation {
    fn target_field(&self) -> Option<&str> {
        match self {
            Aggregation::Count => None,
            Aggregation::DateHistogram { .. } => Some("timestamp"),
            Aggregation::Sum { field }
            | Aggregation::Avg { field }
            | Aggregation::Min { field }
            | Aggregation::Max { field }
            | Aggregation::Terms { field, .. } => Some(field.as_str()),
        }
    }
}

/// A complete log query.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogQuery {
    /// Start of the time range (Unix nanoseconds, inclusive).
    pub from: i64,
    /// End of the time range (Unix nanoseconds, inclusive).
    pub to: i64,
    /// Optional filter chain (all must match — implicit AND).
    #[serde(default)]
    pub filters: Vec<Filter>,
    /// Aggregation to compute (none = return raw records).
    pub aggregation: Option<Aggregation>,
    /// Maximum raw records to return (only when `aggregation` is None).
    #[serde(default = "default_limit")]
    pub limit: usize,
    /// Optional projection list (decode & return only these fields + timestamp).
    /// When `None`, all columns are returned.
    #[serde(default)]
    pub fields: Option<Vec<String>>,
    /// Sort returned records descending by timestamp (default: ascending).
    #[serde(default)]
    pub sort_desc: bool,
}

fn default_limit() -> usize {
    1000
}

impl LogQuery {
    pub fn new(from: i64, to: i64) -> Self {
        Self {
            from,
            to,
            filters: vec![],
            aggregation: None,
            limit: default_limit(),
            fields: None,
            sort_desc: false,
        }
    }

    pub fn with_level(mut self, level: impl Into<String>) -> Self {
        self.filters.push(Filter::Level {
            value: level.into(),
        });
        self
    }

    pub fn with_filter(mut self, filter: Filter) -> Self {
        self.filters.push(filter);
        self
    }

    pub fn with_aggregation(mut self, agg: Aggregation) -> Self {
        self.aggregation = Some(agg);
        self
    }

    pub fn with_limit(mut self, limit: usize) -> Self {
        self.limit = limit;
        self
    }

    pub fn with_fields(mut self, fields: Vec<String>) -> Self {
        self.fields = Some(fields);
        self
    }

    pub fn with_sort_desc(mut self, sort_desc: bool) -> Self {
        self.sort_desc = sort_desc;
        self
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Query result & execution telemetry
// ─────────────────────────────────────────────────────────────────────────────

/// Execution statistics capturing block/partition pruning and projection pushdown.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct QueryStats {
    pub partitions_scanned: usize,
    pub partitions_skipped: usize,
    pub segments_scanned: usize,
    pub segments_skipped: usize,
    pub blocks_scanned: usize,
    pub blocks_skipped: usize,
    pub blocks_skipped_time: usize,
    pub blocks_skipped_minmax: usize,
    pub blocks_skipped_bloom: usize,
    pub columns_decoded: usize,
    pub columns_skipped_projection: usize,
    pub rows_scanned: u64,
}

/// The result of a log query.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueryResult {
    /// Total records matched (before limit).
    pub total: u64,
    /// Raw records (when no aggregation was requested).
    pub records: Vec<LogRecord>,
    /// Aggregation output (when an aggregation was requested).
    pub aggregations: HashMap<String, AggregationResult>,
    /// Time taken in milliseconds.
    pub took_ms: u64,
    /// Pruning and projection pushdown statistics.
    #[serde(default)]
    pub stats: QueryStats,
}

/// A single aggregation result value.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AggregationResult {
    pub value: Option<f64>,
    pub buckets: Vec<Bucket>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Bucket {
    pub key: String,
    pub doc_count: u64,
    pub value: Option<f64>,
}

// ─────────────────────────────────────────────────────────────────────────────
// Columnar block pruning helpers
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PruneReason {
    TimeRange,
    MinMax,
    Bloom,
}

/// Check whether `block` can be safely skipped without reading any column bytes.
fn prune_block(block: &BlockMeta, query: &LogQuery) -> Option<PruneReason> {
    if block.max_ts < query.from || block.min_ts > query.to {
        return Some(PruneReason::TimeRange);
    }

    for filter in &query.filters {
        match filter {
            Filter::Level { value } => {
                let Some(col) = block.columns.get("level") else {
                    return Some(PruneReason::MinMax);
                };
                if col.stats.all_null() {
                    return Some(PruneReason::MinMax);
                }
                if let Some(bloom) = &col.bloom {
                    if !bloom.might_contain_str(value) {
                        return Some(PruneReason::Bloom);
                    }
                }
            }
            Filter::FieldEquals { field, value } => {
                let Some(col) = block.columns.get(field) else {
                    if !value.is_null() {
                        return Some(PruneReason::MinMax);
                    }
                    continue;
                };
                if value.is_null() {
                    if col.stats.null_count == 0 {
                        return Some(PruneReason::MinMax);
                    }
                    continue;
                }
                if col.stats.all_null() {
                    return Some(PruneReason::MinMax);
                }
                match value {
                    Value::String(target) => {
                        if let Some(bloom) = &col.bloom {
                            if !bloom.might_contain_str(target) {
                                return Some(PruneReason::Bloom);
                            }
                        }
                        if !col.stats.str_stats_truncated {
                            if let (Some(min_s), Some(max_s)) =
                                (&col.stats.min_str, &col.stats.max_str)
                            {
                                if target < min_s || target > max_s {
                                    return Some(PruneReason::MinMax);
                                }
                            }
                        }
                    }
                    Value::Number(num) => {
                        if let Some(target) = num.as_f64() {
                            if let (Some(min_v), Some(max_v)) =
                                (col.stats.numeric_min(), col.stats.numeric_max())
                            {
                                if target < min_v || target > max_v {
                                    return Some(PruneReason::MinMax);
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            Filter::FieldRange { field, min, max } => {
                let Some(col) = block.columns.get(field) else {
                    return Some(PruneReason::MinMax);
                };
                if col.stats.all_null() {
                    return Some(PruneReason::MinMax);
                }
                if let (Some(col_min), Some(col_max)) =
                    (col.stats.numeric_min(), col.stats.numeric_max())
                {
                    if let Some(q_min) = *min {
                        if col_max < q_min {
                            return Some(PruneReason::MinMax);
                        }
                    }
                    if let Some(q_max) = *max {
                        if col_min > q_max {
                            return Some(PruneReason::MinMax);
                        }
                    }
                }
            }
            Filter::FieldContains { field, .. } => {
                let Some(col) = block.columns.get(field) else {
                    return Some(PruneReason::MinMax);
                };
                if col.stats.all_null() {
                    return Some(PruneReason::MinMax);
                }
            }
        }
    }

    None
}

// ─────────────────────────────────────────────────────────────────────────────
// Partial aggregation accumulator (merges parallel block scans cleanly)
// ─────────────────────────────────────────────────────────────────────────────

enum PartialAgg {
    Count(u64),
    Sum(f64),
    Avg {
        sum: f64,
        count: u64,
    },
    Min(Option<f64>),
    Max(Option<f64>),
    DateHistogram {
        interval_ns: i64,
        counts: HashMap<i64, u64>,
    },
    Terms {
        size: usize,
        counts: HashMap<String, u64>,
    },
}

impl PartialAgg {
    fn from_spec(agg: &Aggregation) -> Self {
        match agg {
            Aggregation::Count => Self::Count(0),
            Aggregation::Sum { .. } => Self::Sum(0.0),
            Aggregation::Avg { .. } => Self::Avg { sum: 0.0, count: 0 },
            Aggregation::Min { .. } => Self::Min(None),
            Aggregation::Max { .. } => Self::Max(None),
            Aggregation::DateHistogram { interval_secs } => Self::DateHistogram {
                interval_ns: ((*interval_secs).max(1) as i64).saturating_mul(1_000_000_000),
                counts: HashMap::new(),
            },
            Aggregation::Terms { size, .. } => Self::Terms {
                size: *size,
                counts: HashMap::new(),
            },
        }
    }

    fn observe_numeric(&mut self, v: f64) {
        match self {
            Self::Sum(s) => *s += v,
            Self::Avg { sum, count } => {
                *sum += v;
                *count += 1;
            }
            Self::Min(m) => *m = Some(m.map_or(v, |cur| cur.min(v))),
            Self::Max(m) => *m = Some(m.map_or(v, |cur| cur.max(v))),
            _ => {}
        }
    }

    fn observe_timestamp(&mut self, ts: i64) {
        if let Self::DateHistogram {
            interval_ns,
            counts,
        } = self
        {
            let bucket_ts = ts.div_euclid(*interval_ns).saturating_mul(*interval_ns);
            *counts.entry(bucket_ts).or_insert(0) += 1;
        }
    }

    fn observe_term(&mut self, key: String) {
        if let Self::Terms { counts, .. } = self {
            *counts.entry(key).or_insert(0) += 1;
        }
    }

    fn merge(&mut self, other: Self) {
        match (self, other) {
            (Self::Count(a), Self::Count(b)) => *a += b,
            (Self::Sum(a), Self::Sum(b)) => *a += b,
            (Self::Avg { sum: sa, count: ca }, Self::Avg { sum: sb, count: cb }) => {
                *sa += sb;
                *ca += cb;
            }
            (Self::Min(a), Self::Min(Some(vb))) => {
                *a = Some(a.map_or(vb, |va| va.min(vb)));
            }
            (Self::Max(a), Self::Max(Some(vb))) => {
                *a = Some(a.map_or(vb, |va| va.max(vb)));
            }
            (Self::DateHistogram { counts: ca, .. }, Self::DateHistogram { counts: cb, .. }) => {
                for (k, v) in cb {
                    *ca.entry(k).or_insert(0) += v;
                }
            }
            (Self::Terms { counts: ca, .. }, Self::Terms { counts: cb, .. }) => {
                for (k, v) in cb {
                    *ca.entry(k).or_insert(0) += v;
                }
            }
            _ => {}
        }
    }

    fn finish(self) -> AggregationResult {
        match self {
            Self::Count(c) => AggregationResult {
                value: Some(c as f64),
                buckets: vec![],
            },
            Self::Sum(s) => AggregationResult {
                value: Some(s),
                buckets: vec![],
            },
            Self::Avg { sum, count } => AggregationResult {
                value: if count == 0 {
                    None
                } else {
                    Some(sum / count as f64)
                },
                buckets: vec![],
            },
            Self::Min(m) => AggregationResult {
                value: m,
                buckets: vec![],
            },
            Self::Max(m) => AggregationResult {
                value: m,
                buckets: vec![],
            },
            Self::DateHistogram { counts, .. } => {
                let mut buckets: Vec<Bucket> = counts
                    .into_iter()
                    .map(|(ts, count)| Bucket {
                        key: ts.to_string(),
                        doc_count: count,
                        value: None,
                    })
                    .collect();
                buckets.sort_by_key(|b| b.key.parse::<i64>().unwrap_or(0));
                AggregationResult {
                    value: None,
                    buckets,
                }
            }
            Self::Terms { size, counts } => {
                let mut buckets: Vec<Bucket> = counts
                    .into_iter()
                    .map(|(key, count)| Bucket {
                        key,
                        doc_count: count,
                        value: None,
                    })
                    .collect();
                buckets.sort_by(|a, b| {
                    b.doc_count
                        .cmp(&a.doc_count)
                        .then_with(|| a.key.cmp(&b.key))
                });
                buckets.truncate(size);
                AggregationResult {
                    value: None,
                    buckets,
                }
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// ColumnarQueryExecutor
// ─────────────────────────────────────────────────────────────────────────────

struct BlockScanOutput {
    matched_count: u64,
    rows_scanned: u64,
    columns_decoded: usize,
    columns_skipped_projection: usize,
    records: Vec<LogRecord>,
    agg: Option<PartialAgg>,
}

/// Optimized query executor over an immutable-segment [`ColumnarLogStore`].
pub struct ColumnarQueryExecutor<'a> {
    store: &'a ColumnarLogStore,
}

impl<'a> ColumnarQueryExecutor<'a> {
    pub fn new(store: &'a ColumnarLogStore) -> Self {
        Self { store }
    }

    pub fn execute(&self, query: &LogQuery) -> Result<QueryResult> {
        let start = std::time::Instant::now();
        if query.from > query.to {
            return Err(XerjError::invalid_query("from > to in time range"));
        }

        let (snapshot, memtable_batches) = self.store.read_view_for_range(query.from, query.to);
        let mut stats = QueryStats::default();

        // Step 1: Partition, segment, and block pruning using only in-memory metadata.
        let mut surviving_blocks: Vec<(Arc<SegmentReader>, usize)> = Vec::new();

        for (pid, pmanifest) in &snapshot.manifest.partitions {
            let Some(seg_readers) = snapshot.segments.get(pid) else {
                continue;
            };
            if pmanifest.end_ts_ns < query.from || pmanifest.start_ts_ns > query.to {
                stats.partitions_skipped += 1;
                stats.segments_skipped += seg_readers.len();
                let skipped_blks: usize = seg_readers.iter().map(|r| r.footer().blocks.len()).sum();
                stats.blocks_skipped += skipped_blks;
                stats.blocks_skipped_time += skipped_blks;
                continue;
            }
            stats.partitions_scanned += 1;

            for reader in seg_readers {
                let footer = reader.footer();
                if footer.max_ts < query.from || footer.min_ts > query.to {
                    stats.segments_skipped += 1;
                    stats.blocks_skipped += footer.blocks.len();
                    stats.blocks_skipped_time += footer.blocks.len();
                    continue;
                }
                stats.segments_scanned += 1;

                for (block_idx, block) in footer.blocks.iter().enumerate() {
                    if let Some(reason) = prune_block(block, query) {
                        stats.blocks_skipped += 1;
                        match reason {
                            PruneReason::TimeRange => stats.blocks_skipped_time += 1,
                            PruneReason::MinMax => stats.blocks_skipped_minmax += 1,
                            PruneReason::Bloom => stats.blocks_skipped_bloom += 1,
                        }
                    } else {
                        stats.blocks_scanned += 1;
                        surviving_blocks.push((Arc::clone(reader), block_idx));
                    }
                }
            }
        }

        // Step 2: Scan surviving blocks in parallel via rayon (zero std::thread::spawn).
        let block_outputs: Result<Vec<BlockScanOutput>> = if surviving_blocks.len() <= 1 {
            surviving_blocks
                .iter()
                .map(|(reader, idx)| scan_block(reader, *idx, query))
                .collect()
        } else {
            surviving_blocks
                .par_iter()
                .map(|(reader, idx)| scan_block(reader, *idx, query))
                .collect()
        };
        let block_outputs = block_outputs?;

        let mut total_matched = 0u64;
        let mut collected_records: Vec<LogRecord> = Vec::new();
        let mut merged_agg = query.aggregation.as_ref().map(PartialAgg::from_spec);

        for out in block_outputs {
            total_matched += out.matched_count;
            stats.rows_scanned += out.rows_scanned;
            stats.columns_decoded += out.columns_decoded;
            stats.columns_skipped_projection += out.columns_skipped_projection;
            if let (Some(dst), Some(src)) = (&mut merged_agg, out.agg) {
                dst.merge(src);
            } else {
                collected_records.extend(out.records);
            }
        }

        // Step 3: Scan any unflushed / frozen memtable batches overlapping the range.
        for batch in memtable_batches {
            for rec in batch.iter() {
                stats.rows_scanned += 1;
                if rec.timestamp < query.from || rec.timestamp > query.to {
                    continue;
                }
                if !query.filters.iter().all(|f| f.matches(rec)) {
                    continue;
                }
                total_matched += 1;
                if let (Some(agg_spec), Some(partial)) = (&query.aggregation, &mut merged_agg) {
                    accumulate_record_agg(agg_spec, partial, rec);
                } else {
                    collected_records.push(project_record(rec, query.fields.as_deref()));
                }
            }
        }

        let took_ms = start.elapsed().as_millis() as u64;

        match merged_agg {
            None => {
                if query.sort_desc {
                    collected_records.sort_by_key(|r| std::cmp::Reverse(r.timestamp));
                } else {
                    collected_records.sort_by_key(|r| r.timestamp);
                }
                collected_records.truncate(query.limit);
                Ok(QueryResult {
                    total: total_matched,
                    records: collected_records,
                    aggregations: HashMap::new(),
                    took_ms,
                    stats,
                })
            }
            Some(partial) => {
                let mut aggregations = HashMap::new();
                aggregations.insert("result".to_owned(), partial.finish());
                Ok(QueryResult {
                    total: total_matched,
                    records: vec![],
                    aggregations,
                    took_ms,
                    stats,
                })
            }
        }
    }
}

fn scan_block(
    reader: &SegmentReader,
    block_idx: usize,
    query: &LogQuery,
) -> Result<BlockScanOutput> {
    let block = &reader.footer().blocks[block_idx];
    let row_count = block.row_count as usize;
    let total_block_cols = block.columns.len();

    let needs_time_check = block.min_ts < query.from || block.max_ts > query.to;

    // 1. Decode ONLY filter columns (+ timestamp if block straddles query range).
    let mut decoded: HashMap<String, Vec<ColumnValue>> = HashMap::new();
    if needs_time_check {
        if let Some(ts) = reader.read_column(block_idx, "timestamp")? {
            decoded.insert("timestamp".to_owned(), ts);
        }
    }
    for f in &query.filters {
        let col_name = f.field_name();
        if !decoded.contains_key(col_name) && block.columns.contains_key(col_name) {
            if let Some(vals) = reader.read_column(block_idx, col_name)? {
                decoded.insert(col_name.to_owned(), vals);
            }
        }
    }

    // 2. Evaluate time range and predicates column-wise.
    let ts_slice = decoded.get("timestamp");
    let mut matched_indices: Vec<usize> = Vec::new();
    for row in 0..row_count {
        if needs_time_check {
            let ts = match ts_slice.and_then(|v| v.get(row)) {
                Some(ColumnValue::Timestamp(t)) => *t,
                _ => continue,
            };
            if ts < query.from || ts > query.to {
                continue;
            }
        }
        let mut ok = true;
        for f in &query.filters {
            let col_val = decoded.get(f.field_name()).and_then(|v| v.get(row));
            if !f.matches_column_value(col_val) {
                ok = false;
                break;
            }
        }
        if ok {
            matched_indices.push(row);
        }
    }

    // Late materialization: if 0 rows matched, skip decoding all output columns!
    if matched_indices.is_empty() {
        let cols_decoded = decoded.len();
        return Ok(BlockScanOutput {
            matched_count: 0,
            rows_scanned: row_count as u64,
            columns_decoded: cols_decoded,
            columns_skipped_projection: total_block_cols.saturating_sub(cols_decoded),
            records: Vec::new(),
            agg: query.aggregation.as_ref().map(PartialAgg::from_spec),
        });
    }

    // 3. Projection pushdown: decode ONLY the columns needed by aggregation or `query.fields`.
    if let Some(agg_spec) = &query.aggregation {
        let mut partial = PartialAgg::from_spec(agg_spec);
        if let Some(target_col) = agg_spec.target_field() {
            if !decoded.contains_key(target_col) && block.columns.contains_key(target_col) {
                if let Some(vals) = reader.read_column(block_idx, target_col)? {
                    decoded.insert(target_col.to_owned(), vals);
                }
            }
        }
        match agg_spec {
            Aggregation::Count => {
                partial = PartialAgg::Count(matched_indices.len() as u64);
            }
            Aggregation::DateHistogram { .. } => {
                if let Some(ts_vals) = decoded.get("timestamp") {
                    for &row in &matched_indices {
                        if let Some(ColumnValue::Timestamp(t)) = ts_vals.get(row) {
                            partial.observe_timestamp(*t);
                        }
                    }
                }
            }
            Aggregation::Sum { field }
            | Aggregation::Avg { field }
            | Aggregation::Min { field }
            | Aggregation::Max { field } => {
                if let Some(vals) = decoded.get(field) {
                    for &row in &matched_indices {
                        match vals.get(row) {
                            Some(ColumnValue::F64(f)) => partial.observe_numeric(*f),
                            Some(ColumnValue::I64(i)) => partial.observe_numeric(*i as f64),
                            Some(ColumnValue::Timestamp(t)) => partial.observe_numeric(*t as f64),
                            _ => {}
                        }
                    }
                }
            }
            Aggregation::Terms { field, .. } => {
                if let Some(vals) = decoded.get(field) {
                    for &row in &matched_indices {
                        match vals.get(row) {
                            Some(ColumnValue::String(s)) => partial.observe_term(s.clone()),
                            Some(ColumnValue::I64(n)) => partial.observe_term(n.to_string()),
                            Some(ColumnValue::F64(f)) => partial.observe_term(f.to_string()),
                            Some(ColumnValue::Bool(b)) => partial.observe_term(b.to_string()),
                            Some(ColumnValue::Null) | None if field == "level" => {
                                partial.observe_term("UNKNOWN".to_owned());
                            }
                            _ => {}
                        }
                    }
                }
            }
        }

        let cols_decoded = decoded.len();
        return Ok(BlockScanOutput {
            matched_count: matched_indices.len() as u64,
            rows_scanned: row_count as u64,
            columns_decoded: cols_decoded,
            columns_skipped_projection: total_block_cols.saturating_sub(cols_decoded),
            records: Vec::new(),
            agg: Some(partial),
        });
    }

    // Raw record projection pushdown
    let mut requested: HashSet<String> = HashSet::new();
    requested.insert("timestamp".to_owned());
    match &query.fields {
        Some(proj) => {
            for f in proj {
                requested.insert(f.clone());
            }
        }
        None => {
            for col_name in block.columns.keys() {
                if col_name != "_template" {
                    requested.insert(col_name.clone());
                }
            }
        }
    }

    for col_name in &requested {
        if !decoded.contains_key(col_name) && block.columns.contains_key(col_name) {
            if let Some(vals) = reader.read_column(block_idx, col_name)? {
                decoded.insert(col_name.clone(), vals);
            }
        }
    }

    let cols_decoded = decoded.len();
    let include_level = requested.contains("level");
    let include_message = requested.contains("message");
    let extra_cols: Vec<String> = requested
        .iter()
        .filter(|c| !matches!(c.as_str(), "timestamp" | "level" | "message"))
        .filter(|c| decoded.contains_key(*c))
        .cloned()
        .collect();

    let ts_vals = decoded.get("timestamp");
    let level_vals = if include_level {
        decoded.get("level")
    } else {
        None
    };
    let msg_vals = if include_message {
        decoded.get("message")
    } else {
        None
    };

    let mut records = Vec::with_capacity(matched_indices.len());
    for row in matched_indices {
        let timestamp = match ts_vals.and_then(|v| v.get(row)) {
            Some(ColumnValue::Timestamp(t)) => *t,
            _ => 0,
        };
        let level = level_vals.and_then(|v| match v.get(row) {
            Some(ColumnValue::String(s)) => Some(s.clone()),
            _ => None,
        });
        let message = msg_vals.and_then(|v| match v.get(row) {
            Some(ColumnValue::String(s)) => Some(s.clone()),
            _ => None,
        });
        let mut fields = HashMap::with_capacity(extra_cols.len());
        for col_name in &extra_cols {
            if let Some(val) = decoded.get(col_name).and_then(|v| v.get(row)) {
                if !matches!(val, ColumnValue::Null) {
                    fields.insert(col_name.clone(), column_value_to_json(val));
                }
            }
        }
        records.push(LogRecord {
            timestamp,
            level,
            message,
            fields,
        });
    }

    Ok(BlockScanOutput {
        matched_count: records.len() as u64,
        rows_scanned: row_count as u64,
        columns_decoded: cols_decoded,
        columns_skipped_projection: total_block_cols.saturating_sub(cols_decoded),
        records,
        agg: None,
    })
}

fn project_record(rec: &LogRecord, fields: Option<&[String]>) -> LogRecord {
    let Some(req) = fields else {
        return rec.clone();
    };
    let set: HashSet<&str> = req.iter().map(String::as_str).collect();
    let mut out_fields = HashMap::new();
    for (k, v) in &rec.fields {
        if set.contains(k.as_str()) {
            out_fields.insert(k.clone(), v.clone());
        }
    }
    LogRecord {
        timestamp: rec.timestamp,
        level: if set.contains("level") {
            rec.level.clone()
        } else {
            None
        },
        message: if set.contains("message") {
            rec.message.clone()
        } else {
            None
        },
        fields: out_fields,
    }
}

fn accumulate_record_agg(spec: &Aggregation, partial: &mut PartialAgg, r: &LogRecord) {
    match spec {
        Aggregation::Count => {
            if let PartialAgg::Count(c) = partial {
                *c += 1;
            }
        }
        Aggregation::Sum { field }
        | Aggregation::Avg { field }
        | Aggregation::Min { field }
        | Aggregation::Max { field } => {
            if let Some(v) = r.fields.get(field).and_then(Value::as_f64) {
                partial.observe_numeric(v);
            }
        }
        Aggregation::DateHistogram { .. } => {
            partial.observe_timestamp(r.timestamp);
        }
        Aggregation::Terms { field, .. } => {
            let key = match r.fields.get(field) {
                Some(Value::String(s)) => Some(s.clone()),
                Some(v) if !v.is_null() => Some(v.to_string()),
                _ if field == "level" => {
                    Some(r.level.clone().unwrap_or_else(|| "UNKNOWN".to_owned()))
                }
                _ => None,
            };
            if let Some(k) = key {
                partial.observe_term(k);
            }
        }
    }
}

impl ColumnarLogStore {
    /// Execute a [`LogQuery`] against this columnar store with partition/block
    /// pruning, Bloom filter skipping, projection pushdown, and parallel scanning.
    pub fn query(&self, query: &LogQuery) -> Result<QueryResult> {
        ColumnarQueryExecutor::new(self).execute(query)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// LogQueryExecutor (in-memory LogIngester compatibility)
// ─────────────────────────────────────────────────────────────────────────────

/// Executes log queries against an in-memory [`LogIngester`].
pub struct LogQueryExecutor<'a> {
    ingester: &'a LogIngester,
}

impl<'a> LogQueryExecutor<'a> {
    pub fn new(ingester: &'a LogIngester) -> Self {
        Self { ingester }
    }

    /// Execute a query and return results.
    pub fn execute(&self, query: &LogQuery) -> Result<QueryResult> {
        let start = std::time::Instant::now();

        if query.from > query.to {
            return Err(XerjError::invalid_query("from > to in time range"));
        }

        let from_secs = query.from / 1_000_000_000;
        let to_secs = query.to / 1_000_000_000;
        let from_bucket = HourBucket::from_timestamp_secs(from_secs);
        let to_bucket = HourBucket::from_timestamp_secs(to_secs);

        let mut stats = QueryStats::default();
        let mut matching: Vec<LogRecord> = Vec::new();
        for bucket in self.ingester.active_buckets() {
            if bucket < from_bucket || bucket > to_bucket {
                stats.partitions_skipped += 1;
                continue;
            }
            stats.partitions_scanned += 1;

            if let Some(records) = self.ingester.read_bucket(bucket) {
                for record in records {
                    stats.rows_scanned += 1;
                    if record.timestamp < query.from || record.timestamp > query.to {
                        continue;
                    }
                    if !query.filters.iter().all(|f| f.matches(&record)) {
                        continue;
                    }
                    matching.push(record);
                }
            }
        }

        let total = matching.len() as u64;
        let took_ms = start.elapsed().as_millis() as u64;

        match &query.aggregation {
            None => {
                let mut records: Vec<LogRecord> = matching
                    .into_iter()
                    .map(|r| project_record(&r, query.fields.as_deref()))
                    .collect();
                if query.sort_desc {
                    records.sort_by_key(|r| std::cmp::Reverse(r.timestamp));
                }
                records.truncate(query.limit);
                Ok(QueryResult {
                    total,
                    records,
                    aggregations: HashMap::new(),
                    took_ms,
                    stats,
                })
            }
            Some(agg) => {
                let mut partial = PartialAgg::from_spec(agg);
                for r in &matching {
                    accumulate_record_agg(agg, &mut partial, r);
                }
                Ok(QueryResult {
                    total,
                    records: vec![],
                    aggregations: {
                        let mut m = HashMap::new();
                        m.insert("result".to_owned(), partial.finish());
                        m
                    },
                    took_ms,
                    stats,
                })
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
    use crate::segment::{ColumnarLogStore, LogStoreConfig};
    use tempfile::TempDir;

    fn ts(offset_secs: i64) -> i64 {
        // Base timestamp: 2023-11-14 00:00:00 UTC in nanoseconds
        1_699_920_000_000_000_000i64 + offset_secs * 1_000_000_000
    }

    fn setup_ingester() -> LogIngester {
        let ingester = LogIngester::new();
        let records = vec![
            LogRecord {
                timestamp: ts(0),
                level: Some("INFO".into()),
                message: Some("start".into()),
                fields: HashMap::new(),
            },
            LogRecord {
                timestamp: ts(10),
                level: Some("WARN".into()),
                message: Some("slow".into()),
                fields: {
                    let mut m = HashMap::new();
                    m.insert("latency_ms".into(), Value::from(150.0));
                    m
                },
            },
            LogRecord {
                timestamp: ts(20),
                level: Some("ERROR".into()),
                message: Some("fail".into()),
                fields: {
                    let mut m = HashMap::new();
                    m.insert("latency_ms".into(), Value::from(5000.0));
                    m
                },
            },
            LogRecord {
                timestamp: ts(30),
                level: Some("INFO".into()),
                message: Some("done".into()),
                fields: HashMap::new(),
            },
        ];
        for r in records {
            ingester.ingest(r).unwrap();
        }
        ingester
    }

    #[test]
    fn count_all() {
        let ingester = setup_ingester();
        let exec = LogQueryExecutor::new(&ingester);
        let q = LogQuery::new(ts(-1), ts(60)).with_aggregation(Aggregation::Count);
        let result = exec.execute(&q).unwrap();
        assert_eq!(result.aggregations["result"].value, Some(4.0));
    }

    #[test]
    fn filter_by_level() {
        let ingester = setup_ingester();
        let exec = LogQueryExecutor::new(&ingester);
        let q = LogQuery::new(ts(-1), ts(60)).with_level("INFO");
        let result = exec.execute(&q).unwrap();
        assert_eq!(result.total, 2);
    }

    #[test]
    fn sum_aggregation() {
        let ingester = setup_ingester();
        let exec = LogQueryExecutor::new(&ingester);
        let q = LogQuery::new(ts(-1), ts(60)).with_aggregation(Aggregation::Sum {
            field: "latency_ms".into(),
        });
        let result = exec.execute(&q).unwrap();
        assert_eq!(result.aggregations["result"].value, Some(5150.0));
    }

    #[test]
    fn max_aggregation() {
        let ingester = setup_ingester();
        let exec = LogQueryExecutor::new(&ingester);
        let q = LogQuery::new(ts(-1), ts(60)).with_aggregation(Aggregation::Max {
            field: "latency_ms".into(),
        });
        let result = exec.execute(&q).unwrap();
        assert_eq!(result.aggregations["result"].value, Some(5000.0));
    }

    #[test]
    fn terms_aggregation() {
        let ingester = setup_ingester();
        let exec = LogQueryExecutor::new(&ingester);
        let q = LogQuery::new(ts(-1), ts(60)).with_aggregation(Aggregation::Terms {
            field: "level".into(),
            size: 5,
        });
        let result = exec.execute(&q).unwrap();
        let buckets = &result.aggregations["result"].buckets;
        assert_eq!(buckets[0].key, "INFO");
        assert_eq!(buckets[0].doc_count, 2);
    }

    #[test]
    fn invalid_time_range() {
        let ingester = LogIngester::new();
        let exec = LogQueryExecutor::new(&ingester);
        let q = LogQuery::new(ts(100), ts(0));
        assert!(exec.execute(&q).is_err());
    }

    #[test]
    fn columnar_block_skipping_time_minmax_bloom_and_projection() {
        let dir = TempDir::new().unwrap();
        let cfg = LogStoreConfig {
            block_size_rows: 50,
            memtable_flush_rows: 1000,
            ..Default::default()
        };
        let store = ColumnarLogStore::open(dir.path(), "prod-logs", cfg).unwrap();

        // 10 blocks of 50 rows each = 500 rows across one hour.
        // Only block 7 (rows 350..400) has service == "payments-rare" and latency_ms >= 900.
        let mut records = Vec::with_capacity(500);
        for i in 0..500i64 {
            let block = i / 50;
            let mut fields = HashMap::new();
            let service = if block == 7 && i % 10 == 0 {
                "payments-rare"
            } else {
                "edge-gateway"
            };
            let latency = if block == 7 {
                900.0 + (i % 50) as f64
            } else {
                10.0 + (i % 50) as f64
            };
            fields.insert("service".into(), Value::String(service.into()));
            fields.insert("host".into(), Value::String(format!("node-{}", i % 8)));
            fields.insert("region".into(), Value::String("us-east-1".into()));
            fields.insert("latency_ms".into(), Value::from(latency));
            fields.insert("status_code".into(), Value::from(200i64));
            records.push(LogRecord {
                timestamp: ts(i * 5),
                level: Some(if block == 7 { "ERROR" } else { "INFO" }.into()),
                message: Some(format!("handled request {i} on {service}")),
                fields,
            });
        }
        store.ingest_batch(records).unwrap();
        store.flush_all().unwrap();

        // 1. Time-range pruning: narrow window hitting only block 2
        let q_time = LogQuery::new(ts(105 * 5), ts(120 * 5));
        let res_time = store.query(&q_time).unwrap();
        assert_eq!(res_time.total, 16);
        assert!(res_time.stats.blocks_skipped_time >= 8);
        assert_eq!(res_time.stats.blocks_scanned, 1);

        // 2. Bloom filter pruning: exact string lookup for "payments-rare"
        let q_bloom = LogQuery::new(ts(0), ts(3000))
            .with_filter(Filter::FieldEquals {
                field: "service".into(),
                value: Value::String("payments-rare".into()),
            })
            .with_fields(vec!["service".into(), "latency_ms".into()]);
        let res_bloom = store.query(&q_bloom).unwrap();
        assert_eq!(res_bloom.total, 5);
        assert!(
            res_bloom.stats.blocks_skipped_bloom >= 8,
            "expected Bloom filter to skip >=8 blocks, got {:?}",
            res_bloom.stats
        );
        assert_eq!(res_bloom.stats.blocks_scanned, 1);
        // Projection pushdown: only timestamp + service + latency_ms decoded (out of 9 columns!)
        assert_eq!(res_bloom.stats.columns_decoded, 3);
        assert!(res_bloom.stats.columns_skipped_projection >= 5);
        for rec in &res_bloom.records {
            assert!(rec.level.is_none(), "level was not projected");
            assert!(rec.message.is_none(), "message was not projected");
            assert!(rec.fields.contains_key("service"));
            assert!(rec.fields.contains_key("latency_ms"));
            assert!(!rec.fields.contains_key("region"));
        }

        // 3. Min/max numeric pruning: latency_ms >= 920
        let q_range = LogQuery::new(ts(0), ts(3000))
            .with_filter(Filter::FieldRange {
                field: "latency_ms".into(),
                min: Some(920.0),
                max: None,
            })
            .with_aggregation(Aggregation::Avg {
                field: "latency_ms".into(),
            });
        let res_range = store.query(&q_range).unwrap();
        assert_eq!(res_range.total, 30);
        assert!(
            res_range.stats.blocks_skipped_minmax >= 9,
            "expected numeric min/max to skip 9 blocks, got {:?}",
            res_range.stats
        );
        assert!((res_range.aggregations["result"].value.unwrap() - 934.5).abs() < 1e-6);
    }

    #[test]
    fn concurrent_queries_during_compaction_and_retention() {
        let dir = TempDir::new().unwrap();
        let cfg = LogStoreConfig {
            block_size_rows: 32,
            memtable_flush_rows: 10_000,
            retention_policy: crate::retention::RetentionPolicy::retain_days(30),
            ..Default::default()
        };
        let store = Arc::new(ColumnarLogStore::open(dir.path(), "concurrent", cfg).unwrap());

        let base_old = 1_700_000_000i64;
        let base_new = base_old + 55 * 86_400;
        let now = chrono::DateTime::from_timestamp(base_old + 60 * 86_400, 0).unwrap();

        // Write 4 small segments in the recent partition + 1 old segment
        for seg in 0..4 {
            let recs: Vec<LogRecord> = (0..50)
                .map(|i| LogRecord {
                    timestamp: (base_new + seg * 100 + i) * 1_000_000_000,
                    level: Some("INFO".into()),
                    message: Some(format!("seg {seg} row {i}")),
                    fields: HashMap::new(),
                })
                .collect();
            store.ingest_batch(recs).unwrap();
            store.flush_all().unwrap();
        }
        store
            .ingest(LogRecord {
                timestamp: base_old * 1_000_000_000,
                level: Some("WARN".into()),
                message: Some("expired".into()),
                fields: HashMap::new(),
            })
            .unwrap();
        store.flush_all().unwrap();

        // Run concurrent readers via rayon::scope while compacting & enforcing retention
        let recent_from = (base_new - 10) * 1_000_000_000;
        let recent_to = (base_new + 10_000) * 1_000_000_000;

        rayon::scope(|s| {
            for _ in 0..4 {
                let st = Arc::clone(&store);
                s.spawn(move |_| {
                    for _ in 0..20 {
                        let q = LogQuery::new(recent_from, recent_to)
                            .with_aggregation(Aggregation::Count);
                        let res = st.query(&q).unwrap();
                        assert_eq!(res.total, 200);
                    }
                });
            }
            let st_maint = Arc::clone(&store);
            s.spawn(move |_| {
                let _ = st_maint.compact_all(2).unwrap();
                let _ = st_maint.enforce_retention_at(now).unwrap();
            });
        });

        let final_stats = store.stats();
        assert_eq!(final_stats.partition_count, 1);
        assert_eq!(final_stats.segment_count, 1);
        assert_eq!(final_stats.flushed_rows, 200);
    }
}

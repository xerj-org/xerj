//! # xerj-logs
//!
//! Adaptive columnar time-series & log storage engine for the xerj search engine.
//!
//! Provides:
//! - [`columnar`]  — Column-oriented storage with type-specific encoding, block metadata & Bloom filters
//! - [`segment`]   — Immutable time-partitioned `.xlog` segments, atomic manifest, compaction & retention
//! - [`ingest`]    — Structured log ingestion with template extraction
//! - [`query`]     — Time-range & predicate-pushed columnar query executor with projection pushdown
//! - [`retention`] — Automatic data expiry based on retention policy

pub mod columnar;
pub mod ingest;
pub mod query;
pub mod retention;
pub mod segment;

pub use columnar::{
    BlockMeta, BloomFilter, Column, ColumnBlockMeta, ColumnReader, ColumnStats, ColumnType,
    ColumnValue, ColumnWriter,
};
pub use ingest::{HourBucket, LogIngester, LogRecord};
pub use query::{
    Aggregation, AggregationResult, Bucket, ColumnarQueryExecutor, Filter, LogQuery,
    LogQueryExecutor, QueryResult, QueryStats,
};
pub use retention::{RetentionManager, RetentionPolicy};
pub use segment::{
    ColumnarLogStore, CompactionReport, IngestBatchResult, LogStoreConfig, PartitionBounds,
    PartitionCompactionResult, PartitionGranularity, PartitionManifest, PartitionStats,
    RetentionEnforcementReport, SegmentFooter, SegmentManifestEntry, SegmentReader, StoreManifest,
    StoreSnapshot, StoreStats,
};

pub use xerj_common::Result;

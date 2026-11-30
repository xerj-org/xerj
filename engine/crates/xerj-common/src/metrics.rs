//! Prometheus metrics for the xerj engine.
//!
//! Metrics are registered in a dedicated [`prometheus::Registry`] (not the
//! global default) so that tests can create isolated registries and crates
//! can embed the registry in their own state without racing on global
//! singletons.
//!
//! ## Usage
//!
//! ```no_run
//! use xerj_common::metrics::Metrics;
//!
//! let metrics = Metrics::new().expect("metrics init failed");
//!
//! // Record a document being indexed
//! metrics.docs_indexed.inc();
//! metrics.index_latency.observe(0.003); // 3 ms
//!
//! // Expose via HTTP scrape endpoint:
//! // let body = metrics.gather_text();
//! ```

use prometheus::{
    exponential_buckets, histogram_opts, Histogram, HistogramOpts, HistogramVec, IntCounter,
    IntCounterVec, IntGauge, IntGaugeVec, Opts, Registry,
};

use crate::error::XerjError;

// ═════════════════════════════════════════════════════════════════════════════
// Process-global metrics handle
// ═════════════════════════════════════════════════════════════════════════════

// The registry stays per-instance (see the module docs), but some call sites
// are constructed before the server's `Metrics` exists and without a handle
// to it: the engine's flush/merge pipeline (#804) and the storage layer's
// segment-open path (#819). The server installs the single process-wide
// instance here once at startup; call sites record through `global_metrics()`,
// which is `None` (a no-op) when nothing is installed, so libraries never
// fabricate observations. `xerj_engine::set_engine_metrics` delegates here,
// keeping one install site per process.
static GLOBAL_METRICS: std::sync::OnceLock<std::sync::Arc<Metrics>> = std::sync::OnceLock::new();

/// Install the process-wide metrics handle. Idempotent; the first call wins
/// (later calls are ignored).
pub fn set_global_metrics(metrics: std::sync::Arc<Metrics>) {
    let _ = GLOBAL_METRICS.set(metrics);
}

/// The installed process-wide metrics handle, or `None` if no server has
/// installed one (unit tests, embedded uses).
pub fn global_metrics() -> Option<&'static std::sync::Arc<Metrics>> {
    GLOBAL_METRICS.get()
}

// ═════════════════════════════════════════════════════════════════════════════
// Metrics collection
// ═════════════════════════════════════════════════════════════════════════════

/// All Prometheus metrics for the engine, grouped by type.
///
/// A single `Metrics` instance is created at startup and shared (via `Arc`)
/// across all subsystems.
#[derive(Clone)]
pub struct Metrics {
    /// The Prometheus registry that owns all metrics in this struct.
    pub registry: Registry,

    // ── Counters ─────────────────────────────────────────────────────────────
    /// Total number of documents successfully indexed.
    pub docs_indexed: IntCounter,
    /// Total number of search queries executed.
    pub queries_executed: IntCounter,
    /// Total bytes written to segment files (uncompressed).
    pub bytes_written: IntCounter,
    /// Total on-disk bytes read from segment (.seg) files at open-time
    /// validation (reader-cache misses only).
    pub bytes_read: IntCounter,

    // ── Per-index counters ────────────────────────────────────────────────────
    /// Documents indexed, labelled by index name.
    pub docs_indexed_by_index: IntCounterVec,
    /// Queries executed, labelled by index name.
    pub queries_by_index: IntCounterVec,

    // ── Histograms ────────────────────────────────────────────────────────────
    /// End-to-end query latency in seconds.
    pub query_latency: Histogram,
    /// End-to-end index (ingest) latency in seconds.
    pub index_latency: Histogram,
    /// Time taken to flush an in-memory buffer to a segment in seconds.
    pub flush_duration: Histogram,
    /// Time taken to complete a segment merge in seconds.
    pub merge_duration: Histogram,
    /// WAL write latency in seconds.
    pub wal_write_latency: Histogram,

    // ── Per-operation histograms ──────────────────────────────────────────────
    /// Query latency in seconds, labelled by query type.
    pub query_latency_by_type: HistogramVec,

    // ── Gauges ────────────────────────────────────────────────────────────────
    /// Number of open segments across all indices.
    pub segment_count: IntGauge,
    /// Total number of live (non-deleted) documents across all indices.
    pub doc_count: IntGauge,
    /// Approximate engine memory usage in bytes.
    pub memory_usage: IntGauge,
    /// Number of searches currently in flight.
    pub active_searches: IntGauge,
    /// Size of the WAL on disk in bytes.
    pub wal_size_bytes: IntGauge,

    // ── Query cache (RC4-W4 item 4) ───────────────────────────────────────────
    /// Cumulative internal query-result cache hits across all indices. Exposed
    /// as a gauge because it is reconciled from the engine's own atomic counters
    /// at scrape time (Prometheus `IntCounter` has no set()); the value is
    /// monotonic across a process lifetime, so `hits / (hits + misses)` gives
    /// the cache hit ratio directly.
    pub query_cache_hits: IntGauge,
    /// Cumulative internal query-result cache misses across all indices.
    pub query_cache_misses: IntGauge,

    // ── Rerank stage ──────────────────────────────────────────────────────────
    // Reranking is a search feature the operator pays a third party for, per
    // judged document, on a volume the CALLER chooses. These are the meter.
    /// `rerank` requests by outcome: `applied` (the judge's order was served),
    /// `degraded` (deadline missed, engine order served under a 200),
    /// `refused` (400 / 403 / 503 — nothing was sent to the provider) and
    /// `failed` (502 — the provider was called and the contract broke).
    pub rerank_requests: IntCounterVec,
    /// Documents the provider returned a verdict for. The billing unit.
    pub rerank_documents_judged: IntCounter,
    /// Tokens the provider reported, by `kind` (`input` / `output`). Zero when
    /// the provider omits usage — this is its meter reading, not an estimate.
    pub rerank_provider_tokens: IntCounterVec,

    // ── Cluster (refreshed at scrape time) ────────────────────────────────────
    // Read from the node's own Raft view and shard routing table by the
    // `/v1/metrics` handler. A node with no cluster handle reports 0 for all
    // of them and no `xerj_shard_*` series.
    /// This node's current Raft term.
    pub raft_term: IntGauge,
    /// 1 when this node is the Raft leader, otherwise 0.
    pub raft_is_leader: IntGauge,
    /// Highest Raft log index this node knows is committed on a majority.
    pub raft_commit_index: IntGauge,
    /// Highest Raft log index this node has applied (engine applier included).
    pub raft_applied_index: IntGauge,
    /// `commit_index - applied_index`: committed entries not yet applied here.
    pub raft_apply_lag: IntGauge,
    /// Members of the configured ring, this node included. Configured, not
    /// live: this gauge does not count which peers answer
    /// (`/_cluster/health` probes them).
    pub cluster_members: IntGauge,
    /// Replicas of a shard currently in the in-sync set (primary excluded),
    /// by `index` and `shard`.
    pub shard_in_sync_replicas: IntGaugeVec,
    /// Replicas placed for a shard at index create, less any replica later
    /// promoted to primary (primary excluded), by `index` and `shard`. `placed - in_sync > 0` is an under-replicated
    /// shard.
    pub shard_placed_replicas: IntGaugeVec,
    /// In-sync replicas dropped after a write the primary applied: one did
    /// not acknowledge its copy, or the primary could not build the copy at
    /// all. Counted per replica per write; the replica leaves the in-sync set
    /// only when that shrink commits through Raft.
    pub replication_nacks: IntCounter,
    /// Documents a primary copied onto a lagging replica in backfill passes
    /// that completed and re-published the replica as in sync.
    pub replica_backfill_docs: IntCounter,

    // ── Memory governor (refreshed at scrape time) ────────────────────────────
    /// 1 while a parent breaker is engaged, by `breaker` (`memory`,
    /// `memtable`). While engaged, writes are refused with HTTP 429.
    pub breaker_engaged: IntGaugeVec,
    /// Refusals the memory governor returned as a 429
    /// `circuit_breaking_exception`, by `breaker`. One per refusing call, not
    /// per HTTP request: a bulk that touches N indices while a latch is
    /// engaged can add up to N, and one refused shared segment load adds 1
    /// however many readers get its 429.
    pub breaker_rejections: IntCounterVec,
    /// Resolved process memory limit in bytes (the machine size when the
    /// config sets no cap). 0 when no governor is installed.
    pub memory_limit_bytes: IntGauge,
    /// RSS watermark at which the memory breaker engages, in bytes. 0 when
    /// the check is off or no governor is installed.
    pub memory_watermark_bytes: IntGauge,

    // ── Object storage (COS / S3) ────────────────────────────────────────────
    /// Wire-attempt count of object-store requests, labelled by `backend`,
    /// `op`, `class` (`class_a` / `class_b` / `free`), and `outcome`
    /// (`ok` / `retry` / `error` / `refused`).
    pub object_store_requests: IntCounterVec,
    /// Per-attempt object-store request latency in seconds, labelled by
    /// `backend` and `op`.
    pub object_store_request_duration: HistogramVec,
    /// Actual object-store bytes transferred, labelled by `backend` and
    /// `direction` (`read` / `write`).
    pub object_store_bytes: IntCounterVec,
    /// Multipart upload lifecycle counts, labelled by `backend` and `outcome`
    /// (`completed` / `aborted` / `failed`).
    pub object_store_multipart_uploads: IntCounterVec,
    /// End-to-end CRC64 mismatch count, labelled by `backend` and `direction`
    /// (`read` / `write`). Normally 0.
    pub object_store_crc64_mismatch: IntCounterVec,
    /// Number of times an index writer was fenced due to a catalogue conflict,
    /// labelled by `index`.
    pub object_store_writer_fenced: IntCounterVec,
}

/// One scrape-time sample of this node's Raft view, for
/// [`Metrics::set_cluster`]. Plain numbers so `xerj-common` does not depend
/// on `xerj-cluster`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClusterSample {
    pub term: u64,
    pub is_leader: bool,
    pub commit_index: u64,
    pub applied_index: u64,
    pub members: usize,
}

/// One shard's replica counts, for [`Metrics::set_shard_replication`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShardReplicationSample {
    pub index: String,
    pub shard: u32,
    pub placed_replicas: usize,
    pub in_sync_replicas: usize,
}

impl Metrics {
    /// Create a new `Metrics` instance with its own isolated registry.
    pub fn new() -> Result<Self, XerjError> {
        let registry = Registry::new();
        Self::with_registry(registry)
    }

    /// Create `Metrics` registered against the provided registry.
    ///
    /// Use this when you need to merge xerj metrics into an existing
    /// Prometheus registry (e.g., alongside application-level metrics).
    pub fn with_registry(registry: Registry) -> Result<Self, XerjError> {
        // ── Counters ──────────────────────────────────────────────────────────
        let docs_indexed = IntCounter::with_opts(Opts::new(
            "xerj_docs_indexed_total",
            "Total number of documents successfully indexed",
        ))
        .map_err(|e| XerjError::internal(format!("metrics: {e}")))?;

        let queries_executed = IntCounter::with_opts(Opts::new(
            "xerj_queries_executed_total",
            "Total number of search queries executed",
        ))
        .map_err(|e| XerjError::internal(format!("metrics: {e}")))?;

        let bytes_written = IntCounter::with_opts(Opts::new(
            "xerj_bytes_written_total",
            "Total on-disk bytes written to segment (.seg) files by flush and merge",
        ))
        .map_err(|e| XerjError::internal(format!("metrics: {e}")))?;

        let bytes_read = IntCounter::with_opts(Opts::new(
            "xerj_bytes_read_total",
            "Total on-disk bytes read from segment (.seg) files at open-time validation (reader-cache misses only)",
        ))
        .map_err(|e| XerjError::internal(format!("metrics: {e}")))?;

        let docs_indexed_by_index = IntCounterVec::new(
            Opts::new(
                "xerj_docs_indexed_by_index_total",
                "Documents indexed, labelled by index name",
            ),
            &["index"],
        )
        .map_err(|e| XerjError::internal(format!("metrics: {e}")))?;

        let queries_by_index = IntCounterVec::new(
            Opts::new(
                "xerj_queries_by_index_total",
                "Queries executed, labelled by index name",
            ),
            &["index"],
        )
        .map_err(|e| XerjError::internal(format!("metrics: {e}")))?;

        // ── Histograms ────────────────────────────────────────────────────────
        // Latency buckets: 500µs → 30s (15 buckets)
        let latency_buckets =
            exponential_buckets(0.0005, 2.0, 15).expect("latency bucket config is valid");

        let query_latency = Histogram::with_opts(
            HistogramOpts::new("xerj_query_latency_seconds", "End-to-end query latency")
                .buckets(latency_buckets.clone()),
        )
        .map_err(|e| XerjError::internal(format!("metrics: {e}")))?;

        let index_latency = Histogram::with_opts(
            HistogramOpts::new(
                "xerj_index_latency_seconds",
                "End-to-end document indexing latency",
            )
            .buckets(latency_buckets.clone()),
        )
        .map_err(|e| XerjError::internal(format!("metrics: {e}")))?;

        // Flush/merge duration buckets: 10ms → ~5min
        let duration_buckets =
            exponential_buckets(0.01, 2.0, 15).expect("duration bucket config is valid");

        let flush_duration = Histogram::with_opts(
            HistogramOpts::new(
                "xerj_flush_duration_seconds",
                "Time to flush an in-memory buffer to a segment",
            )
            .buckets(duration_buckets.clone()),
        )
        .map_err(|e| XerjError::internal(format!("metrics: {e}")))?;

        let merge_duration = Histogram::with_opts(
            HistogramOpts::new(
                "xerj_merge_duration_seconds",
                "Time to complete a segment merge operation",
            )
            .buckets(duration_buckets),
        )
        .map_err(|e| XerjError::internal(format!("metrics: {e}")))?;

        let wal_write_latency = Histogram::with_opts(
            HistogramOpts::new("xerj_wal_write_latency_seconds", "WAL write latency")
                .buckets(latency_buckets),
        )
        .map_err(|e| XerjError::internal(format!("metrics: {e}")))?;

        let query_latency_by_type = HistogramVec::new(
            histogram_opts!(
                "xerj_query_latency_by_type_seconds",
                "Query latency, labelled by query type",
                exponential_buckets(0.0005, 2.0, 15).expect("valid")
            ),
            &["query_type"],
        )
        .map_err(|e| XerjError::internal(format!("metrics: {e}")))?;

        // ── Gauges ────────────────────────────────────────────────────────────
        let segment_count = IntGauge::with_opts(Opts::new(
            "xerj_segment_count",
            "Number of open segments across all indices",
        ))
        .map_err(|e| XerjError::internal(format!("metrics: {e}")))?;

        let doc_count = IntGauge::with_opts(Opts::new(
            "xerj_doc_count",
            "Total live documents across all indices",
        ))
        .map_err(|e| XerjError::internal(format!("metrics: {e}")))?;

        let memory_usage = IntGauge::with_opts(Opts::new(
            "xerj_memory_usage_bytes",
            "Approximate engine memory usage in bytes",
        ))
        .map_err(|e| XerjError::internal(format!("metrics: {e}")))?;

        let active_searches = IntGauge::with_opts(Opts::new(
            "xerj_active_searches",
            "Number of searches currently in flight",
        ))
        .map_err(|e| XerjError::internal(format!("metrics: {e}")))?;

        let wal_size_bytes = IntGauge::with_opts(Opts::new(
            "xerj_wal_size_bytes",
            "Current WAL size on disk in bytes",
        ))
        .map_err(|e| XerjError::internal(format!("metrics: {e}")))?;

        let query_cache_hits = IntGauge::with_opts(Opts::new(
            "xerj_query_cache_hits",
            "Cumulative internal query-result cache hits across all indices",
        ))
        .map_err(|e| XerjError::internal(format!("metrics: {e}")))?;

        let query_cache_misses = IntGauge::with_opts(Opts::new(
            "xerj_query_cache_misses",
            "Cumulative internal query-result cache misses across all indices",
        ))
        .map_err(|e| XerjError::internal(format!("metrics: {e}")))?;

        let rerank_requests = IntCounterVec::new(
            Opts::new(
                "xerj_rerank_requests_total",
                "Searches that carried a `rerank` block, by outcome \
                 (applied, degraded, refused, failed)",
            ),
            &["outcome"],
        )
        .map_err(|e| XerjError::internal(format!("metrics: {e}")))?;

        let rerank_documents_judged = IntCounter::with_opts(Opts::new(
            "xerj_rerank_documents_judged_total",
            "Documents the rerank provider returned a verdict for",
        ))
        .map_err(|e| XerjError::internal(format!("metrics: {e}")))?;

        let rerank_provider_tokens = IntCounterVec::new(
            Opts::new(
                "xerj_rerank_provider_tokens_total",
                "Tokens the rerank provider reported, by kind (input, output)",
            ),
            &["kind"],
        )
        .map_err(|e| XerjError::internal(format!("metrics: {e}")))?;

        // ── Cluster / governor (scrape-time) ──────────────────────────────────
        let gauge = |name: &str, help: &str| {
            IntGauge::with_opts(Opts::new(name, help))
                .map_err(|e| XerjError::internal(format!("metrics: {e}")))
        };
        let raft_term = gauge("xerj_raft_term", "This node's current Raft term")?;
        let raft_is_leader = gauge(
            "xerj_raft_is_leader",
            "1 when this node is the Raft leader, otherwise 0",
        )?;
        let raft_commit_index = gauge(
            "xerj_raft_commit_index",
            "Highest Raft log index this node knows is committed",
        )?;
        let raft_applied_index = gauge(
            "xerj_raft_applied_index",
            "Highest Raft log index this node has applied",
        )?;
        let raft_apply_lag = gauge(
            "xerj_raft_apply_lag",
            "Committed Raft entries this node has not applied yet (commit_index - applied_index)",
        )?;
        let cluster_members = gauge(
            "xerj_cluster_members",
            "Members of the configured cluster ring, this node included (configured, not live); 0 on a single node",
        )?;
        let shard_in_sync_replicas = IntGaugeVec::new(
            Opts::new(
                "xerj_shard_in_sync_replicas",
                "Replicas of a shard in the in-sync set, primary excluded",
            ),
            &["index", "shard"],
        )
        .map_err(|e| XerjError::internal(format!("metrics: {e}")))?;
        let shard_placed_replicas = IntGaugeVec::new(
            Opts::new(
                "xerj_shard_placed_replicas",
                "Replicas placed for a shard at index create, less any promoted to primary; primary excluded",
            ),
            &["index", "shard"],
        )
        .map_err(|e| XerjError::internal(format!("metrics: {e}")))?;
        let replication_nacks = IntCounter::with_opts(Opts::new(
            "xerj_replication_nacks_total",
            "In-sync replicas that did not receive and acknowledge a write the primary applied, per replica per write",
        ))
        .map_err(|e| XerjError::internal(format!("metrics: {e}")))?;
        let replica_backfill_docs = IntCounter::with_opts(Opts::new(
            "xerj_replica_backfill_docs_total",
            "Documents copied from a primary onto a lagging replica by completed backfill passes",
        ))
        .map_err(|e| XerjError::internal(format!("metrics: {e}")))?;
        let breaker_engaged = IntGaugeVec::new(
            Opts::new(
                "xerj_breaker_engaged",
                "1 while a parent memory breaker is engaged and writes are refused with 429",
            ),
            &["breaker"],
        )
        .map_err(|e| XerjError::internal(format!("metrics: {e}")))?;
        let breaker_rejections = IntCounterVec::new(
            Opts::new(
                "xerj_breaker_rejections_total",
                "Memory-governor refusals returned as a 429 circuit_breaking_exception (one per refusing call, not per HTTP request)",
            ),
            &["breaker"],
        )
        .map_err(|e| XerjError::internal(format!("metrics: {e}")))?;
        let memory_limit_bytes = gauge(
            "xerj_memory_limit_bytes",
            "Resolved process memory limit in bytes (machine size when uncapped)",
        )?;
        let memory_watermark_bytes = gauge(
            "xerj_memory_watermark_bytes",
            "RSS watermark at which the memory breaker engages, in bytes (0 = off)",
        )?;

        let object_store_requests = IntCounterVec::new(
            Opts::new(
                "xerj_object_store_requests_total",
                "Object-store wire attempts by backend, operation, billing class, and outcome",
            ),
            &["backend", "op", "class", "outcome"],
        )
        .map_err(|e| XerjError::internal(format!("metrics: {e}")))?;

        let object_store_request_duration = HistogramVec::new(
            histogram_opts!(
                "xerj_object_store_request_duration_seconds",
                "Single object-store request attempt latency in seconds",
                exponential_buckets(0.002, 2.0, 15).expect("valid")
            ),
            &["backend", "op"],
        )
        .map_err(|e| XerjError::internal(format!("metrics: {e}")))?;

        let object_store_bytes = IntCounterVec::new(
            Opts::new(
                "xerj_object_store_bytes_total",
                "Bytes transferred to/from object storage by backend and direction",
            ),
            &["backend", "direction"],
        )
        .map_err(|e| XerjError::internal(format!("metrics: {e}")))?;

        let object_store_multipart_uploads = IntCounterVec::new(
            Opts::new(
                "xerj_object_store_multipart_uploads_total",
                "Object-store multipart upload outcomes (completed, aborted, failed)",
            ),
            &["backend", "outcome"],
        )
        .map_err(|e| XerjError::internal(format!("metrics: {e}")))?;

        let object_store_crc64_mismatch = IntCounterVec::new(
            Opts::new(
                "xerj_object_store_crc64_mismatch_total",
                "Object-store end-to-end CRC64 checksum mismatches by backend and direction",
            ),
            &["backend", "direction"],
        )
        .map_err(|e| XerjError::internal(format!("metrics: {e}")))?;

        let object_store_writer_fenced = IntCounterVec::new(
            Opts::new(
                "xerj_object_store_writer_fenced_total",
                "Object-store single-writer fencing events by index",
            ),
            &["index"],
        )
        .map_err(|e| XerjError::internal(format!("metrics: {e}")))?;

        // ── Register everything ───────────────────────────────────────────────
        macro_rules! reg {
            ($metric:expr) => {
                registry
                    .register(Box::new($metric.clone()))
                    .map_err(|e| XerjError::internal(format!("metrics register: {e}")))?;
            };
        }

        reg!(docs_indexed);
        reg!(queries_executed);
        reg!(bytes_written);
        reg!(bytes_read);
        reg!(docs_indexed_by_index);
        reg!(queries_by_index);
        reg!(query_latency);
        reg!(index_latency);
        reg!(flush_duration);
        reg!(merge_duration);
        reg!(wal_write_latency);
        reg!(query_latency_by_type);
        reg!(segment_count);
        reg!(doc_count);
        reg!(memory_usage);
        reg!(active_searches);
        reg!(wal_size_bytes);
        reg!(query_cache_hits);
        reg!(query_cache_misses);
        reg!(rerank_requests);
        reg!(rerank_documents_judged);
        reg!(rerank_provider_tokens);
        reg!(raft_term);
        reg!(raft_is_leader);
        reg!(raft_commit_index);
        reg!(raft_applied_index);
        reg!(raft_apply_lag);
        reg!(cluster_members);
        reg!(shard_in_sync_replicas);
        reg!(shard_placed_replicas);
        reg!(replication_nacks);
        reg!(replica_backfill_docs);
        reg!(breaker_engaged);
        reg!(breaker_rejections);
        reg!(memory_limit_bytes);
        reg!(memory_watermark_bytes);
        reg!(object_store_requests);
        reg!(object_store_request_duration);
        reg!(object_store_bytes);
        reg!(object_store_multipart_uploads);
        reg!(object_store_crc64_mismatch);
        reg!(object_store_writer_fenced);

        Ok(Self {
            registry,
            docs_indexed,
            queries_executed,
            bytes_written,
            bytes_read,
            docs_indexed_by_index,
            queries_by_index,
            query_latency,
            index_latency,
            flush_duration,
            merge_duration,
            wal_write_latency,
            query_latency_by_type,
            segment_count,
            doc_count,
            memory_usage,
            active_searches,
            wal_size_bytes,
            query_cache_hits,
            query_cache_misses,
            rerank_requests,
            rerank_documents_judged,
            rerank_provider_tokens,
            raft_term,
            raft_is_leader,
            raft_commit_index,
            raft_applied_index,
            raft_apply_lag,
            cluster_members,
            shard_in_sync_replicas,
            shard_placed_replicas,
            replication_nacks,
            replica_backfill_docs,
            breaker_engaged,
            breaker_rejections,
            memory_limit_bytes,
            memory_watermark_bytes,
            object_store_requests,
            object_store_request_duration,
            object_store_bytes,
            object_store_multipart_uploads,
            object_store_crc64_mismatch,
            object_store_writer_fenced,
        })
    }

    /// Set the Raft gauges from one sample of this node's view. `None` (no
    /// cluster handle: a single node) zeroes them.
    pub fn set_cluster(&self, sample: Option<ClusterSample>) {
        let s = sample.unwrap_or_default();
        self.raft_term.set(clamp_i64(s.term));
        self.raft_is_leader.set(i64::from(s.is_leader));
        self.raft_commit_index.set(clamp_i64(s.commit_index));
        self.raft_applied_index.set(clamp_i64(s.applied_index));
        self.raft_apply_lag
            .set(clamp_i64(s.commit_index.saturating_sub(s.applied_index)));
        self.cluster_members.set(clamp_i64(s.members as u64));
    }

    /// Replace every `xerj_shard_*` series with `rows`. Series of shards that
    /// are no longer planned (a deleted index) disappear. The caller
    /// serializes scrapes, so a concurrent scrape never sees the reset
    /// half-way.
    pub fn set_shard_replication(&self, rows: &[ShardReplicationSample]) {
        self.shard_in_sync_replicas.reset();
        self.shard_placed_replicas.reset();
        for row in rows {
            let shard = row.shard.to_string();
            let labels = [row.index.as_str(), shard.as_str()];
            self.shard_in_sync_replicas
                .with_label_values(&labels)
                .set(clamp_i64(row.in_sync_replicas as u64));
            self.shard_placed_replicas
                .with_label_values(&labels)
                .set(clamp_i64(row.placed_replicas as u64));
        }
    }

    /// Set the governor gauges. `engaged` is `(breaker, engaged)`.
    pub fn set_memory_governor(
        &self,
        limit_bytes: u64,
        watermark_bytes: u64,
        engaged: &[(&str, bool)],
    ) {
        self.memory_limit_bytes.set(clamp_i64(limit_bytes));
        self.memory_watermark_bytes.set(clamp_i64(watermark_bytes));
        for (breaker, on) in engaged {
            self.breaker_engaged
                .with_label_values(&[breaker])
                .set(i64::from(*on));
        }
    }

    /// Raise `xerj_breaker_rejections_total{breaker}` to `total`, the
    /// governor's own cumulative count. The counter never goes down: a
    /// smaller `total` (a different governor in a test process) is ignored.
    /// The caller serializes scrapes, so two scrapes never add the same delta.
    pub fn sync_breaker_rejections(&self, breaker: &str, total: u64) {
        let counter = self.breaker_rejections.with_label_values(&[breaker]);
        let seen = counter.get();
        if total > seen {
            counter.inc_by(total - seen);
        }
    }

    /// Reconcile the query-cache gauges from the engine's cumulative counters.
    /// Called by the `/v1/metrics` handler at scrape time.
    pub fn set_query_cache(&self, hits: u64, misses: u64) {
        self.query_cache_hits.set(hits as i64);
        self.query_cache_misses.set(misses as i64);
    }

    // ── Scrape helpers ────────────────────────────────────────────────────────

    /// Gather all metrics from the registry as a `MetricFamily` vector.
    pub fn gather(&self) -> Vec<prometheus::proto::MetricFamily> {
        self.registry.gather()
    }

    /// Encode all metrics to the Prometheus text exposition format.
    ///
    /// The returned string can be served directly from `/metrics`.
    pub fn gather_text(&self) -> Result<String, XerjError> {
        use prometheus::Encoder;
        let encoder = prometheus::TextEncoder::new();
        let mut buf = Vec::new();
        encoder
            .encode(&self.gather(), &mut buf)
            .map_err(|e| XerjError::internal(format!("metrics encode: {e}")))?;
        String::from_utf8(buf).map_err(|e| XerjError::internal(format!("metrics utf8: {e}")))
    }

    // ── Ergonomic recording helpers ───────────────────────────────────────────

    /// Record a successful document indexing operation.
    ///
    /// Increments both the global counter and the per-index counter.
    pub fn record_doc_indexed(&self, index: &str) {
        self.docs_indexed.inc();
        self.docs_indexed_by_index.with_label_values(&[index]).inc();
    }

    /// Record `n` documents successfully indexed into `index` in a single
    /// batch. Increments the global and per-index counters with one atomic
    /// `inc_by` each — cheaper on the hot bulk path than calling
    /// [`Self::record_doc_indexed`] per document (which contends the global
    /// counter once per doc). A no-op when `n == 0`.
    pub fn record_docs_indexed(&self, index: &str, n: u64) {
        if n == 0 {
            return;
        }
        self.docs_indexed.inc_by(n);
        self.docs_indexed_by_index
            .with_label_values(&[index])
            .inc_by(n);
    }

    /// Record `n` on-disk bytes written to a segment (.seg) file — called
    /// once per segment finalized by flush or merge with the sealed segment's
    /// `size_bytes`. A no-op when `n == 0`. (#804: the counter was registered
    /// but never incremented, so it read a flat zero regardless of write
    /// volume.)
    pub fn record_bytes_written(&self, n: u64) {
        if n == 0 {
            return;
        }
        self.bytes_written.inc_by(n);
    }

    /// Record `n` on-disk bytes read from a segment (.seg) file, called once
    /// per validated `SegmentReader` open with the opened file's length (the
    /// open path reads and CRC-checks the whole file; the reader-cache hit
    /// path reuses the mmap and reads nothing). A no-op when `n == 0`.
    /// (#819: the counter was registered but never incremented, so it read a
    /// flat zero regardless of read volume.)
    pub fn record_bytes_read(&self, n: u64) {
        if n != 0 {
            self.bytes_read.inc_by(n);
        }
    }

    /// Drop the per-index label series for `index` (RC4-W4 item 5).
    ///
    /// Called when an index is deleted so its `queries_by_index` /
    /// `docs_indexed_by_index` label series don't linger for the lifetime of
    /// the process (unbounded metric cardinality). Removing a label that was
    /// never created is a harmless no-op — the error is ignored.
    pub fn prune_index_labels(&self, index: &str) {
        let _ = self.queries_by_index.remove_label_values(&[index]);
        let _ = self.docs_indexed_by_index.remove_label_values(&[index]);
    }

    /// Record a completed query.
    ///
    /// Increments counters and records latency histograms.
    pub fn record_query(&self, index: &str, query_type: &str, latency_secs: f64) {
        self.queries_executed.inc();
        self.queries_by_index.with_label_values(&[index]).inc();
        self.query_latency.observe(latency_secs);
        self.query_latency_by_type
            .with_label_values(&[query_type])
            .observe(latency_secs);
    }

    /// Record the index-agnostic side of a completed query: the global counter
    /// and both the overall and by-type latency histograms — but NOT
    /// `queries_by_index`. Use this when the caller increments
    /// `queries_by_index` itself, once per *resolved* concrete index (a
    /// multi-index or wildcard search touches several), which is more accurate
    /// than attributing the whole request to a single raw label.
    pub fn record_query_global(&self, query_type: &str, latency_secs: f64) {
        self.queries_executed.inc();
        self.query_latency.observe(latency_secs);
        self.query_latency_by_type
            .with_label_values(&[query_type])
            .observe(latency_secs);
    }

    /// Guard type that decrements `active_searches` when dropped.
    ///
    /// ```no_run
    /// # use xerj_common::metrics::Metrics;
    /// # let metrics = Metrics::new().unwrap();
    /// let _guard = metrics.active_search_guard();
    /// // active_searches is now incremented; decremented when `_guard` is dropped.
    /// ```
    pub fn active_search_guard(&self) -> ActiveSearchGuard {
        self.active_searches.inc();
        ActiveSearchGuard {
            gauge: self.active_searches.clone(),
        }
    }

    // ── Type-erased observe helpers ───────────────────────────────────────────
    //
    // These let crates that do NOT depend on the `prometheus` crate (e.g.
    // `xerj-engine`) record into the duration histograms at their real call
    // sites without ever naming a `prometheus` type. `secs` is the observed
    // duration in seconds (Prometheus convention).

    /// Observe one completed memtable→segment flush, in seconds.
    pub fn observe_flush(&self, secs: f64) {
        self.flush_duration.observe(secs);
    }

    /// Observe one completed segment merge, in seconds.
    pub fn observe_merge(&self, secs: f64) {
        self.merge_duration.observe(secs);
    }

    /// Observe one WAL append (durability write) latency, in seconds.
    pub fn observe_wal_write(&self, secs: f64) {
        self.wal_write_latency.observe(secs);
    }

    /// Observe one end-to-end indexing (ingest) operation latency, in seconds.
    pub fn observe_index(&self, secs: f64) {
        self.index_latency.observe(secs);
    }

    // ── Object-storage recording helpers ──────────────────────────────────────

    /// Record one object-store wire attempt and its latency.
    pub fn record_object_store_request(
        &self,
        backend: &str,
        op: &str,
        class: &str,
        outcome: &str,
        duration_secs: Option<f64>,
    ) {
        self.object_store_requests
            .with_label_values(&[backend, op, class, outcome])
            .inc();
        if let Some(secs) = duration_secs {
            self.object_store_request_duration
                .with_label_values(&[backend, op])
                .observe(secs);
        }
    }

    /// Record bytes transferred to or from an object-store backend.
    pub fn record_object_store_bytes(&self, backend: &str, direction: &str, bytes: u64) {
        if bytes != 0 {
            self.object_store_bytes
                .with_label_values(&[backend, direction])
                .inc_by(bytes);
        }
    }

    /// Record a multipart upload outcome (`completed` / `aborted` / `failed`).
    pub fn record_object_store_multipart(&self, backend: &str, outcome: &str) {
        self.object_store_multipart_uploads
            .with_label_values(&[backend, outcome])
            .inc();
    }

    /// Record an end-to-end CRC64 mismatch on object-store `read` or `write`.
    pub fn record_object_store_crc64_mismatch(&self, backend: &str, direction: &str) {
        self.object_store_crc64_mismatch
            .with_label_values(&[backend, direction])
            .inc();
    }

    /// Record a single-writer fencing event for `index`.
    pub fn record_object_store_writer_fenced(&self, index: &str) {
        self.object_store_writer_fenced
            .with_label_values(&[index])
            .inc();
    }
}

fn clamp_i64(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

/// RAII guard for the `active_searches` gauge.
pub struct ActiveSearchGuard {
    gauge: IntGauge,
}

impl Drop for ActiveSearchGuard {
    fn drop(&mut self) {
        self.gauge.dec();
    }
}

// ═════════════════════════════════════════════════════════════════════════════
// Tests
// ═════════════════════════════════════════════════════════════════════════════

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metrics_init_succeeds() {
        Metrics::new().expect("metrics should initialise without error");
    }

    #[test]
    fn counter_increments() {
        let m = Metrics::new().unwrap();
        assert_eq!(m.docs_indexed.get(), 0);
        m.record_doc_indexed("test-index");
        assert_eq!(m.docs_indexed.get(), 1);
        assert_eq!(
            m.docs_indexed_by_index
                .with_label_values(&["test-index"])
                .get(),
            1
        );
    }

    #[test]
    fn active_search_guard_decrements_on_drop() {
        let m = Metrics::new().unwrap();
        assert_eq!(m.active_searches.get(), 0);
        {
            let _g = m.active_search_guard();
            assert_eq!(m.active_searches.get(), 1);
        }
        assert_eq!(m.active_searches.get(), 0);
    }

    #[test]
    fn gather_text_is_valid_utf8() {
        let m = Metrics::new().unwrap();
        m.docs_indexed.inc();
        let text = m.gather_text().unwrap();
        assert!(text.contains("xerj_docs_indexed_total"));
    }

    /// `/metrics` must emit the Prometheus text exposition format exactly:
    /// a `# HELP` line, a `# TYPE` line, then the sample.
    ///
    /// This pins the wire contract independently of which `proto` backend the
    /// `prometheus` crate was compiled with. We build with
    /// `default-features = false`, which drops the optional `protobuf` feature
    /// (and with it protobuf 2.x, GHSA-2gh3-rmm4-6rq5); `proto::MetricFamily`
    /// is then prometheus's pure-Rust `plain_model` rather than generated
    /// protobuf code. The text output is required to be byte-identical either
    /// way, and a scrape breaking silently is exactly the regression that
    /// feature flip could cause.
    #[test]
    fn gather_text_emits_prometheus_exposition_format() {
        let m = Metrics::new().unwrap();
        m.docs_indexed.inc_by(3);
        let text = m.gather_text().unwrap();

        assert!(
            text.contains(
                "# HELP xerj_docs_indexed_total Total number of documents successfully indexed"
            ),
            "missing/incorrect HELP line:\n{text}"
        );
        assert!(
            text.contains("# TYPE xerj_docs_indexed_total counter"),
            "missing/incorrect TYPE line:\n{text}"
        );
        assert!(
            text.lines().any(|l| l == "xerj_docs_indexed_total 3"),
            "missing unlabelled sample line:\n{text}"
        );
    }

    /// Labelled series must survive the same encoder path — label rendering is
    /// the other place a `proto` backend swap could diverge.
    #[test]
    fn gather_text_renders_labelled_series() {
        let m = Metrics::new().unwrap();
        m.record_docs_indexed("my-index", 2);
        let text = m.gather_text().unwrap();

        assert!(
            text.contains("# TYPE xerj_docs_indexed_by_index_total counter"),
            "missing TYPE line for labelled counter:\n{text}"
        );
        assert!(
            text.lines()
                .any(|l| l == "xerj_docs_indexed_by_index_total{index=\"my-index\"} 2"),
            "missing/incorrect labelled sample line:\n{text}"
        );
    }

    /// The SLA series an operator alerts on render under their documented
    /// names once a scrape has set them.
    #[test]
    fn sla_series_render_under_their_names() {
        let m = Metrics::new().unwrap();
        m.set_cluster(Some(ClusterSample {
            term: 7,
            is_leader: true,
            commit_index: 42,
            applied_index: 40,
            members: 3,
        }));
        m.set_shard_replication(&[ShardReplicationSample {
            index: "orders".into(),
            shard: 1,
            placed_replicas: 2,
            in_sync_replicas: 1,
        }]);
        m.replication_nacks.inc();
        m.replica_backfill_docs.inc_by(5);
        m.set_memory_governor(1 << 30, 900 << 20, &[("memory", true), ("memtable", false)]);
        m.sync_breaker_rejections("memory", 3);
        let text = m.gather_text().unwrap();
        for line in [
            "xerj_raft_term 7",
            "xerj_raft_is_leader 1",
            "xerj_raft_commit_index 42",
            "xerj_raft_applied_index 40",
            "xerj_raft_apply_lag 2",
            "xerj_cluster_members 3",
            "xerj_shard_in_sync_replicas{index=\"orders\",shard=\"1\"} 1",
            "xerj_shard_placed_replicas{index=\"orders\",shard=\"1\"} 2",
            "xerj_replication_nacks_total 1",
            "xerj_replica_backfill_docs_total 5",
            "xerj_breaker_engaged{breaker=\"memory\"} 1",
            "xerj_breaker_engaged{breaker=\"memtable\"} 0",
            "xerj_breaker_rejections_total{breaker=\"memory\"} 3",
            "xerj_memory_limit_bytes 1073741824",
            "xerj_memory_watermark_bytes 943718400",
        ] {
            assert!(text.lines().any(|l| l == line), "missing `{line}`:\n{text}");
        }
        assert!(text.contains("# TYPE xerj_replication_nacks_total counter"));
        assert!(text.contains("# TYPE xerj_breaker_rejections_total counter"));
    }

    /// A single node (no cluster handle) reports zeros, and a deleted index's
    /// shard series disappear on the next scrape instead of lingering.
    #[test]
    fn cluster_gauges_zero_without_a_handle_and_shard_series_are_replaced() {
        let m = Metrics::new().unwrap();
        m.set_cluster(Some(ClusterSample {
            term: 2,
            is_leader: true,
            commit_index: 5,
            applied_index: 5,
            members: 3,
        }));
        m.set_cluster(None);
        assert_eq!(m.raft_term.get(), 0);
        assert_eq!(m.raft_is_leader.get(), 0);
        assert_eq!(m.cluster_members.get(), 0);

        let row = |index: &str| ShardReplicationSample {
            index: index.into(),
            shard: 0,
            placed_replicas: 1,
            in_sync_replicas: 1,
        };
        m.set_shard_replication(&[row("old"), row("kept")]);
        m.set_shard_replication(&[row("kept")]);
        let text = m.gather_text().unwrap();
        assert!(!text.contains("index=\"old\""), "{text}");
        assert!(text.contains("index=\"kept\""), "{text}");
    }

    /// The rejection counter follows the governor's cumulative count and
    /// never goes backwards.
    #[test]
    fn breaker_rejections_catch_up_and_never_decrease() {
        let m = Metrics::new().unwrap();
        m.sync_breaker_rejections("memtable", 2);
        m.sync_breaker_rejections("memtable", 2);
        m.sync_breaker_rejections("memtable", 5);
        m.sync_breaker_rejections("memtable", 1);
        assert_eq!(
            m.breaker_rejections.with_label_values(&["memtable"]).get(),
            5
        );
    }

    #[test]
    fn isolated_registries_do_not_conflict() {
        // Two Metrics instances must not share state
        let m1 = Metrics::new().unwrap();
        let m2 = Metrics::new().unwrap();
        m1.docs_indexed.inc();
        assert_eq!(m1.docs_indexed.get(), 1);
        assert_eq!(m2.docs_indexed.get(), 0);
    }
}

//! Adaptive columnar time-series & log storage manager wired into [`Engine`].
//!
//! Backed by `<data_dir>/_logs/<index>/<partition_id>/seg-<id>.xlog` + atomic
//! `manifest.json`. Initialized lazily so indices and nodes that never use
//! columnar logs incur zero startup or runtime overhead.

use chrono::{DateTime, Utc};
use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use tracing::{debug, info, warn};
use xerj_common::config::LogsConfig;
use xerj_common::types::IndexName;
use xerj_compress::codec::CompressionLevel;
use xerj_logs::{
    ColumnarLogStore, CompactionReport, LogQuery, LogRecord, LogStoreConfig, PartitionGranularity,
    QueryResult, RetentionEnforcementReport, RetentionPolicy, StoreStats,
};

use crate::{Engine, EngineError, Result};

// ─────────────────────────────────────────────────────────────────────────────
// Settings detection
// ─────────────────────────────────────────────────────────────────────────────

/// Return `true` when an index's settings opt into adaptive columnar time-series
/// storage (`settings.index.mode = "time_series"` or
/// `settings.index.columnar_logs = true`).
pub fn is_columnar_logs_settings(settings: &Value) -> bool {
    let mode = settings
        .pointer("/index/mode")
        .or_else(|| settings.get("index.mode"))
        .or_else(|| settings.get("mode"))
        .and_then(Value::as_str);
    if matches!(mode, Some("time_series")) {
        return true;
    }

    let flag = settings
        .pointer("/index/columnar_logs")
        .or_else(|| settings.get("index.columnar_logs"))
        .or_else(|| settings.get("columnar_logs"));
    match flag {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => s.eq_ignore_ascii_case("true"),
        _ => false,
    }
}

/// Convert a generic JSON log/time-series document into a [`LogRecord`].
///
/// Recognizes `timestamp` or `@timestamp` (Unix nanoseconds, microseconds,
/// milliseconds, seconds, or RFC 3339 string), `level` / `severity`, and
/// `message` / `msg`. All remaining top-level fields are preserved in `fields`.
pub fn json_value_to_log_record(doc: &Value) -> Result<LogRecord> {
    let obj = doc.as_object().ok_or_else(|| {
        EngineError::Common(xerj_common::XerjError::serialization(
            "log record must be a JSON object",
        ))
    })?;

    let timestamp = extract_timestamp_ns(obj.get("timestamp").or_else(|| obj.get("@timestamp")));

    let level = obj
        .get("level")
        .or_else(|| obj.get("severity"))
        .or_else(|| obj.get("log.level"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);

    let message = obj
        .get("message")
        .or_else(|| obj.get("msg"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);

    let mut fields = HashMap::with_capacity(obj.len());
    for (k, v) in obj {
        if matches!(k.as_str(), "timestamp" | "@timestamp" | "level" | "message") {
            continue;
        }
        fields.insert(k.clone(), v.clone());
    }

    Ok(LogRecord {
        timestamp,
        level,
        message,
        fields,
    })
}

fn extract_timestamp_ns(val: Option<&Value>) -> i64 {
    match val {
        Some(Value::Number(n)) => {
            if let Some(raw) = n.as_i64() {
                normalize_epoch_to_ns(raw)
            } else if let Some(f) = n.as_f64() {
                normalize_epoch_to_ns(f as i64)
            } else {
                now_ns()
            }
        }
        Some(Value::String(s)) => {
            if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
                dt.timestamp_nanos_opt().unwrap_or_else(now_ns)
            } else if let Ok(raw) = s.trim().parse::<i64>() {
                normalize_epoch_to_ns(raw)
            } else {
                now_ns()
            }
        }
        _ => now_ns(),
    }
}

fn normalize_epoch_to_ns(raw: i64) -> i64 {
    let abs = raw.unsigned_abs();
    if (1_000_000_000..10_000_000_000).contains(&abs) {
        // Epoch seconds (2001..2286)
        raw.saturating_mul(1_000_000_000)
    } else if (1_000_000_000_000..10_000_000_000_000).contains(&abs) {
        // Epoch milliseconds (2001..2286)
        raw.saturating_mul(1_000_000)
    } else if (1_000_000_000_000_000..10_000_000_000_000_000).contains(&abs) {
        // Epoch microseconds (2001..2286)
        raw.saturating_mul(1_000)
    } else {
        raw
    }
}

fn now_ns() -> i64 {
    Utc::now().timestamp_nanos_opt().unwrap_or(0)
}

/// Convert a [`LogRecord`] back into a JSON document suitable for hybrid
/// full-text indexing inside the engine's inverted index.
pub fn log_record_to_json_doc(record: &LogRecord) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("timestamp".to_owned(), Value::from(record.timestamp));
    if let Some(dt) = DateTime::from_timestamp(
        record.timestamp.div_euclid(1_000_000_000),
        record.timestamp.rem_euclid(1_000_000_000) as u32,
    ) {
        map.insert("@timestamp".to_owned(), Value::String(dt.to_rfc3339()));
    }
    if let Some(level) = &record.level {
        map.insert("level".to_owned(), Value::String(level.clone()));
    }
    if let Some(msg) = &record.message {
        map.insert("message".to_owned(), Value::String(msg.clone()));
    }
    for (k, v) in &record.fields {
        map.entry(k.clone()).or_insert_with(|| v.clone());
    }
    Value::Object(map)
}

// ─────────────────────────────────────────────────────────────────────────────
// LogStoreManager
// ─────────────────────────────────────────────────────────────────────────────

/// Summary returned by [`Engine::ingest_columnar_logs`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ColumnarIngestSummary {
    pub index: String,
    pub ingested: usize,
    pub partitions_touched: usize,
    pub flushed_segments: usize,
    pub hybrid_fts_indexed: usize,
}

/// Lazily initialized manager for per-index [`ColumnarLogStore`] instances
/// under `<data_dir>/_logs/`.
///
/// Construction does not create directories or touch disk; stores are opened
/// on demand when an index opts into columnar time-series mode or receives
/// `/v1/logs/{index}/*` traffic.
pub struct LogStoreManager {
    logs_root: PathBuf,
    default_logs_config: LogsConfig,
    stores: DashMap<String, Arc<ColumnarLogStore>>,
    enabled_indices: DashMap<String, ()>,
}

impl LogStoreManager {
    /// Create a lazy manager rooted at `<data_dir>/_logs/`. Performs zero disk I/O.
    pub fn new(logs_root: PathBuf, default_logs_config: LogsConfig) -> Self {
        Self {
            logs_root,
            default_logs_config,
            stores: DashMap::new(),
            enabled_indices: DashMap::new(),
        }
    }

    pub fn logs_root(&self) -> &PathBuf {
        &self.logs_root
    }

    fn build_store_config(&self, settings: Option<&Value>) -> LogStoreConfig {
        let mut cfg = LogStoreConfig {
            partition_granularity: PartitionGranularity::from_spec(
                &self.default_logs_config.time_partition,
            )
            .unwrap_or_default(),
            retention_policy: if self.default_logs_config.retention_days == 0 {
                RetentionPolicy::retain_forever()
            } else {
                RetentionPolicy::retain_days(self.default_logs_config.retention_days)
            },
            ..Default::default()
        };

        if let Some(s) = settings {
            let retention = s
                .pointer("/index/logs/retention_days")
                .or_else(|| s.get("index.logs.retention_days"))
                .or_else(|| s.pointer("/logs/retention_days"))
                .and_then(Value::as_u64);
            if let Some(days) = retention {
                cfg.retention_policy = if days == 0 {
                    RetentionPolicy::retain_forever()
                } else {
                    RetentionPolicy::retain_days(days as u32)
                };
            }

            let gran = s
                .pointer("/index/logs/time_partition")
                .or_else(|| s.get("index.logs.time_partition"))
                .or_else(|| s.pointer("/logs/time_partition"))
                .and_then(Value::as_str)
                .and_then(PartitionGranularity::from_spec);
            if let Some(g) = gran {
                cfg.partition_granularity = g;
            }

            let block_rows = s
                .pointer("/index/logs/block_size_rows")
                .or_else(|| s.get("index.logs.block_size_rows"))
                .and_then(Value::as_u64);
            if let Some(rows) = block_rows {
                cfg.block_size_rows = (rows as usize).clamp(64, 65_536);
            }

            let comp = s
                .pointer("/index/logs/compression")
                .or_else(|| s.get("index.logs.compression"))
                .and_then(Value::as_str)
                .and_then(CompressionLevel::from_str);
            if let Some(c) = comp {
                cfg.compression = c;
            }
        }

        cfg
    }

    /// Register `index` as columnar-logs-enabled (without eagerly writing to
    /// disk until the first write/query if not yet persisted).
    pub fn mark_enabled(&self, index: &str) {
        self.enabled_indices.insert(index.to_owned(), ());
    }

    /// Return `true` if `index` is tracked in memory or has a persisted
    /// `<data_dir>/_logs/<index>/manifest.json` on disk.
    pub fn has_index(&self, index: &str) -> bool {
        if self.enabled_indices.contains_key(index) || self.stores.contains_key(index) {
            return true;
        }
        self.logs_root.join(index).join("manifest.json").exists()
    }

    /// Open (or return cached) [`ColumnarLogStore`] for `index`, creating its
    /// directory and manifest on disk if it does not exist yet.
    pub fn get_or_open(
        &self,
        index: &str,
        settings: Option<&Value>,
    ) -> Result<Arc<ColumnarLogStore>> {
        let _ = IndexName::new(index).map_err(EngineError::Common)?;

        if let Some(existing) = self.stores.get(index) {
            return Ok(Arc::clone(existing.value()));
        }

        let cfg = self.build_store_config(settings);
        let store = Arc::new(
            ColumnarLogStore::open(&self.logs_root, index, cfg).map_err(EngineError::Common)?,
        );
        let entry = self
            .stores
            .entry(index.to_owned())
            .or_insert_with(|| Arc::clone(&store));
        self.enabled_indices.insert(index.to_owned(), ());
        Ok(Arc::clone(entry.value()))
    }

    /// Return an existing store if open in memory or persisted on disk; returns
    /// `Ok(None)` if no columnar log store exists for `index`.
    pub fn get_existing(&self, index: &str) -> Result<Option<Arc<ColumnarLogStore>>> {
        let _ = IndexName::new(index).map_err(EngineError::Common)?;
        if let Some(existing) = self.stores.get(index) {
            return Ok(Some(Arc::clone(existing.value())));
        }
        if !self.logs_root.join(index).join("manifest.json").exists() {
            return Ok(None);
        }
        self.get_or_open(index, None).map(Some)
    }

    /// List every index that currently has an open or persisted columnar log store.
    /// Returns immediately with zero disk scan if `<data_dir>/_logs/` does not exist.
    pub fn list_indices(&self) -> Vec<String> {
        let mut names: BTreeSet<String> = self.stores.iter().map(|e| e.key().clone()).collect();
        if self.logs_root.is_dir() {
            if let Ok(entries) = std::fs::read_dir(&self.logs_root) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_dir() && path.join("manifest.json").exists() {
                        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                            names.insert(name.to_owned());
                        }
                    }
                }
            }
        }
        names.into_iter().collect()
    }

    /// Drop in-memory handle and remove `<data_dir>/_logs/<index>/` from disk.
    pub fn delete_index(&self, index: &str) -> Result<()> {
        self.stores.remove(index);
        self.enabled_indices.remove(index);
        let dir = self.logs_root.join(index);
        if dir.exists() {
            std::fs::remove_dir_all(&dir)?;
        }
        Ok(())
    }

    /// Flush all currently open columnar log stores to durable `.xlog` segments.
    pub fn flush_all_open(&self) -> Result<usize> {
        let stores: Vec<Arc<ColumnarLogStore>> =
            self.stores.iter().map(|e| Arc::clone(e.value())).collect();
        let mut flushed = 0usize;
        for store in stores {
            flushed += store.flush_all().map_err(EngineError::Common)?.len();
        }
        Ok(flushed)
    }

    /// Enforce retention across every persisted/open columnar log store.
    pub fn enforce_retention_all(&self) -> Vec<(String, RetentionEnforcementReport)> {
        let indices = self.list_indices();
        if indices.is_empty() {
            return Vec::new();
        }
        let mut reports = Vec::new();
        for idx in indices {
            match self.get_existing(&idx) {
                Ok(Some(store)) => match store.enforce_retention() {
                    Ok(report) => {
                        if !report.expired_partitions.is_empty() {
                            reports.push((idx, report));
                        }
                    }
                    Err(e) => {
                        warn!(index = idx.as_str(), error = %e, "columnar log retention check failed");
                    }
                },
                Ok(None) => {}
                Err(e) => {
                    warn!(index = idx.as_str(), error = %e, "failed to open columnar log store for retention");
                }
            }
        }
        reports
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Engine integration helpers
// ─────────────────────────────────────────────────────────────────────────────

impl Engine {
    /// Return `true` when `index` is enabled for adaptive columnar time-series
    /// storage (either via `settings.index.mode = "time_series"` /
    /// `settings.index.columnar_logs = true` or via `/v1/logs/{index}/*`).
    pub fn is_columnar_logs_index(&self, index: &str) -> bool {
        if self.log_stores.has_index(index) {
            return true;
        }
        self.index_settings
            .get(index)
            .is_some_and(|v| is_columnar_logs_settings(v.value()))
    }

    /// Ensure a columnar log store is opened for `index` (respecting per-index
    /// visibility guard and cluster-state write fence).
    pub fn ensure_columnar_log_store(
        &self,
        index: &str,
        settings: Option<&Value>,
    ) -> Result<Arc<ColumnarLogStore>> {
        self.ensure_cluster_state_writable()?;
        if !crate::index_guard::visible(index) {
            return Err(EngineError::Common(
                xerj_common::XerjError::index_not_found(index),
            ));
        }
        let persisted_settings = if settings.is_none() {
            self.index_settings.get(index).map(|v| v.value().clone())
        } else {
            None
        };
        let eff = settings.or(persisted_settings.as_ref());
        self.log_stores.get_or_open(index, eff)
    }

    /// Ingest structured records into the adaptive columnar time-series store
    /// for `index`, optionally flushing to immutable `.xlog` segments and/or
    /// dual-indexing into the full-text engine for hybrid retrieval.
    pub async fn ingest_columnar_logs(
        &self,
        index: &str,
        records: Vec<LogRecord>,
        flush: bool,
        hybrid_fts: bool,
    ) -> Result<ColumnarIngestSummary> {
        let store = self.ensure_columnar_log_store(index, None)?;
        let fts_docs = if hybrid_fts {
            Some(
                records
                    .iter()
                    .map(log_record_to_json_doc)
                    .collect::<Vec<Value>>(),
            )
        } else {
            None
        };

        let batch = store.ingest_batch(records).map_err(EngineError::Common)?;
        let mut flushed_segments = batch.auto_flushed_segments;
        if flush {
            flushed_segments += store.flush_all().map_err(EngineError::Common)?.len();
        }

        let mut hybrid_fts_indexed = 0usize;
        if let Some(docs) = fts_docs {
            let fts_idx = self.get_or_create_index(index)?;
            for doc in docs {
                fts_idx.index_document(None, doc).await?;
                hybrid_fts_indexed += 1;
            }
        }

        Ok(ColumnarIngestSummary {
            index: index.to_owned(),
            ingested: batch.ingested,
            partitions_touched: batch.partitions_touched,
            flushed_segments,
            hybrid_fts_indexed,
        })
    }

    /// Best-effort mirror of an ES/native JSON document into the columnar log
    /// store when `index` has opted into `time_series` / `columnar_logs` mode.
    ///
    /// Never fails the primary document write path.
    pub fn mirror_doc_to_columnar_logs(&self, index: &str, doc: &Value) {
        if !self.is_columnar_logs_index(index) {
            return;
        }
        let Ok(record) = json_value_to_log_record(doc) else {
            return;
        };
        let settings = self.index_settings.get(index).map(|v| v.value().clone());
        match self.log_stores.get_or_open(index, settings.as_ref()) {
            Ok(store) => {
                if let Err(e) = store.ingest(record) {
                    debug!(index, error = %e, "columnar log mirror ingest failed");
                }
            }
            Err(e) => {
                debug!(index, error = %e, "columnar log mirror open failed");
            }
        }
    }

    /// Execute an optimized columnar time-series query against `index`.
    pub fn query_columnar_logs(&self, index: &str, query: &LogQuery) -> Result<QueryResult> {
        if !crate::index_guard::visible(index) {
            return Err(EngineError::Common(
                xerj_common::XerjError::index_not_found(index),
            ));
        }
        let Some(store) = self.log_stores.get_existing(index)? else {
            return Err(EngineError::Common(
                xerj_common::XerjError::index_not_found(index),
            ));
        };
        store.query(query).map_err(EngineError::Common)
    }

    /// Flush (optionally) and compact immutable segments for `index` (either
    /// one specific partition or all partitions with ≥ 2 segments).
    pub fn compact_columnar_logs(
        &self,
        index: &str,
        partition: Option<&str>,
        flush_first: bool,
    ) -> Result<CompactionReport> {
        self.ensure_cluster_state_writable()?;
        if !crate::index_guard::visible(index) {
            return Err(EngineError::Common(
                xerj_common::XerjError::index_not_found(index),
            ));
        }
        let Some(store) = self.log_stores.get_existing(index)? else {
            return Err(EngineError::Common(
                xerj_common::XerjError::index_not_found(index),
            ));
        };
        if flush_first {
            let _ = store.flush_all().map_err(EngineError::Common)?;
        }
        if let Some(pid) = partition {
            let mut report = CompactionReport::default();
            if let Some(detail) = store.compact_partition(pid).map_err(EngineError::Common)? {
                report.partitions_compacted = 1;
                report.segments_merged = detail.input_segments;
                report.bytes_before = detail.bytes_before;
                report.bytes_after = detail.bytes_after;
                report.details.push(detail);
            }
            Ok(report)
        } else {
            store.compact_all(2).map_err(EngineError::Common)
        }
    }

    /// Update the retention policy for `index` and optionally enforce it now.
    pub fn set_columnar_logs_retention(
        &self,
        index: &str,
        policy: RetentionPolicy,
        enforce_now: bool,
    ) -> Result<RetentionEnforcementReport> {
        self.ensure_cluster_state_writable()?;
        if !crate::index_guard::visible(index) {
            return Err(EngineError::Common(
                xerj_common::XerjError::index_not_found(index),
            ));
        }
        let store = self.ensure_columnar_log_store(index, None)?;
        store
            .set_retention_policy(policy)
            .map_err(EngineError::Common)?;
        if enforce_now {
            store.enforce_retention().map_err(EngineError::Common)
        } else {
            Ok(RetentionEnforcementReport::default())
        }
    }

    /// Return columnar time-series storage statistics for `index`.
    pub fn columnar_logs_stats(&self, index: &str) -> Result<StoreStats> {
        if !crate::index_guard::visible(index) {
            return Err(EngineError::Common(
                xerj_common::XerjError::index_not_found(index),
            ));
        }
        let Some(store) = self.log_stores.get_existing(index)? else {
            return Err(EngineError::Common(
                xerj_common::XerjError::index_not_found(index),
            ));
        };
        Ok(store.stats())
    }

    /// Run retention enforcement across all columnar log stores on this node.
    pub fn enforce_columnar_logs_retention(&self) -> Vec<(String, RetentionEnforcementReport)> {
        self.log_stores.enforce_retention_all()
    }

    /// Spawn a lightweight background tokio task that periodically enforces
    /// columnar log retention using a `Weak<Engine>` handle (exits cleanly
    /// when `Engine` is dropped; zero `std::thread::spawn`).
    pub fn spawn_logs_retention_manager(self: &Arc<Self>, interval: std::time::Duration) {
        let interval = interval.max(std::time::Duration::from_secs(1));
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(interval);
            tick.tick().await; // skip immediate tick
            loop {
                tick.tick().await;
                let Some(engine) = weak.upgrade() else {
                    return;
                };
                let reports =
                    tokio::task::spawn_blocking(move || engine.enforce_columnar_logs_retention())
                        .await
                        .unwrap_or_default();
                for (index, rep) in reports {
                    info!(
                        index = index.as_str(),
                        expired = rep.expired_partitions.len(),
                        reclaimed_bytes = rep.reclaimed_bytes,
                        "background columnar log retention reclaimed partitions"
                    );
                }
            }
        });
    }
}

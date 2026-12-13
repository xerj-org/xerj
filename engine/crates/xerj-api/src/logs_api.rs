//! Native HTTP endpoints for the adaptive columnar time-series & log engine
//! (`xerj-logs`, issue #3856).
//!
//! Routes (mounted via [`logs_routes`] on both native and ES-compat routers):
//! ```text
//! POST /v1/logs/:index/_ingest     ingest structured records (JSON array, object, or NDJSON)
//! POST /v1/logs/:index/_query      time-range & predicate-pushed columnar query
//! POST /v1/logs/:index/_compact    compact immutable partition segments
//! POST /v1/logs/:index/_retention  configure & enforce retention policy
//! GET  /v1/logs/:index/_stats      inspect partition, segment, compression & row stats
//! ```

use axum::{
    body::Bytes,
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Instant;
use xerj_common::types::IndexName;
use xerj_engine::{
    json_value_to_log_record,
    xerj_logs::{LogQuery, LogRecord, RetentionPolicy},
};

use crate::{error::ApiError, extract::OptionalJson, state::AppState};

/// Build the isolated router fragment for `/v1/logs/:index/*` endpoints.
pub fn logs_routes() -> Router<AppState> {
    Router::new()
        .route("/v1/logs/:index/_ingest", post(ingest_logs))
        .route("/v1/logs/:index/_query", post(query_logs))
        .route("/v1/logs/:index/_compact", post(compact_logs))
        .route("/v1/logs/:index/_retention", post(set_retention))
        .route("/v1/logs/:index/_stats", get(logs_stats))
}

fn validate_index_name(index: &str) -> Result<(), axum::response::Response> {
    if let Err(e) = IndexName::validate(index) {
        return Err(ApiError::new(e).into_response());
    }
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────────
// POST /v1/logs/:index/_ingest
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Default, Deserialize)]
pub struct IngestLogsParams {
    #[serde(default)]
    pub flush: bool,
    #[serde(default)]
    pub hybrid_fts: bool,
}

#[derive(Debug, Deserialize)]
struct IngestLogsEnvelope {
    records: Vec<Value>,
    #[serde(default)]
    flush: Option<bool>,
    #[serde(default)]
    hybrid_fts: Option<bool>,
}

#[derive(Debug, Serialize)]
struct IngestLogsResponse {
    index: String,
    ingested: usize,
    partitions_touched: usize,
    flushed_segments: usize,
    hybrid_fts_indexed: usize,
    errors: usize,
    took_ms: u64,
}

pub async fn ingest_logs(
    State(state): State<AppState>,
    Path(index): Path<String>,
    Query(params): Query<IngestLogsParams>,
    body: Bytes,
) -> impl IntoResponse {
    let started = Instant::now();
    if let Err(resp) = validate_index_name(&index) {
        return resp;
    }

    let mut flush = params.flush;
    let mut hybrid_fts = params.hybrid_fts;
    let mut raw_values: Vec<Value> = Vec::new();
    let mut parse_errors = 0usize;

    let trimmed = std::str::from_utf8(&body).unwrap_or("").trim();
    if trimmed.is_empty() {
        return ApiError::new(xerj_common::XerjError::invalid_query(
            "empty ingest payload",
        ))
        .into_response();
    }

    if trimmed.starts_with('[') {
        match serde_json::from_str::<Vec<Value>>(trimmed) {
            Ok(arr) => raw_values = arr,
            Err(e) => {
                return ApiError::new(xerj_common::XerjError::serialization(format!(
                    "invalid JSON array: {e}"
                )))
                .into_response();
            }
        }
    } else if let Ok(env) = serde_json::from_str::<IngestLogsEnvelope>(trimmed) {
        if let Some(f) = env.flush {
            flush = f;
        }
        if let Some(h) = env.hybrid_fts {
            hybrid_fts = h;
        }
        raw_values = env.records;
    } else if let Ok(single @ Value::Object(_)) = serde_json::from_str::<Value>(trimmed) {
        raw_values.push(single);
    } else {
        // Fallback: NDJSON (one JSON object per line)
        for line in trimmed.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            match serde_json::from_str::<Value>(line) {
                Ok(v) => raw_values.push(v),
                Err(_) => parse_errors += 1,
            }
        }
    }

    let mut records: Vec<LogRecord> = Vec::with_capacity(raw_values.len());
    for v in &raw_values {
        match json_value_to_log_record(v) {
            Ok(r) => records.push(r),
            Err(_) => parse_errors += 1,
        }
    }

    match state
        .engine
        .ingest_columnar_logs(&index, records, flush, hybrid_fts)
        .await
    {
        Ok(summary) => {
            for _ in 0..summary.ingested {
                state.metrics.record_doc_indexed(&index);
            }
            let resp = IngestLogsResponse {
                index: summary.index,
                ingested: summary.ingested,
                partitions_touched: summary.partitions_touched,
                flushed_segments: summary.flushed_segments,
                hybrid_fts_indexed: summary.hybrid_fts_indexed,
                errors: parse_errors,
                took_ms: started.elapsed().as_millis() as u64,
            };
            (StatusCode::CREATED, Json(resp)).into_response()
        }
        Err(e) => ApiError::new(xerj_common::XerjError::from(e)).into_response(),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// POST /v1/logs/:index/_query
// ─────────────────────────────────────────────────────────────────────────────

pub async fn query_logs(
    State(state): State<AppState>,
    Path(index): Path<String>,
    Json(query): Json<LogQuery>,
) -> impl IntoResponse {
    if let Err(resp) = validate_index_name(&index) {
        return resp;
    }

    let engine = state.engine.clone();
    let idx_name = index.clone();
    let res =
        tokio::task::spawn_blocking(move || engine.query_columnar_logs(&idx_name, &query)).await;

    match res {
        Ok(Ok(result)) => (StatusCode::OK, Json(result)).into_response(),
        Ok(Err(e)) => ApiError::new(xerj_common::XerjError::from(e)).into_response(),
        Err(join_err) => ApiError::new(xerj_common::XerjError::internal(format!(
            "logs query worker failed: {join_err}"
        )))
        .into_response(),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// POST /v1/logs/:index/_compact
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Default, Deserialize)]
pub struct CompactLogsRequest {
    pub partition: Option<String>,
    #[serde(default = "default_true")]
    pub flush_first: bool,
}

fn default_true() -> bool {
    true
}

pub async fn compact_logs(
    State(state): State<AppState>,
    Path(index): Path<String>,
    body: OptionalJson<CompactLogsRequest>,
) -> impl IntoResponse {
    if let Err(resp) = validate_index_name(&index) {
        return resp;
    }

    let req = body.0.unwrap_or(CompactLogsRequest {
        partition: None,
        flush_first: true,
    });
    let engine = state.engine.clone();
    let idx_name = index.clone();
    let res = tokio::task::spawn_blocking(move || {
        engine.compact_columnar_logs(&idx_name, req.partition.as_deref(), req.flush_first)
    })
    .await;

    match res {
        Ok(Ok(report)) => (StatusCode::OK, Json(report)).into_response(),
        Ok(Err(e)) => ApiError::new(xerj_common::XerjError::from(e)).into_response(),
        Err(join_err) => ApiError::new(xerj_common::XerjError::internal(format!(
            "logs compaction worker failed: {join_err}"
        )))
        .into_response(),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// POST /v1/logs/:index/_retention
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct RetentionLogsRequest {
    /// Retain data for this many days (`None` = retain indefinitely).
    pub retention_days: Option<u32>,
    /// Optional background check interval in seconds.
    pub check_interval_secs: Option<u64>,
    /// Immediately run retention enforcement after updating policy (default: true).
    #[serde(default = "default_true")]
    pub enforce_now: bool,
}

pub async fn set_retention(
    State(state): State<AppState>,
    Path(index): Path<String>,
    Json(req): Json<RetentionLogsRequest>,
) -> impl IntoResponse {
    let started = Instant::now();
    if let Err(resp) = validate_index_name(&index) {
        return resp;
    }

    let mut policy = match req.retention_days {
        Some(days) => RetentionPolicy::retain_days(days),
        None => RetentionPolicy::retain_forever(),
    };
    if let Some(secs) = req.check_interval_secs {
        policy.check_interval_secs = secs.max(1);
    }

    let policy_echo = policy.clone();
    let enforce_now = req.enforce_now;
    let engine = state.engine.clone();
    let idx_name = index.clone();
    let res = tokio::task::spawn_blocking(move || {
        engine.set_columnar_logs_retention(&idx_name, policy, enforce_now)
    })
    .await;

    match res {
        Ok(Ok(report)) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "index": index,
                "policy": policy_echo,
                "expired_partitions": report.expired_partitions,
                "removed_segments": report.removed_segments,
                "reclaimed_bytes": report.reclaimed_bytes,
                "took_ms": started.elapsed().as_millis() as u64,
            })),
        )
            .into_response(),
        Ok(Err(e)) => ApiError::new(xerj_common::XerjError::from(e)).into_response(),
        Err(join_err) => ApiError::new(xerj_common::XerjError::internal(format!(
            "logs retention worker failed: {join_err}"
        )))
        .into_response(),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// GET /v1/logs/:index/_stats
// ─────────────────────────────────────────────────────────────────────────────

pub async fn logs_stats(
    State(state): State<AppState>,
    Path(index): Path<String>,
) -> impl IntoResponse {
    if let Err(resp) = validate_index_name(&index) {
        return resp;
    }

    let engine = state.engine.clone();
    let idx_name = index.clone();
    let res = tokio::task::spawn_blocking(move || engine.columnar_logs_stats(&idx_name)).await;

    match res {
        Ok(Ok(stats)) => (StatusCode::OK, Json(stats)).into_response(),
        Ok(Err(e)) => ApiError::new(xerj_common::XerjError::from(e)).into_response(),
        Err(join_err) => ApiError::new(xerj_common::XerjError::internal(format!(
            "logs stats worker failed: {join_err}"
        )))
        .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use tempfile::TempDir;
    use tower::ServiceExt;
    use xerj_common::{config::Config, metrics::Metrics};
    use xerj_engine::Engine;

    async fn json_response(resp: axum::response::Response) -> (StatusCode, Value) {
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let val: Value = serde_json::from_slice(&bytes).unwrap();
        (status, val)
    }

    #[tokio::test]
    async fn logs_http_endpoints_ingest_query_compact_retention_stats() {
        let dir = TempDir::new().unwrap();
        let mut cfg = Config::default();
        cfg.server.data_dir = dir.path().to_string_lossy().into_owned();
        cfg.auth.enabled = false;
        let engine = Engine::new(cfg.clone()).unwrap();
        let state = AppState::new(cfg, engine, Metrics::new().unwrap());
        let app = crate::router::build_native_router(state);

        let now_secs = chrono::Utc::now().timestamp();
        let recent_base = (now_secs / 3600 - 1) * 3600;
        let old_base = (now_secs / 3600 - 40 * 24) * 3600;

        // 1. Ingest batch 1 (recent + expired) with flush=true
        let ingest_body = serde_json::json!({
            "flush": true,
            "records": [
                {
                    "timestamp": recent_base * 1_000_000_000,
                    "level": "ERROR",
                    "message": "db connection reset",
                    "service": "ledger",
                    "latency_ms": 320.0
                },
                {
                    "timestamp": old_base * 1_000_000_000,
                    "level": "INFO",
                    "message": "expired log",
                    "service": "legacy",
                    "latency_ms": 5.0
                }
            ]
        });
        let (status, val) = json_response(
            app.clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/v1/logs/api-logs/_ingest")
                        .header("content-type", "application/json")
                        .body(Body::from(ingest_body.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(val["ingested"], 2);
        assert_eq!(val["flushed_segments"], 2);

        // 2. Ingest batch 2 into the same recent partition (creates 2nd segment for compaction)
        let batch2 = serde_json::json!({
            "flush": true,
            "records": [
                {
                    "timestamp": (recent_base + 30) * 1_000_000_000,
                    "level": "INFO",
                    "message": "healthy request",
                    "service": "ledger",
                    "latency_ms": 15.0
                }
            ]
        });
        let (status, _) = json_response(
            app.clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/v1/logs/api-logs/_ingest")
                        .header("content-type", "application/json")
                        .body(Body::from(batch2.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);

        // 3. Query with filter + projection
        let query_body = serde_json::json!({
            "from": (recent_base - 10) * 1_000_000_000,
            "to": (recent_base + 3599) * 1_000_000_000,
            "filters": [{ "type": "level", "value": "ERROR" }],
            "fields": ["level", "service", "latency_ms"]
        });
        let (status, qval) = json_response(
            app.clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/v1/logs/api-logs/_query")
                        .header("content-type", "application/json")
                        .body(Body::from(query_body.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(qval["total"], 1);
        assert_eq!(qval["records"][0]["service"], "ledger");
        assert!(qval["stats"]["partitions_skipped"].as_u64().unwrap() >= 1);

        // 4. Compact segments
        let (status, cval) = json_response(
            app.clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/v1/logs/api-logs/_compact")
                        .header("content-type", "application/json")
                        .body(Body::from("{}"))
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(cval["partitions_compacted"], 1);
        assert_eq!(cval["segments_merged"], 2);

        // 5. Retention policy enforcement (30 days expires the 40-day-old partition)
        let (status, rval) = json_response(
            app.clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/v1/logs/api-logs/_retention")
                        .header("content-type", "application/json")
                        .body(Body::from(r#"{"retention_days": 30, "enforce_now": true}"#))
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(rval["expired_partitions"].as_array().unwrap().len(), 1);

        // 6. Stats endpoint reflects compacted + retention-cleaned state
        let (status, sval) = json_response(
            app.oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/logs/api-logs/_stats")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(sval["partition_count"], 1);
        assert_eq!(sval["segment_count"], 1);
        assert_eq!(sval["flushed_rows"], 2);
    }
}

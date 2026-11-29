//! Review of #3749 (findings 1 and 4): a 429 `circuit_breaking_exception`
//! that reaches the client must raise `xerj_breaker_rejections_total` on
//! `/v1/metrics`.
//!
//! `limits.max_query_memory_mb` refuses a deep result window at
//! `check_query_alloc` ("result-window hydration") with a 429. That refusal
//! used to count nothing, so the documented alert
//! `rate(xerj_breaker_rejections_total[5m]) > 0` never fired for it.
//!
//! Own test binary on purpose: `Engine::new` installs the process-wide
//! governor once (first config wins), and this test needs the low budget.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::json;
use tower::ServiceExt;
use xerj_common::types::{FieldConfig, FieldType, Schema};

/// 1 MiB. Hydration prices a hit at 1 KiB, so a window of 2 010 hits
/// (`from` 2 000 + `size` 10) is about 2 MiB and is refused.
const BUDGET_MB: u64 = 1;

async fn app() -> (axum::Router, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = xerj_common::config::Config::default();
    config.server.data_dir = dir.path().to_string_lossy().into_owned();
    config.storage.wal_sync = xerj_common::config::WalSync::Async;
    config.limits.max_query_memory_mb = BUDGET_MB;
    let metrics = xerj_common::metrics::Metrics::new().expect("metrics");
    let engine = xerj_engine::Engine::new(config.clone()).expect("engine");
    let state = xerj_api::state::AppState::new(config, engine, metrics);

    let mut schema = Schema::empty();
    schema
        .add_field(FieldConfig::new("body", FieldType::Text))
        .expect("body");
    state.engine.create_index("docs", schema).expect("create");
    let idx = state.engine.get_index("docs").expect("get");
    idx.index_document(Some("d0".into()), json!({"body": "one document"}))
        .await
        .expect("index");
    idx.refresh().await.expect("refresh");
    (xerj_api::router::build_es_compat_router(state), dir)
}

async fn call(app: &axum::Router, req: Request<Body>) -> (StatusCode, String) {
    let response = app.clone().oneshot(req).await.expect("oneshot");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

async fn search(app: &axum::Router, from: u64, size: u64) -> (StatusCode, String) {
    call(
        app,
        Request::builder()
            .method("POST")
            .uri("/docs/_search")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"from": from, "size": size, "query": {"match_all": {}}}).to_string(),
            ))
            .unwrap(),
    )
    .await
}

async fn query_rejections(app: &axum::Router) -> Option<f64> {
    let (status, text) = call(
        app,
        Request::builder()
            .uri("/v1/metrics")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    text.lines()
        .find(|l| l.starts_with("xerj_breaker_rejections_total{breaker=\"query\"}"))
        .and_then(|l| l.rsplit(' ').next())
        .and_then(|v| v.parse().ok())
}

#[tokio::test]
async fn a_query_memory_429_is_counted_on_v1_metrics() {
    let (app, _dir) = app().await;
    assert_eq!(query_rejections(&app).await, Some(0.0));

    let (status, body) = search(&app, 0, 10).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        query_rejections(&app).await,
        Some(0.0),
        "admitted: no count"
    );

    let (status, body) = search(&app, 2_000, 10).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert!(body.contains("circuit_breaking_exception"), "{body}");
    assert_eq!(
        query_rejections(&app).await,
        Some(1.0),
        "the 429 the client saw must be counted"
    );
}

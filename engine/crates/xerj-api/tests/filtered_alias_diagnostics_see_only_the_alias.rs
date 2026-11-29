//! Part of #3764 (item 3): two diagnostic outputs of a search through a
//! filtered alias read documents the alias hides.
//!
//! Hits, totals and aggregations through a filtered alias apply each
//! member's filter (#3065). Two diagnostics built their own document set
//! from the request alone and skipped it:
//!
//! - the `significant_text` profile debug block (`total_buckets`,
//!   `values_fetched`, `chars_fetched`, `extract_count`,
//!   `collect_analyzed_count`) walked every document the user query matched
//!   in the member, filter or not. Elasticsearch 8.13 adds the alias filter
//!   to the shard query, so the aggregator that records these counters only
//!   sees the documents the alias admits;
//! - the zero-hit `unknown_value` hint sampled the member with a bare
//!   `match_all`, so it could name a keyword value that exists only in
//!   documents the alias excludes: a value the caller cannot get back through
//!   the alias, and one the alias was set up to hide.
//!
//! These go through the real HTTP routes because the alias resolution and
//! both diagnostics live in the search handler.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

async fn app() -> (axum::Router, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = xerj_common::config::Config::default();
    config.server.data_dir = dir.path().to_string_lossy().into_owned();
    config.storage.wal_sync = xerj_common::config::WalSync::Async;
    let metrics = xerj_common::metrics::Metrics::new().expect("metrics");
    let engine = xerj_engine::Engine::new(config.clone()).expect("engine");
    let state = xerj_api::state::AppState::new(config, engine, metrics);
    (xerj_api::router::build_es_compat_router(state), dir)
}

async fn call(app: &axum::Router, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(path);
    let body = if body.is_null() {
        Body::empty()
    } else {
        req = req.header("content-type", "application/json");
        Body::from(body.to_string())
    };
    let response = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// One index `docs`, two tenants. Tenant `x` holds one document, tenant `y`
/// two. Alias `tenant_x` admits only tenant `x`.
async fn seed(app: &axum::Router) {
    let (st, body) = call(
        app,
        "PUT",
        "/docs",
        json!({"mappings": {"properties": {
            "tenant": {"type": "keyword"},
            "kind": {"type": "keyword"},
            "text": {"type": "text"}
        }}}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "create docs: {body}");
    for (id, doc) in [
        (
            "1",
            json!({"tenant": "x", "kind": "public", "text": "alpha beta"}),
        ),
        (
            "2",
            json!({"tenant": "y", "kind": "hidden", "text": "gamma delta epsilon"}),
        ),
        (
            "3",
            json!({"tenant": "y", "kind": "hidden", "text": "zeta eta theta iota"}),
        ),
    ] {
        let (st, body) = call(app, "POST", &format!("/docs/_doc/{id}"), doc).await;
        assert_eq!(st, StatusCode::CREATED, "index doc {id}: {body}");
    }
    let (st, _) = call(app, "POST", "/docs/_refresh", Value::Null).await;
    assert_eq!(st, StatusCode::OK, "refresh docs");
    let (st, body) = call(
        app,
        "POST",
        "/_aliases",
        json!({"actions": [
            {"add": {"index": "docs", "alias": "tenant_x",
                     "filter": {"term": {"tenant": "x"}}}}
        ]}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "create alias tenant_x: {body}");
}

/// The `significant_text` profile debug block of a top-level agg named `sig`.
async fn sig_text_debug(app: &axum::Router, index: &str, query: Value) -> Value {
    let (st, body) = call(
        app,
        "POST",
        &format!("/{index}/_search"),
        json!({
            "size": 0,
            "profile": true,
            "query": query,
            "aggs": {"sig": {"significant_text": {"field": "text"}}}
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "_search status: {body}");
    let aggs = body["profile"]["shards"][0]["aggregations"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let node = aggs
        .iter()
        .find(|a| a["description"].as_str() == Some("sig"))
        .unwrap_or_else(|| panic!("no profile entry for agg `sig`: {body}"));
    node["debug"].clone()
}

/// Through the alias, the debug counters count tenant `x`'s one document
/// ("alpha beta": 1 value, 10 chars, 2 terms), exactly as the same search
/// on the index with the alias filter written into the query does.
#[tokio::test]
async fn significant_text_profile_debug_counts_only_documents_the_alias_admits() {
    let (app, _dir) = app().await;
    seed(&app).await;

    let through_alias = sig_text_debug(&app, "tenant_x", json!({"match_all": {}})).await;
    let filter_written_out = sig_text_debug(
        &app,
        "docs",
        json!({"bool": {"must": [{"match_all": {}}],
                        "filter": [{"term": {"tenant": "x"}}]}}),
    )
    .await;

    for key in [
        "total_buckets",
        "values_fetched",
        "chars_fetched",
        "extract_count",
        "collect_analyzed_count",
    ] {
        assert_eq!(
            through_alias[key], filter_written_out[key],
            "`{key}` through the filtered alias must match the same search with the \
             filter written into the query.\nalias: {through_alias}\nindex: {filter_written_out}"
        );
    }
    assert_eq!(through_alias["extract_count"], 1, "{through_alias}");
    assert_eq!(through_alias["values_fetched"], 1, "{through_alias}");
    assert_eq!(through_alias["chars_fetched"], 10, "{through_alias}");
    assert_eq!(through_alias["total_buckets"], 2, "{through_alias}");
    assert_eq!(
        through_alias["collect_analyzed_count"], 2,
        "{through_alias}"
    );
}

/// A zero-hit `term` on `kind` through the alias still gets the hint, but
/// the values it names come from tenant `x`'s documents only: `public`,
/// never `hidden`.
#[tokio::test]
async fn zero_hit_value_hint_names_only_values_the_alias_admits() {
    let (app, _dir) = app().await;
    seed(&app).await;

    let (st, body) = call(
        &app,
        "POST",
        "/tenant_x/_search",
        json!({"size": 10, "query": {"term": {"kind": "missing"}}}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "_search status: {body}");
    assert_eq!(body["hits"]["total"]["value"], 0, "{body}");
    let hints = body["_xerj"]["hints"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let hint = hints
        .iter()
        .find(|h| h["code"].as_str() == Some("unknown_value"))
        .unwrap_or_else(|| panic!("unknown_value hint expected: {body}"));
    let reason = hint["reason"].as_str().unwrap_or_default();
    assert!(
        !reason.contains("hidden"),
        "the hint must not name a value that only documents outside the alias \
         filter hold: {reason}"
    );
    assert!(
        reason.contains("public"),
        "the hint must still name the value the alias admits: {reason}"
    );
}

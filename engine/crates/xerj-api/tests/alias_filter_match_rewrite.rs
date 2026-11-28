//! Alias filters get the exact-value `match` rewrite the user query gets
//! (#3065 + #3171). Since #3065 (PR #3185) each member's alias filter is
//! parsed separately from `body.query`, and #3171 (PR #3178) moved the
//! keyword/numeric/boolean `match` to `term` rewrite into
//! `rewrite_exact_value_matches`; `search_impl` runs that rewrite over every
//! member filter too, as it did before the move.
//!
//! This pins the user-visible contract on the composed tree: a `match` on a
//! keyword field inside an alias filter is the same exact term it is in a
//! query, on `_search` and `_count`. It is not a mutation test for the
//! member-filter rewrite loop: in filter context the engine already answers
//! this shape exactly, so the test also passes with that loop removed.
//!
//! Goes through the real HTTP route because that is the only place the alias
//! resolution, the rewrite, and the per-member fan-out meet.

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

async fn search_ids(app: &axum::Router, index: &str, query: Value) -> (u64, Vec<String>) {
    let (st, body) = call(
        app,
        "POST",
        &format!("/{index}/_search"),
        json!({"query": query, "size": 10}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "_search {index} status: {body}");
    let total = body["hits"]["total"]["value"].as_u64().unwrap_or(u64::MAX);
    let mut ids: Vec<String> = body["hits"]["hits"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(|h| h["_id"].as_str().map(str::to_string))
        .collect();
    ids.sort();
    (total, ids)
}

/// Index `t1` maps `tag` as keyword and holds "foo" (doc 0) and "foo bar"
/// (doc 1). The user query `match tag: foo` matches only doc 0 (exact term);
/// an alias whose filter is the same clause must expose only doc 0 too, on
/// `_search` and `_count`.
#[tokio::test]
async fn alias_filter_match_on_a_keyword_field_is_exact() {
    let (app, _dir) = app().await;
    let (st, _) = call(
        &app,
        "PUT",
        "/t1",
        json!({"mappings": {"properties": {"tag": {"type": "keyword"}}}}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "create t1");
    for (id, doc) in [
        ("0", json!({"tag": "foo"})),
        ("1", json!({"tag": "foo bar"})),
    ] {
        let (st, _) = call(&app, "POST", &format!("/t1/_doc/{id}"), doc).await;
        assert_eq!(st, StatusCode::CREATED, "index doc {id} into t1");
    }
    let (st, _) = call(&app, "POST", "/t1/_refresh", Value::Null).await;
    assert_eq!(st, StatusCode::OK, "refresh t1");

    // Precondition: the user query gets the rewrite and matches doc 0 only.
    let (total, ids) = search_ids(&app, "t1", json!({"match": {"tag": "foo"}})).await;
    assert_eq!(
        (total, ids),
        (1, vec!["0".to_string()]),
        "precondition: match on a keyword field is an exact term"
    );

    let (st, body) = call(
        &app,
        "PUT",
        "/t1/_alias/ali",
        json!({"filter": {"match": {"tag": "foo"}}}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "create filtered alias: {body}");

    let (total, ids) = search_ids(&app, "ali", json!({"match_all": {}})).await;
    assert_eq!(
        (total, ids),
        (1, vec!["0".to_string()]),
        "alias filter `match tag: foo` must be the same exact term as the query"
    );

    let (st, body) = call(
        &app,
        "POST",
        "/ali/_count",
        json!({"query": {"match_all": {}}}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "_count through alias: {body}");
    assert_eq!(body["count"], json!(1), "_count through alias: {body}");
}

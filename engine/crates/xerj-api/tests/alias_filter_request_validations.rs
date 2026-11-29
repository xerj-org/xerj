//! Review follow-up on #3185 (fixes #3065): request-level validations in
//! `search_impl` must see alias filters.
//!
//! Before #3065 a filtered alias's filter was ANDed into `body.query`, so
//! every check that walks `body.query` also walked the filter. After #3065
//! the filters are kept per member and applied at the fan-out, and these
//! checks only looked at the user query:
//!
//! * `search.allow_expensive_queries: false` (`find_disallowed_expensive_query`),
//!   the only place that setting is enforced;
//! * `exists` on `_source` (`exists_on_source_field`);
//! * `_seq_no` under `index.disable_sequence_numbers`;
//! * the `ids` length cap against `index.max_result_window`.
//!
//! A filtered alias therefore ran an expensive filter on every request on a
//! cluster that had turned expensive queries off. Each test below is red on
//! the #3185 head before the fix and green after it. The last test pins that
//! `explain: true` through a filtered alias describes the filter again, as
//! it did before #3065.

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

/// Two members: `t1` unfiltered, `t2` filtered by `filter` through alias
/// `ali`. Each holds two docs with a keyword `name`.
async fn setup(app: &axum::Router, t2_settings: Value, filter: Value) {
    for (ix, settings) in [("t1", json!({})), ("t2", t2_settings)] {
        let (st, body) = call(
            app,
            "PUT",
            &format!("/{ix}"),
            json!({
                "settings": settings,
                "mappings": {"properties": {"name": {"type": "keyword"}}}
            }),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "create {ix}: {body}");
        for (id, name) in [("0", "ax"), ("1", "b")] {
            let (st, body) = call(
                app,
                "PUT",
                &format!("/{ix}/_doc/{ix}-{id}?refresh=true"),
                json!({"name": name}),
            )
            .await;
            assert!(st.is_success(), "index {ix}/{id}: {body}");
        }
    }
    let (st, body) = call(
        app,
        "POST",
        "/_aliases",
        json!({"actions": [
            {"add": {"index": "t1", "alias": "ali"}},
            {"add": {"index": "t2", "alias": "ali", "filter": filter}}
        ]}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "aliases: {body}");
}

async fn search(app: &axum::Router, index: &str, body: Value) -> (StatusCode, Value) {
    call(app, "POST", &format!("/{index}/_search"), body).await
}

#[tokio::test]
async fn expensive_alias_filter_is_refused_when_expensive_queries_are_off() {
    let (app, _dir) = app().await;
    setup(&app, json!({}), json!({"wildcard": {"name": "*x*"}})).await;
    // Sanity: with expensive queries allowed the alias answers t1's two docs
    // plus t2's `ax`.
    let (st, body) = search(&app, "ali", json!({"query": {"match_all": {}}})).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["hits"]["total"]["value"], 3, "{body}");

    let (st, body) = call(
        &app,
        "PUT",
        "/_cluster/settings",
        json!({"persistent": {"search.allow_expensive_queries": false}}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "cluster settings: {body}");

    // The user's own query is cheap; the alias filter is a wildcard on a
    // keyword field. ES builds the alias filter into the shard query and
    // refuses it.
    let (st, body) = search(&app, "ali", json!({"query": {"match_all": {}}})).await;
    assert_eq!(
        st,
        StatusCode::BAD_REQUEST,
        "expected 400, got {st}: {body}"
    );
    assert!(
        body.to_string().contains("allow_expensive_queries"),
        "reason should name the setting: {body}"
    );
    // The concrete index, which carries no filter, still answers.
    let (st, body) = search(&app, "t1", json!({"query": {"match_all": {}}})).await;
    assert_eq!(st, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn alias_filter_exists_on_source_is_refused() {
    let (app, _dir) = app().await;
    setup(&app, json!({}), json!({"exists": {"field": "_source"}})).await;
    let (st, body) = search(&app, "ali", json!({"query": {"match_all": {}}})).await;
    assert_eq!(
        st,
        StatusCode::BAD_REQUEST,
        "expected 400, got {st}: {body}"
    );
    assert!(
        body.to_string().contains("_source field is not searchable"),
        "{body}"
    );
}

#[tokio::test]
async fn alias_filter_on_seq_no_is_refused_when_seq_no_is_disabled() {
    let (app, _dir) = app().await;
    setup(
        &app,
        json!({"index": {"disable_sequence_numbers": true}}),
        json!({"range": {"_seq_no": {"gte": 0}}}),
    )
    .await;
    let (st, body) = search(&app, "ali", json!({"query": {"match_all": {}}})).await;
    assert_eq!(
        st,
        StatusCode::BAD_REQUEST,
        "expected 400, got {st}: {body}"
    );
    assert!(
        body.to_string().contains("_seq_no cannot be queried"),
        "{body}"
    );
}

#[tokio::test]
async fn alias_filter_ids_over_the_members_result_window_is_refused() {
    let (app, _dir) = app().await;
    setup(
        &app,
        json!({"index": {"max_result_window": 2}}),
        json!({"ids": {"values": ["t2-0", "t2-1", "x", "y"]}}),
    )
    .await;
    // `size: 1` keeps the page itself inside t2's window of 2, so the only
    // thing over the limit is the filter's four ids.
    let (st, body) = search(&app, "ali", json!({"query": {"match_all": {}}, "size": 1})).await;
    assert_eq!(
        st,
        StatusCode::BAD_REQUEST,
        "expected 400, got {st}: {body}"
    );
    assert!(
        body.to_string().contains("Too many ids specified"),
        "{body}"
    );
}

#[tokio::test]
async fn explain_through_a_filtered_alias_describes_the_filter() {
    let (app, _dir) = app().await;
    setup(&app, json!({}), json!({"term": {"name": "ax"}})).await;
    let (st, body) = search(
        &app,
        "ali",
        json!({"query": {"match_all": {}}, "explain": true, "size": 10}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    let hits = body["hits"]["hits"].as_array().cloned().unwrap_or_default();
    assert_eq!(hits.len(), 3, "{body}");
    for hit in &hits {
        let explanation = hit["_explanation"].to_string();
        let filtered = explanation.contains("filter: weight(name:");
        match hit["_index"].as_str() {
            Some("t2") => assert!(filtered, "t2 hit must explain its alias filter: {hit}"),
            _ => assert!(!filtered, "t1 hit must not carry t2's filter: {hit}"),
        }
    }
}

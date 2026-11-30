//! Issue #3487: a `match` on a `boolean` field inside `constant_score.filter`
//! or `bool.filter` matched nothing until the first `_flush`, and `_count`
//! disagreed with `_search`. Index `b` holds three docs (`active`: true,
//! false, true).
//!
//! ```text
//! index    query                                         _search  _count   after _flush
//! dynamic  match {active: true}                          2        2        2 / 2
//! dynamic  constant_score.filter.match {active: true}    0        0        2 / 2
//! dynamic  bool.filter [match {active: true}]            0        0        2 / 2
//! mapped   constant_score.filter.match {active: true}    2        0        2 / 2
//! mapped   bool.filter [match {active: true}]            2        0        2 / 2
//! ```
//!
//! Two causes. The wrapped clause is answered by the stored-doc scan, whose
//! `Match` arm had no case for a JSON boolean doc value (#3178 added it). And
//! the API-layer `match` to `term` rewrite reads only the explicit mapping,
//! so it never saw a dynamically mapped boolean; the engine answered the
//! clause as a tokenised `match` instead of the exact `term` ES runs.
//!
//! Every spelling of the value (`true`, `"true"`, `{"query": "true"}`) must
//! give ES's answer on `_search` and `_count`, mapped and dynamic, before and
//! after `_flush`.
#![allow(
    clippy::disallowed_methods,
    reason = "integration test; the #1122 rule (engine/clippy.toml) guards the shipped node"
)]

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

async fn send(
    app: &axum::Router,
    method: &str,
    path: &str,
    ctype: &str,
    body: String,
) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(path);
    if !body.is_empty() {
        req = req.header("content-type", ctype);
    }
    let response = app
        .clone()
        .oneshot(req.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// Index `b` with `active` true / false / true. `mapped` declares `active` as
/// `boolean`; otherwise the field is inferred from the first document.
async fn seeded(mapped: bool) -> (axum::Router, tempfile::TempDir) {
    let (app, dir) = app().await;
    if mapped {
        let (st, body) = send(
            &app,
            "PUT",
            "/b",
            "application/json",
            json!({"mappings": {"properties": {"active": {"type": "boolean"}}}}).to_string(),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "create index: {body}");
    }
    let ndjson = "{\"index\":{\"_id\":\"1\"}}\n{\"active\":true}\n\
                  {\"index\":{\"_id\":\"2\"}}\n{\"active\":false}\n\
                  {\"index\":{\"_id\":\"3\"}}\n{\"active\":true}\n";
    let (st, body) = send(
        &app,
        "POST",
        "/b/_bulk?refresh=true",
        "application/x-ndjson",
        ndjson.to_string(),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "bulk index: {body}");
    assert_eq!(body["errors"], json!(false), "bulk errors: {body}");
    (app, dir)
}

async fn total(app: &axum::Router, path: &str, query: &Value) -> (StatusCode, Value) {
    let (st, resp) = send(
        app,
        "POST",
        path,
        "application/json",
        json!({ "query": query }).to_string(),
    )
    .await;
    let got = if path.ends_with("_count") {
        resp["count"].clone()
    } else {
        resp["hits"]["total"]["value"].clone()
    };
    (st, got)
}

/// `match {active: <spelling>}` for every accepted spelling of `value`.
fn match_clauses(value: bool) -> Vec<Value> {
    let text = value.to_string();
    vec![
        json!({"match": {"active": value}}),
        json!({"match": {"active": text}}),
        json!({"match": {"active": {"query": text}}}),
        json!({"match": {"active": {"query": value}}}),
    ]
}

/// The clause wrapped the ways #3487 reports (`constant_score.filter`,
/// `bool.filter`), plus the other `bool` slots and the bare clause so a
/// regression in any of them is named. The flag is whether the wrapper keeps
/// the docs the clause matches (`false`: it keeps the others).
fn wrapped(clause: &Value) -> Vec<(&'static str, Value, bool)> {
    vec![
        ("bare match", clause.clone(), true),
        (
            "constant_score.filter",
            json!({"constant_score": {"filter": clause}}),
            true,
        ),
        ("bool.filter", json!({"bool": {"filter": [clause]}}), true),
        ("bool.must", json!({"bool": {"must": [clause]}}), true),
        (
            "bool.should",
            json!({"bool": {"should": [clause], "minimum_should_match": 1}}),
            true,
        ),
        (
            "bool.must_not",
            json!({"bool": {"must_not": [clause]}}),
            false,
        ),
    ]
}

/// ES answers 2 (`true`) or 1 (`false`) for every row, on both endpoints, in
/// both phases, however the value is spelled.
async fn check_all(app: &axum::Router, index_kind: &str, phase: &str) {
    for value in [true, false] {
        let docs_matching: u64 = if value { 2 } else { 1 };
        for clause in match_clauses(value) {
            for (shape, query, keeps_matches) in wrapped(&clause) {
                let want = if keeps_matches {
                    docs_matching
                } else {
                    3 - docs_matching
                };
                for path in ["/b/_search", "/b/_count"] {
                    let (st, got) = total(app, path, &query).await;
                    assert_eq!(
                        st,
                        StatusCode::OK,
                        "{index_kind} {phase} {path} {shape} {query}: {got}"
                    );
                    assert_eq!(
                        got,
                        json!(want),
                        "{index_kind} {phase} {path} {shape} {query}"
                    );
                }
            }
        }
    }
}

async fn flush(app: &axum::Router) {
    let (st, body) = send(app, "POST", "/b/_flush", "application/json", String::new()).await;
    assert_eq!(st, StatusCode::OK, "flush: {body}");
}

/// A debug build's frames for these requests come close to the 2 MiB stack
/// `#[tokio::test]` gives its threads, so each test sizes its own, as
/// `script_limits_http.rs` does.
fn run_sized<F>(fut: F)
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    const STACK_BYTES: usize = 8 * 1024 * 1024;
    std::thread::Builder::new()
        .stack_size(STACK_BYTES)
        .spawn(move || {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_stack_size(STACK_BYTES)
                .enable_all()
                .build()
                .expect("test runtime")
                .block_on(fut)
        })
        .expect("spawn test thread")
        .join()
        .expect("test thread panicked");
}

#[test]
fn boolean_match_in_filter_context_dynamic_mapping() {
    run_sized(async {
        let (app, _dir) = seeded(false).await;
        check_all(&app, "dynamic", "before _flush").await;
        flush(&app).await;
        check_all(&app, "dynamic", "after _flush").await;
    });
}

#[test]
fn boolean_match_in_filter_context_explicit_mapping() {
    run_sized(async {
        let (app, _dir) = seeded(true).await;
        check_all(&app, "mapped", "before _flush").await;
        flush(&app).await;
        check_all(&app, "mapped", "after _flush").await;
    });
}

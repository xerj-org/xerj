//! Issue #3764 item 7: a `boolean` field accepts exactly `true` / `false`.
//!
//! ES builds a term from the whole query value on a boolean field
//! (`BooleanFieldMapper.indexedValueForSearch`), and a value that is not
//! exactly `true` or `false` is refused. A lenient clause (a JSON `match` with
//! `lenient: true`, and `query_string` when it names no `default_field`) turns
//! the refusal into "matches nothing"; a strict one is a 400 (#3511).
//!
//! The engine used to tokenise the value with a case-folding analyzer, so
//! `"TRUE"` was `true` and matched every `true` doc. #3178 made the JSON
//! `match` rewrite exact, but that rewrite reads only the explicit mapping
//! and never sees `query_string`, which lowers to the same `Match` node
//! inside the parser. The engine answers it now, on the one node every
//! spelling lowers to, so a dynamically mapped boolean and `query_string`
//! agree with ES too.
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

/// Index `p`: `active` true on docs 1 and 3, false on 2 and 4; `tag` red on
/// 1 and 2, blue on 3 and 4. `mapped` declares both fields; otherwise the
/// engine infers them.
async fn seeded(mapped: bool) -> (axum::Router, tempfile::TempDir) {
    let (app, dir) = app().await;
    if mapped {
        let (st, body) = send(
            &app,
            "PUT",
            "/p",
            "application/json",
            json!({"mappings": {"properties": {
                "active": {"type": "boolean"},
                "tag": {"type": "keyword"}
            }}})
            .to_string(),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "create index: {body}");
    }
    let ndjson = "{\"index\":{\"_id\":\"1\"}}\n{\"active\":true,\"tag\":\"red\"}\n\
                  {\"index\":{\"_id\":\"2\"}}\n{\"active\":false,\"tag\":\"red\"}\n\
                  {\"index\":{\"_id\":\"3\"}}\n{\"active\":true,\"tag\":\"blue\"}\n\
                  {\"index\":{\"_id\":\"4\"}}\n{\"active\":false,\"tag\":\"blue\"}\n";
    let (st, body) = send(
        &app,
        "POST",
        "/p/_bulk?refresh=true",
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

fn qs(query: &str) -> Value {
    json!({"query_string": {"query": query}})
}

fn lenient_match(value: &str) -> Value {
    json!({"match": {"active": {"query": value, "lenient": true}}})
}

/// Exact spellings match, any other spelling matches nothing, and a clause
/// that refuses the value inside a compound query behaves as an empty clause
/// (`NOT` of it keeps every doc, as `MatchNoDocsQuery` does in ES).
fn lenient_cases() -> Vec<(String, Value, u64)> {
    let mut cases: Vec<(String, Value, u64)> = vec![
        ("qs active:true".into(), qs("active:true"), 2),
        ("qs active:false".into(), qs("active:false"), 2),
        ("qs active:TRUE".into(), qs("active:TRUE"), 0),
        ("qs active:True".into(), qs("active:True"), 0),
        ("qs active:FALSE".into(), qs("active:FALSE"), 0),
        (
            "qs tag:red AND active:true".into(),
            qs("tag:red AND active:true"),
            1,
        ),
        (
            "qs tag:red AND active:TRUE".into(),
            qs("tag:red AND active:TRUE"),
            0,
        ),
        (
            "qs tag:red OR active:TRUE".into(),
            qs("tag:red OR active:TRUE"),
            2,
        ),
        (
            "qs active:true OR active:TRUE".into(),
            qs("active:true OR active:TRUE"),
            2,
        ),
        ("qs NOT active:TRUE".into(), qs("NOT active:TRUE"), 4),
        ("qs NOT active:true".into(), qs("NOT active:true"), 2),
        (
            "qs default_field active, lenient, TRUE".into(),
            json!({"query_string": {"query": "TRUE", "default_field": "active", "lenient": true}}),
            0,
        ),
        (
            "qs default_field active, lenient, true".into(),
            json!({"query_string": {"query": "true", "default_field": "active", "lenient": true}}),
            2,
        ),
    ];
    for value in ["true", "false"] {
        cases.push((format!("lenient match {value}"), lenient_match(value), 2));
    }
    for value in ["TRUE", "True", "tRuE", "FALSE", "False"] {
        cases.push((format!("lenient match {value}"), lenient_match(value), 0));
        cases.push((
            format!("bool.filter lenient match {value}"),
            json!({"bool": {"filter": [lenient_match(value)]}}),
            0,
        ));
        cases.push((
            format!("constant_score lenient match {value}"),
            json!({"constant_score": {"filter": lenient_match(value)}}),
            0,
        ));
        cases.push((
            format!("tag:red must + lenient match {value}"),
            json!({"bool": {"must": [{"term": {"tag": "red"}}, lenient_match(value)]}}),
            0,
        ));
    }
    cases
}

async fn check_lenient_cases(app: &axum::Router, kind: &str, phase: &str) {
    for (label, query, want) in lenient_cases() {
        for path in ["/p/_search", "/p/_count"] {
            let (st, got) = total(app, path, &query).await;
            assert_eq!(st, StatusCode::OK, "{kind} {phase} {path} {label}: {got}");
            assert_eq!(got, json!(want), "{kind} {phase} {path} {label}");
        }
    }
}

/// Without `lenient`, a value that is not exactly `true` / `false` is ES's
/// 400, wherever the clause sits, on a mapped and on a dynamic boolean alike.
async fn check_strict_cases(app: &axum::Router, kind: &str, phase: &str) {
    let strict = |value: &str| json!({"match": {"active": {"query": value}}});
    for value in ["TRUE", "True", "FALSE", "yes"] {
        for (label, query) in [
            ("match", strict(value)),
            ("bool.filter", json!({"bool": {"filter": [strict(value)]}})),
            (
                "constant_score",
                json!({"constant_score": {"filter": strict(value)}}),
            ),
        ] {
            for path in ["/p/_search", "/p/_count"] {
                let (st, got) = total(app, path, &query).await;
                assert_eq!(
                    st,
                    StatusCode::BAD_REQUEST,
                    "{kind} {phase} {path} strict {label} {value}: {got}"
                );
            }
        }
    }
}

async fn flush(app: &axum::Router) {
    let (st, body) = send(app, "POST", "/p/_flush", "application/json", String::new()).await;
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
fn boolean_values_are_exact_on_a_mapped_field() {
    run_sized(async {
        let (app, _dir) = seeded(true).await;
        check_lenient_cases(&app, "mapped", "before _flush").await;
        check_strict_cases(&app, "mapped", "before _flush").await;
        flush(&app).await;
        check_lenient_cases(&app, "mapped", "after _flush").await;
        check_strict_cases(&app, "mapped", "after _flush").await;
    });
}

#[test]
fn boolean_values_are_exact_on_a_dynamically_mapped_field() {
    run_sized(async {
        let (app, _dir) = seeded(false).await;
        check_lenient_cases(&app, "dynamic", "before _flush").await;
        check_strict_cases(&app, "dynamic", "before _flush").await;
        flush(&app).await;
        check_lenient_cases(&app, "dynamic", "after _flush").await;
        check_strict_cases(&app, "dynamic", "after _flush").await;
    });
}

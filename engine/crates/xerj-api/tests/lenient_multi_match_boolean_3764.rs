//! Issue #3764: a lenient `multi_match` on a `boolean` field whose text is not
//! exactly `true` or `false`.
//!
//! A boolean field reads its query text as exactly `true` or `false`
//! (`BooleanFieldMapper.indexedValueForSearch`, read for semantics only). Any
//! other text (`TRUE`, `True`, `true false`) cannot build a term, and a lenient
//! clause turns that refusal into "this field matches nothing"; a strict one is
//! a 400 (#3511). #3782 made `match` and `match_phrase` exact. A `multi_match`
//! never lowers to those nodes: the stored-doc scan case-folded its text, so
//! before a `_flush` a lenient `multi_match` "TRUE" matched every `true` doc,
//! and the answer changed at `_flush`.
//!
//! Expected: each boolean field that cannot read the text drops out of the
//! clause, the other fields answer as before, and a clause left with no field
//! matches nothing. Every case runs on `_search` and `_count`, on a mapped and
//! on a dynamically mapped boolean, before and after `_flush`.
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

/// Index `p`: `active` is true on docs 1 and 3, false on 2 and 4; `tag` is
/// red on 1 and 2, blue on 3 and 4; `title` is text, and only doc 3's title
/// holds the word `true`. `mapped` declares the fields (`boolean`, `keyword`,
/// `text`); otherwise the engine infers them.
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
                "tag": {"type": "keyword"},
                "title": {"type": "text"}
            }}})
            .to_string(),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "create index: {body}");
    }
    let ndjson = "{\"index\":{\"_id\":\"1\"}}\n\
                  {\"active\":true,\"tag\":\"red\",\"title\":\"red apple\"}\n\
                  {\"index\":{\"_id\":\"2\"}}\n\
                  {\"active\":false,\"tag\":\"red\",\"title\":\"green pear\"}\n\
                  {\"index\":{\"_id\":\"3\"}}\n\
                  {\"active\":true,\"tag\":\"blue\",\"title\":\"a true story\"}\n\
                  {\"index\":{\"_id\":\"4\"}}\n\
                  {\"active\":false,\"tag\":\"blue\",\"title\":\"blue sky\"}\n";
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

fn mm(query: &str, fields: &[&str]) -> Value {
    json!({"multi_match": {"query": query, "fields": fields, "lenient": true}})
}

fn mm_typed(query: &str, fields: &[&str], kind: &str) -> Value {
    json!({"multi_match": {"query": query, "fields": fields, "type": kind, "lenient": true}})
}

/// Text a boolean field cannot read: that field drops out and the others
/// answer. `title` holds `true` only on doc 3, so `TRUE` over `active` and
/// `title` is doc 3 alone.
fn unreadable_cases() -> Vec<(String, Value, u64)> {
    let mut cases: Vec<(String, Value, u64)> = Vec::new();
    for value in [
        "TRUE",
        "True",
        "tRuE",
        "FALSE",
        "False",
        "true false",
        "yes",
    ] {
        cases.push((format!("[active] {value}"), mm(value, &["active"]), 0));
        cases.push((format!("[active^2] {value}"), mm(value, &["active^2"]), 0));
        cases.push((format!("[act*] {value}"), mm(value, &["act*"]), 0));
    }
    cases.extend([
        (
            "[active, tag] TRUE".into(),
            mm("TRUE", &["active", "tag"]),
            0,
        ),
        ("[active, tag] red".into(), mm("red", &["active", "tag"]), 2),
        (
            "[active^2, tag^3] red".into(),
            mm("red", &["active^2", "tag^3"]),
            2,
        ),
        (
            "[active, title] TRUE".into(),
            mm("TRUE", &["active", "title"]),
            1,
        ),
        (
            "[active^2, tag, title] True".into(),
            mm("True", &["active^2", "tag", "title"]),
            1,
        ),
        (
            "most_fields [active, title] TRUE".into(),
            mm_typed("TRUE", &["active", "title"], "most_fields"),
            1,
        ),
        (
            "cross_fields [active] TRUE".into(),
            mm_typed("TRUE", &["active"], "cross_fields"),
            0,
        ),
        (
            "phrase [active] TRUE".into(),
            mm_typed("TRUE", &["active"], "phrase"),
            0,
        ),
        (
            "phrase_prefix [active] TRUE".into(),
            mm_typed("TRUE", &["active"], "phrase_prefix"),
            0,
        ),
        (
            "cross_fields [active, title] TRUE".into(),
            mm_typed("TRUE", &["active", "title"], "cross_fields"),
            1,
        ),
        // `simple_query_string` lowers a term over several fields to a
        // `multi_match` and carries `lenient` along.
        (
            "simple_query_string [active, title] TRUE".into(),
            json!({"simple_query_string": {
                "query": "TRUE",
                "fields": ["active", "title"],
                "lenient": true
            }}),
            1,
        ),
        (
            "bool.filter [active^2, tag] True".into(),
            json!({"bool": {"filter": [mm("True", &["active^2", "tag"])]}}),
            0,
        ),
        (
            "constant_score [active] TRUE".into(),
            json!({"constant_score": {"filter": mm("TRUE", &["active"])}}),
            0,
        ),
        (
            "tag:red must + [active] TRUE".into(),
            json!({"bool": {"must": [{"term": {"tag": "red"}}, mm("TRUE", &["active"])]}}),
            0,
        ),
        (
            "tag:red should + [active] TRUE".into(),
            json!({"bool": {"should": [{"term": {"tag": "red"}}, mm("TRUE", &["active"])]}}),
            2,
        ),
        (
            "must_not [active] TRUE".into(),
            json!({"bool": {"must_not": [mm("TRUE", &["active"])]}}),
            4,
        ),
    ]);
    cases
}

/// Exact `true` / `false` on the boolean field, which already matched before
/// this change and must keep matching.
fn exact_cases() -> Vec<(String, Value, u64)> {
    vec![
        ("[active] true".into(), mm("true", &["active"]), 2),
        ("[active] false".into(), mm("false", &["active"]), 2),
        ("[active^2] true".into(), mm("true", &["active^2"]), 2),
        ("[act*] false".into(), mm("false", &["act*"]), 2),
        (
            "[active, tag] true".into(),
            mm("true", &["active", "tag"]),
            2,
        ),
        (
            "[active, title] true".into(),
            mm("true", &["active", "title"]),
            2,
        ),
        (
            "tag:red must + [active] true".into(),
            json!({"bool": {"must": [{"term": {"tag": "red"}}, mm("true", &["active"])]}}),
            1,
        ),
    ]
}

/// Every case on `_search` and `_count`; a mismatch is recorded in `failed`
/// rather than stopping the run, so one run lists every case that is wrong.
async fn check_cases(
    app: &axum::Router,
    cases: Vec<(String, Value, u64)>,
    at: &str,
    failed: &mut Vec<String>,
) {
    for (label, query, want) in cases {
        for path in ["/p/_search", "/p/_count"] {
            let (st, got) = total(app, path, &query).await;
            if st != StatusCode::OK || got != json!(want) {
                failed.push(format!("{at} {path} {label}: {st} {got}, want 200 {want}"));
            }
        }
    }
}

/// Without `lenient`, text a boolean field cannot read is ES's 400, with or
/// without a `^boost` and beside another field.
async fn check_strict_cases(app: &axum::Router, at: &str, failed: &mut Vec<String>) {
    for fields in [vec!["active"], vec!["active^2"], vec!["active", "tag"]] {
        let query = json!({"multi_match": {"query": "TRUE", "fields": fields}});
        for path in ["/p/_search", "/p/_count"] {
            let (st, got) = total(app, path, &query).await;
            if st != StatusCode::BAD_REQUEST {
                failed.push(format!(
                    "{at} {path} strict {fields:?}: {st} {got}, want 400"
                ));
            }
        }
    }
}

/// Seed `p`, run every case before `_flush` and again after it, and fail
/// with the full list of wrong answers.
async fn run_all(mapped: bool) {
    let kind = if mapped { "mapped" } else { "dynamic" };
    let (app, _dir) = seeded(mapped).await;
    let mut failed = Vec::new();
    for phase in ["before _flush", "after _flush"] {
        if phase == "after _flush" {
            flush(&app).await;
        }
        let at = format!("{kind} {phase}");
        check_cases(&app, unreadable_cases(), &at, &mut failed).await;
        check_cases(&app, exact_cases(), &at, &mut failed).await;
        check_strict_cases(&app, &at, &mut failed).await;
    }
    assert!(
        failed.is_empty(),
        "{} wrong answers:\n{}",
        failed.len(),
        failed.join("\n")
    );
}

async fn flush(app: &axum::Router) {
    let (st, body) = send(app, "POST", "/p/_flush", "application/json", String::new()).await;
    assert_eq!(st, StatusCode::OK, "flush: {body}");
}

/// A debug build's frames for these requests come close to the 2 MiB stack
/// `#[tokio::test]` gives its threads, so each test sizes its own, as
/// `boolean_exact_spelling_3764.rs` does.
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
fn lenient_multi_match_skips_an_unreadable_mapped_boolean() {
    run_sized(run_all(true));
}

#[test]
fn lenient_multi_match_skips_an_unreadable_dynamic_boolean() {
    run_sized(run_all(false));
}

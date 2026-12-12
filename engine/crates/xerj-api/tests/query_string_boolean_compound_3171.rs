//! Issue #3171: a boolean field works alone in `query_string` but matches
//! nothing once combined with another clause. Index `p` with `active` mapped
//! `boolean` and 300 docs (163 with `active: false`, 41 of those with
//! `tag: red`):
//!
//! ```text
//! query_string "active:false"                 163
//! query_string "tag:red"                       77
//! query_string "tag:red AND active:false"       0    (41 in the data)
//! query_string "NOT active:true"              300    (163)
//! query_string "active:false OR tag:red"       77    (199)
//! ```
//!
//! Root cause: in `es_compat.rs`, `match` on numeric and boolean fields is
//! rewritten to an exact `term`, except when the clause is `lenient` and its
//! value does not parse as a number (`lenient_non_numeric`, from #1284).
//! That exemption was meant for numeric fields, but `"true"` and `"false"`
//! never parse as numbers, so every lenient boolean clause stays a `match`.
//! `query_string` without `default_field` is lenient by default, so the
//! boolean clause inside a compound query stays a `match`, which matches
//! nothing there. Elasticsearch 8.x returns the combined counts.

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

async fn seeded() -> (axum::Router, tempfile::TempDir) {
    let (app, dir) = app().await;
    let (st, body) = send(
        &app,
        "PUT",
        "/p",
        "application/json",
        json!({"mappings": {"properties": {
            "active": {"type": "boolean"},
            "tag": {"type": "keyword"},
            "n": {"type": "long"}
        }}})
        .to_string(),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "create index: {body}");
    // 300 docs: 41 active:false/tag:red/n:1, 122 active:false/tag:blue,
    // 36 active:true/tag:red, 101 active:true/tag:blue (n:2 elsewhere).
    let mut ndjson = String::new();
    let mut id = 0;
    for (count, active, tag, n) in [
        (41, false, "red", 1),
        (122, false, "blue", 2),
        (36, true, "red", 2),
        (101, true, "blue", 2),
    ] {
        for _ in 0..count {
            id += 1;
            ndjson.push_str(&format!(
                "{{\"index\":{{\"_id\":\"{id}\"}}}}\n{{\"active\":{active},\"tag\":\"{tag}\",\"n\":{n}}}\n"
            ));
        }
    }
    let (st, body) = send(
        &app,
        "POST",
        "/p/_bulk?refresh=true",
        "application/x-ndjson",
        ndjson,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "bulk index: {body}");
    assert_eq!(body["errors"], json!(false), "bulk errors: {body}");
    (app, dir)
}

async fn hits(app: &axum::Router, path: &str, query: &Value) -> (StatusCode, Value) {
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

/// #3487: filters can take the stored-document scan before the first flush.
/// Exercise both that path and the exact-value rewrite for explicit mappings.
#[test]
fn boolean_match_filters_across_flush() {
    check_boolean_filters(vec![
        (json!(true), 2),
        (json!("true"), 2),
        (json!({"query": "true"}), 2),
        (json!(false), 1),
        (json!("false"), 1),
    ]);
}

#[test]
fn lenient_boolean_filters_require_exact_values() {
    check_boolean_filters(vec![
        (json!({"query": "abc", "lenient": true}), 0),
        (json!({"query": "TRUE", "lenient": true}), 0),
        (json!({"query": "not false", "lenient": true}), 0),
    ]);
}

fn check_boolean_filters(cases: Vec<(Value, u64)>) {
    let mut queries = Vec::new();
    for (value, want) in cases {
        let clause = json!({"match": {"active": value}});
        queries.push((json!({"constant_score": {"filter": clause}}), want));
        queries.push((json!({"bool": {"filter": [clause]}}), want));
    }
    check_boolean_queries(queries);
}

/// Quoted query_string clauses lower to MatchPhrase, not Match (#3487).
#[test]
fn lenient_quoted_boolean_queries_require_exact_values() {
    let mut cases = Vec::new();
    for (value, want) in [
        ("TRUE", 0),
        ("FALSE", 0),
        ("not false", 0),
        ("true", 2),
        ("false", 1),
    ] {
        let clause = json!({"query_string": {
            "query": format!(r#"active:"{value}""#), "lenient": true
        }});
        let filtered = json!({"constant_score": {"filter": clause}});
        cases.push((clause, want));
        cases.push((filtered, want));
    }
    check_boolean_queries(cases);
}

#[test]
fn lenient_multi_match_skips_invalid_boolean_fields() {
    check_boolean_queries(vec![
        (
            json!({"multi_match": {"query": "TRUE", "fields": ["active"], "lenient": true}}),
            0,
        ),
        (
            json!({"multi_match": {"query": "FALSE", "fields": ["active^2"], "lenient": true}}),
            0,
        ),
        // Only the inactive document contains "true" in its text field.
        (
            json!({"multi_match": {"query": "TRUE", "fields": ["active^2", "note"], "lenient": true}}),
            1,
        ),
        (
            json!({"multi_match": {"query": "true", "fields": ["active"], "lenient": true}}),
            2,
        ),
    ]);
}

fn check_boolean_queries(cases: Vec<(Value, u64)>) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_stack_size(4 * 1024 * 1024)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(rt.spawn(async move {
        let (app, _dir) = app().await;
        for (index, mapping) in [
            ("dynamic", json!({})),
            (
                "mapped",
                json!({"mappings": {"properties": {"active": {"type": "boolean"}}}}),
            ),
        ] {
            let (st, body) = send(
                &app,
                "PUT",
                &format!("/{index}"),
                "application/json",
                mapping.to_string(),
            )
            .await;
            assert_eq!(st, StatusCode::OK, "create {index}: {body}");
            for (id, active) in [true, false, true].into_iter().enumerate() {
                let path = format!("/{index}/_doc/{id}");
                let (st, body) = send(
                    &app,
                    "PUT",
                    &path,
                    "application/json",
                    json!({"active": active, "note": if active { "other" } else { "true" }})
                        .to_string(),
                )
                .await;
                assert_eq!(st, StatusCode::CREATED, "{path}: {body}");
            }
            for phase in ["before", "after"] {
                if phase == "after" {
                    let path = format!("/{index}/_flush");
                    let (st, body) =
                        send(&app, "POST", &path, "application/json", String::new()).await;
                    assert_eq!(st, StatusCode::OK, "{path}: {body}");
                }
                for (query, want) in &cases {
                    for endpoint in ["_search", "_count"] {
                        let path = format!("/{index}/{endpoint}");
                        let (st, got) = hits(&app, &path, query).await;
                        assert_eq!(st, StatusCode::OK, "{phase} flush: {path} {query}");
                        assert_eq!(got, json!(*want), "{phase} flush: {path} {query}");
                    }
                }
            }
        }
    }))
    .unwrap();
}

/// The reported cases: a lone boolean clause works, but AND / NOT / OR
/// combinations return the wrong count. Checked twice: once with the docs
/// memtable-resident (stored-doc scan path) and once after `_flush`
/// (segment path), so the counts cannot change at flush.
#[tokio::test]
async fn boolean_field_combines_in_query_string() {
    let (app, _dir) = seeded().await;
    let cases = [
        (json!({"query_string": {"query": "active:false"}}), 163),
        (json!({"query_string": {"query": "tag:red"}}), 77),
        (
            json!({"query_string": {"query": "tag:red AND active:false"}}),
            41,
        ),
        // The parser lowers this to a lenient match after the API rewrite.
        (
            json!({"query_string": {"query": "tag:red AND active:TRUE", "lenient": true}}),
            0,
        ),
        (
            json!({"multi_match": {"query": "red", "fields": ["active", "tag^2"], "lenient": true}}),
            77,
        ),
        (json!({"query_string": {"query": "NOT active:true"}}), 163),
        (
            json!({"query_string": {"query": "active:false OR tag:red"}}),
            199,
        ),
        // The same shape as an explicit bool query, lenient and not.
        (
            json!({"bool": {"must": [
                {"match": {"tag": "red"}},
                {"match": {"active": {"query": "false", "lenient": true}}},
            ]}}),
            41,
        ),
        (
            json!({"bool": {"must": [
                {"match": {"tag": "red"}},
                {"match": {"active": "false"}},
            ]}}),
            41,
        ),
    ];
    check_cases(&app, &cases).await;
    let (st, body) = send(&app, "POST", "/p/_flush", "application/json", String::new()).await;
    assert_eq!(st, StatusCode::OK, "flush: {body}");
    check_cases(&app, &cases).await;
}

async fn check_cases(app: &axum::Router, cases: &[(Value, u64)]) {
    for (query, want) in cases {
        for path in ["/p/_count", "/p/_search"] {
            let (st, got) = hits(app, path, query).await;
            assert_eq!(st, StatusCode::OK, "{path} {query}");
            assert_eq!(got, json!(*want), "{path} {query}");
        }
    }
}

/// Keyword and integer fields still combine correctly, and the #1284
/// lenient exemption for numeric fields is unchanged: a lenient `match`
/// whose value is not a number stays a 200 with 0 hits.
#[tokio::test]
async fn numeric_lenient_and_other_fields_unchanged() {
    let (app, _dir) = seeded().await;
    for (query, want) in [
        (json!({"query_string": {"query": "tag:red AND n:1"}}), 41),
        (json!({"query_string": {"query": "n:1"}}), 41),
        (json!({"query_string": {"query": "n:abc"}}), 0),
        (
            json!({"match": {"n": {"query": "abc", "lenient": true}}}),
            0,
        ),
        // A lenient boolean clause with a value that is not a boolean
        // still answers 200 with 0 hits: the rewrite leaves it a
        // `match`, and the match predicate matches nothing.
        (
            json!({"match": {"active": {"query": "abc", "lenient": true}}}),
            0,
        ),
    ] {
        for path in ["/p/_count", "/p/_search"] {
            let (st, got) = hits(&app, path, &query).await;
            assert_eq!(st, StatusCode::OK, "{path} {query}");
            assert_eq!(got, json!(want), "{path} {query}");
        }
    }
    // Without `lenient`, a value that is not a boolean is a 400, as
    // in ES (#3511): the rewrite leaves it a `match` and the strict
    // typed-value check refuses it, on both endpoints.
    for strict in [
        json!({"match": {"active": "abc"}}),
        json!({"query_string": {"query": r#"active:"TRUE""#, "lenient": false}}),
        // The direct match_phrase DSL is always strict.
        json!({"match_phrase": {"active": {"query": "TRUE", "slop": 1}}}),
    ] {
        for path in ["/p/_count", "/p/_search"] {
            let (st, _got) = hits(&app, path, &strict).await;
            assert_eq!(st, StatusCode::BAD_REQUEST, "{path} {strict}");
        }
    }
}

/// Review follow-up: a lenient `match` on a boolean field whose value is a
/// mixed-case spelling (`"TRUE"`, `"True"`, `"FALSE"`) is not a boolean to
/// the engine, whose check is case-sensitive (`typed_value_error` in
/// `xerj-engine/src/index.rs` accepts exactly `true`/`false`, as ES's
/// `Booleans.parseBoolean` does). The rewrite used `eq_ignore_ascii_case`,
/// so it turned the clause into `term {active: "TRUE"}` and the request
/// failed with 400 "Can't parse boolean value [TRUE]". A lenient clause
/// must answer 200 with no hits instead, as ES does (its lenient `match`
/// turns the refused value into `MatchNoDocsQuery`), on `_search` and on
/// `_count` (which this PR routes through the same rewrite). Leaving the
/// clause a `match` is not enough: the engine's tokenizer case-folds
/// "TRUE" and matched all 137 `active: true` docs.
#[tokio::test]
async fn lenient_mixed_case_boolean_match_answers_no_hits() {
    let (app, _dir) = seeded().await;
    for value in ["TRUE", "True", "FALSE", "False"] {
        let query = json!({"match": {"active": {"query": value, "lenient": true}}});
        for path in ["/p/_search", "/p/_count"] {
            let (st, got) = hits(&app, path, &query).await;
            assert_eq!(st, StatusCode::OK, "{path} lenient {value}: {got}");
            assert_eq!(got, json!(0), "{path} lenient {value}");
        }
        // The same clause inside a compound query must not fail the
        // request either.
        let compound = json!({"bool": {"must": [
            {"term": {"tag": "red"}},
            {"match": {"active": {"query": value, "lenient": true}}}
        ]}});
        let (st, got) = hits(&app, "/p/_count", &compound).await;
        assert_eq!(st, StatusCode::OK, "compound lenient {value}: {got}");
        assert_eq!(got, json!(0), "compound lenient {value}");
    }
    // Without `lenient` the same value is still ES's 400 (#3511).
    let strict = json!({"match": {"active": {"query": "TRUE"}}});
    let (st, got) = hits(&app, "/p/_search", &strict).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "non-lenient TRUE: {got}");
    // Lowercase still rewrites to the exact term and counts as before.
    let query = json!({"match": {"active": {"query": "false", "lenient": true}}});
    let (st, got) = hits(&app, "/p/_count", &query).await;
    assert_eq!(st, StatusCode::OK, "{got}");
    assert_eq!(got, json!(163));
}

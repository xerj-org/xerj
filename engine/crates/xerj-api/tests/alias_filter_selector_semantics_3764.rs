//! Issue #3764 items 1, 4 and 5, from the review of #3185: how an index that
//! several selectors reach is filtered, and what the filter costs the query.
//!
//! * Item 4: an index selected through two filtered aliases
//!   (`index=fa,fb`) is filtered by BOTH filters ORed (`bool.should`,
//!   `minimum_should_match: 1`), as ES does and as `_reindex` already does.
//!   xerj ANDed them, so two aliases over disjoint slices answered nothing.
//! * Item 5: an index named directly, or through an unfiltered alias, and
//!   also through a filtered alias (`index=t,fa`) is not filtered: the
//!   caller asked for the whole index. xerj filtered it.
//! * Item 1: ES counts the clauses of the query the shard runs, which is the
//!   user query plus the alias filter ANDed onto it. xerj parsed them apart,
//!   so each stayed under `MAX_CLAUSE_COUNT` (1,024) while the query that ran
//!   did not, and `_search` answered 200 where `_count` (which builds one
//!   combined query) and ES answer 400 `too_many_clauses`.
//!
//! These go through the real HTTP routes: the selector resolution, the
//! per-member filter and the clause budget only meet there.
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

async fn call(app: &axum::Router, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
    let text = if body.is_null() {
        String::new()
    } else {
        body.to_string()
    };
    send(app, method, path, "application/json", text).await
}

/// Index `t` holds docs 1..=4 with `cat` a, b, c, d; index `u` holds docs 5
/// and 6 with `cat` a and z. Aliases: `fa` (t, `cat: a`), `fb` (t,
/// `cat: b`), `un` (t, no filter), `mix` (t with `cat: a`, u unfiltered).
async fn seed(app: &axum::Router) {
    for (index, docs) in [
        ("t", vec![("1", "a"), ("2", "b"), ("3", "c"), ("4", "d")]),
        ("u", vec![("5", "a"), ("6", "z")]),
    ] {
        let (st, body) = call(
            app,
            "PUT",
            &format!("/{index}"),
            json!({"mappings": {"properties": {"cat": {"type": "keyword"}}}}),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "create {index}: {body}");
        for (id, cat) in docs {
            let (st, body) = call(
                app,
                "POST",
                &format!("/{index}/_doc/{id}"),
                json!({"cat": cat}),
            )
            .await;
            assert_eq!(st, StatusCode::CREATED, "index doc {id}: {body}");
        }
        let (st, body) = call(app, "POST", &format!("/{index}/_refresh"), Value::Null).await;
        assert_eq!(st, StatusCode::OK, "refresh {index}: {body}");
    }
    let (st, body) = call(
        app,
        "POST",
        "/_aliases",
        json!({"actions": [
            {"add": {"index": "t", "alias": "fa", "filter": {"term": {"cat": "a"}}}},
            {"add": {"index": "t", "alias": "fb", "filter": {"term": {"cat": "b"}}}},
            {"add": {"index": "t", "alias": "un"}},
            {"add": {"index": "t", "alias": "mix", "filter": {"term": {"cat": "a"}}}},
            {"add": {"index": "u", "alias": "mix"}},
        ]}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "create aliases: {body}");
}

async fn ids_of(app: &axum::Router, selector: &str, query: &Value) -> Vec<String> {
    let (st, body) = call(
        app,
        "POST",
        &format!("/{selector}/_search"),
        json!({"query": query, "size": 50}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "_search {selector}: {body}");
    let mut ids: Vec<String> = body["hits"]["hits"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(|h| h["_id"].as_str().map(str::to_string))
        .collect();
    ids.sort();
    assert_eq!(
        body["hits"]["total"]["value"].as_u64(),
        Some(ids.len() as u64),
        "_search {selector}: total disagrees with the hits: {body}"
    );
    ids
}

async fn count_of(app: &axum::Router, selector: &str, query: &Value) -> u64 {
    let (st, body) = call(
        app,
        "POST",
        &format!("/{selector}/_count"),
        json!({"query": query}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "_count {selector}: {body}");
    body["count"].as_u64().unwrap_or(u64::MAX)
}

async fn msearch_total(app: &axum::Router, selector: &str, query: &Value) -> u64 {
    let ndjson = format!(
        "{}\n{}\n",
        json!({"index": selector}),
        json!({"query": query})
    );
    let (st, body) = send(app, "POST", "/_msearch", "application/x-ndjson", ndjson).await;
    assert_eq!(st, StatusCode::OK, "_msearch {selector}: {body}");
    assert_eq!(body["responses"][0]["status"], json!(200), "{body}");
    body["responses"][0]["hits"]["total"]["value"]
        .as_u64()
        .unwrap_or(u64::MAX)
}

fn strs(ids: &[&str]) -> Vec<String> {
    ids.iter().map(|s| s.to_string()).collect()
}

/// Every read path must agree on what a selector exposes.
async fn expect(app: &axum::Router, selector: &str, want: &[&str]) {
    let all = json!({"match_all": {}});
    assert_eq!(ids_of(app, selector, &all).await, strs(want), "{selector}");
    assert_eq!(
        count_of(app, selector, &all).await,
        want.len() as u64,
        "_count {selector}"
    );
    assert_eq!(
        msearch_total(app, selector, &all).await,
        want.len() as u64,
        "_msearch {selector}"
    );
}

/// Item 4. Two filters on the same index are a union: a document visible
/// through either alias is visible through the pair.
#[tokio::test]
async fn two_filtered_aliases_over_one_index_are_ored() {
    let (app, _dir) = app().await;
    seed(&app).await;

    expect(&app, "fa", &["1"]).await;
    expect(&app, "fb", &["2"]).await;
    expect(&app, "fa,fb", &["1", "2"]).await;
    expect(&app, "fb,fa", &["1", "2"]).await;

    // A filter that appears twice is one filter.
    expect(&app, "fa,fa", &["1"]).await;

    // The union is per index: `mix` filters `t` and leaves `u` whole, and the
    // second alias widens `t` only.
    expect(&app, "mix", &["1", "5", "6"]).await;
    expect(&app, "mix,fb", &["1", "2", "5", "6"]).await;
}

/// Item 5. Naming the index itself, or an alias that exposes all of it, asks
/// for the whole index; a filtered alias in the same expression cannot narrow
/// that.
#[tokio::test]
async fn a_directly_named_index_is_not_narrowed_by_a_filtered_alias() {
    let (app, _dir) = app().await;
    seed(&app).await;

    let whole_t = ["1", "2", "3", "4"];
    expect(&app, "t,fa", &whole_t).await;
    expect(&app, "fa,t", &whole_t).await;
    expect(&app, "fa,fb,t", &whole_t).await;
    // An alias with no filter is the same request as the index name.
    expect(&app, "fa,un", &whole_t).await;
    expect(&app, "un,fa,fb", &whole_t).await;
    // A wildcard that matches the index names it too.
    expect(&app, "t*,fa", &whole_t).await;
    expect(&app, "fa,*", &["1", "2", "3", "4", "5", "6"]).await;
    expect(&app, "_all", &["1", "2", "3", "4", "5", "6"]).await;
    // `u` is named directly, so `mix` keeps its filter on `t` only.
    expect(&app, "u,mix", &["1", "5", "6"]).await;
    expect(&app, "t,mix", &["1", "2", "3", "4", "5", "6"]).await;
}

/// The write paths resolve the selector the same way: a `_delete_by_query`
/// removes exactly what a `_search` over the same selector returns.
#[tokio::test]
async fn delete_by_query_follows_the_same_selector_semantics() {
    let (app, _dir) = app().await;
    seed(&app).await;
    let (st, body) = call(
        &app,
        "POST",
        "/fa,fb/_delete_by_query?refresh=true",
        json!({"query": {"match_all": {}}}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["deleted"], json!(2), "the union is deleted: {body}");
    expect(&app, "t", &["3", "4"]).await;

    let (app, _dir) = app_with_seed().await;
    let (st, body) = call(
        &app,
        "POST",
        "/t,fa/_delete_by_query?refresh=true",
        json!({"query": {"match_all": {}}}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(
        body["deleted"],
        json!(4),
        "naming the index deletes all of it: {body}"
    );
}

async fn app_with_seed() -> (axum::Router, tempfile::TempDir) {
    let (app, dir) = app().await;
    seed(&app).await;
    (app, dir)
}

/// A `bool.should` of `n` `term` clauses: `n` clauses against the budget.
fn wide_should(n: usize, field_value: &str) -> Value {
    let clauses: Vec<Value> = (0..n)
        .map(|i| json!({"term": {"cat": format!("{field_value}{i}")}}))
        .collect();
    json!({"bool": {"should": clauses}})
}

async fn status_of(app: &axum::Router, path: &str, query: &Value) -> (StatusCode, Value) {
    call(app, "POST", path, json!({"query": query})).await
}

/// Item 1. ES counts the combined shard query. A filter of 10 clauses and the
/// two clauses of the `bool` that joins it to the query cost 12; a user query
/// of 1,012 clauses is exactly at the cap with it and 1,013 is one over.
///
/// A query this wide is executed by the cases that stay under the cap, and a
/// debug build's frames for that overflow the 2 MiB stack `#[tokio::test]`
/// gives its threads, so the test sizes its own (as `script_limits_http.rs`
/// does).
#[test]
fn alias_filter_clauses_count_against_the_query_budget() {
    const STACK_BYTES: usize = 16 * 1024 * 1024;
    std::thread::Builder::new()
        .stack_size(STACK_BYTES)
        .spawn(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_stack_size(STACK_BYTES)
                .enable_all()
                .build()
                .expect("test runtime")
                .block_on(alias_filter_clauses_count_against_the_query_budget_body())
        })
        .expect("spawn test thread")
        .join()
        .expect("test thread panicked");
}

async fn alias_filter_clauses_count_against_the_query_budget_body() {
    let (app, _dir) = app().await;
    seed(&app).await;
    let (st, body) = call(
        &app,
        "POST",
        "/_aliases",
        json!({"actions": [
            {"add": {"index": "t", "alias": "wide", "filter": wide_should(10, "f")}},
            {"add": {"index": "t", "alias": "wide2", "filter": wide_should(10, "g")}},
        ]}),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "create alias: {body}");

    // 1,012 + 10 + 2 = 1,024: at the cap, so it runs, on every path.
    let at_cap = wide_should(1_012, "q");
    for path in ["/wide/_search", "/wide/_count"] {
        let (st, body) = status_of(&app, path, &at_cap).await;
        assert_eq!(st, StatusCode::OK, "{path} at the cap: {body}");
    }
    // One more clause is 1,025: refused on every path, as ES refuses it.
    let over_cap = wide_should(1_013, "q");
    for path in ["/wide/_search", "/wide/_count"] {
        let (st, body) = status_of(&app, path, &over_cap).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{path} over the cap: {body}");
        assert!(
            body.to_string().contains("too_many_clauses"),
            "{path}: the refusal is ES's own: {body}"
        );
    }
    let ndjson = format!(
        "{}\n{}\n",
        json!({"index": "wide"}),
        json!({"query": over_cap})
    );
    let (st, body) = send(&app, "POST", "/_msearch", "application/x-ndjson", ndjson).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["responses"][0]["status"], json!(400), "{body}");
    assert!(
        body["responses"][0]
            .to_string()
            .contains("too_many_clauses"),
        "_msearch item: {body}"
    );

    // The same query is fine against the index itself and against an alias
    // with no filter: the budget is the query the shard runs.
    for path in ["/t/_search", "/un/_search", "/t/_count", "/un/_count"] {
        let (st, body) = status_of(&app, path, &over_cap).await;
        assert_eq!(st, StatusCode::OK, "{path} without a filter: {body}");
    }
    // Naming the index beside the alias drops the filter, and its cost.
    let (st, body) = status_of(&app, "/t,wide/_search", &over_cap).await;
    assert_eq!(st, StatusCode::OK, "t,wide: {body}");

    // Two filters ORed are one `bool.should` filter: 2 + 10 + 10 clauses
    // beside the 2 that join it, so 1,012 - 12 = 1,000 clauses is at the cap
    // and 1,001 is over.
    let (st, body) = status_of(&app, "/wide,wide2/_search", &wide_should(1_000, "q")).await;
    assert_eq!(st, StatusCode::OK, "two filters at the cap: {body}");
    let (st, body) = status_of(&app, "/wide,wide2/_search", &wide_should(1_001, "q")).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "two filters over: {body}");
    let (st, body) = status_of(&app, "/wide,wide2/_count", &wide_should(1_001, "q")).await;
    assert_eq!(
        st,
        StatusCode::BAD_REQUEST,
        "two filters over, _count: {body}"
    );
}

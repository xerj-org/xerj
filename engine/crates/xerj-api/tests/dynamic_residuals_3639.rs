//! Issue #3639: dynamic mapping residuals after #3552.
//!
//! Covers all four residuals, verified BOTH before `_flush` (memtable) AND
//! after `_flush` (flushed segments), plus restart persistence for
//! `dynamic: runtime`:
//!
//! 1. Object-level `dynamic: false` under a `dynamic: true` root keeps new
//!    children in `_source` only (unmapped, unsearchable, excluded from
//!    aggs/fields/docvalue_fields/sort), inherited by undeclared nested
//!    objects, while a descendant with `dynamic: true` re-opens mapping.
//! 2. Under a `strict` root, an object setting `dynamic: true` accepts new
//!    fields AND exposes them in `GET _mapping` (and makes them searchable,
//!    aggregatable, and sortable).
//! 3. `dynamic: runtime` (root or object-level) registers new fields under
//!    `mappings.runtime` (NOT `mappings.properties`), does not index them
//!    into FTS or `.dv`, and keeps them queryable/aggregatable/sortable from
//!    `_source` with runtime-field types (`keyword` for strings, `long` /
//!    `double` / `boolean` / `date`), surviving reopen.
//! 4. Under a `dynamic: false` root, `filter`, `filters`, and
//!    `adjacency_matrix` aggregations plus `fields` and `docvalue_fields`
//!    (and `sort` with `unmapped_type`) mask unmapped fields so they cannot
//!    read `_source`.
#![allow(
    clippy::disallowed_methods,
    reason = "integration test; the #1122 rule (engine/clippy.toml) guards the shipped node"
)]

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

fn build_app_on(dir: &std::path::Path) -> axum::Router {
    let mut config = xerj_common::config::Config::default();
    config.server.data_dir = dir.to_string_lossy().into_owned();
    config.storage.wal_sync = xerj_common::config::WalSync::Async;
    let metrics = xerj_common::metrics::Metrics::new().expect("metrics");
    let engine = xerj_engine::Engine::new(config.clone()).expect("engine");
    let state = xerj_api::state::AppState::new(config, engine, metrics);
    xerj_api::router::build_es_compat_router(state)
}

async fn app() -> (axum::Router, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let router = build_app_on(dir.path());
    (router, dir)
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

async fn ok_json(app: &axum::Router, method: &str, path: &str, body: Value) -> Value {
    let (st, resp) = send(app, method, path, "application/json", body.to_string()).await;
    assert!(
        st.is_success(),
        "{method} {path} expected 2xx, got {st}: {resp}"
    );
    resp
}

async fn search_hits(app: &axum::Router, index: &str, body: Value) -> Value {
    ok_json(app, "POST", &format!("/{index}/_search"), body).await
}

fn hit_total(resp: &Value) -> u64 {
    resp["hits"]["total"]["value"]
        .as_u64()
        .expect("hits.total.value")
}

// ── Bullet 1: object with `dynamic: false` under a `dynamic: true` root ─────

#[tokio::test]
async fn object_dynamic_false_under_true_root_keeps_new_fields_unmapped_before_and_after_flush() {
    let (app, _dir) = app().await;

    ok_json(
        &app,
        "PUT",
        "/obj_df",
        json!({
            "mappings": {
                "properties": {
                    "title": { "type": "text" },
                    "locked": {
                        "type": "object",
                        "dynamic": false,
                        "properties": {
                            "a": { "type": "long" },
                            "sub": {
                                "properties": {
                                    "x": { "type": "long" }
                                }
                            },
                            "reopened": {
                                "type": "object",
                                "dynamic": true
                            }
                        }
                    }
                }
            }
        }),
    )
    .await;

    let ndjson = concat!(
        "{\"index\":{\"_id\":\"1\"}}\n",
        "{\"title\":\"t1\",\"other\":\"v1\",\"locked\":{\"a\":1,\"b\":10,\"c\":\"secret1\",\"nest\":{\"k\":100},\"sub\":{\"x\":1,\"y\":11},\"reopened\":{\"ok\":1}}}\n",
        "{\"index\":{\"_id\":\"2\"}}\n",
        "{\"title\":\"t2\",\"other\":\"v2\",\"locked\":{\"a\":2,\"b\":20,\"c\":\"secret2\",\"nest\":{\"k\":200},\"sub\":{\"x\":2,\"y\":22},\"reopened\":{\"ok\":2}}}\n",
        "{\"index\":{\"_id\":\"3\"}}\n",
        "{\"title\":\"t3\",\"other\":\"v3\",\"locked\":{\"a\":3,\"b\":30,\"c\":\"secret3\",\"nest\":{\"k\":300},\"sub\":{\"x\":3,\"y\":33},\"reopened\":{\"ok\":3}}}\n"
    );
    let (st, bulk_resp) = send(
        &app,
        "POST",
        "/obj_df/_bulk?refresh=true",
        "application/x-ndjson",
        ndjson.to_string(),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "bulk: {bulk_resp}");
    assert_eq!(bulk_resp["errors"], false);

    // Single-doc write path too.
    ok_json(
        &app,
        "PUT",
        "/obj_df/_doc/4?refresh=true",
        json!({
            "title": "t4",
            "other": "v4",
            "locked": {
                "a": 4, "b": 40, "c": "secret4",
                "nest": { "k": 400 },
                "sub": { "x": 4, "y": 44 },
                "reopened": { "ok": 4 }
            }
        }),
    )
    .await;

    // Mapping: root `other`, `locked.a`, `locked.sub.x`, `locked.reopened.ok` mapped;
    // `locked.b`, `locked.c`, `locked.nest`, `locked.sub.y` NOT mapped.
    let (st, mapping) = send(&app, "GET", "/obj_df/_mapping", "", String::new()).await;
    assert_eq!(st, StatusCode::OK);
    let props = &mapping["obj_df"]["mappings"]["properties"];
    assert!(
        props.get("other").is_some(),
        "root dynamic field must map: {mapping}"
    );
    let locked_props = &props["locked"]["properties"];
    assert!(locked_props.get("a").is_some());
    assert!(
        locked_props.get("b").is_none(),
        "locked.b must stay unmapped: {mapping}"
    );
    assert!(
        locked_props.get("c").is_none(),
        "locked.c must stay unmapped: {mapping}"
    );
    assert!(
        locked_props.get("nest").is_none(),
        "locked.nest must stay unmapped: {mapping}"
    );
    assert!(locked_props["sub"]["properties"].get("x").is_some());
    assert!(
        locked_props["sub"]["properties"].get("y").is_none(),
        "inherited dynamic:false must block locked.sub.y: {mapping}"
    );
    assert!(
        locked_props["reopened"]["properties"].get("ok").is_some(),
        "reopened dynamic:true must map locked.reopened.ok: {mapping}"
    );

    async fn check_all(app: &axum::Router, phase: &str) {
        // Unmapped under dynamic:false -> 0 hits across all query types.
        for (label, q) in [
            ("term locked.b", json!({"term": {"locked.b": 20}})),
            (
                "range locked.b",
                json!({"range": {"locked.b": {"gte": 20}}}),
            ),
            ("match locked.c", json!({"match": {"locked.c": "secret2"}})),
            ("exists locked.b", json!({"exists": {"field": "locked.b"}})),
            (
                "range locked.nest.k",
                json!({"range": {"locked.nest.k": {"gte": 200}}}),
            ),
            ("term locked.sub.y", json!({"term": {"locked.sub.y": 22}})),
            (
                "query_string locked.b",
                json!({"query_string": {"query": "locked.b:20"}}),
            ),
        ] {
            let r = search_hits(app, "obj_df", json!({"query": q})).await;
            assert_eq!(
                hit_total(&r),
                0,
                "{phase}: {label} should return 0, got {r}"
            );
        }

        // Bool folds.
        let must_not = search_hits(
            app,
            "obj_df",
            json!({"query": {"bool": {"must_not": [{"term": {"locked.b": 20}}]}}}),
        )
        .await;
        assert_eq!(
            hit_total(&must_not),
            4,
            "{phase}: must_not unmapped must match all 4"
        );

        // Declared & reopened & root dynamic fields remain searchable.
        assert_eq!(
            hit_total(
                &search_hits(
                    app,
                    "obj_df",
                    json!({"query": {"range": {"locked.a": {"gte": 2}}}})
                )
                .await
            ),
            3,
            "{phase}: locked.a"
        );
        assert_eq!(
            hit_total(
                &search_hits(
                    app,
                    "obj_df",
                    json!({"query": {"range": {"locked.sub.x": {"gte": 3}}}})
                )
                .await
            ),
            2,
            "{phase}: locked.sub.x"
        );
        assert_eq!(
            hit_total(
                &search_hits(
                    app,
                    "obj_df",
                    json!({"query": {"range": {"locked.reopened.ok": {"gte": 2}}}})
                )
                .await
            ),
            3,
            "{phase}: locked.reopened.ok"
        );
        assert_eq!(
            hit_total(
                &search_hits(app, "obj_df", json!({"query": {"match": {"other": "v2"}}})).await
            ),
            1,
            "{phase}: root dynamic other"
        );

        // Aggs: terms/avg/max/missing/filter/filters/adjacency_matrix.
        let agg = search_hits(
            app,
            "obj_df",
            json!({
                "size": 0,
                "aggs": {
                    "by_b": { "terms": { "field": "locked.b" } },
                    "avg_y": { "avg": { "field": "locked.sub.y" } },
                    "miss_b": { "missing": { "field": "locked.b" } },
                    "max_a": { "max": { "field": "locked.a" } },
                    "max_ok": { "max": { "field": "locked.reopened.ok" } },
                    "f_b": { "filter": { "term": { "locked.b": 20 } } },
                    "fs": {
                        "filters": {
                            "other_bucket": true,
                            "filters": {
                                "unmapped": { "term": { "locked.b": 20 } },
                                "mapped": { "term": { "locked.a": 2 } }
                            }
                        }
                    },
                    "adj": {
                        "adjacency_matrix": {
                            "filters": {
                                "unmapped": { "term": { "locked.b": 20 } },
                                "mapped": { "term": { "locked.a": 2 } }
                            }
                        }
                    }
                }
            }),
        )
        .await;
        let aggs = &agg["aggregations"];
        assert_eq!(
            aggs["by_b"]["buckets"].as_array().unwrap().len(),
            0,
            "{phase}: by_b"
        );
        assert!(aggs["avg_y"]["value"].is_null(), "{phase}: avg_y");
        assert_eq!(aggs["miss_b"]["doc_count"], 4, "{phase}: miss_b");
        assert_eq!(aggs["max_a"]["value"], 4.0, "{phase}: max_a");
        assert_eq!(aggs["max_ok"]["value"], 4.0, "{phase}: max_ok");
        assert_eq!(aggs["f_b"]["doc_count"], 0, "{phase}: f_b");
        assert_eq!(
            aggs["fs"]["buckets"]["unmapped"]["doc_count"], 0,
            "{phase}: fs.unmapped"
        );
        assert_eq!(
            aggs["fs"]["buckets"]["mapped"]["doc_count"], 1,
            "{phase}: fs.mapped"
        );
        assert_eq!(
            aggs["fs"]["buckets"]["_other_"]["doc_count"], 3,
            "{phase}: fs._other_"
        );
        let adj_keys: Vec<&str> = aggs["adj"]["buckets"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|b| b["key"].as_str())
            .collect();
        assert_eq!(
            adj_keys,
            vec!["mapped"],
            "{phase}: adjacency_matrix: {aggs}"
        );

        // `fields` (explicit & wildcard) and `docvalue_fields` exclude unmapped fields.
        let f_resp = search_hits(
            app,
            "obj_df",
            json!({
                "query": { "term": { "locked.a": 2 } },
                "_source": false,
                "fields": ["locked.a", "locked.b", "locked.sub.x", "locked.sub.y", "locked.reopened.ok", "locked.*"]
            }),
        )
        .await;
        let fields = &f_resp["hits"]["hits"][0]["fields"];
        assert_eq!(fields["locked.a"], json!([2]), "{phase}: fields: {fields}");
        assert_eq!(
            fields["locked.sub.x"],
            json!([2]),
            "{phase}: fields: {fields}"
        );
        assert_eq!(
            fields["locked.reopened.ok"],
            json!([2]),
            "{phase}: fields: {fields}"
        );
        assert!(
            fields.get("locked.b").is_none(),
            "{phase}: locked.b leaked in fields: {fields}"
        );
        assert!(
            fields.get("locked.c").is_none(),
            "{phase}: locked.c leaked in fields: {fields}"
        );
        assert!(
            fields.get("locked.nest.k").is_none(),
            "{phase}: locked.nest.k leaked in fields: {fields}"
        );
        assert!(
            fields.get("locked.sub.y").is_none(),
            "{phase}: locked.sub.y leaked in fields: {fields}"
        );

        let dv_resp = search_hits(
            app,
            "obj_df",
            json!({
                "query": { "term": { "locked.a": 2 } },
                "_source": false,
                "docvalue_fields": ["locked.a", "locked.b", "locked.sub.y", "locked.reopened.ok"]
            }),
        )
        .await;
        let dv_fields = &dv_resp["hits"]["hits"][0]["fields"];
        assert_eq!(
            dv_fields["locked.a"],
            json!([2]),
            "{phase}: docvalue_fields: {dv_fields}"
        );
        assert_eq!(
            dv_fields["locked.reopened.ok"],
            json!([2]),
            "{phase}: docvalue_fields: {dv_fields}"
        );
        assert!(
            dv_fields.get("locked.b").is_none(),
            "{phase}: locked.b leaked in docvalue_fields: {dv_fields}"
        );
        assert!(
            dv_fields.get("locked.sub.y").is_none(),
            "{phase}: locked.sub.y leaked in docvalue_fields: {dv_fields}"
        );

        // Sort without unmapped_type -> 400; with unmapped_type -> null sort keys (not _source values).
        let (st, err) = send(
            app,
            "POST",
            "/obj_df/_search",
            "application/json",
            json!({"sort": [{"locked.b": "desc"}]}).to_string(),
        )
        .await;
        assert_eq!(
            st,
            StatusCode::BAD_REQUEST,
            "{phase}: sort without unmapped_type: {err}"
        );

        let sorted = search_hits(
            app,
            "obj_df",
            json!({"sort": [{"locked.b": {"order": "desc", "unmapped_type": "long"}}]}),
        )
        .await;
        for hit in sorted["hits"]["hits"].as_array().unwrap() {
            assert_eq!(
                hit["sort"],
                json!([null]),
                "{phase}: unmapped_type sort must emit null, not _source value: {hit}"
            );
        }

        // `_source` still carries the unmapped fields verbatim.
        let (st, doc) = send(app, "GET", "/obj_df/_doc/2", "", String::new()).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(
            doc["_source"]["locked"]["b"], 20,
            "{phase}: _source.locked.b"
        );
        assert_eq!(
            doc["_source"]["locked"]["sub"]["y"], 22,
            "{phase}: _source.locked.sub.y"
        );
    }

    check_all(&app, "before _flush").await;
    ok_json(&app, "POST", "/obj_df/_flush", json!({})).await;
    check_all(&app, "after _flush").await;
}

// ── Bullet 2: `strict` root + object with `dynamic: true` appears in GET _mapping ──

#[tokio::test]
async fn strict_root_with_dynamic_true_child_maps_and_surfaces_in_get_mapping() {
    let (app, _dir) = app().await;

    ok_json(
        &app,
        "PUT",
        "/strict_open",
        json!({
            "mappings": {
                "dynamic": "strict",
                "properties": {
                    "title": { "type": "text" },
                    "inner": {
                        "properties": {
                            "a": { "type": "long" }
                        }
                    },
                    "open": {
                        "type": "object",
                        "dynamic": true
                    },
                    "off": {
                        "type": "object",
                        "dynamic": false
                    }
                }
            }
        }),
    )
    .await;

    // Single-doc write introduces `open.anything` and `open.sub.deep`.
    ok_json(
        &app,
        "PUT",
        "/strict_open/_doc/1?refresh=true",
        json!({
            "title": "one",
            "inner": { "a": 1 },
            "open": { "anything": 10, "sub": { "deep": "alpha" } },
            "off": { "hidden": 99 }
        }),
    )
    .await;

    // Bulk write introduces another dynamic field `open.from_bulk` and fails strict violation.
    let ndjson = concat!(
        "{\"index\":{\"_id\":\"2\"}}\n",
        "{\"title\":\"two\",\"inner\":{\"a\":2},\"open\":{\"anything\":20,\"from_bulk\":true,\"sub\":{\"deep\":\"beta\",\"extra\":5}},\"off\":{\"hidden\":88}}\n",
        "{\"index\":{\"_id\":\"3\"}}\n",
        "{\"title\":\"bad\",\"z\":1}\n"
    );
    let (st, bulk_resp) = send(
        &app,
        "POST",
        "/strict_open/_bulk?refresh=true",
        "application/x-ndjson",
        ndjson.to_string(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(bulk_resp["errors"], true);
    assert_eq!(bulk_resp["items"][0]["index"]["status"], 201);
    assert_eq!(bulk_resp["items"][1]["index"]["status"], 400);
    assert_eq!(
        bulk_resp["items"][1]["index"]["error"]["type"],
        "strict_dynamic_mapping_exception"
    );

    // GET _mapping AND GET /{index} must show all dynamic fields under `open`,
    // and NONE under `off` or root `z`.
    for endpoint in ["/strict_open/_mapping", "/strict_open"] {
        let (st, resp) = send(&app, "GET", endpoint, "", String::new()).await;
        assert_eq!(st, StatusCode::OK, "{endpoint}: {resp}");
        let props = &resp["strict_open"]["mappings"]["properties"];
        assert!(props.get("z").is_none(), "{endpoint}: z must not exist");
        let open_props = &props["open"]["properties"];
        assert_eq!(open_props["anything"]["type"], "long", "{endpoint}: {resp}");
        assert_eq!(
            open_props["from_bulk"]["type"], "boolean",
            "{endpoint}: {resp}"
        );
        assert_eq!(
            open_props["sub"]["properties"]["deep"]["type"], "text",
            "{endpoint}: {resp}"
        );
        assert_eq!(
            open_props["sub"]["properties"]["extra"]["type"], "long",
            "{endpoint}: {resp}"
        );
        assert!(
            props["off"]
                .get("properties")
                .and_then(|p| p.get("hidden"))
                .is_none(),
            "{endpoint}: off.hidden must stay unmapped: {resp}"
        );
    }

    async fn check_all(app: &axum::Router, phase: &str) {
        assert_eq!(
            hit_total(
                &search_hits(
                    app,
                    "strict_open",
                    json!({"query": {"range": {"open.anything": {"gte": 15}}}})
                )
                .await
            ),
            1,
            "{phase}: open.anything range"
        );
        assert_eq!(
            hit_total(
                &search_hits(
                    app,
                    "strict_open",
                    json!({"query": {"match": {"open.sub.deep": "alpha"}}})
                )
                .await
            ),
            1,
            "{phase}: open.sub.deep match"
        );
        assert_eq!(
            hit_total(
                &search_hits(
                    app,
                    "strict_open",
                    json!({"query": {"term": {"open.from_bulk": true}}})
                )
                .await
            ),
            1,
            "{phase}: open.from_bulk term"
        );
        // `off.hidden` (dynamic: false child under strict root) must stay unsearchable & unaggregated.
        assert_eq!(
            hit_total(
                &search_hits(
                    app,
                    "strict_open",
                    json!({"query": {"term": {"off.hidden": 99}}})
                )
                .await
            ),
            0,
            "{phase}: off.hidden must be unsearchable"
        );
        // Sort on dynamically mapped `open.anything` must succeed and order properly.
        let sorted = search_hits(
            app,
            "strict_open",
            json!({"sort": [{"open.anything": "desc"}]}),
        )
        .await;
        let ids: Vec<&str> = sorted["hits"]["hits"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|h| h["_id"].as_str())
            .collect();
        assert_eq!(ids, vec!["2", "1"], "{phase}: sort open.anything");
    }

    check_all(&app, "before _flush").await;
    ok_json(&app, "POST", "/strict_open/_flush", json!({})).await;
    check_all(&app, "after _flush").await;
}

// ── Bullet 3: `dynamic: runtime` (root + object-level + reopen persistence) ──

#[tokio::test]
async fn dynamic_runtime_maps_under_runtime_not_properties_and_reads_from_source() {
    let dir = tempfile::tempdir().expect("tempdir");
    let app = build_app_on(dir.path());

    ok_json(
        &app,
        "PUT",
        "/dynrt",
        json!({
            "mappings": {
                "dynamic": "runtime",
                "properties": {
                    "title": { "type": "text" },
                    "o2": {
                        "properties": {
                            "a": { "type": "long" }
                        }
                    }
                }
            }
        }),
    )
    .await;

    let ndjson = concat!(
        "{\"index\":{\"_id\":\"1\"}}\n",
        "{\"title\":\"hello world\",\"r\":1,\"d\":1.5,\"flag\":true,\"s\":\"Hello World\",\"ts\":\"2026-01-01\",\"obj\":{\"k\":\"Foo Bar\",\"n\":10},\"o2\":{\"a\":1,\"b\":100}}\n",
        "{\"index\":{\"_id\":\"2\"}}\n",
        "{\"title\":\"second doc\",\"r\":2,\"d\":2.5,\"flag\":false,\"s\":\"hello\",\"ts\":\"2026-02-01\",\"obj\":{\"k\":\"Baz\",\"n\":20},\"o2\":{\"a\":2,\"b\":200}}\n"
    );
    let (st, bulk_resp) = send(
        &app,
        "POST",
        "/dynrt/_bulk?refresh=true",
        "application/x-ndjson",
        ndjson.to_string(),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "bulk: {bulk_resp}");
    assert_eq!(bulk_resp["errors"], false);

    // Single-doc write introduces `late_rt` and populates existing runtime fields.
    ok_json(
        &app,
        "PUT",
        "/dynrt/_doc/3?refresh=true",
        json!({
            "title": "third doc",
            "r": 3,
            "s": "Hello World",
            "obj": { "k": "Foo Bar", "n": 30 },
            "o2": { "a": 3, "b": 300 },
            "late_rt": "extra"
        }),
    )
    .await;

    async fn check_mapping(app: &axum::Router, phase: &str) {
        let (st, mapping) = send(app, "GET", "/dynrt/_mapping", "", String::new()).await;
        assert_eq!(st, StatusCode::OK, "{phase}: {mapping}");
        let m = &mapping["dynrt"]["mappings"];
        assert_eq!(m["dynamic"], "runtime", "{phase}: {m}");
        let props = &m["properties"];
        assert!(props.get("title").is_some(), "{phase}: title in properties");
        assert!(
            props["o2"]["properties"].get("a").is_some(),
            "{phase}: o2.a in properties"
        );
        for forbidden in ["r", "d", "flag", "s", "ts", "obj", "late_rt"] {
            assert!(
                props.get(forbidden).is_none(),
                "{phase}: runtime field `{forbidden}` must NOT be in properties: {m}"
            );
        }
        assert!(
            props["o2"]["properties"].get("b").is_none(),
            "{phase}: o2.b must NOT be in properties: {m}"
        );
        let rt = &m["runtime"];
        assert_eq!(rt["r"]["type"], "long", "{phase}: {rt}");
        assert_eq!(rt["d"]["type"], "double", "{phase}: {rt}");
        assert_eq!(rt["flag"]["type"], "boolean", "{phase}: {rt}");
        assert_eq!(
            rt["s"]["type"], "keyword",
            "{phase}: string runtime must be keyword: {rt}"
        );
        assert_eq!(rt["ts"]["type"], "date", "{phase}: {rt}");
        assert_eq!(rt["obj.k"]["type"], "keyword", "{phase}: {rt}");
        assert_eq!(rt["obj.n"]["type"], "long", "{phase}: {rt}");
        assert_eq!(rt["o2.b"]["type"], "long", "{phase}: {rt}");
        assert_eq!(rt["late_rt"]["type"], "keyword", "{phase}: {rt}");
    }

    async fn check_queries(app: &axum::Router, phase: &str) {
        assert_eq!(
            hit_total(&search_hits(app, "dynrt", json!({"query": {"term": {"r": 2}}})).await),
            1,
            "{phase}: term r:2"
        );
        assert_eq!(
            hit_total(
                &search_hits(
                    app,
                    "dynrt",
                    json!({"query": {"range": {"obj.n": {"gte": 20}}}})
                )
                .await
            ),
            2,
            "{phase}: range obj.n >= 20"
        );
        assert_eq!(
            hit_total(
                &search_hits(
                    app,
                    "dynrt",
                    json!({"query": {"range": {"o2.b": {"gte": 200}}}})
                )
                .await
            ),
            2,
            "{phase}: range o2.b >= 200"
        );
        // `s` is a keyword runtime field (NOT analyzed text): exact match only!
        assert_eq!(
            hit_total(
                &search_hits(
                    app,
                    "dynrt",
                    json!({"query": {"term": {"s": "Hello World"}}})
                )
                .await
            ),
            2,
            "{phase}: term s exact"
        );
        assert_eq!(
            hit_total(&search_hits(app, "dynrt", json!({"query": {"term": {"s": "hello"}}})).await),
            1,
            "{phase}: term s lowercase must match ONLY doc 2, not tokenized doc 1/3"
        );
        assert_eq!(
            hit_total(
                &search_hits(app, "dynrt", json!({"query": {"match": {"s": "hello"}}})).await
            ),
            1,
            "{phase}: match on keyword runtime field s must match ONLY doc 2"
        );
        assert_eq!(
            hit_total(
                &search_hits(
                    app,
                    "dynrt",
                    json!({"query": {"match": {"s": "Hello World"}}})
                )
                .await
            ),
            2,
            "{phase}: match on keyword runtime field s exact"
        );
        assert_eq!(
            hit_total(
                &search_hits(
                    app,
                    "dynrt",
                    json!({"query": {"exists": {"field": "flag"}}})
                )
                .await
            ),
            2,
            "{phase}: exists flag"
        );
        assert_eq!(
            hit_total(&search_hits(app, "dynrt", json!({"query": {"term": {"flag": true}}})).await),
            1,
            "{phase}: term flag true"
        );
        // Mixed declared indexed `title` + runtime `s`.
        assert_eq!(
            hit_total(&search_hits(
                app,
                "dynrt",
                json!({"query": {"bool": {"must": [{"match": {"title": "hello"}}, {"term": {"s": "Hello World"}}]}}})
            ).await),
            1,
            "{phase}: bool must declared + runtime"
        );
        // Aggs over runtime fields.
        let agg = search_hits(
            app,
            "dynrt",
            json!({
                "size": 0,
                "aggs": {
                    "by_s": { "terms": { "field": "s" } },
                    "avg_n": { "avg": { "field": "obj.n" } },
                    "max_b": { "max": { "field": "o2.b" } },
                    "f_r": { "filter": { "term": { "r": 2 } } }
                }
            }),
        )
        .await;
        let aggs = &agg["aggregations"];
        assert_eq!(
            aggs["by_s"]["buckets"].as_array().unwrap().len(),
            2,
            "{phase}: by_s: {aggs}"
        );
        assert_eq!(aggs["avg_n"]["value"], 20.0, "{phase}: avg_n");
        assert_eq!(aggs["max_b"]["value"], 300.0, "{phase}: max_b");
        assert_eq!(aggs["f_r"]["doc_count"], 1, "{phase}: f_r");

        // Sort on runtime fields without `unmapped_type`.
        let sorted = search_hits(app, "dynrt", json!({"sort": [{"r": "desc"}]})).await;
        let ids: Vec<&str> = sorted["hits"]["hits"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|h| h["_id"].as_str())
            .collect();
        assert_eq!(ids, vec!["3", "2", "1"], "{phase}: sort r desc");

        // `fields` and `docvalue_fields` read runtime fields.
        let f_resp = search_hits(
            app,
            "dynrt",
            json!({
                "query": { "term": { "r": 1 } },
                "_source": false,
                "fields": ["s", "r", "obj.k"],
                "docvalue_fields": ["o2.b"]
            }),
        )
        .await;
        let fields = &f_resp["hits"]["hits"][0]["fields"];
        assert_eq!(fields["s"], json!(["Hello World"]), "{phase}: fields.s");
        assert_eq!(fields["r"], json!([1]), "{phase}: fields.r");
        assert_eq!(fields["obj.k"], json!(["Foo Bar"]), "{phase}: fields.obj.k");
        assert_eq!(
            fields["o2.b"],
            json!([100]),
            "{phase}: docvalue_fields.o2.b"
        );
    }

    check_mapping(&app, "before _flush").await;
    check_queries(&app, "before _flush").await;

    ok_json(&app, "POST", "/dynrt/_flush", json!({})).await;

    // Verify flushed segment did NOT index runtime fields (`r`, `s`) into `.dv` or FTS.
    let seg_dir = dir.path().join("dynrt").join("segments");
    let seg_entries: Vec<String> = std::fs::read_dir(&seg_dir)
        .expect("segments dir")
        .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
        .collect();
    assert!(
        seg_entries.iter().any(|n| n.contains(".title.")),
        "declared `title` should be indexed in FTS: {seg_entries:?}"
    );
    assert!(
        !seg_entries
            .iter()
            .any(|n| n.contains(".s.") || n.contains(".r.") || n.contains(".late_rt.")),
        "runtime fields must NOT have FTS sidecars: {seg_entries:?}"
    );

    check_mapping(&app, "after _flush").await;
    check_queries(&app, "after _flush").await;

    // Restart / reopen persistence check: drop app and reopen on same data_dir.
    drop(app);
    let reopened_app = build_app_on(dir.path());
    check_mapping(&reopened_app, "after reopen").await;
    check_queries(&reopened_app, "after reopen").await;
}

// ── Bullet 3b: object-level `dynamic: runtime` under a `dynamic: true` root ──

#[tokio::test]
async fn object_dynamic_runtime_under_true_root_maps_under_runtime_not_properties() {
    let (app, _dir) = app().await;

    ok_json(
        &app,
        "PUT",
        "/obj_rt",
        json!({
            "mappings": {
                "properties": {
                    "rt_box": {
                        "type": "object",
                        "dynamic": "runtime",
                        "properties": {
                            "fixed": { "type": "long" }
                        }
                    }
                }
            }
        }),
    )
    .await;

    ok_json(
        &app,
        "PUT",
        "/obj_rt/_doc/1?refresh=true",
        json!({
            "top": "indexed",
            "rt_box": { "fixed": 5, "dyn_str": "Exact Case", "dyn_num": 42 }
        }),
    )
    .await;

    let (st, mapping) = send(&app, "GET", "/obj_rt/_mapping", "", String::new()).await;
    assert_eq!(st, StatusCode::OK);
    let m = &mapping["obj_rt"]["mappings"];
    assert!(
        m["properties"].get("top").is_some(),
        "root dynamic:true maps top: {m}"
    );
    assert!(m["properties"]["rt_box"]["properties"]
        .get("fixed")
        .is_some());
    assert!(
        m["properties"]["rt_box"]["properties"]
            .get("dyn_str")
            .is_none(),
        "rt_box.dyn_str must NOT be in properties: {m}"
    );
    assert_eq!(m["runtime"]["rt_box.dyn_str"]["type"], "keyword", "{m}");
    assert_eq!(m["runtime"]["rt_box.dyn_num"]["type"], "long", "{m}");

    for phase in ["before _flush", "after _flush"] {
        if phase == "after _flush" {
            ok_json(&app, "POST", "/obj_rt/_flush", json!({})).await;
        }
        assert_eq!(
            hit_total(
                &search_hits(
                    &app,
                    "obj_rt",
                    json!({"query": {"term": {"rt_box.dyn_str": "Exact Case"}}})
                )
                .await
            ),
            1,
            "{phase}: exact match on rt_box.dyn_str"
        );
        assert_eq!(
            hit_total(
                &search_hits(
                    &app,
                    "obj_rt",
                    json!({"query": {"match": {"rt_box.dyn_str": "exact"}}})
                )
                .await
            ),
            0,
            "{phase}: tokenized match must not hit keyword runtime field"
        );
        let agg = search_hits(
            &app,
            "obj_rt",
            json!({"size": 0, "aggs": {"max_dn": {"max": {"field": "rt_box.dyn_num"}}}}),
        )
        .await;
        assert_eq!(
            agg["aggregations"]["max_dn"]["value"], 42.0,
            "{phase}: max_dn"
        );
    }
}

// ── Bullet 4: `dynamic: false` root masks filter/filters/adjacency_matrix/fields/docvalue_fields ──

#[tokio::test]
async fn root_dynamic_false_masks_filter_filters_adjacency_matrix_fields_and_docvalue_fields() {
    let (app, _dir) = app().await;

    ok_json(
        &app,
        "PUT",
        "/dynf_mask",
        json!({
            "mappings": {
                "dynamic": false,
                "properties": {
                    "title": { "type": "text" },
                    "o2": {
                        "properties": {
                            "a": { "type": "long" }
                        }
                    }
                }
            }
        }),
    )
    .await;

    let ndjson = concat!(
        "{\"index\":{\"_id\":\"1\"}}\n",
        "{\"title\":\"t1\",\"r\":1,\"z\":\"word1\",\"obj\":{\"r\":1},\"o2\":{\"a\":1,\"b\":10}}\n",
        "{\"index\":{\"_id\":\"2\"}}\n",
        "{\"title\":\"t2\",\"r\":2,\"z\":\"word2\",\"obj\":{\"r\":2},\"o2\":{\"a\":2,\"b\":20}}\n",
        "{\"index\":{\"_id\":\"3\"}}\n",
        "{\"title\":\"t3\",\"r\":3,\"z\":\"word3\",\"obj\":{\"r\":3},\"o2\":{\"a\":3,\"b\":30}}\n"
    );
    let (st, bulk_resp) = send(
        &app,
        "POST",
        "/dynf_mask/_bulk?refresh=true",
        "application/x-ndjson",
        ndjson.to_string(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(bulk_resp["errors"], false);

    async fn check_all(app: &axum::Router, phase: &str) {
        let agg_resp = search_hits(
            app,
            "dynf_mask",
            json!({
                "size": 0,
                "aggs": {
                    "f_term_r": { "filter": { "term": { "r": 2 } } },
                    "f_range_b": { "filter": { "range": { "o2.b": { "gte": 20 } } } },
                    "f_exists_r": { "filter": { "exists": { "field": "r" } } },
                    "f_qs_r": { "filter": { "query_string": { "query": "r:2" } } },
                    "f_must_not_r": { "filter": { "bool": { "must_not": [{ "term": { "r": 2 } }] } } },
                    "f_should_mix": { "filter": { "bool": { "should": [{ "term": { "r": 2 } }, { "term": { "o2.a": 1 } }] } } },
                    "f_mapped_a": { "filter": { "range": { "o2.a": { "gte": 2 } } } },
                    "fs_named": {
                        "filters": {
                            "other_bucket": true,
                            "filters": {
                                "unmapped_r": { "term": { "r": 2 } },
                                "unmapped_b": { "range": { "o2.b": { "gte": 20 } } },
                                "mapped_a": { "term": { "o2.a": 1 } }
                            }
                        }
                    },
                    "fs_array": {
                        "filters": {
                            "filters": [
                                { "term": { "r": 2 } },
                                { "exists": { "field": "obj.r" } },
                                { "term": { "o2.a": 3 } }
                            ]
                        }
                    },
                    "adj": {
                        "adjacency_matrix": {
                            "filters": {
                                "unmapped_r": { "term": { "r": 2 } },
                                "unmapped_b": { "range": { "o2.b": { "gte": 10 } } },
                                "mapped_a": { "range": { "o2.a": { "gte": 2 } } },
                                "mapped_title": { "match": { "title": "t2" } }
                            }
                        }
                    },
                    "top": {
                        "top_hits": {
                            "size": 1,
                            "_source": false,
                            "fields": ["title", "r", "o2.b"],
                            "docvalue_fields": ["o2.a", "r"]
                        }
                    }
                }
            }),
        )
        .await;
        let aggs = &agg_resp["aggregations"];
        assert_eq!(
            aggs["f_term_r"]["doc_count"], 0,
            "{phase}: f_term_r: {aggs}"
        );
        assert_eq!(
            aggs["f_range_b"]["doc_count"], 0,
            "{phase}: f_range_b: {aggs}"
        );
        assert_eq!(
            aggs["f_exists_r"]["doc_count"], 0,
            "{phase}: f_exists_r: {aggs}"
        );
        assert_eq!(aggs["f_qs_r"]["doc_count"], 0, "{phase}: f_qs_r: {aggs}");
        assert_eq!(
            aggs["f_must_not_r"]["doc_count"], 3,
            "{phase}: f_must_not_r: {aggs}"
        );
        assert_eq!(
            aggs["f_should_mix"]["doc_count"], 1,
            "{phase}: f_should_mix: {aggs}"
        );
        assert_eq!(
            aggs["f_mapped_a"]["doc_count"], 2,
            "{phase}: f_mapped_a: {aggs}"
        );

        assert_eq!(
            aggs["fs_named"]["buckets"]["unmapped_r"]["doc_count"], 0,
            "{phase}: fs_named.unmapped_r"
        );
        assert_eq!(
            aggs["fs_named"]["buckets"]["unmapped_b"]["doc_count"], 0,
            "{phase}: fs_named.unmapped_b"
        );
        assert_eq!(
            aggs["fs_named"]["buckets"]["mapped_a"]["doc_count"], 1,
            "{phase}: fs_named.mapped_a"
        );
        assert_eq!(
            aggs["fs_named"]["buckets"]["_other_"]["doc_count"], 2,
            "{phase}: fs_named._other_"
        );

        let arr_buckets = aggs["fs_array"]["buckets"].as_array().unwrap();
        assert_eq!(arr_buckets[0]["doc_count"], 0, "{phase}: fs_array[0]");
        assert_eq!(arr_buckets[1]["doc_count"], 0, "{phase}: fs_array[1]");
        assert_eq!(arr_buckets[2]["doc_count"], 1, "{phase}: fs_array[2]");

        let adj_buckets = aggs["adj"]["buckets"].as_array().unwrap();
        for b in adj_buckets {
            let key = b["key"].as_str().unwrap();
            assert!(
                !key.contains("unmapped"),
                "{phase}: adjacency_matrix must not contain unmapped bucket `{key}`: {adj_buckets:?}"
            );
        }
        assert!(
            adj_buckets
                .iter()
                .any(|b| b["key"] == "mapped_a" && b["doc_count"] == 2),
            "{phase}: adjacency_matrix missing mapped_a: {adj_buckets:?}"
        );
        assert!(
            adj_buckets
                .iter()
                .any(|b| b["key"] == "mapped_title" && b["doc_count"] == 1),
            "{phase}: adjacency_matrix missing mapped_title: {adj_buckets:?}"
        );

        let top_hit_fields = &aggs["top"]["hits"]["hits"][0]["fields"];
        assert!(
            top_hit_fields.get("r").is_none(),
            "{phase}: top_hits leaked r: {top_hit_fields}"
        );
        assert!(
            top_hit_fields.get("o2.b").is_none(),
            "{phase}: top_hits leaked o2.b: {top_hit_fields}"
        );

        // Top-level `fields` (explicit and wildcard) + `docvalue_fields`.
        let f_explicit = search_hits(
            app,
            "dynf_mask",
            json!({
                "query": { "term": { "o2.a": 2 } },
                "_source": false,
                "fields": ["title", "r", "z", "obj.r", "o2.a", "o2.b"]
            }),
        )
        .await;
        let fields = &f_explicit["hits"]["hits"][0]["fields"];
        assert_eq!(fields["title"], json!(["t2"]), "{phase}: fields.title");
        assert_eq!(fields["o2.a"], json!([2]), "{phase}: fields.o2.a");
        for hidden in ["r", "z", "obj.r", "o2.b"] {
            assert!(
                fields.get(hidden).is_none(),
                "{phase}: `{hidden}` leaked in explicit fields: {fields}"
            );
        }

        let f_wild = search_hits(
            app,
            "dynf_mask",
            json!({
                "query": { "term": { "o2.a": 2 } },
                "_source": false,
                "fields": ["*"]
            }),
        )
        .await;
        let wfields = &f_wild["hits"]["hits"][0]["fields"];
        assert_eq!(
            wfields["title"],
            json!(["t2"]),
            "{phase}: wildcard fields.title"
        );
        assert_eq!(wfields["o2.a"], json!([2]), "{phase}: wildcard fields.o2.a");
        for hidden in ["r", "z", "obj.r", "o2.b"] {
            assert!(
                wfields.get(hidden).is_none(),
                "{phase}: `{hidden}` leaked in wildcard fields: {wfields}"
            );
        }

        let dv = search_hits(
            app,
            "dynf_mask",
            json!({
                "query": { "term": { "o2.a": 2 } },
                "_source": false,
                "docvalue_fields": ["o2.a", "r", "r.keyword", "z", "obj.r", "o2.b"]
            }),
        )
        .await;
        let dv_fields = &dv["hits"]["hits"][0]["fields"];
        assert_eq!(
            dv_fields["o2.a"],
            json!([2]),
            "{phase}: docvalue_fields.o2.a"
        );
        for hidden in ["r", "r.keyword", "z", "obj.r", "o2.b"] {
            assert!(
                dv_fields.get(hidden).is_none(),
                "{phase}: `{hidden}` leaked in docvalue_fields: {dv_fields}"
            );
        }

        // Request-level `runtime_mappings` still overrides and emits cleanly!
        let rt_override = search_hits(
            app,
            "dynf_mask",
            json!({
                "query": { "term": { "o2.a": 2 } },
                "_source": false,
                "runtime_mappings": {
                    "computed_r": {
                        "type": "long",
                        "script": { "source": "emit(doc['o2.a'].value * 10)" }
                    }
                },
                "fields": ["computed_r", "r"]
            }),
        )
        .await;
        let rt_fields = &rt_override["hits"]["hits"][0]["fields"];
        assert_eq!(
            rt_fields["computed_r"][0].as_f64(),
            Some(20.0),
            "{phase}: runtime_mappings script: {rt_fields}"
        );
        assert!(
            rt_fields.get("r").is_none(),
            "{phase}: unmapped r still omitted"
        );
    }

    check_all(&app, "before _flush").await;
    ok_json(&app, "POST", "/dynf_mask/_flush", json!({})).await;
    check_all(&app, "after _flush").await;
}

//! What a text answer from `xerj_search` / `xerj_def` may and may not drop.
//!
//! Two indexed folders can hold the same relative path. The answer names
//! each file by its folder (as `xerj search` does, #2644) instead of merging
//! them into one block. An index of records (no file path) keeps its JSON
//! documents, and the arguments only JSON can carry are not ignored.

use serde_json::{json, Value};

/// A node that answers the mapping, the catalog and the search with fixed
/// bodies. `catalog: None` answers the catalog with 404, like a node that
/// never ran `xerj autoindex`.
async fn mock_node(mapping: Value, catalog: Option<Value>, search: Value) -> String {
    let app = axum::Router::new().fallback(move |request: axum::extract::Request| {
        let (mapping, catalog, search) = (mapping.clone(), catalog.clone(), search.clone());
        async move {
            let path = request.uri().path().to_string();
            if path.ends_with("/_mapping") {
                (axum::http::StatusCode::OK, mapping.to_string())
            } else if path.starts_with("/autoindex-catalog") {
                match catalog {
                    Some(body) => (axum::http::StatusCode::OK, body.to_string()),
                    None => (
                        axum::http::StatusCode::NOT_FOUND,
                        json!({"error": {"type": "index_not_found_exception"}, "status": 404})
                            .to_string(),
                    ),
                }
            } else if path.ends_with("/_search") {
                (axum::http::StatusCode::OK, search.to_string())
            } else {
                (axum::http::StatusCode::NOT_FOUND, "{}".to_string())
            }
        }
    });
    let listener = xerj_common::loopback_test::expect_loopback(
        tokio::net::TcpListener::bind("127.0.0.1:0").await,
    );
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

async fn call(url: &str, tool: &str, arguments: Value) -> (bool, String) {
    let msg = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                     "params": {"name": tool, "arguments": arguments}});
    let resp = xerj_mcp::handle_message_for_test(url, None, msg)
        .await
        .expect("a request gets a response");
    let text = resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("no text content: {resp}"))
        .to_string();
    (resp["result"]["isError"] == true, text)
}

fn code_mapping() -> Value {
    let properties = json!({"properties": {
        "ax_path": {"type": "keyword"}, "name": {"type": "keyword"},
        "kind": {"type": "keyword"}, "code": {"type": "text"},
        "line": {"type": "long"}, "body": {"type": "text"}
    }});
    json!({"ax-docs": {"mappings": properties}, "ax-b-docs": {"mappings": properties}})
}

/// `RetryPolicy` declared at `src/lib.rs:2` in two folders.
fn two_folder_hits() -> Value {
    let hit = |index: &str, score: f64, code: &str| {
        json!({"_index": index, "_id": format!("{index}:src/lib.rs:2"), "_score": score,
               "_source": {"ax_path": "src/lib.rs", "name": "RetryPolicy", "kind": "struct",
                           "line": 2, "start_line": 2, "code": code}})
    };
    json!({"hits": {"total": {"value": 2, "relation": "eq"}, "hits": [
        hit("ax-b-docs", 9.0, "pub struct RetryPolicy { pub max_attempts: u32, pub jitter: bool }"),
        hit("ax-docs", 8.5, "pub struct RetryPolicy { pub max_attempts: u32 }"),
    ]}})
}

fn catalog_runs(a: &str, b: &str) -> Value {
    let run = |prefix: &str, root: &str| {
        json!({"_id": format!("run-{prefix}"), "_source": {
            "doc_kind": "run", "prefix": prefix, "root": root,
            "started": "2999-01-01T00:00:00Z", "run_id": format!("run-{prefix}")}})
    };
    json!({"hits": {"total": {"value": 2}, "hits": [run("ax", a), run("ax-b", b)]}})
}

/// The two blocks of a compact answer: the `─── ` headers, in order.
fn headers(text: &str) -> Vec<&str> {
    text.lines()
        .filter_map(|l| l.strip_prefix("─── "))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_same_path_in_two_folders_is_two_files() {
    // No catalog: each file is named by its index.
    let url = mock_node(code_mapping(), None, two_folder_hits()).await;
    let (err, text) = call(&url, "xerj_search", json!({"query": "retry policy"})).await;
    assert!(!err, "{text}");
    assert_eq!(
        headers(&text),
        vec![
            "[ax-b-docs] src/lib.rs:2 [struct]",
            "[ax-docs] src/lib.rs:2 [struct]"
        ],
        "{text}"
    );
    assert!(text.contains("2 file(s) from 'ax-*'"), "{text}");
    assert!(text.contains("jitter") && text.contains("u32 }"), "{text}");
    let (err, text) = call(&url, "xerj_def", json!({"symbol": "RetryPolicy"})).await;
    assert!(!err, "{text}");
    assert_eq!(headers(&text).len(), 2, "{text}");
    assert!(text.contains("[ax-docs] src/lib.rs:2"), "{text}");
    assert!(text.contains("2 definition file(s)"), "{text}");
    let (_, meatl) = call(
        &url,
        "xerj_search",
        json!({"query": "retry policy", "format": "meatl"}),
    )
    .await;
    assert_eq!(meatl.lines().count(), 2, "{meatl}");
    for line in meatl.lines() {
        assert_eq!(
            xerj_common::xccode::render::meatl_check(line),
            Ok(()),
            "{line}"
        );
    }

    // With the catalog: each file is led by its folder, like `xerj search`.
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let (a, b) = (
        a.path().to_string_lossy().into_owned(),
        b.path().to_string_lossy().into_owned(),
    );
    let url = mock_node(
        code_mapping(),
        Some(catalog_runs(&a, &b)),
        two_folder_hits(),
    )
    .await;
    for (tool, args) in [
        ("xerj_search", json!({"query": "retry policy"})),
        ("xerj_def", json!({"symbol": "RetryPolicy"})),
    ] {
        let (err, text) = call(&url, tool, args).await;
        assert!(!err, "{text}");
        let shown = headers(&text);
        assert_eq!(shown.len(), 2, "{tool}: {text}");
        assert!(
            shown[0].starts_with(&format!("{b}/src/lib.rs:2")),
            "{tool}: {text}"
        );
        assert!(
            shown[1].starts_with(&format!("{a}/src/lib.rs:2")),
            "{tool}: {text}"
        );
    }
}

fn products() -> (Value, Value) {
    let mapping = json!({"products": {"mappings": {"properties": {
        "name": {"type": "text"}, "price": {"type": "long"},
        "sku": {"type": "keyword"}, "description": {"type": "text"}
    }}}});
    let search = json!({"hits": {"total": {"value": 1, "relation": "eq"}, "hits": [
        {"_index": "products", "_id": "1", "_score": 1.3,
         "_source": {"name": "red running shoes", "price": 79, "sku": "RS-1",
                     "description": "lightweight red shoes for running"}}
    ]}});
    (mapping, search)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_index_of_records_keeps_its_documents() {
    let (mapping, search) = products();
    let url = mock_node(mapping, None, search).await;

    // No file path in the mapping: the plain query answers in JSON, whole.
    let (err, text) = call(
        &url,
        "xerj_search",
        json!({"index": "products", "query": "red shoes"}),
    )
    .await;
    assert!(!err, "{text}");
    let body: Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"));
    let source = &body["hits"]["hits"][0]["_source"];
    assert_eq!(source["price"], 79, "{text}");
    assert_eq!(source["sku"], "RS-1", "{text}");
    assert_eq!(
        source["description"], "lightweight red shoes for running",
        "{text}"
    );

    // An explicit text format is still honoured.
    let (err, text) = call(
        &url,
        "xerj_search",
        json!({"index": "products", "query": "red shoes", "format": "compact"}),
    )
    .await;
    assert!(!err, "{text}");
    assert!(text.starts_with("─── products/1\n"), "{text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn arguments_only_json_can_carry_are_not_ignored() {
    let url = mock_node(code_mapping(), None, two_folder_hits()).await;
    // `_source` and `judge` with no format: the answer is JSON.
    for extra in [json!({"_source": ["kind"]}), json!({"judge": true})] {
        let mut args = json!({"query": "retry policy"});
        for (k, v) in extra.as_object().unwrap() {
            args[k] = v.clone();
        }
        let (err, text) = call(&url, "xerj_search", args.clone()).await;
        assert!(!err, "{args}: {text}");
        assert!(
            serde_json::from_str::<Value>(&text).is_ok_and(|v| v.get("hits").is_some()),
            "{args}: {text}"
        );
        // With a text format they are refused, not dropped.
        args["format"] = json!("compact");
        let (err, text) = call(&url, "xerj_search", args.clone()).await;
        assert!(err, "{args}: {text}");
        assert!(text.contains("format \"json\""), "{text}");
    }
    // `judge: false` asks for nothing: the text answer stands.
    let (err, text) = call(
        &url,
        "xerj_search",
        json!({"query": "retry policy", "judge": false}),
    )
    .await;
    assert!(!err && text.starts_with("─── "), "{text}");
}

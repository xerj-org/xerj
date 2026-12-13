//! End-to-end loopback tests for `xerj_callers`, `xerj_callees`, and `xerj_impact` (#1791).

use std::sync::Arc;

use axum::extract::State;
use axum::http::Method;
use axum::routing::any;
use axum::{Json, Router};
use serde_json::{json, Value};

#[derive(Clone)]
struct MockNode {
    ast_enabled: bool,
    docs: Arc<Vec<Value>>,
}

async fn mock_handler(
    State(state): State<MockNode>,
    method: Method,
    uri: axum::http::Uri,
    body: axum::body::Bytes,
) -> Json<Value> {
    let path = uri.path();
    if method == Method::GET && path.ends_with("/_mapping") {
        if state.ast_enabled {
            return Json(json!({
                "cg-code": {
                    "mappings": {
                        "properties": {
                            "name": { "type": "keyword" },
                            "kind": { "type": "keyword" },
                            "language": { "type": "keyword" },
                            "callees": { "type": "keyword" },
                            "body": { "type": "text" }
                        }
                    }
                }
            }));
        } else {
            return Json(json!({
                "old-code": {
                    "mappings": {
                        "properties": {
                            "name": { "type": "keyword" },
                            "kind": { "type": "keyword" },
                            "body": { "type": "text" }
                        }
                    }
                }
            }));
        }
    }
    if path.ends_with("/_analyze") {
        let req: Value = serde_json::from_slice(&body).unwrap_or_default();
        let tok = req["text"].as_str().unwrap_or("").to_lowercase();
        return Json(json!({ "tokens": [{ "token": tok }] }));
    }
    if path.ends_with("/_search") {
        let req: Value = serde_json::from_slice(&body).unwrap_or_default();
        if path.contains("autoindex-catalog") {
            return Json(json!({ "hits": { "total": { "value": 0 }, "hits": [] } }));
        }
        let mut matched: Vec<Value> = Vec::new();
        // Match AST filter queries (`term` / `terms` on `name` or `callees`).
        if let Some(filters) = req.pointer("/query/bool/filter").and_then(Value::as_array) {
            for doc in state.docs.iter() {
                let mut ok = true;
                for f in filters {
                    if let Some(target_name) = f.pointer("/term/name").and_then(Value::as_str) {
                        if doc.get("name").and_then(Value::as_str) != Some(target_name) {
                            ok = false;
                        }
                    }
                    if let Some(target_callee) = f.pointer("/term/callees").and_then(Value::as_str)
                    {
                        let has = doc
                            .get("callees")
                            .and_then(Value::as_array)
                            .is_some_and(|a| a.iter().any(|v| v.as_str() == Some(target_callee)));
                        if !has {
                            ok = false;
                        }
                    }
                    if let Some(targets) = f.pointer("/terms/callees").and_then(Value::as_array) {
                        let wanted: Vec<&str> = targets.iter().filter_map(Value::as_str).collect();
                        let has = doc
                            .get("callees")
                            .and_then(Value::as_array)
                            .is_some_and(|a| {
                                a.iter()
                                    .filter_map(Value::as_str)
                                    .any(|c| wanted.contains(&c))
                            });
                        if !has {
                            ok = false;
                        }
                    }
                    if let Some(kinds) = f.pointer("/terms/kind").and_then(Value::as_array) {
                        let allowed: Vec<&str> = kinds.iter().filter_map(Value::as_str).collect();
                        let got = doc.get("kind").and_then(Value::as_str).unwrap_or("");
                        if !allowed.contains(&got) {
                            ok = false;
                        }
                    }
                }
                if ok {
                    matched.push(json!({ "_id": doc["name"], "_source": doc }));
                }
            }
        } else if let Some(should) = req.pointer("/query/bool/should").and_then(Value::as_array) {
            // Lexical fallback query (`match_phrase` on `body`).
            let needle = should
                .iter()
                .find_map(|c| c.pointer("/match_phrase/body").and_then(Value::as_str))
                .unwrap_or("");
            for doc in state.docs.iter() {
                if doc
                    .get("body")
                    .and_then(Value::as_str)
                    .is_some_and(|b| b.contains(needle))
                {
                    matched.push(json!({ "_id": doc["ax_path"], "_source": doc }));
                }
            }
        }
        let from = req["from"].as_u64().unwrap_or(0) as usize;
        let size = req["size"].as_u64().unwrap_or(50) as usize;
        let total = matched.len();
        let page: Vec<Value> = matched.into_iter().skip(from).take(size).collect();
        return Json(json!({
            "hits": {
                "total": { "value": total },
                "hits": page
            }
        }));
    }
    Json(json!({}))
}

async fn start_mock(ast_enabled: bool, docs: Vec<Value>) -> String {
    let state = MockNode {
        ast_enabled,
        docs: Arc::new(docs),
    };
    let app = Router::new().fallback(any(mock_handler)).with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

fn call_msg(name: &str, arguments: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": name, "arguments": arguments }
    })
}

#[tokio::test]
async fn ast_callers_callees_and_impact_work_end_to_end_including_cycles() {
    // Call graph:
    //   top (src/main.rs:1) -> mid (line 4)
    //   mid (src/mid.rs:10) -> leaf (line 14), cycle_a (line 16)
    //   cycle_a (src/cycle.rs:1) -> leaf (line 3), cycle_b (line 4)
    //   cycle_b (src/cycle.rs:10) -> cycle_a (line 12)
    //   leaf (src/leaf.rs:5) -> leaf (line 7) [self-recursive]
    let docs = vec![
        json!({
            "name": "top", "kind": "function", "language": "rust",
            "ax_path": "src/main.rs", "line": 1, "end_line": 8,
            "callees": ["mid"],
            "call_sites": [{"callee": "mid", "line": 4}]
        }),
        json!({
            "name": "mid", "kind": "function", "language": "rust",
            "ax_path": "src/mid.rs", "line": 10, "end_line": 20,
            "callees": ["leaf", "cycle_a"],
            "call_sites": [{"callee": "leaf", "line": 14}, {"callee": "cycle_a", "line": 16}]
        }),
        json!({
            "name": "cycle_a", "kind": "function", "language": "rust",
            "ax_path": "src/cycle.rs", "line": 1, "end_line": 8,
            "callees": ["leaf", "cycle_b"],
            "call_sites": [{"callee": "leaf", "line": 3}, {"callee": "cycle_b", "line": 4}]
        }),
        json!({
            "name": "cycle_b", "kind": "function", "language": "rust",
            "ax_path": "src/cycle.rs", "line": 10, "end_line": 15,
            "callees": ["cycle_a"],
            "call_sites": [{"callee": "cycle_a", "line": 12}]
        }),
        json!({
            "name": "leaf", "kind": "function", "language": "rust",
            "ax_path": "src/leaf.rs", "line": 5, "end_line": 9,
            "callees": ["leaf"],
            "call_sites": [{"callee": "leaf", "line": 7}]
        }),
    ];
    let url = start_mock(true, docs).await;

    // 1. xerj_callees (compact + verbose)
    let compact = xerj_mcp::handle_message_for_test(
        &url,
        None,
        call_msg("xerj_callees", json!({"prefix": "cg", "symbol": "mid"})),
    )
    .await
    .unwrap();
    let txt = compact["result"]["content"][0]["text"].as_str().unwrap();
    assert!(txt.contains("mode=ast_callgraph"), "{txt}");
    assert!(txt.contains("leaf (src/mid.rs:14)"), "{txt}");
    assert!(txt.contains("cycle_a (src/mid.rs:16)"), "{txt}");

    let verbose = xerj_mcp::handle_message_for_test(
        &url,
        None,
        call_msg(
            "xerj_callees",
            json!({"prefix": "cg", "symbol": "mid", "verbose": true}),
        ),
    )
    .await
    .unwrap();
    let v: Value =
        serde_json::from_str(verbose["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(v["mode"], "ast_callgraph");
    assert_eq!(v["callees"], json!(["leaf", "cycle_a"]));
    assert_eq!(v["definitions"][0]["call_sites"][0]["loc"], "src/mid.rs:14");

    // 2. xerj_callers
    let callers_resp = xerj_mcp::handle_message_for_test(
        &url,
        None,
        call_msg(
            "xerj_callers",
            json!({"prefix": "cg", "symbol": "leaf", "verbose": true}),
        ),
    )
    .await
    .unwrap();
    let cv: Value = serde_json::from_str(
        callers_resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(cv["mode"], "ast_callgraph");
    assert_eq!(cv["total"], 3, "{cv}");
    let caller_names: Vec<&str> = cv["callers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(caller_names, vec!["cycle_a", "leaf", "mid"]);

    // 3. xerj_impact (depth=3 traverses mid->top and cycle_a->cycle_b without infinite loop)
    let impact_resp = xerj_mcp::handle_message_for_test(
        &url,
        None,
        call_msg(
            "xerj_impact",
            json!({"prefix": "cg", "symbol": "leaf", "depth": 3, "verbose": true}),
        ),
    )
    .await
    .unwrap();
    let iv: Value = serde_json::from_str(
        impact_resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(iv["mode"], "ast_callgraph");
    assert_eq!(iv["depth"], 3);
    assert_eq!(iv["truncated"], false);
    assert_eq!(iv["hops"].as_array().unwrap().len(), 2, "{iv}");
    assert_eq!(iv["hops"][0]["hop"], 1);
    assert_eq!(iv["hops"][0]["count"], 3);
    assert_eq!(iv["hops"][1]["hop"], 2);
    let hop2_names: Vec<&str> = iv["hops"][1]["callers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(hop2_names, vec!["cycle_b", "top"]);
    assert_eq!(
        iv["affected_files"],
        json!(["src/cycle.rs", "src/leaf.rs", "src/main.rs", "src/mid.rs"])
    );
}

#[tokio::test]
async fn older_index_without_callees_falls_back_cleanly_with_lexical_tag() {
    let docs = vec![json!({
        "ax_path": "src/legacy.rs",
        "start_line": 1,
        "end_line": 5,
        "body": "fn target() {}\nfn caller_old() {\n    target();\n}\n// target mentioned\n",
        "symbols": [
            {"name": "target", "kind": "function", "line": 1, "end_line": 1},
            {"name": "caller_old", "kind": "function", "line": 2, "end_line": 4}
        ]
    })];
    let url = start_mock(false, docs).await;

    let resp = xerj_mcp::handle_message_for_test(
        &url,
        None,
        call_msg(
            "xerj_callers",
            json!({"prefix": "old", "symbol": "target", "verbose": true}),
        ),
    )
    .await
    .unwrap();
    let v: Value =
        serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(v["mode"], "lexical_fallback", "{v}");
    assert!(
        v["callers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "caller_old"),
        "{v}"
    );

    // Callees on an older index explicitly tags unavailable_older_index.
    let callees = xerj_mcp::handle_message_for_test(
        &url,
        None,
        call_msg(
            "xerj_callees",
            json!({"prefix": "old", "symbol": "caller_old", "verbose": true}),
        ),
    )
    .await
    .unwrap();
    let cv: Value =
        serde_json::from_str(callees["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(cv["mode"], "unavailable_older_index", "{cv}");
}

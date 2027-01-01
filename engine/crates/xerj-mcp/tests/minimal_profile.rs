//! End-to-end stdio tests for `--profile minimal` and comma-separated `--tools` (#4001).

mod common;

use common::{reply_by_id, run_mcp};
use std::sync::{Arc, Mutex};

use axum::{routing::any, Json, Router};
use serde_json::json;

/// Minimal loopback mock node so end-to-end `tools/call` assertions verify real
/// request routing without touching any user data directory.
async fn mock_node() -> (String, Arc<Mutex<Vec<String>>>) {
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let log = seen.clone();
    let app = Router::new().fallback(any(
        move |uri: axum::http::Uri, method: axum::http::Method| {
            let entry = format!("{method} {}", uri.path());
            log.lock().unwrap().push(entry);
            async move {
                let path = uri.path();
                if path == "/" {
                    (
                        axum::http::StatusCode::OK,
                        Json(json!({
                            "name": "mock-node",
                            "version": { "number": "1.0.0-test" }
                        })),
                    )
                } else if path == "/_cluster/health" {
                    (
                        axum::http::StatusCode::OK,
                        Json(json!({ "status": "green", "number_of_nodes": 1 })),
                    )
                } else if path == "/_cat/indices" {
                    (axum::http::StatusCode::OK, Json(json!([])))
                } else if path.ends_with("/_mapping") {
                    (
                        axum::http::StatusCode::OK,
                        Json(json!({
                            "ax-code": {
                                "mappings": {
                                    "properties": {
                                        "body": { "type": "text" },
                                        "name": { "type": "keyword" },
                                        "kind": { "type": "keyword" }
                                    }
                                }
                            }
                        })),
                    )
                } else if path.ends_with("/_analyze") {
                    (
                        axum::http::StatusCode::OK,
                        Json(json!({ "tokens": [{ "token": "activedialog" }] })),
                    )
                } else if path.ends_with("/_search") {
                    (
                        axum::http::StatusCode::OK,
                        Json(json!({
                            "took": 1,
                            "hits": {
                                "total": { "value": 1, "relation": "eq" },
                                "hits": [{
                                    "_index": "ax-code",
                                    "_id": "1",
                                    "_score": 5.0,
                                    "_source": {
                                        "ax_path": "src/lib.rs",
                                        "start_line": 1,
                                        "line": 1,
                                        "name": "activeDialog",
                                        "kind": "function",
                                        "code": "fn activeDialog() {}",
                                        "body": "fn activeDialog() {}\nfn caller() {\n    activeDialog();\n}\n",
                                        "symbols": [
                                            { "name": "activeDialog", "kind": "function", "line": 1, "end_line": 1 },
                                            { "name": "caller", "kind": "function", "line": 2, "end_line": 4 }
                                        ]
                                    }
                                }]
                            }
                        })),
                    )
                } else {
                    (
                        axum::http::StatusCode::NOT_FOUND,
                        Json(json!({ "error": "not found" })),
                    )
                }
            }
        },
    ));
    let listener = xerj_common::loopback_test::expect_loopback(
        tokio::net::TcpListener::bind("127.0.0.1:0").await,
    );
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, seen)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn minimal_profile_serves_three_one_sentence_required_only_tools_and_enforces_allowlist() {
    let (url, seen) = mock_node().await;
    let requests = vec![
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "qwen-code-test", "version": "0.30.5" }
            }
        }),
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "xerj_search", "arguments": { "query": "activeDialog" } }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "xerj_search", "arguments": { "query": "activeDialog", "prefix": "proj" } }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": { "name": "xerj_def", "arguments": { "symbol": "activeDialog" } }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": { "name": "xerj_references", "arguments": { "symbol": "activeDialog" } }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": { "name": "xerj_status", "arguments": {} }
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": { "name": "xerj_memory_store", "arguments": { "namespace": "n", "text": "t" } }
        }),
    ];

    let (code, replies, stderr) = run_mcp(&url, &["--profile", "minimal"], &[], &requests);
    assert_eq!(code, Some(0), "stderr: {stderr}");

    let init = reply_by_id(&replies, 1);
    let instructions = init["result"]["instructions"].as_str().unwrap();
    assert!(
        instructions.len() <= 420,
        "instructions too long: {instructions}"
    );
    assert!(
        instructions.contains("xerj_search")
            && instructions.contains("xerj_def")
            && instructions.contains("xerj_references"),
        "{instructions}"
    );
    for unlisted in [
        "xerj_status",
        "xerj_memory_store",
        "xerj_memory_recall",
        "xerj_hub_ask",
    ] {
        assert!(
            !instructions.contains(unlisted),
            "minimal instructions must not advertise unlisted `{unlisted}`: {instructions}"
        );
    }

    let list_reply = reply_by_id(&replies, 2);
    let tools = list_reply["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["xerj_search", "xerj_def", "xerj_references"]);

    let total_bytes = serde_json::to_string(tools).unwrap().len();
    eprintln!("--profile minimal tools/list bytes: {total_bytes}");
    assert!(
        total_bytes <= 1_024,
        "minimal tools/list should fit under 1,024 bytes, got {total_bytes}"
    );

    for (tool, expected_arg) in [
        (&tools[0], "query"),
        (&tools[1], "symbol"),
        (&tools[2], "symbol"),
    ] {
        let desc = tool["description"].as_str().unwrap();
        assert!(
            desc.ends_with('.') && !desc[..desc.len() - 1].contains(". "),
            "{}: description must be a single sentence: `{desc}`",
            tool["name"]
        );
        let props = tool["inputSchema"]["properties"].as_object().unwrap();
        let keys: Vec<&str> = props.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            [expected_arg],
            "{}: minimal schema must list only `{expected_arg}`",
            tool["name"]
        );
        assert_eq!(
            tool["inputSchema"]["required"],
            json!([expected_arg]),
            "{}: required parameter mismatch",
            tool["name"]
        );
        assert_eq!(
            tool["_meta"]["anthropic/alwaysLoad"],
            json!(true),
            "{}: must request upfront loading",
            tool["name"]
        );
    }

    // Enabled tools succeed, including optional `prefix` when an agent rule supplies it.
    for ok_id in [3, 4, 5, 6] {
        let r = reply_by_id(&replies, ok_id);
        assert_eq!(
            r["result"]["isError"],
            json!(false),
            "id={ok_id} failed: {r}"
        );
    }
    assert!(
        seen.lock()
            .unwrap()
            .iter()
            .any(|p| p == "POST /proj-*/_search"),
        "optional prefix on xerj_search must still route to proj-*: {:?}",
        seen.lock().unwrap()
    );

    // Non-minimal tools are rejected on tools/call.
    for blocked_id in [7, 8] {
        let r = reply_by_id(&replies, blocked_id);
        assert_eq!(r["result"]["isError"], json!(true), "id={blocked_id}: {r}");
        let msg = r["result"]["content"][0]["text"].as_str().unwrap();
        assert!(msg.contains("--profile minimal"), "{msg}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tools_flag_and_env_accept_comma_separated_names_and_short_aliases() {
    let (url, _) = mock_node().await;
    let requests = vec![
        json!({ "jsonrpc": "2.0", "id": 3, "method": "initialize", "params": {} }),
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
        // Unlike `--profile`, `--tools` filters only `tools/list`; unlisted tools still run.
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "xerj_status", "arguments": {} }
        }),
    ];

    let (code, replies, stderr) =
        run_mcp(&url, &["--tools", "def,search,refs,def"], &[], &requests);
    assert_eq!(code, Some(0), "stderr: {stderr}");
    let tools = reply_by_id(&replies, 1)["result"]["tools"]
        .as_array()
        .unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["xerj_def", "xerj_search", "xerj_references"]);
    let instructions = reply_by_id(&replies, 3)["result"]["instructions"]
        .as_str()
        .unwrap();
    assert!(
        instructions.contains("Listed tools (3): xerj_def, xerj_search, xerj_references."),
        "{instructions}"
    );
    assert!(
        instructions.contains("Unlisted tools remain callable via tools/call."),
        "{instructions}"
    );
    assert!(instructions.len() <= 350, "{instructions}");
    let refs_bytes = serde_json::to_string(&tools[2]).unwrap().len();
    eprintln!("lean xerj_references bytes: {refs_bytes}");
    assert!(
        refs_bytes <= 1_100,
        "xerj_references lean spec should be compact (was ~2,366 B), got {refs_bytes}"
    );
    assert_eq!(
        reply_by_id(&replies, 2)["result"]["isError"],
        json!(false),
        "unlisted tool call should still succeed under --tools"
    );

    // Single-tool mode via XERJ_MCP_TOOLS=search.
    let (code, replies, stderr) =
        run_mcp(&url, &[], &[("XERJ_MCP_TOOLS", "search")], &requests[..2]);
    assert_eq!(code, Some(0), "stderr: {stderr}");
    let tools = reply_by_id(&replies, 1)["result"]["tools"]
        .as_array()
        .unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["xerj_search"]);

    // Unknown tool in comma list fails closed before serving.
    let (code, _, stderr) = run_mcp(&url, &["--tools", "def,no_such_tool"], &[], &requests[..2]);
    assert_ne!(code, Some(0), "expected non-zero exit for unknown tool");
    assert!(
        stderr.contains("no_such_tool"),
        "expected stderr to name unknown tool, got: {stderr}"
    );
}

#[test]
fn unavailable_hub_selections_fail_before_initialize_or_list() {
    let requests = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
    ];
    let no_hub = ("XERJ_HUB_PUBKEY", xerj_common::hub::HUB_PUBKEY_NONE);
    for (source, args, env) in [
        ("--tools", vec!["--tools", "hub_ask"], vec![no_hub]),
        (
            "XERJ_MCP_TOOLS",
            vec![],
            vec![no_hub, ("XERJ_MCP_TOOLS", "def,xerj_hub_ask")],
        ),
    ] {
        let (code, replies, stderr) = run_mcp("http://127.0.0.1:9", &args, &env, &requests);
        assert_ne!(code, Some(0), "{source} accepted an unavailable tool");
        assert!(replies.is_empty(), "{source} served a partial catalogue");
        assert!(
            stderr.contains(source)
                && stderr.contains("xerj_hub_ask")
                && stderr.contains("unavailable"),
            "{stderr}"
        );
    }
}

#[tokio::test]
async fn read_only_http_refuses_a_partially_unavailable_named_list() {
    let args = [
        "--http",
        "--bind",
        "127.0.0.1:0",
        "--no-autostart",
        "--tools",
        "search,memory_store",
    ]
    .map(str::to_owned);
    let error = tokio::time::timeout(std::time::Duration::from_secs(5), xerj_mcp::run(&args))
        .await
        .expect("an unavailable selection must fail before serving")
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("xerj_memory_store") && error.contains("read-only HTTP"),
        "{error}"
    );
}

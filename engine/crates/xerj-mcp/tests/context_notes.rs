use axum::{
    body::{to_bytes, Body},
    extract::{Request, State},
    http::{Method, StatusCode},
    response::{IntoResponse, Response},
    Router,
};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use xerj_common::context_notes::{ContextNote, ScopeKind};

#[derive(Clone, Default)]
struct Fixture {
    calls: Arc<Mutex<Vec<(String, String, String)>>>,
    missing: bool,
    oversized: bool,
    unrelated: bool,
}
fn note(path: &str, text: &str) -> Value {
    let note = ContextNote::new(ScopeKind::Folder, "project", path, Some("/repo"), text).unwrap();
    json!({"_id":note.id(),"_source":note})
}
fn hits(filtered: bool) -> Value {
    let rows:Vec<Value>=[("a","notes/2024/cache.rs"),("b","notes-archive/cache.rs")].into_iter().map(|(id,path)| {
        let mut hit=json!({"_index":"project-docs","_id":id,"_score":10,"_source":{"ax_run":"run1","ax_path":path,"path":path,"name":"Cache","kind":"struct","line":1,"start_line":1,"code":"pub struct Cache;","body":"pub struct Cache;\nfn caller() { Cache; }\n"}});
        if filtered {hit.as_object_mut().unwrap().remove("_source");}
        hit
    }).collect();
    json!({"timed_out":false,"_shards":{"failed":0},"hits":{"total":{"value":rows.len(),"relation":"eq"},"hits":rows}})
}
async fn endpoint(State(f): State<Fixture>, request: Request) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    let auth = request
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    f.calls
        .lock()
        .unwrap()
        .push((method.to_string(), path.clone(), auth.clone()));
    let bytes = to_bytes(request.into_body(), 4 * 1024 * 1024)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    let reply = if path == "/_alias" {
        json!({"project-docs":{"aliases":{"visible":{"filter":{"match_none":{}}}}},"autoindex-context":{"aliases":{"metadata":{}}}})
    } else if path == "/_cat/indices" {
        json!([{"index":"project-docs"},{"index":"autoindex-context"}])
    } else if path.ends_with("/_mapping") {
        let mut mapping = json!({"body":{"type":"text"},"code":{"type":"text"},"name":{"type":"keyword"},"kind":{"type":"keyword"},"line":{"type":"long"},"ax_path":{"type":"keyword"}});
        if !f.unrelated {
            mapping["ax_run"] = json!({"type":"keyword"});
        }
        json!({"project-docs":{"mappings":{"properties":mapping}}})
    } else if path == "/autoindex-context" && method == Method::HEAD {
        return (
            if f.missing {
                StatusCode::NOT_FOUND
            } else if auth == "ApiKey B" {
                StatusCode::FORBIDDEN
            } else {
                StatusCode::OK
            },
            Body::empty(),
        )
            .into_response();
    } else if path == "/autoindex-context/_search" {
        if auth == "ApiKey B" {
            return (StatusCode::FORBIDDEN, axum::Json(json!({"error":"denied"}))).into_response();
        }
        if f.oversized {
            return axum::Json(json!({"padding":"x".repeat(2*1024*1024)})).into_response();
        }
        let owner = if auth == "ApiKey C" { "C" } else { "A" };
        let notes = vec![
            note("", &format!("root-{owner}")),
            note("notes", &format!("parent-{owner}")),
            note("notes/2024", &format!("child-{owner}")),
        ];
        json!({"timed_out":false,"hits":{"total":{"value":notes.len(),"relation":"eq"},"hits":notes}})
    } else if path == "/autoindex-catalog/_search" {
        json!({"timed_out":false,"hits":{"total":{"value":2,"relation":"eq"},"hits":[{"_source":{"doc_kind":"dataset","index_name":"project-docs","slug":"docs","run_id":"run1"}},{"_source":{"doc_kind":"run","prefix":"project","root":"/repo","run_id":"run1","started":"2026-12-10T00:00:00Z"}}]}})
    } else if path == "/_mget" {
        let docs:Vec<Value>=body["docs"].as_array().unwrap().iter().map(|d| {
            let id=d["_id"].as_str().unwrap();let path=if id=="a" {"notes/2024/cache.rs"} else {"notes-archive/cache.rs"};
            json!({"_index":"project-docs","_id":id,"found":true,"_source":{"ax_path":path,"ax_run":"run1"}})
        }).collect();
        json!({"docs":docs})
    } else if path == "/_msearch" {
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        let responses: Vec<Value> = text
            .lines()
            .collect::<Vec<_>>()
            .chunks(2)
            .map(|pair| {
                if pair[1].contains("missing") {
                    json!({"hits":{"total":{"value":0},"hits":[]}})
                } else {
                    hits(false)
                }
            })
            .collect();
        json!({"responses":responses})
    } else if path.ends_with("/_analyze") {
        json!({"tokens":[{"token":"Cache"}]})
    } else if path.ends_with("/_search") {
        let mut response = hits(body.get("_source") == Some(&Value::Bool(false)));
        if path.starts_with("/*/") || path == "/_search" || path.starts_with("/note-alias/") {
            response["hits"]["hits"].as_array_mut().unwrap().push(json!({"_index":"autoindex-context","_id":"secret","_source":{"text":"PRIVATE NOTE DOCUMENT"}}));
        }
        response
    } else {
        json!({})
    };
    axum::Json(reply).into_response()
}
async fn node(f: Fixture) -> (String, tokio::task::JoinHandle<()>) {
    let app = Router::new().fallback(endpoint).with_state(f);
    let listener = xerj_common::loopback_test::expect_loopback(
        tokio::net::TcpListener::bind("127.0.0.1:0").await,
    );
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, app.into_make_service())
            .await
            .unwrap();
    });
    (url, server)
}
async fn call(url: &str, auth: &str, name: &str, args: Value) -> Value {
    xerj_mcp::handle_message_for_test(url,Some(auth.to_owned()),json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":args}})).await.unwrap()["result"].clone()
}
fn payload(result: &Value) -> Value {
    assert_eq!(result["isError"], false, "{result}");
    serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
}
fn assert_notes(body: &Value) {
    let rows = body.pointer("/hits/hits").unwrap().as_array().unwrap();
    assert_eq!(rows[0]["context"]["text"], "child-A", "{body}");
    assert_eq!(rows[1]["context"]["text"], "root-A", "{body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn context_mcp_search_json_compact_def_and_projection_parity() {
    let f = Fixture::default();
    let (url, server) = node(f.clone()).await;
    let result = call(
        &url,
        "ApiKey A",
        "xerj_search",
        json!({"index":"project-*","query":{"match_all":{}},"format":"json"}),
    )
    .await;
    assert_notes(&payload(&result));
    let compact = call(
        &url,
        "ApiKey A",
        "xerj_search",
        json!({"prefix":"project","query":"Cache","format":"compact"}),
    )
    .await;
    assert!(
        compact["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("child-A"),
        "{compact}"
    );
    let def = call(
        &url,
        "ApiKey A",
        "xerj_def",
        json!({"prefix":"project","symbol":"Cache","format":"json"}),
    )
    .await;
    assert_notes(&payload(&def));
    let projected = payload(
        &call(
            &url,
            "ApiKey A",
            "xerj_search",
            json!({"prefix":"project","query":{"match_all":{}},"_source":false,"format":"json"}),
        )
        .await,
    );
    assert_notes(&projected);
    assert!(projected["hits"]["hits"][0].get("_source").is_none());
    assert!(f
        .calls
        .lock()
        .unwrap()
        .iter()
        .any(|(_, p, _)| p == "/_mget"));
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn context_batch_and_references_keep_notes_and_citations() {
    let f = Fixture::default();
    let (url, server) = node(f.clone()).await;
    let result=payload(&call(&url,"ApiKey A","xerj_batch_search",json!({"prefix":"project","queries":["Cache","missing",{"unexpected":true}],"max_tokens":4000})).await);
    assert_eq!(
        result["results"][0]["hits"][0]["citation"]["context"]["text"], "child-A",
        "{result}"
    );
    assert_eq!(result["results"][1]["status"], "abstain");
    assert_eq!(result["results"][2]["status"], "error");
    let count = f
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, p, _)| p == "/autoindex-context/_search")
        .count();
    assert_eq!(count, 1);
    let refs = payload(
        &call(
            &url,
            "ApiKey A",
            "xerj_references",
            json!({"prefix":"project","symbol":"Cache"}),
        )
        .await,
    );
    assert!(
        refs["references"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["context"]["text"] == "child-A"),
        "{refs}"
    );
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn context_missing_unrelated_forbidden_and_credentials_are_isolated() {
    for f in [
        Fixture {
            missing: true,
            ..Fixture::default()
        },
        Fixture {
            unrelated: true,
            ..Fixture::default()
        },
    ] {
        let (url, server) = node(f.clone()).await;
        let body = payload(
            &call(
                &url,
                "ApiKey A",
                "xerj_search",
                json!({"prefix":"project","query":"Cache","format":"json"}),
            )
            .await,
        );
        assert!(body["hits"]["hits"]
            .as_array()
            .unwrap()
            .iter()
            .all(|h| h.get("context").is_none()));
        assert_eq!(
            f.calls
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, p, _)| p == "/autoindex-context/_search")
                .count(),
            0
        );
        if f.unrelated {
            assert!(!f
                .calls
                .lock()
                .unwrap()
                .iter()
                .any(|(_, p, _)| p.starts_with("/autoindex-context")));
        }
        server.abort();
    }
    let f = Fixture::default();
    let (url, server) = node(f.clone()).await;
    for (auth, expected) in [
        ("ApiKey A", Some("child-A")),
        ("ApiKey B", None),
        ("ApiKey C", Some("child-C")),
    ] {
        let body = payload(
            &call(
                &url,
                auth,
                "xerj_search",
                json!({"prefix":"project","query":"Cache","format":"json"}),
            )
            .await,
        );
        assert_eq!(
            body["hits"]["hits"][0]["context"]["text"].as_str(),
            expected,
            "{body}"
        );
    }
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn context_wildcard_exclusion_and_oversized_notes_are_safe() {
    let f = Fixture::default();
    let (url, server) = node(f.clone()).await;
    let body = payload(
        &call(
            &url,
            "ApiKey A",
            "xerj_search",
            json!({"index":"*","query":{"match_all":{}},"format":"json"}),
        )
        .await,
    );
    assert!(
        body["hits"]["hits"]
            .as_array()
            .unwrap()
            .iter()
            .all(|h| h["_index"] != "autoindex-context"),
        "{body}"
    );
    assert!(f
        .calls
        .lock()
        .unwrap()
        .iter()
        .any(|(_, p, _)| p == "/project-docs/_search"));
    server.abort();
    let f = Fixture {
        oversized: true,
        ..Fixture::default()
    };
    let (url, server) = node(f).await;
    let body = payload(
        &call(
            &url,
            "ApiKey A",
            "xerj_search",
            json!({"prefix":"project","query":"Cache","format":"json"}),
        )
        .await,
    );
    assert!(body["hits"]["hits"][0].get("context").is_none());
    assert_eq!(body["_xerj"]["context_status"], "unavailable");
    server.abort();
}

fn stdio(
    messages: Vec<Value>,
    url: Option<&str>,
    code_home: Option<&std::path::Path>,
) -> Vec<Value> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut command = Command::new(env!("CARGO_BIN_EXE_xerj-mcp"));
    command
        .args(["--tools", "all", "--auth", "ApiKey A"])
        .env("XERJ_DISABLE_FEEDBACK", "true")
        .env("XERJ_MCP_FACTS", "off")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(url) = url {
        command.args(["--url", url]);
    }
    if let Some(root) = code_home {
        command.env("XERJ_CODE_HOME", root);
    }
    let mut child = command.spawn().unwrap();
    let mut input = child.stdin.take().unwrap();
    for message in messages {
        writeln!(input, "{message}").unwrap();
    }
    drop(input);
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}
fn initialize() -> Value {
    json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"context-tests","version":"1"}}})
}

#[test]
fn context_direct_json_rpc_keeps_all_published_input_schemas() {
    let replies = stdio(
        vec![
            initialize(),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
        ],
        None,
        None,
    );
    let served = &replies.iter().find(|r| r["id"] == 2).unwrap()["result"];
    let expected: Value = serde_json::from_str(include_str!(
        "../../../../landing/docs/agents/schemas/mcp-tools.json"
    ))
    .unwrap();
    assert_eq!(served["tools"].as_array().unwrap().len(), 25);
    assert_eq!(served, &expected);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn context_code_tool_uses_the_shared_ranked_boundary() {
    let (url, server) = node(Fixture::default()).await;
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir(home.path().join("state")).unwrap();
    std::fs::write(home.path().join("state/demo.json"),json!({"corpus":"demo","indexed_at":"2026-12-10T00:00:00Z","prefix":"project","index_prefix":"project-","url":url,"autoindex_exit":0}).to_string()).unwrap();
    let replies = stdio(
        vec![
            initialize(),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"xerj_code_search","arguments":{"corpus":"demo","query":"Cache","stale_ok":true}}}),
        ],
        Some(&url),
        Some(home.path()),
    );
    let result = &replies.iter().find(|r| r["id"] == 2).unwrap()["result"];
    assert_eq!(result["isError"], false, "{result}");
    assert!(
        result["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("child-A"),
        "{result}"
    );
    server.abort();
}

#[tokio::test]
async fn context_alias_cannot_expose_companion_documents() {
    let (url, server) = node(Fixture::default()).await;
    let result = call(
        &url,
        "ApiKey A",
        "xerj_search",
        json!({"index":"note-alias","query":{"match_all":{}},"format":"json"}),
    )
    .await;
    assert_eq!(result["isError"], true, "{result}");
    assert!(!result.to_string().contains("PRIVATE NOTE DOCUMENT"));
    server.abort();
}

#[tokio::test]
async fn context_tight_budgets_keep_notes_or_refuse_explicitly() {
    let (url, server) = node(Fixture::default()).await;
    for format in ["json", "compact", "meatl", "meatl_passage"] {
        for budget in [32, 256, 512] {
            let result = call(
                &url,
                "ApiKey A",
                "xerj_search",
                json!({"prefix":"project","query":"Cache","format":format,"max_tokens":budget}),
            )
            .await;
            let text = result["content"][0]["text"].as_str().unwrap();
            if result["isError"] == true {
                assert!(
                    text.contains("context") && text.contains("budget"),
                    "{result}"
                );
            } else {
                assert!(text.contains("child-A"), "{format} {budget}: {text}");
                assert!(text.contains("root-A"), "{format} {budget}: {text}");
            }
        }
    }
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn context_batch_and_references_handle_unavailable_and_insufficient_budgets() {
    for tool in ["xerj_batch_search", "xerj_references"] {
        let f = Fixture::default();
        let (url, server) = node(f).await;
        let args = if tool == "xerj_batch_search" {
            json!({"prefix":"project","queries":["Cache"],"max_tokens":32})
        } else {
            json!({"prefix":"project","symbol":"Cache","max_tokens":32})
        };
        let result = call(&url, "ApiKey A", tool, args.clone()).await;
        assert_eq!(result["isError"], true, "{result}");
        let mut args = args;
        args["max_tokens"] = json!(4000);
        let body = payload(&call(&url, "ApiKey B", tool, args).await);
        assert_eq!(body["_xerj"]["context_status"], "unavailable", "{body}");
        assert!(!body.to_string().contains("child-A"));
        server.abort();
    }
}

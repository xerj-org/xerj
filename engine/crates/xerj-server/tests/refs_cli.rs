//! End-to-end CLI tests for `xerj refs` and `xerj references` (#3999).
use std::sync::{Arc, Mutex};

use axum::{
    extract::State,
    http::{HeaderMap, Method, StatusCode},
    routing::any,
    Json, Router,
};
use serde_json::{json, Value};

#[derive(Clone)]
struct MockState {
    required_auth: Option<String>,
    seen_auth: Arc<Mutex<Vec<Option<String>>>>,
    seen_paths: Arc<Mutex<Vec<String>>>,
    docs: Arc<Vec<Value>>,
}

async fn mock_handler(
    State(state): State<MockState>,
    method: Method,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> (StatusCode, Json<Value>) {
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    state.seen_auth.lock().unwrap().push(auth.clone());
    state
        .seen_paths
        .lock()
        .unwrap()
        .push(uri.path().to_string());

    if let Some(expected) = &state.required_auth {
        if auth.as_deref() != Some(expected.as_str()) {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({
                    "error": { "type": "security_exception", "reason": "unauthorized" },
                    "status": 401
                })),
            );
        }
    }

    let path = uri.path();
    if method == Method::GET && path.ends_with("/_mapping") {
        let prefix = path
            .trim_start_matches('/')
            .strip_suffix("/_mapping")
            .unwrap_or("ax");
        let index_name = if prefix.contains('*') {
            prefix.replace('*', "code")
        } else {
            prefix.to_string()
        };
        return (
            StatusCode::OK,
            Json(json!({
                index_name: {
                    "mappings": {
                        "properties": {
                            "body": { "type": "text" },
                            "symbols": { "type": "nested" }
                        }
                    }
                }
            })),
        );
    }

    if path.ends_with("/_analyze") {
        let req: Value = serde_json::from_slice(&body).unwrap_or_default();
        let tok = req["text"].as_str().unwrap_or("").to_lowercase();
        return (
            StatusCode::OK,
            Json(json!({ "tokens": [{ "token": tok }] })),
        );
    }

    if path.ends_with("/_search") {
        if path.contains("autoindex-catalog") {
            return (
                StatusCode::OK,
                Json(json!({ "hits": { "total": { "value": 0 }, "hits": [] } })),
            );
        }
        let req: Value = serde_json::from_slice(&body).unwrap_or_default();
        let from = req["from"].as_u64().unwrap_or(0) as usize;
        let size = req["size"].as_u64().unwrap_or(100) as usize;
        let total = state.docs.len();
        let page: Vec<Value> = state
            .docs
            .iter()
            .skip(from)
            .take(size)
            .enumerate()
            .map(|(i, d)| json!({ "_id": format!("doc-{}", from + i), "_source": d }))
            .collect();
        return (
            StatusCode::OK,
            Json(json!({
                "hits": {
                    "total": { "value": total },
                    "hits": page
                }
            })),
        );
    }

    (StatusCode::OK, Json(json!({})))
}

async fn start_mock(
    required_auth: Option<&str>,
    docs: Vec<Value>,
) -> (String, MockState, tokio::task::JoinHandle<()>) {
    let state = MockState {
        required_auth: required_auth.map(str::to_string),
        seen_auth: Arc::new(Mutex::new(Vec::new())),
        seen_paths: Arc::new(Mutex::new(Vec::new())),
        docs: Arc::new(docs),
    };
    let app = Router::new()
        .fallback(any(mock_handler))
        .with_state(state.clone());
    let listener = xerj_common::loopback_test::expect_loopback(
        tokio::net::TcpListener::bind("127.0.0.1:0").await,
    );
    let url = format!("http://{}", listener.local_addr().unwrap());
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (url, state, handle)
}

fn sample_docs() -> Vec<Value> {
    vec![
        json!({
            "ax_path": "crates/core/src/processor.rs",
            "start_line": 1,
            "end_line": 10,
            "body": "pub trait Processor {\n    /// Configures max_batch.\n    fn max_batch(&self) -> usize {\n        64\n    }\n}\n/*\n * max_batch block comment\n */\nlet x = 1; // trailing max_batch\n",
            "symbols": [
                { "name": "Processor", "kind": "trait", "line": 1, "end_line": 6 },
                { "name": "max_batch", "kind": "method", "line": 3, "end_line": 5 }
            ]
        }),
        json!({
            "ax_path": "crates/rt-std/src/engine.rs",
            "start_line": 1,
            "end_line": 5,
            "body": "fn run_node() {\n    let (max_batch, max_bytes) = (8, 1024); // max_batch note\n    // another max_batch comment\n    let url = \"https://example.com\"; max_batch_helper();\n}\n",
            "symbols": [
                { "name": "run_node", "kind": "function", "line": 1, "end_line": 5 }
            ]
        }),
        json!({
            "ax_path": "docs/tuning.md",
            "start_line": 1,
            "end_line": 2,
            "body": "# Tuning\nSet `max_batch` to 64.\n"
        }),
    ]
}

#[tokio::test]
async fn cli_refs_and_references_alias_format_json_and_code_only_work() {
    let (url, state, server) = start_mock(Some("ApiKey secret-tok"), sample_docs()).await;
    let home = tempfile::tempdir().unwrap();

    // 1. `xerj references` alias with --url, --prefix, --api-key (also test hoisted --url)
    let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_xerj"))
        .args([
            "--url",
            &url,
            "references",
            "--prefix",
            "proj",
            "--api-key",
            "secret-tok",
            "--disable-feedback",
            "max_batch",
        ])
        .env("HOME", home.path())
        .env("XERJ_NO_AUTOSTART", "1")
        .env("XERJ_DISABLE_FEEDBACK", "true")
        .output()
        .await
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout:\n{stdout}\nstderr:\n{stderr}");

    // Definitions first with [kind name], then uses with [kind name]
    let lines: Vec<&str> = stdout.lines().collect();
    assert!(
        lines[0].starts_with(
            "def  crates/core/src/processor.rs:3 [trait Processor]  fn max_batch(&self) -> usize {"
        ),
        "unexpected first line:\n{stdout}"
    );
    assert!(
        stdout.contains("use  crates/rt-std/src/engine.rs:2 [function run_node]  let (max_batch, max_bytes) = (8, 1024); // max_batch note"),
        "missing use line:\n{stdout}"
    );
    assert!(
        stdout.contains("use  docs/tuning.md:2  Set `max_batch` to 64."),
        "default mode should include docs hit:\n{stdout}"
    );
    assert!(
        state
            .seen_paths
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.contains("proj-")),
        "expected --prefix proj to query proj-* indices: {:?}",
        state.seen_paths.lock().unwrap()
    );
    assert!(
        state
            .seen_auth
            .lock()
            .unwrap()
            .iter()
            .all(|a| a.as_deref() == Some("ApiKey secret-tok")),
        "expected ApiKey auth header: {:?}",
        state.seen_auth.lock().unwrap()
    );

    // 2. `xerj refs --code-only --json` drops comments, doc comments, and Markdown
    let json_out = tokio::process::Command::new(env!("CARGO_BIN_EXE_xerj"))
        .args([
            "refs",
            "--url",
            &url,
            "--prefix",
            "proj",
            "--api-key",
            "secret-tok",
            "--code-only",
            "--json",
            "--disable-feedback",
            "max_batch",
        ])
        .env("HOME", home.path())
        .env("XERJ_NO_AUTOSTART", "1")
        .env("XERJ_DISABLE_FEEDBACK", "true")
        .output()
        .await
        .unwrap();
    assert!(
        json_out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&json_out.stderr)
    );
    let parsed: Value = serde_json::from_slice(&json_out.stdout).expect("valid JSON output");
    assert_eq!(parsed["symbol"], "max_batch");
    assert_eq!(parsed["definitions"].as_array().unwrap().len(), 1);
    assert_eq!(
        parsed["total"], 1,
        "only the 1 real code reference should remain: {parsed}"
    );
    assert_eq!(
        parsed["references"][0]["path"],
        "crates/rt-std/src/engine.rs"
    );
    assert_eq!(parsed["references"][0]["line"], 2);

    // 3. `xerj refs --json` without --code-only matches MCP `xerj_references`
    let full_json_out = tokio::process::Command::new(env!("CARGO_BIN_EXE_xerj"))
        .args([
            "refs",
            "--url",
            &url,
            "--prefix",
            "proj",
            "--api-key",
            "secret-tok",
            "--json",
            "--disable-feedback",
            "max_batch",
        ])
        .env("HOME", home.path())
        .env("XERJ_NO_AUTOSTART", "1")
        .env("XERJ_DISABLE_FEEDBACK", "true")
        .output()
        .await
        .unwrap();
    assert!(full_json_out.status.success());
    let full_parsed: Value = serde_json::from_slice(&full_json_out.stdout).unwrap();
    let mcp = xerj_mcp::handle_message_for_test(
        &url,
        Some("ApiKey secret-tok".to_string()),
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "xerj_references", "arguments": { "prefix": "proj", "symbol": "max_batch", "format": "json" } }
        }),
    )
    .await
    .unwrap();
    let mcp_val: Value =
        serde_json::from_str(mcp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(full_parsed["total"], mcp_val["total"]);
    assert_eq!(full_parsed["definitions"], mcp_val["definitions"]);
    assert_eq!(full_parsed["references"], mcp_val["references"]);

    server.abort();
    let _ = server.await;
}

#[test]
fn cli_references_usage_errors_and_disk_refs_still_work() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    std::fs::write(
        work.path().join("sample.rs"),
        "fn target_fn() {}\nfn caller() { target_fn(); }\n",
    )
    .unwrap();

    // `xerj references` with missing symbol exits 2
    let bad = std::process::Command::new(env!("CARGO_BIN_EXE_xerj"))
        .args(["references", "--disable-feedback"])
        .env("HOME", home.path())
        .env("XERJ_NO_AUTOSTART", "1")
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(2));
    assert!(bad.stdout.is_empty());

    // `xerj references` with unreachable node does not fall back to disk
    let unreachable = std::process::Command::new(env!("CARGO_BIN_EXE_xerj"))
        .args([
            "references",
            "--url",
            "http://127.0.0.1:1",
            "--disable-feedback",
            "target_fn",
        ])
        .current_dir(work.path())
        .env("HOME", home.path())
        .env("XERJ_NO_AUTOSTART", "1")
        .output()
        .unwrap();
    assert_ne!(unreachable.status.code(), Some(0));

    // `xerj refs <symbol> <path>` keeps disk scan working offline
    let disk = std::process::Command::new(env!("CARGO_BIN_EXE_xerj"))
        .args(["refs", "target_fn", work.path().to_str().unwrap()])
        .env("HOME", home.path())
        .env("XERJ_NO_AUTOSTART", "1")
        .output()
        .unwrap();
    let disk_out = String::from_utf8_lossy(&disk.stdout);
    assert!(
        disk.status.success(),
        "{disk_out}\n{}",
        String::from_utf8_lossy(&disk.stderr)
    );
    assert!(disk_out.contains("target_fn"), "{disk_out}");
}

#[test]
fn plain_cli_refs_skips_autostart_and_falls_back_on_non_http_listener() {
    use std::io::{Read, Write};

    let work = tempfile::tempdir().unwrap();
    std::fs::write(
        work.path().join("sample.rs"),
        "fn target_fn() {}\nfn caller() { target_fn(); }\n",
    )
    .unwrap();

    // 1. A recorded local node on a closed port must NOT be autostarted by plain `xerj refs`.
    let closed_listener =
        xerj_common::loopback_test::expect_loopback(std::net::TcpListener::bind("127.0.0.1:0"));
    let closed_port = closed_listener.local_addr().unwrap().port();
    drop(closed_listener);
    let closed_url = format!("http://127.0.0.1:{closed_port}");

    let home = tempfile::tempdir().unwrap();
    let data_dir = tempfile::tempdir().unwrap();
    let by_port = home.path().join(".xerj/by-port");
    std::fs::create_dir_all(&by_port).unwrap();
    std::fs::write(
        by_port.join(format!("{closed_port}.data-dir")),
        format!("{}\n", data_dir.path().display()),
    )
    .unwrap();
    let record = json!({
        "port": closed_port,
        "args": ["--definitely-not-a-valid-flag", "--data-dir", data_dir.path()],
        "cwd": null,
        "pid": 1,
        "role": "primary"
    });
    std::fs::write(
        data_dir
            .path()
            .join(xerj_common::localnode::LAUNCH_RECORD_FILE),
        serde_json::to_string(&record).unwrap(),
    )
    .unwrap();

    let no_autostart_out = std::process::Command::new(env!("CARGO_BIN_EXE_xerj"))
        .args(["refs", "target_fn"])
        .current_dir(work.path())
        .env("HOME", home.path())
        .env("XERJ_URL", &closed_url)
        .env("XERJ_DISABLE_FEEDBACK", "true")
        .env_remove("XERJ_NO_AUTOSTART")
        .output()
        .unwrap();
    let na_stdout = String::from_utf8_lossy(&no_autostart_out.stdout);
    let na_stderr = String::from_utf8_lossy(&no_autostart_out.stderr);
    assert!(
        no_autostart_out.status.success(),
        "stdout:\n{na_stdout}\nstderr:\n{na_stderr}"
    );
    assert!(na_stdout.contains("target_fn"), "stdout:\n{na_stdout}");
    assert!(
        !na_stderr.contains("local node")
            && !na_stderr.contains("nothing answers")
            && !na_stderr.contains("started"),
        "plain `xerj refs` should not attempt autostart, stderr:\n{na_stderr}"
    );
    assert!(!xerj_common::localnode::url_accepts(&closed_url));

    // 2. A non-HTTP TCP listener on the port must not suppress disk fallback.
    let fake_tcp =
        xerj_common::loopback_test::expect_loopback(std::net::TcpListener::bind("127.0.0.1:0"));
    let fake_port = fake_tcp.local_addr().unwrap().port();
    let fake_url = format!("http://127.0.0.1:{fake_port}");
    let fake_thread = xerj_common::thread_spawn::try_spawn("non-http-stub", move || {
        if let Ok((mut stream, _)) = fake_tcp.accept() {
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_millis(200)));
            let mut buf = [0u8; 256];
            let _ = stream.read(&mut buf);
            let _ = stream.write_all(b"NOT-HTTP\r\n");
        }
    })
    .expect("spawn non-http stub");

    let non_http_out = std::process::Command::new(env!("CARGO_BIN_EXE_xerj"))
        .args(["refs", "target_fn"])
        .current_dir(work.path())
        .env("HOME", home.path())
        .env("XERJ_URL", &fake_url)
        .env("XERJ_NO_AUTOSTART", "1")
        .env("XERJ_DISABLE_FEEDBACK", "true")
        .output()
        .unwrap();
    let _ = fake_thread.join();
    let nh_stdout = String::from_utf8_lossy(&non_http_out.stdout);
    let nh_stderr = String::from_utf8_lossy(&non_http_out.stderr);
    assert!(
        non_http_out.status.success(),
        "stdout:\n{nh_stdout}\nstderr:\n{nh_stderr}"
    );
    assert!(nh_stdout.contains("target_fn"), "stdout:\n{nh_stdout}");
}

//! `index.xerj_vectors: deferred` (rc.106): a `semantic_text` index publishes
//! documents without their derived vectors, so they are keyword-searchable at
//! once, and the node embeds them in the background with the index's own
//! embedder. These tests pin the contract:
//!
//! * the bulk response comes back before any embedding call is made;
//! * BM25 finds every document straight away;
//! * `GET /{index}/_xerj_vectors` reports the pending share, then 100% once
//!   the backfill is done, and `semantic` search then finds the documents;
//! * an index without the setting still embeds inline (`state: inline`);
//! * a node restart in the middle resumes from the index's own state.
//!
//! The mock answers OpenAI `/v1/embeddings` and counts the texts it embedded.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

const DIMS: usize = 8;

async fn mock_embedder() -> (String, Arc<AtomicUsize>) {
    let texts = Arc::new(AtomicUsize::new(0));
    let counter = texts.clone();
    let app = axum::Router::new().route(
        "/v1/embeddings",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            let counter = counter.clone();
            async move {
                let inputs: Vec<String> = match body.get("input") {
                    Some(Value::Array(items)) => items
                        .iter()
                        .map(|v| v.as_str().unwrap_or("").to_string())
                        .collect(),
                    Some(Value::String(s)) => vec![s.clone()],
                    _ => vec![],
                };
                counter.fetch_add(inputs.len(), Ordering::SeqCst);
                let data: Vec<Value> = inputs
                    .iter()
                    .enumerate()
                    .map(|(index, text)| {
                        // A crude bag-of-letters vector: texts sharing words point
                        // the same way, which is all `semantic` needs here.
                        let mut embedding = vec![0.01_f64; DIMS];
                        for b in text.bytes() {
                            embedding[(b as usize) % DIMS] += 1.0;
                        }
                        json!({"index": index, "embedding": embedding})
                    })
                    .collect();
                (StatusCode::OK, axum::Json(json!({"data": data})))
            }
        }),
    );
    let listener = xerj_common::loopback_test::expect_loopback(
        tokio::net::TcpListener::bind("127.0.0.1:0").await,
    );
    let addr = listener.local_addr().expect("mock embedder addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}/v1/embeddings"), texts)
}

fn proxy_node(endpoint: &str, data_dir: &std::path::Path) -> axum::Router {
    let mut config = xerj_common::config::Config::default();
    config.server.data_dir = data_dir.to_string_lossy().into_owned();
    config.auth.enabled = false;
    config.storage.wal_sync = xerj_common::config::WalSync::Async;
    config.embedding.mode = "proxy".into();
    config.embedding.default_endpoint = endpoint.to_string();
    config.embedding.default_model = "mock-embed".into();
    let metrics = xerj_common::metrics::Metrics::new().expect("metrics");
    let engine = xerj_engine::Engine::new(config.clone()).expect("engine");
    let state = xerj_api::state::AppState::new(config, engine, metrics);
    xerj_api::router::build_es_compat_router(state)
}

async fn call(app: &axum::Router, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(path);
    let body = if body.is_null() {
        Body::empty()
    } else {
        req = req.header("content-type", "application/json");
        Body::from(body.to_string())
    };
    let response = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn bulk(app: &axum::Router, index: &str, docs: usize) {
    let mut ndjson = String::new();
    for i in 0..docs {
        ndjson.push_str(&json!({"index": {"_index": index, "_id": i.to_string()}}).to_string());
        ndjson.push('\n');
        ndjson.push_str(
            &json!({"body": format!("document number {i} about the quarterly revenue report")})
                .to_string(),
        );
        ndjson.push('\n');
    }
    let request = Request::builder()
        .method("POST")
        .uri("/_bulk?refresh=true")
        .header("content-type", "application/x-ndjson")
        .body(Body::from(ndjson))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    assert_eq!(status, StatusCode::OK, "bulk failed: {body}");
    assert_eq!(body.get("errors"), Some(&json!(false)), "bulk: {body}");
}

async fn create(app: &axum::Router, index: &str, deferred: bool) {
    let mut body = json!({"mappings": {"properties": {
        "body": {"type": "semantic_text", "dimensions": DIMS}
    }}});
    if deferred {
        body["settings"] = json!({"index": {"xerj_vectors": "deferred"}});
    }
    let (status, resp) = call(app, "PUT", &format!("/{index}"), body).await;
    assert_eq!(status, StatusCode::OK, "create: {resp}");
}

async fn vectors(app: &axum::Router, index: &str) -> Value {
    let (status, body) = call(app, "GET", &format!("/{index}/_xerj_vectors"), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body.pointer(&format!("/indices/{index}"))
        .cloned()
        .unwrap_or(Value::Null)
}

async fn wait_complete(app: &axum::Router, index: &str) -> Value {
    let started = std::time::Instant::now();
    loop {
        let status = vectors(app, index).await;
        if status["state"] == "complete" && status["coverage_pct"] == json!(100.0) {
            return status;
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(60),
            "backfill did not finish: {status}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

async fn semantic_hits(app: &axum::Router, index: &str) -> usize {
    let (status, body) = call(
        app,
        "POST",
        &format!("/{index}/_search"),
        json!({"size": 50, "query": {"semantic": {"field": "body", "query": "quarterly revenue", "k": 50}}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body.pointer("/hits/hits")
        .and_then(Value::as_array)
        .map_or(0, Vec::len)
}

async fn bm25_count(app: &axum::Router, index: &str) -> u64 {
    let (status, body) = call(
        app,
        "POST",
        &format!("/{index}/_count"),
        json!({"query": {"match": {"body": "revenue"}}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["count"].as_u64().unwrap_or(0)
}

fn quiet(ms: u64) {
    // One value for the whole test binary; every test sets the same one.
    std::env::set_var("XERJ_VECTOR_BACKFILL_QUIET_MS", ms.to_string());
    std::env::set_var("XERJ_VECTOR_BACKFILL_RETRY_MS", "300");
}

#[tokio::test(flavor = "multi_thread")]
async fn deferred_index_is_keyword_searchable_first_and_backfills_vectors() {
    quiet(1_500);
    let (endpoint, texts) = mock_embedder().await;
    let dir = tempfile::tempdir().unwrap();
    let app = proxy_node(&endpoint, dir.path());
    create(&app, "kb", true).await;
    let before = texts.load(Ordering::SeqCst);
    bulk(&app, "kb", 40).await;
    // Published without embedding anything.
    assert_eq!(texts.load(Ordering::SeqCst), before, "bulk embedded inline");
    assert_eq!(bm25_count(&app, "kb").await, 40);
    let status = vectors(&app, "kb").await;
    assert_eq!(status["mode"], "deferred", "{status}");
    assert_eq!(status["docs_with_vectors"], 0, "{status}");
    assert_eq!(status["docs_pending"], 40, "{status}");
    assert_ne!(status["state"], "complete", "{status}");
    assert_eq!(
        semantic_hits(&app, "kb").await,
        0,
        "no vector yet, no kNN hit"
    );

    let done = wait_complete(&app, "kb").await;
    assert_eq!(done["semantic_docs"], 40, "{done}");
    assert_eq!(done["docs_with_vectors"], 40, "{done}");
    assert_eq!(done["docs_pending"], 0, "{done}");
    assert_eq!(done["failed"], 0, "{done}");
    assert!(
        texts.load(Ordering::SeqCst) >= before + 40,
        "backfill embedded"
    );
    let (_, refreshed) = call(&app, "POST", "/kb/_refresh", Value::Null).await;
    let _ = refreshed;
    assert_eq!(semantic_hits(&app, "kb").await, 40);
    // Backfill re-publishes; it never duplicates.
    assert_eq!(bm25_count(&app, "kb").await, 40);
    let (_, doc) = call(&app, "GET", "/kb/_doc/3", Value::Null).await;
    assert!(
        doc.pointer("/_source/body_vector").is_some(),
        "vector stored: {doc}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_index_without_the_setting_embeds_inline() {
    quiet(1_500);
    let (endpoint, texts) = mock_embedder().await;
    let dir = tempfile::tempdir().unwrap();
    let app = proxy_node(&endpoint, dir.path());
    create(&app, "inline", false).await;
    let before = texts.load(Ordering::SeqCst);
    bulk(&app, "inline", 5).await;
    assert!(
        texts.load(Ordering::SeqCst) >= before + 5,
        "inline embedding"
    );
    let status = vectors(&app, "inline").await;
    assert_eq!(status["mode"], "inline", "{status}");
    assert_eq!(status["state"], "inline", "{status}");
    assert_eq!(semantic_hits(&app, "inline").await, 5);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restart_mid_backfill_resumes_from_the_index_itself() {
    quiet(1_500);
    let (endpoint, texts) = mock_embedder().await;
    let dir = tempfile::tempdir().unwrap();
    {
        let app = proxy_node(&endpoint, dir.path());
        create(&app, "resume", true).await;
        bulk(&app, "resume", 12).await;
        let (_, flushed) = call(&app, "POST", "/resume/_flush", Value::Null).await;
        let _ = flushed;
        // Dropped inside the quiet period: nothing was embedded.
    }
    let before = texts.load(Ordering::SeqCst);
    let app = proxy_node(&endpoint, dir.path());
    assert_eq!(bm25_count(&app, "resume").await, 12);
    let done = wait_complete(&app, "resume").await;
    assert_eq!(done["docs_with_vectors"], 12, "{done}");
    assert!(texts.load(Ordering::SeqCst) >= before + 12);
    let _ = call(&app, "POST", "/resume/_refresh", Value::Null).await;
    assert_eq!(semantic_hits(&app, "resume").await, 12);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_write_blocked_index_pauses_without_embedding_then_resumes() {
    quiet(1_500);
    let (endpoint, texts) = mock_embedder().await;
    let dir = tempfile::tempdir().unwrap();
    let app = proxy_node(&endpoint, dir.path());
    create(&app, "blocked", true).await;
    bulk(&app, "blocked", 10).await;
    let (status, body) = call(
        &app,
        "PUT",
        "/blocked/_settings",
        json!({"index": {"blocks": {"write": true}}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let before = texts.load(Ordering::SeqCst);
    // Past the quiet period: the pass sees the block and pauses.
    let started = std::time::Instant::now();
    let paused = loop {
        let s = vectors(&app, "blocked").await;
        if s["last_error"]
            .as_str()
            .is_some_and(|e| e.contains("paused"))
        {
            break s;
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(30),
            "{s}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    };
    assert_eq!(paused["docs_with_vectors"], 0, "{paused}");
    tokio::time::sleep(std::time::Duration::from_millis(1_000)).await;
    assert_eq!(
        texts.load(Ordering::SeqCst),
        before,
        "nothing is embedded while writes are refused"
    );
    let (status, body) = call(
        &app,
        "PUT",
        "/blocked/_settings",
        json!({"index": {"blocks": {"write": false}}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let done = wait_complete(&app, "blocked").await;
    assert_eq!(done["docs_with_vectors"], 10, "{done}");
    assert!(done.get("last_error").is_none(), "{done}");
}

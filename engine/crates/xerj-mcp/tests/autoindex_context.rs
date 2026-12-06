//! End-to-end integration test for `xerj autoindex context` (#3802):
//! context notes stored in `autoindex-catalog` attach to search, msearch,
//! `xerj_search`, `xerj_def`, and `xerj_batch_search` results with deepest-wins
//! tree inheritance.
use serde_json::{json, Value};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn context_notes_inherit_deepest_wins_across_search_and_mcp() {
    let tmp = tempfile::tempdir().unwrap();
    let mut config = xerj_common::config::Config::default();
    config.server.data_dir = tmp.path().join("data").to_string_lossy().into_owned();
    config.storage.wal_sync = xerj_common::config::WalSync::Async;
    config.auth.enabled = false;
    let metrics = xerj_common::metrics::Metrics::new().unwrap();
    let engine = xerj_engine::Engine::new(config.clone()).unwrap();
    let state = xerj_api::state::AppState::new(config, engine, metrics);
    let app = xerj_api::router::build_es_compat_router(state);
    let listener = xerj_common::loopback_test::expect_loopback(
        tokio::net::TcpListener::bind("127.0.0.1:0").await,
    );
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, app.into_make_service())
            .await
            .unwrap();
    });

    let client = reqwest::Client::new();
    for index in ["ax-notes", "work-docs"] {
        let res = client
            .put(format!("{url}/{index}"))
            .json(&json!({
                "settings": {"index": {"strict_unknown_fields": true}},
                "mappings": {"properties": {
                    "ax_path": {"type": "keyword"},
                    "title": {"type": "text"},
                    "body": {"type": "text"}
                }}
            }))
            .send()
            .await
            .unwrap();
        assert!(res.status().is_success(), "{}", res.text().await.unwrap());
    }

    let docs = [
        (
            "ax-notes",
            "1",
            "notes/2024/plan.md",
            "quarterly roadmap alpha",
        ),
        ("ax-notes", "2", "notes/ideas.md", "quarterly roadmap alpha"),
        (
            "ax-notes",
            "3",
            "meetings/standup.md",
            "quarterly roadmap alpha",
        ),
        (
            "work-docs",
            "4",
            "notes/client.md",
            "quarterly roadmap alpha",
        ),
    ];
    for (index, id, path, body) in docs {
        let res = client
            .put(format!("{url}/{index}/_doc/{id}?refresh=true"))
            .json(&json!({"ax_path": path, "title": path, "body": body}))
            .send()
            .await
            .unwrap();
        assert!(res.status().is_success(), "{}", res.text().await.unwrap());
    }

    let url_clone = url.clone();
    tokio::task::spawn_blocking(move || {
        let es = xerj_autoindex::esclient::Es::new(&url_clone, None).unwrap();
        xerj_autoindex::context::add_context(
            &es,
            Some("./notes"),
            Some("ax"),
            "Personal notes, not client work",
        )
        .unwrap();
        xerj_autoindex::context::add_context(
            &es,
            Some("./notes/2024"),
            Some("ax"),
            "2024 personal archive",
        )
        .unwrap();
        xerj_autoindex::context::add_context(&es, None, Some("work"), "Client work, NDA").unwrap();

        let listed = xerj_autoindex::context::list_contexts(&es, None).unwrap();
        assert_eq!(listed.len(), 3);
    })
    .await
    .unwrap();

    // 1. Plain `xerj_search` on `ax`: deepest note wins under `notes/2024`,
    //    parent note inherits under `notes/`, and `meetings/` gets none.
    let mcp = xerj_mcp::handle_message_for_test(
        &url,
        None,
        json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "xerj_search", "arguments": {"prefix": "ax", "query": "quarterly roadmap"}}
        }),
    )
    .await
    .unwrap();
    assert_eq!(mcp["result"]["isError"], false, "{mcp}");
    let body: Value =
        serde_json::from_str(mcp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let hits = body["hits"]["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 3, "{body}");

    let ctx_for = |path: &str| -> Option<String> {
        hits.iter()
            .find(|h| h.pointer("/_source/ax_path").and_then(Value::as_str) == Some(path))
            .and_then(|h| h.get("_context"))
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    assert_eq!(
        ctx_for("notes/2024/plan.md").as_deref(),
        Some("2024 personal archive")
    );
    assert_eq!(
        ctx_for("notes/ideas.md").as_deref(),
        Some("Personal notes, not client work")
    );
    assert_eq!(ctx_for("meetings/standup.md"), None);

    // 2. Prefix-level context note applies across `work-*` even with overlapping folder name `notes/`.
    let mcp_work = xerj_mcp::handle_message_for_test(
        &url,
        None,
        json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": "xerj_search", "arguments": {"prefix": "work", "query": "quarterly"}}
        }),
    )
    .await
    .unwrap();
    let work_body: Value =
        serde_json::from_str(mcp_work["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(work_body["hits"]["hits"][0]["_context"], "Client work, NDA");

    // 3. `xerj_batch_search` (`_msearch` + citations) also preserves `_context`.
    let batch = xerj_mcp::handle_message_for_test(
        &url,
        None,
        json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {"name": "xerj_batch_search", "arguments": {
                "prefix": "ax",
                "queries": ["quarterly roadmap"]
            }}
        }),
    )
    .await
    .unwrap();
    assert_eq!(batch["result"]["isError"], false, "{batch}");
    let batch_body: Value =
        serde_json::from_str(batch["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let batch_hits = batch_body["results"][0]["hits"]
        .as_array()
        .unwrap_or_else(|| panic!("missing results[0].hits in {batch_body}"));
    assert!(
        batch_hits.iter().any(|h| {
            h.pointer("/citation/ax_path").and_then(Value::as_str) == Some("notes/2024/plan.md")
                && h.pointer("/citation/_context").and_then(Value::as_str)
                    == Some("2024 personal archive")
        }),
        "{batch_body}"
    );

    // 4. Removing the child note falls back to the parent note cleanly.
    let url_clone = url.clone();
    tokio::task::spawn_blocking(move || {
        let es = xerj_autoindex::esclient::Es::new(&url_clone, None).unwrap();
        let removed =
            xerj_autoindex::context::remove_context(&es, Some("./notes/2024"), Some("ax")).unwrap();
        assert_eq!(removed.len(), 1);
    })
    .await
    .unwrap();

    let after_rm = xerj_mcp::handle_message_for_test(
        &url,
        None,
        json!({
            "jsonrpc": "2.0", "id": 4, "method": "tools/call",
            "params": {"name": "xerj_search", "arguments": {"prefix": "ax", "query": "quarterly"}}
        }),
    )
    .await
    .unwrap();
    let after_body: Value =
        serde_json::from_str(after_rm["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let plan_after = after_body["hits"]["hits"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| {
            h.pointer("/_source/ax_path").and_then(Value::as_str) == Some("notes/2024/plan.md")
        })
        .unwrap();
    assert_eq!(plan_after["_context"], "Personal notes, not client work");

    server.abort();
    let _ = server.await;
}

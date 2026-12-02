use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;
use xerj_api::{router::build_es_compat_router, state::AppState};
use xerj_common::{config::Config, metrics::Metrics};
use xerj_engine::Engine;

fn app(config: &Config) -> axum::Router {
    build_es_compat_router(AppState::new(
        config.clone(),
        Engine::new(config.clone()).unwrap(),
        Metrics::new().unwrap(),
    ))
}

async fn send(app: &axum::Router, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn snapshot_listing_reads_committed_manifests_after_restart() {
    let data = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.server.data_dir = data.path().to_str().unwrap().into();
    config.auth.enabled = false;
    let repository = json!({"type": "fs", "settings": {"location": data.path().join("backups")}});
    let first = app(&config);
    assert_eq!(
        send(&first, "PUT", "/_snapshot/backups", repository.clone())
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        send(&first, "GET", "/_snapshot/backups/_all", json!({})).await,
        (StatusCode::OK, json!({"snapshots": []}))
    );
    assert_eq!(
        send(&first, "PUT", "/docs", json!({})).await.0,
        StatusCode::OK
    );
    for name in ["second", "first"] {
        let (status, response) = send(
            &first,
            "PUT",
            &format!("/_snapshot/backups/{name}"),
            json!({"indices": "docs"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{response}");
    }
    // A crash can leave a fully written manifest in an unpublished sibling.
    for name in [
        ".first.building-00000000000000000000000000000001",
        ".first.replaced-00000000000000000000000000000002",
    ] {
        let work = data.path().join("backups").join(name);
        std::fs::create_dir(&work).unwrap();
        std::fs::copy(
            data.path().join("backups/first/manifest.json"),
            work.join("manifest.json"),
        )
        .unwrap();
    }
    std::fs::create_dir(data.path().join("backups/incomplete")).unwrap();
    drop(first);
    let restarted = app(&config);
    send(&restarted, "PUT", "/_snapshot/backups", repository).await;
    let (status, response) = send(&restarted, "GET", "/_snapshot/backups/_all", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    let snapshots = response["snapshots"].as_array().unwrap();
    assert_eq!(snapshots.len(), 2);
    assert_eq!(snapshots[0]["snapshot"], "first");
    assert_eq!(snapshots[1]["snapshot"], "second");
    let (status, wildcard) = send(&restarted, "GET", "/_snapshot/backups/*", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(wildcard, response);
    struct NoIndices;
    impl xerj_engine::index_guard::IndexVisibility for NoIndices {
        fn visible(&self, _: &str) -> bool {
            false
        }
    }
    let hidden = xerj_engine::index_guard::scoped(
        std::sync::Arc::new(NoIndices),
        send(&restarted, "GET", "/_snapshot/backups/_all", json!({})),
    )
    .await;
    assert_eq!(hidden, (StatusCode::OK, json!({"snapshots": []})));
    let hidden = xerj_engine::index_guard::scoped(
        std::sync::Arc::new(NoIndices),
        send(&restarted, "GET", "/_snapshot/backups/first", json!({})),
    )
    .await;
    assert_eq!(hidden.0, StatusCode::NOT_FOUND);
    let special = ".published.building-00000000000000000000000000000003";
    let (status, created) = send(
        &restarted,
        "PUT",
        &format!("/_snapshot/backups/{special}"),
        json!({"indices": "docs"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let (status, special_info) = send(
        &restarted,
        "GET",
        &format!("/_snapshot/backups/{special}"),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{special_info}");
    assert_eq!(special_info["snapshots"][0]["snapshot"], special);
    for snapshot in snapshots {
        assert_eq!(snapshot["indices"], json!(["docs"]));
        assert!(snapshot.get("xerj_files").is_none());
    }
    let (status, named) = send(&restarted, "GET", "/_snapshot/backups/first", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{named}");
    assert_eq!(named["snapshots"][0], snapshots[0]);
    assert_eq!(
        send(&restarted, "GET", "/_snapshot/missing/_all", json!({}))
            .await
            .0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn snapshot_listing_refuses_corrupt_manifests_and_external_roots() {
    let data = tempfile::tempdir().unwrap();
    let external = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.server.data_dir = data.path().to_str().unwrap().into();
    config.auth.enabled = false;
    let router = app(&config);
    let root = data.path().join("backups");
    std::fs::create_dir_all(root.join("broken")).unwrap();
    std::fs::write(root.join("broken/manifest.json"), b"{truncated").unwrap();
    send(
        &router,
        "PUT",
        "/_snapshot/local",
        json!({"type":"fs","settings":{"location":root}}),
    )
    .await;
    assert!(send(&router, "GET", "/_snapshot/local/_all", json!({}))
        .await
        .0
        .is_server_error());
    send(
        &router,
        "PUT",
        "/_snapshot/external",
        json!({"type":"fs","settings":{"location":external.path()}}),
    )
    .await;
    assert_eq!(
        send(&router, "GET", "/_snapshot/external/_all", json!({}))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
}

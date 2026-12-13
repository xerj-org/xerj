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

#[tokio::test]
async fn delete_snapshot_endpoint_deletes_handles_404_and_refuses_traversal() {
    let data = tempfile::tempdir().unwrap();
    let external = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.server.data_dir = data.path().to_str().unwrap().into();
    config.auth.enabled = false;
    let router = app(&config);
    let root = data.path().join("backups");
    let repository = json!({"type": "fs", "settings": {"location": root}});

    assert_eq!(
        send(&router, "PUT", "/_snapshot/backups", repository)
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        send(&router, "PUT", "/docs", json!({})).await.0,
        StatusCode::OK
    );
    for name in ["s1", "s2"] {
        assert_eq!(
            send(
                &router,
                "PUT",
                &format!("/_snapshot/backups/{name}"),
                json!({"indices": "docs"}),
            )
            .await
            .0,
            StatusCode::OK
        );
    }

    // Delete existing snapshot.
    let (status, body) = send(&router, "DELETE", "/_snapshot/backups/s1", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({"acknowledged": true}));
    assert!(!root.join("s1").exists());
    assert!(root.join("s2").is_dir());

    // Subsequent GET and DELETE return 404 without echoing host paths.
    assert_eq!(
        send(&router, "GET", "/_snapshot/backups/s1", json!({}))
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    let (status, body) = send(&router, "DELETE", "/_snapshot/backups/s1", json!({})).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let body_str = body.to_string();
    assert!(
        !body_str.contains(data.path().to_str().unwrap()),
        "error must not echo host path: {body_str}"
    );

    // Missing repo -> 404.
    assert_eq!(
        send(&router, "DELETE", "/_snapshot/missing/s1", json!({}))
            .await
            .0,
        StatusCode::NOT_FOUND
    );

    // Path traversal attempts are refused and never delete outside the repo.
    let outside_sentinel = data.path().join("sentinel");
    std::fs::create_dir_all(&outside_sentinel).unwrap();
    std::fs::write(outside_sentinel.join("manifest.json"), b"{}").unwrap();
    for bad in [
        "/_snapshot/backups/..%2Fsentinel",
        "/_snapshot/backups/..",
        "/_snapshot/backups/.",
    ] {
        let (status, body) = send(&router, "DELETE", bad, json!({})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad} -> {body}");
        assert!(
            !body.to_string().contains(data.path().to_str().unwrap()),
            "{bad} echoed host path: {body}"
        );
    }
    assert!(
        outside_sentinel.is_dir(),
        "traversal attempt must not touch sibling directory"
    );
    assert!(root.join("s2").is_dir(), "unrelated snapshot untouched");

    // External repo outside data_dir is refused without echoing its host path.
    std::fs::create_dir_all(external.path().join("ext")).unwrap();
    std::fs::write(external.path().join("ext/manifest.json"), b"{}").unwrap();
    assert_eq!(
        send(
            &router,
            "PUT",
            "/_snapshot/external",
            json!({"type": "fs", "settings": {"location": external.path()}}),
        )
        .await
        .0,
        StatusCode::OK
    );
    let (status, body) = send(&router, "DELETE", "/_snapshot/external/ext", json!({})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        !body.to_string().contains(external.path().to_str().unwrap()),
        "error must not echo external host path: {body}"
    );
    assert!(external.path().join("ext").is_dir());
}

#[tokio::test]
async fn verify_snapshot_endpoint_checks_integrity_without_touching_live_index() {
    let data = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.server.data_dir = data.path().to_str().unwrap().into();
    config.auth.enabled = false;
    let router = app(&config);
    let root = data.path().join("backups");

    assert_eq!(
        send(
            &router,
            "PUT",
            "/_snapshot/backups",
            json!({"type": "fs", "settings": {"location": root}}),
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        send(&router, "PUT", "/docs", json!({})).await.0,
        StatusCode::OK
    );
    for i in 0..5 {
        assert_eq!(
            send(
                &router,
                "PUT",
                &format!("/docs/_doc/d{i}"),
                json!({"title": format!("doc {i}")}),
            )
            .await
            .0,
            StatusCode::CREATED
        );
    }
    assert_eq!(
        send(&router, "POST", "/docs/_flush", json!({})).await.0,
        StatusCode::OK
    );

    for name in ["clean", "corrupt", "missing_file", "legacy"] {
        assert_eq!(
            send(
                &router,
                "PUT",
                &format!("/_snapshot/backups/{name}"),
                json!({"indices": "docs"}),
            )
            .await
            .0,
            StatusCode::OK
        );
    }

    // Add 3 more docs after snapshots: live index has 8 documents.
    for i in 5..8 {
        assert_eq!(
            send(
                &router,
                "PUT",
                &format!("/docs/_doc/d{i}"),
                json!({"title": format!("doc {i}")}),
            )
            .await
            .0,
            StatusCode::CREATED
        );
    }

    // Clean snapshot verifies with verified: true and files_checked > 0.
    let (status, body) = send(
        &router,
        "POST",
        "/_snapshot/backups/clean/_verify",
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["snapshot"], "clean");
    assert_eq!(body["verified"], true);
    assert_eq!(body["indices"], json!(["docs"]));
    assert!(body["files_checked"].as_u64().unwrap() > 0, "{body}");

    // Flip one byte in `corrupt` snapshot -> fails without touching live index.
    let seg = std::fs::read_dir(root.join("corrupt/docs/segments"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().and_then(|x| x.to_str()) == Some("seg"))
        .expect("segment file in snapshot");
    let mut bytes = std::fs::read(&seg).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0xff;
    std::fs::write(&seg, &bytes).unwrap();
    let (status, body) = send(
        &router,
        "POST",
        "/_snapshot/backups/corrupt/_verify",
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    let body_str = body.to_string();
    assert!(body_str.contains("sha256 mismatch"), "{body_str}");
    assert!(
        !body_str.contains(data.path().to_str().unwrap()),
        "error must not echo host path: {body_str}"
    );

    // Delete one file in `missing_file` snapshot -> fails with missing.
    let missing_seg = std::fs::read_dir(root.join("missing_file/docs/segments"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().and_then(|x| x.to_str()) == Some("seg"))
        .expect("segment file in snapshot");
    std::fs::remove_file(&missing_seg).unwrap();
    let (status, body) = send(
        &router,
        "POST",
        "/_snapshot/backups/missing_file/_verify",
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert!(body.to_string().contains("missing"), "{body}");

    // Legacy manifest without `xerj_files` -> honest verified: false.
    let legacy_manifest_path = root.join("legacy/manifest.json");
    let mut manifest: Value =
        serde_json::from_slice(&std::fs::read(&legacy_manifest_path).unwrap()).unwrap();
    manifest.as_object_mut().unwrap().remove("xerj_files");
    std::fs::write(
        &legacy_manifest_path,
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
    let (status, body) = send(
        &router,
        "POST",
        "/_snapshot/backups/legacy/_verify",
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["snapshot"], "legacy");
    assert_eq!(body["verified"], false);
    assert_eq!(body["reason"], "legacy manifest without checksums");
    assert_eq!(body["indices"], json!(["docs"]));
    assert_eq!(body["files_checked"], 0);

    // Missing snapshot and missing repo -> 404.
    assert_eq!(
        send(
            &router,
            "POST",
            "/_snapshot/backups/does_not_exist/_verify",
            json!({}),
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        send(
            &router,
            "POST",
            "/_snapshot/missing/clean/_verify",
            json!({})
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );

    // Live index still has all 8 documents untouched.
    let (status, count) = send(&router, "GET", "/docs/_count", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{count}");
    assert_eq!(count["count"], 8);
}

#[tokio::test]
async fn snapshot_repo_registration_and_deletion_persist_across_restart() {
    let data = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.server.data_dir = data.path().to_str().unwrap().into();
    config.auth.enabled = false;
    let repository = json!({
        "type": "fs",
        "settings": { "location": data.path().join("my-backups") }
    });

    // Boot 1: register repo, create an index, take a snapshot.
    {
        let router = app(&config);
        let (status, body) = send(&router, "PUT", "/_snapshot/my_repo", repository.clone()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, json!({"acknowledged": true}));

        assert_eq!(
            send(&router, "PUT", "/docs", json!({})).await.0,
            StatusCode::OK
        );
        let (status, snap) = send(
            &router,
            "PUT",
            "/_snapshot/my_repo/snap1",
            json!({"indices": "docs"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{snap}");
    }

    // Boot 2: reopen on the same data_dir WITHOUT re-registering `my_repo`.
    // Both GET /_snapshot/my_repo and GET /_snapshot/my_repo/_all must work immediately.
    {
        let restarted = app(&config);
        let (status, repo_body) = send(&restarted, "GET", "/_snapshot/my_repo", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{repo_body}");
        assert_eq!(repo_body, json!({"my_repo": repository}));

        let (status, all_repos) = send(&restarted, "GET", "/_snapshot/_all", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{all_repos}");
        assert_eq!(all_repos, json!({"my_repo": repository}));

        let (status, snaps) = send(&restarted, "GET", "/_snapshot/my_repo/_all", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{snaps}");
        let list = snaps["snapshots"].as_array().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0]["snapshot"], "snap1");

        let (status, del) = send(&restarted, "DELETE", "/_snapshot/my_repo", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{del}");
        assert_eq!(del, json!({"acknowledged": true}));

        assert_eq!(
            send(&restarted, "DELETE", "/_snapshot/my_repo", json!({}))
                .await
                .0,
            StatusCode::NOT_FOUND
        );
    }

    // Boot 3: deletion persisted durably across restart.
    {
        let restarted = app(&config);
        assert_eq!(
            send(&restarted, "GET", "/_snapshot/my_repo", json!({}))
                .await
                .0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            send(&restarted, "GET", "/_snapshot/my_repo/_all", json!({}))
                .await
                .0,
            StatusCode::NOT_FOUND
        );
        let (status, all_repos) = send(&restarted, "GET", "/_snapshot/_all", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{all_repos}");
        assert_eq!(all_repos, json!({}));
    }
}

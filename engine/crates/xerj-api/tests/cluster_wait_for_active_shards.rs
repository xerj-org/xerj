//! `wait_for_active_shards` on document writes.
//!
//! On a 3-node ring with `number_of_replicas: 2`, one replica is taken out of
//! the in-sync set. A write that asks for 3 active copies (or `all`) is then
//! refused with `503 unavailable_shards_exception` once `timeout` passes, and
//! nothing is written; a write that asks for 2 is stored. A write that asks
//! for `all` while the replica is still out waits, and is stored once backfill
//! puts the replica back in sync. Single-node mode holds one copy, so asking
//! for 2 times out the same way.
//!
//! A replica that stops answering while still in the in-sync set is not
//! counted (each listed replica is probed), and a `DELETE` on a missing index
//! answers 404 at once instead of waiting for copies.

use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use tokio::sync::watch;
use tower::ServiceExt;
use xerj_api::cluster_shard::ApiShardHandler;
use xerj_cluster::node::in_memory::{InMemoryBus, InMemoryTransport};
use xerj_cluster::runner::ClusterRunner;
use xerj_cluster::{ApplyEffect, ClusterCommand, ClusterHandle, ClusterNode};
use xerj_engine::EngineMetadataApplier;

struct Member {
    app: Router,
    state: xerj_api::state::AppState,
    engine: std::sync::Arc<xerj_engine::Engine>,
    shutdown: watch::Sender<bool>,
    handle: ClusterHandle,
    _runner: tokio::task::JoinHandle<()>,
    _dir: tempfile::TempDir,
}

/// Hang guard for raft waits, not a timing budget.
const RAFT_HANG_GUARD: Duration = Duration::from_secs(120);

async fn ring() -> Vec<Member> {
    let bus = InMemoryBus::new();
    let ids = ["n1", "n2", "n3"];
    let mut members = Vec::new();
    for id in ids {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = xerj_common::config::Config::default();
        config.server.data_dir = dir.path().to_string_lossy().into_owned();
        let metrics = xerj_common::metrics::Metrics::new().expect("metrics");
        let engine = xerj_engine::Engine::new(config.clone()).expect("engine");
        let state = xerj_api::state::AppState::new(config, engine, metrics);
        let peers: Vec<String> = ids
            .iter()
            .filter(|peer| **peer != id)
            .map(|peer| (*peer).to_string())
            .collect();
        let transport = InMemoryTransport::new(id.to_string(), bus.clone()).await;
        let mut node = ClusterNode::new(id.to_string(), peers, Box::new(transport));
        node.set_applier(std::sync::Arc::new(EngineMetadataApplier {
            engine: std::sync::Arc::clone(&state.engine),
        }));
        let handle = node.handle();
        state.engine.attach_cluster(handle.clone());
        handle.set_shard_handler(std::sync::Arc::new(ApiShardHandler::new(state.clone())));
        let engine = std::sync::Arc::clone(&state.engine);
        let (shutdown, shutdown_rx) = watch::channel(false);
        let mut runner = ClusterRunner::new(node, Duration::from_millis(5), shutdown_rx);
        let task = tokio::spawn(async move {
            runner.run().await;
        });
        let app = xerj_api::router::build_es_compat_router(state.clone());
        members.push(Member {
            app,
            state,
            engine,
            shutdown,
            handle,
            _runner: task,
            _dir: dir,
        });
    }
    members
}

async fn send(app: &Router, req: Request<Body>) -> (StatusCode, Value) {
    let response = app.clone().oneshot(req).await.expect("response");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn request(method: &str, path: &str, content_type: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", content_type)
        .body(Body::from(body.to_string()))
        .expect("request")
}

fn raft_not_acknowledged(status: StatusCode, body: &Value) -> bool {
    let text = body.to_string();
    status == StatusCode::SERVICE_UNAVAILABLE
        && [
            "no elected raft leader",
            "timed out waiting for the metadata change to commit on a majority",
            "raft leadership changed before the metadata write committed",
        ]
        .iter()
        .any(|reason| text.contains(reason))
}

/// Send; while raft has not acknowledged a metadata change, send again.
/// Elections run on wall-clock timers (#3469); these tests are about what
/// happens after a change commits.
async fn send_retrying(app: &Router, make: impl Fn() -> Request<Body>) -> (StatusCode, Value) {
    for _ in 0..500 {
        let (status, body) = send(app, make()).await;
        if raft_not_acknowledged(status, &body) {
            tokio::time::sleep(Duration::from_millis(20)).await;
            continue;
        }
        if body.pointer("/error/type").and_then(Value::as_str)
            == Some("resource_already_exists_exception")
        {
            return (StatusCode::OK, body);
        }
        return (status, body);
    }
    panic!("raft never acknowledged the request");
}

async fn wait_leader(members: &[Member]) {
    tokio::time::timeout(RAFT_HANG_GUARD, async {
        loop {
            if members.iter().filter(|m| m.handle.is_leader()).count() == 1 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("one raft leader");
}

async fn wait_open(member: &Member, index: &str) {
    tokio::time::timeout(RAFT_HANG_GUARD, async {
        while member.engine.get_index(index).is_err() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{index} never opened on {}", member.handle.node_id()));
}

async fn wait_in_sync(members: &[Member], shard: u32, want: &[String]) {
    let mut want = want.to_vec();
    want.sort();
    tokio::time::timeout(RAFT_HANG_GUARD, async {
        loop {
            let done = members.iter().all(|member| {
                let mut got = member.engine.replica_nodes("orders", shard);
                got.sort();
                got == want
            });
            if done {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        let seen: Vec<Vec<String>> = members
            .iter()
            .map(|m| m.engine.replica_nodes("orders", shard))
            .collect();
        panic!("in-sync for shard {shard} stayed {seen:?}, wanted {want:?}")
    });
}

async fn title_on(member: &Member, index: &str, id: &str) -> Option<String> {
    member
        .engine
        .get_index(index)
        .ok()?
        .get_document(id)
        .await
        .ok()
        .flatten()
        .and_then(|doc| doc.get("title").and_then(Value::as_str).map(str::to_string))
}

fn error_type(body: &Value) -> Option<&str> {
    body.pointer("/error/type").and_then(Value::as_str)
}

fn restore_handler(member: &Member) {
    member
        .handle
        .set_shard_handler(std::sync::Arc::new(ApiShardHandler::new(
            member.state.clone(),
        )));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn writes_wait_for_the_requested_active_copies_and_write_nothing_when_short() {
    let members = ring().await;
    wait_leader(&members).await;

    let settings = json!({ "settings": { "index": { "number_of_replicas": 2 } } }).to_string();
    let (status, body) = send_retrying(&members[0].app, || {
        request("PUT", "/orders", "application/json", &settings)
    })
    .await;
    assert!(status.is_success(), "create: {status} {body}");
    for member in &members {
        wait_open(member, "orders").await;
    }

    // An id whose shard has a primary and two placed replicas.
    let (id, primary, replica_a, replica_b, shard) = (0..64)
        .find_map(|n| {
            let id = format!("w{n}");
            let primary = members
                .iter()
                .position(|m| m.engine.owns_shard("orders", &id))?;
            let (shard, _) = members[primary]
                .engine
                .primary_of("orders", &id)
                .ok()
                .flatten()?;
            let replicas = members[primary]
                .engine
                .placed_replica_nodes("orders", shard);
            if replicas.len() != 2 {
                return None;
            }
            let at = |node: &str| members.iter().position(|m| m.handle.node_id() == node);
            Some((id, primary, at(&replicas[0])?, at(&replicas[1])?, shard))
        })
        .expect("an id whose shard has two placed replicas");
    for member in [replica_a, replica_b] {
        let store = xerj_cluster::replica_index_name("orders", shard).expect("store");
        wait_open(&members[member], &store).await;
    }
    let live_id = members[replica_b].handle.node_id().to_string();
    let stale_id = members[replica_a].handle.node_id().to_string();

    // Take replica_a out of the in-sync set. Its handler stays cleared so
    // backfill cannot copy the shard back and re-publish it yet.
    members[replica_a].handle.clear_shard_handler();
    for _ in 0..500 {
        match members[primary]
            .handle
            .propose(ClusterCommand::SetShardInSync {
                index: "orders".to_string(),
                shard,
                nodes: vec![live_id.clone()],
            })
            .await
        {
            Ok(ApplyEffect::Applied) => break,
            _ => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    }
    wait_in_sync(&members, shard, std::slice::from_ref(&live_id)).await;

    // The write goes through a node that is not the primary: the coordinating
    // node checks before forwarding.
    let writer = &members[replica_b].app;
    let doc = json!({ "title": "three" }).to_string();

    let (status, body) = send(
        writer,
        request(
            "PUT",
            &format!("/orders/_doc/{id}?wait_for_active_shards=3&timeout=300ms"),
            "application/json",
            &doc,
        ),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "two active copies cannot meet a request for three: {body}"
    );
    assert_eq!(
        error_type(&body),
        Some("unavailable_shards_exception"),
        "{body}"
    );
    let reason = body
        .pointer("/error/reason")
        .and_then(Value::as_str)
        .unwrap_or("");
    assert!(
        reason.contains("have 2, needed 3") && reason.contains("Timeout: [300ms]"),
        "{body}"
    );
    for member in &members {
        assert_eq!(
            title_on(member, "orders", &id).await,
            None,
            "a refused write is not stored on {}",
            member.handle.node_id()
        );
    }

    let (status, body) = send(
        writer,
        request(
            "PUT",
            &format!("/orders/_doc/{id}?wait_for_active_shards=all&timeout=200ms"),
            "application/json",
            &doc,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(
        body.pointer("/error/reason")
            .and_then(Value::as_str)
            .is_some_and(|r| r.contains("shard count of [ALL]")),
        "{body}"
    );

    let (status, body) = send(
        writer,
        request(
            "PUT",
            &format!("/orders/_create/{id}?wait_for_active_shards=3&timeout=200ms"),
            "application/json",
            &doc,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "_create: {body}");
    assert_eq!(title_on(&members[primary], "orders", &id).await, None);

    // Two copies are active, so asking for two stores the write.
    let (status, body) = send(
        writer,
        request(
            "PUT",
            &format!("/orders/_doc/{id}?wait_for_active_shards=2&timeout=5s"),
            "application/json",
            &json!({ "title": "two" }).to_string(),
        ),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "two of two active copies: {body}"
    );
    assert_eq!(
        title_on(&members[primary], "orders", &id).await.as_deref(),
        Some("two")
    );

    // `_update`, `DELETE`, and a `_bulk` action are refused the same way and
    // leave the stored document as it was.
    let (status, body) = send(
        writer,
        request(
            "POST",
            &format!("/orders/_update/{id}?wait_for_active_shards=3&timeout=200ms"),
            "application/json",
            &json!({ "doc": { "title": "updated" } }).to_string(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "_update: {body}");
    assert_eq!(error_type(&body), Some("unavailable_shards_exception"));

    let (status, body) = send(
        writer,
        Request::delete(format!(
            "/orders/_doc/{id}?wait_for_active_shards=3&timeout=200ms"
        ))
        .body(Body::empty())
        .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "DELETE: {body}");

    let bulk = format!(
        "{}\n{}\n",
        json!({ "index": { "_index": "orders", "_id": id } }),
        json!({ "title": "bulk" })
    );
    let (status, body) = send(
        writer,
        request(
            "POST",
            "/_bulk?wait_for_active_shards=3&timeout=200ms",
            "application/x-ndjson",
            &bulk,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "_bulk: {body}");
    assert_eq!(body["errors"], json!(true), "{body}");
    assert_eq!(
        body.pointer("/items/0/index/status"),
        Some(&json!(503)),
        "{body}"
    );
    assert_eq!(
        body.pointer("/items/0/index/error/type")
            .and_then(Value::as_str),
        Some("unavailable_shards_exception"),
        "{body}"
    );
    assert_eq!(
        title_on(&members[primary], "orders", &id).await.as_deref(),
        Some("two"),
        "refused _update, DELETE and _bulk left the document unchanged"
    );

    // A malformed count is a 400 before anything runs.
    let (status, body) = send(
        writer,
        request(
            "PUT",
            &format!("/orders/_doc/{id}?wait_for_active_shards=most"),
            "application/json",
            &doc,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(error_type(&body), Some("illegal_argument_exception"));

    // `all` waits: once replica_a answers again, backfill copies the shard
    // and re-publishes it, and the waiting write goes through.
    let waiting_app = writer.clone();
    let waiting_path = format!("/orders/_doc/{id}?wait_for_active_shards=all&timeout=60s");
    let waiting = tokio::spawn(async move {
        send(
            &waiting_app,
            request(
                "PUT",
                &waiting_path,
                "application/json",
                &json!({ "title": "all" }).to_string(),
            ),
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!waiting.is_finished(), "the write waits for the third copy");
    restore_handler(&members[replica_a]);
    let (status, body) = waiting.await.expect("waiting write");
    assert_eq!(status, StatusCode::OK, "all copies active again: {body}");
    let mut both = vec![live_id.clone(), stale_id.clone()];
    both.sort();
    wait_in_sync(&members, shard, &both).await;
    assert_eq!(
        title_on(&members[primary], "orders", &id).await.as_deref(),
        Some("all")
    );

    for member in &members {
        let _ = member.shutdown.send(true);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn single_node_holds_one_copy() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = xerj_common::config::Config::default();
    config.server.data_dir = dir.path().to_string_lossy().into_owned();
    let metrics = xerj_common::metrics::Metrics::new().expect("metrics");
    let engine = xerj_engine::Engine::new(config.clone()).expect("engine");
    let state = xerj_api::state::AppState::new(config, engine, metrics);
    let app = xerj_api::router::build_es_compat_router(state.clone());

    let doc = json!({ "title": "one" }).to_string();
    let (status, body) = send(
        &app,
        request(
            "PUT",
            "/solo/_doc/a?wait_for_active_shards=2&timeout=100ms",
            "application/json",
            &doc,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(
        error_type(&body),
        Some("unavailable_shards_exception"),
        "{body}"
    );
    assert!(
        state.engine.get_index("solo").is_err()
            || state
                .engine
                .get_index("solo")
                .expect("index")
                .get_document("a")
                .await
                .expect("get")
                .is_none(),
        "nothing was written"
    );

    for wait in ["all", "1", "0"] {
        let (status, body) = send(
            &app,
            request(
                "PUT",
                &format!("/solo/_doc/{wait}?wait_for_active_shards={wait}"),
                "application/json",
                &doc,
            ),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::CREATED,
            "wait_for_active_shards={wait}: {body}"
        );
    }

    let bulk = format!(
        "{}\n{}\n",
        json!({ "index": { "_index": "solo", "_id": "b" } }),
        json!({ "title": "bulk" })
    );
    let (status, body) = send(
        &app,
        request(
            "POST",
            "/_bulk?wait_for_active_shards=2&timeout=100ms",
            "application/x-ndjson",
            &bulk,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body.pointer("/items/0/index/status"),
        Some(&json!(503)),
        "{body}"
    );
    assert!(state
        .engine
        .get_index("solo")
        .expect("index")
        .get_document("b")
        .await
        .expect("get")
        .is_none());

    let (status, body) = send(
        &app,
        request(
            "PUT",
            "/solo/_doc/c?wait_for_active_shards=-1",
            "application/json",
            &doc,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, body) = send(
        &app,
        request(
            "PUT",
            "/solo/_doc/c?wait_for_active_shards=1&timeout=soon",
            "application/json",
            &doc,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

/// Create `orders` with two replicas and return
/// `(id, primary, replica_a, replica_b, shard)` for an id whose shard has a
/// primary and two placed replicas, with both replica stores open.
async fn orders_with_two_replicas(members: &[Member]) -> (String, usize, usize, usize, u32) {
    let settings = json!({ "settings": { "index": { "number_of_replicas": 2 } } }).to_string();
    let (status, body) = send_retrying(&members[0].app, || {
        request("PUT", "/orders", "application/json", &settings)
    })
    .await;
    assert!(status.is_success(), "create: {status} {body}");
    for member in members {
        wait_open(member, "orders").await;
    }
    let found = (0..64)
        .find_map(|n| {
            let id = format!("w{n}");
            let primary = members
                .iter()
                .position(|m| m.engine.owns_shard("orders", &id))?;
            let (shard, _) = members[primary]
                .engine
                .primary_of("orders", &id)
                .ok()
                .flatten()?;
            let replicas = members[primary]
                .engine
                .placed_replica_nodes("orders", shard);
            if replicas.len() != 2 {
                return None;
            }
            let at = |node: &str| members.iter().position(|m| m.handle.node_id() == node);
            Some((id, primary, at(&replicas[0])?, at(&replicas[1])?, shard))
        })
        .expect("an id whose shard has two placed replicas");
    let (_, _, replica_a, replica_b, shard) = &found;
    for member in [*replica_a, *replica_b] {
        let store = xerj_cluster::replica_index_name("orders", *shard).expect("store");
        wait_open(&members[member], &store).await;
    }
    found
}

/// A replica that stopped answering, before any write has failed against it
/// and shrunk the in-sync set, is not an active copy (review finding 1 on
/// #3759). Without a liveness probe the check counted it, the write was
/// forwarded, and the primary stored the document despite `=3`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dead_replica_still_in_the_in_sync_set_is_not_an_active_copy() {
    let members = ring().await;
    wait_leader(&members).await;
    let (id, primary, replica_a, replica_b, shard) = orders_with_two_replicas(&members).await;
    let mut both = vec![
        members[replica_a].handle.node_id().to_string(),
        members[replica_b].handle.node_id().to_string(),
    ];
    both.sort();
    wait_in_sync(&members, shard, &both).await;

    // replica_a stops answering shard calls. Nothing shrinks the in-sync set.
    members[replica_a].handle.clear_shard_handler();

    // Sent through the primary and through the live replica: both nodes'
    // in-sync sets still list replica_a.
    for writer in [primary, replica_b] {
        let (status, body) = send(
            &members[writer].app,
            request(
                "PUT",
                &format!("/orders/_doc/{id}?wait_for_active_shards=3&timeout=300ms"),
                "application/json",
                &json!({ "title": "three" }).to_string(),
            ),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::SERVICE_UNAVAILABLE,
            "a dead replica is not an active copy (writer {}): {body}",
            members[writer].handle.node_id()
        );
        assert_eq!(
            error_type(&body),
            Some("unavailable_shards_exception"),
            "{body}"
        );
        assert!(
            body.pointer("/error/reason")
                .and_then(Value::as_str)
                .is_some_and(|r| r.contains("have 2, needed 3")),
            "{body}"
        );
        for member in &members {
            assert_eq!(
                title_on(member, "orders", &id).await,
                None,
                "a refused write is not stored on {}",
                member.handle.node_id()
            );
        }
    }
    // The refusal changed no cluster state: replica_a is still listed.
    wait_in_sync(&members, shard, &both).await;

    // `_bulk` probes the same way.
    let bulk = format!(
        "{}\n{}\n",
        json!({ "index": { "_index": "orders", "_id": id } }),
        json!({ "title": "bulk" })
    );
    let (status, body) = send(
        &members[replica_b].app,
        request(
            "POST",
            "/_bulk?wait_for_active_shards=3&timeout=200ms",
            "application/x-ndjson",
            &bulk,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "_bulk: {body}");
    assert_eq!(
        body.pointer("/items/0/index/error/type")
            .and_then(Value::as_str),
        Some("unavailable_shards_exception"),
        "{body}"
    );
    assert_eq!(title_on(&members[primary], "orders", &id).await, None);

    // Once replica_a answers again it counts, with no in-sync change needed.
    restore_handler(&members[replica_a]);
    let (status, body) = send(
        &members[replica_b].app,
        request(
            "PUT",
            &format!("/orders/_doc/{id}?wait_for_active_shards=3&timeout=30s"),
            "application/json",
            &json!({ "title": "back" }).to_string(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "three live copies: {body}");
    assert_eq!(
        title_on(&members[primary], "orders", &id).await.as_deref(),
        Some("back")
    );

    for member in &members {
        let _ = member.shutdown.send(true);
    }
}

/// A write to an index that does not exist answers as it did before the
/// parameter was honoured, instead of waiting `timeout` for copies of an
/// index that has none (review finding 3 on #3759).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delete_on_a_missing_index_does_not_wait_for_copies() {
    let members = ring().await;
    wait_leader(&members).await;
    let (baseline_status, baseline) = send(
        &members[0].app,
        Request::delete("/missing/_doc/x")
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(baseline_status, StatusCode::NOT_FOUND, "{baseline}");
    // `timeout=60s` and a 20s hang guard: waiting for copies fails the guard.
    let (status, body) = tokio::time::timeout(
        Duration::from_secs(20),
        send(
            &members[0].app,
            Request::delete("/missing/_doc/x?wait_for_active_shards=2&timeout=60s")
                .body(Body::empty())
                .expect("request"),
        ),
    )
    .await
    .expect("DELETE on a missing index waited for active copies");
    assert_eq!(status, baseline_status, "{body}");
    assert_eq!(error_type(&body), error_type(&baseline), "{body}");
    for member in &members {
        let _ = member.shutdown.send(true);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn single_node_delete_on_a_missing_index_does_not_wait_for_copies() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = xerj_common::config::Config::default();
    config.server.data_dir = dir.path().to_string_lossy().into_owned();
    let metrics = xerj_common::metrics::Metrics::new().expect("metrics");
    let engine = xerj_engine::Engine::new(config.clone()).expect("engine");
    let state = xerj_api::state::AppState::new(config, engine, metrics);
    let app = xerj_api::router::build_es_compat_router(state.clone());
    let (status, body) = tokio::time::timeout(
        Duration::from_secs(20),
        send(
            &app,
            Request::delete("/missing/_doc/x?wait_for_active_shards=2&timeout=60s")
                .body(Body::empty())
                .expect("request"),
        ),
    )
    .await
    .expect("DELETE on a missing index waited for active copies");
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert!(state.engine.get_index("missing").is_err());
}

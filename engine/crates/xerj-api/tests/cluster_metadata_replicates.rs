//! Index create, mapping, settings, and delete on one member of a 3-node
//! ring show up on the others. A document written on one member is readable
//! from the others because it is stored on the shard owner. A ring that is
//! not running refuses the create instead of applying it locally.
#![allow(
    clippy::disallowed_methods,
    reason = "integration test; the #1122 rule (engine/clippy.toml) guards the shipped node"
)]

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use tokio::sync::watch;
use tower::ServiceExt;
use xerj_api::cluster_shard::ApiShardHandler;
use xerj_cluster::node::in_memory::{InMemoryBus, InMemoryTransport};
use xerj_cluster::runner::ClusterRunner;
use xerj_cluster::{ClusterHandle, ClusterNode};
use xerj_engine::EngineMetadataApplier;

struct Member {
    app: Router,
    state: xerj_api::state::AppState,
    engine: std::sync::Arc<xerj_engine::Engine>,
    shutdown: watch::Sender<bool>,
    handle: ClusterHandle,
    /// Held when the runner is not started, so the proposal channel stays open.
    _node: Option<ClusterNode>,
    runner: Option<tokio::task::JoinHandle<()>>,
    _dir: tempfile::TempDir,
}

async fn ring(start_runners: bool) -> Vec<Member> {
    ring_with_failover(start_runners, 0).await
}

/// Same ring as [`ring`], with `cluster.primary_failover_timeout_ms` set on
/// every member. Only the leader acts on it.
async fn ring_with_failover(start_runners: bool, failover_ms: u64) -> Vec<Member> {
    let bus = InMemoryBus::new();
    let ids = ["n1", "n2", "n3"];
    let mut members = Vec::new();
    for id in ids {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = xerj_common::config::Config::default();
        config.server.data_dir = dir.path().to_string_lossy().into_owned();
        config.cluster.primary_failover_timeout_ms = failover_ms;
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
        let (kept, runner) = if start_runners {
            let mut runner = ClusterRunner::new(node, Duration::from_millis(5), shutdown_rx);
            let task = tokio::spawn(async move {
                runner.run().await;
            });
            (None, Some(task))
        } else {
            handle.set_timeout(Duration::from_millis(400));
            let _ = shutdown_rx;
            (Some(node), None)
        };
        let app = xerj_api::router::build_es_compat_router(state.clone());
        members.push(Member {
            app,
            state,
            engine,
            shutdown,
            handle,
            _node: kept,
            runner,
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
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, body)
}

/// The `ProposeError` reasons that mean "raft did not acknowledge this
/// change; nothing was reported applied" (`xerj_cluster::propose`). Shutdown
/// is left out: these tests stop members on purpose.
const RAFT_NOT_ACKNOWLEDGED: [&str; 3] = [
    "no elected raft leader",
    "timed out waiting for the metadata change to commit on a majority",
    "raft leadership changed before the metadata write committed",
];

fn raft_not_acknowledged(status: StatusCode, body: &Value) -> bool {
    status == StatusCode::SERVICE_UNAVAILABLE && {
        let text = body.to_string();
        RAFT_NOT_ACKNOWLEDGED
            .iter()
            .any(|reason| text.contains(reason))
    }
}

/// Upper bound on raft-unacknowledged answers before a write gives up. A
/// hang guard, not a timing budget: the loop ends when the answer changes.
const RAFT_RETRY_GUARD: u32 = 500;

/// Send a write; while the answer is a raft-unacknowledged 503, send it again.
///
/// #3469: raft elections run on wall-clock timers (150-300 ms election
/// timeout, 50 ms heartbeat), so on a loaded box a starved runner loses or
/// never settles leadership, and a metadata change (an index create, or the
/// in-sync change a replicated write proposes) answers 503 "not
/// acknowledged". These tests are about what happens once a change commits,
/// not about elections, so they wait for the commit the way a client does:
/// send again until raft answers. The wait ends on that answer, not on a
/// sleep. A change whose unacknowledged attempt committed after all answers
/// the retry with "already done" (`resource_already_exists_exception` for a
/// create, 404 for a delete); that is the change succeeding, so it is
/// returned as 200.
async fn send_write(app: &Router, make: impl Fn() -> Request<Body>) -> (StatusCode, Value) {
    let is_delete = make().method() == axum::http::Method::DELETE;
    let mut unacknowledged = 0u32;
    loop {
        let (status, body) = send(app, make()).await;
        if raft_not_acknowledged(status, &body) {
            unacknowledged += 1;
            assert!(
                unacknowledged < RAFT_RETRY_GUARD,
                "raft never acknowledged the write: {status} {body}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
            continue;
        }
        let already_done = if is_delete {
            status == StatusCode::NOT_FOUND
        } else {
            body.pointer("/error/type").and_then(Value::as_str)
                == Some("resource_already_exists_exception")
        };
        if unacknowledged > 0 && already_done {
            return (StatusCode::OK, body);
        }
        return (status, body);
    }
}

fn json_request(method: &str, path: &str, content_type: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", content_type)
        .body(Body::from(body.to_string()))
        .expect("request")
}

async fn put_json(app: &Router, path: &str, body: Value) -> (StatusCode, Value) {
    let body = body.to_string();
    send_write(app, || json_request("PUT", path, "application/json", &body)).await
}

/// One PUT, no retry: for asserting the raft-unavailable answer itself.
async fn put_json_once(app: &Router, path: &str, body: Value) -> (StatusCode, Value) {
    send(
        app,
        json_request("PUT", path, "application/json", &body.to_string()),
    )
    .await
}

async fn post_json(app: &Router, path: &str, body: Value) -> (StatusCode, Value) {
    let body = body.to_string();
    send_write(app, || {
        json_request("POST", path, "application/json", &body)
    })
    .await
}

async fn post_ndjson(app: &Router, path: &str, body: &str) -> (StatusCode, Value) {
    send_write(app, || {
        json_request("POST", path, "application/x-ndjson", body)
    })
    .await
}

async fn get(app: &Router, path: &str) -> (StatusCode, Value) {
    send(
        app,
        Request::get(path).body(Body::empty()).expect("request"),
    )
    .await
}

async fn delete(app: &Router, path: &str) -> (StatusCode, Value) {
    send_write(app, || {
        Request::delete(path).body(Body::empty()).expect("request")
    })
    .await
}

/// Hang guard for a raft wait, not a timing budget. The wait ends when the
/// member applies the index; only a ring that stops making progress gets here.
const RAFT_HANG_GUARD: Duration = Duration::from_secs(120);

/// Terms a ring may start without settling on one leader before
/// [`wait_leader`] gives up. A hang guard, not a timing budget: each new
/// term is an election that ran, so the ring is making progress.
const ELECTION_GUARD: u64 = 500;

/// Backfill passes a member may finish without reaching the state a wait
/// wants before it gives up. A hang guard, not a timing budget.
const BACKFILL_PASS_GUARD: u64 = 500;

/// Wait until exactly one live member reports itself raft leader.
///
/// #3496: this used to poll every 20 ms against a 10 s wall-clock deadline,
/// which a starved runner missed 10 times in 120 at load 53-154. Elections
/// run on wall-clock timers and have no log index, so the wait wakes on
/// each role, leader, or term change any live member publishes
/// (`ClusterHandle::wait_role_change`). It fails when no member publishes
/// a change for [`RAFT_HANG_GUARD`] (the ring stopped), or after
/// [`ELECTION_GUARD`] terms with no single leader (elections never settle).
async fn wait_leader(members: &[Member], dead: &[bool]) -> usize {
    let live: Vec<usize> = (0..members.len()).filter(|i| !dead[*i]).collect();
    let max_term = || {
        live.iter()
            .map(|i| members[*i].handle.term())
            .max()
            .unwrap_or(0)
    };
    let first_term = max_term();
    loop {
        // Read the change counters before the leaders, so a change that
        // lands between the two still wakes the wait below.
        let seen: Vec<u64> = live
            .iter()
            .map(|i| members[*i].handle.role_changes())
            .collect();
        let leaders: Vec<usize> = live
            .iter()
            .copied()
            .filter(|i| members[*i].handle.is_leader())
            .collect();
        if leaders.len() == 1 {
            return leaders[0];
        }
        let term = max_term();
        assert!(
            term - first_term < ELECTION_GUARD,
            "no single raft leader after {} elections (terms {first_term}..{term}, leaders {leaders:?})",
            term - first_term
        );
        let mut changes = tokio::task::JoinSet::new();
        for (i, seen) in live.iter().zip(seen) {
            let handle = members[*i].handle.clone();
            changes.spawn(async move {
                let result = handle.wait_role_change(seen).await;
                (handle.node_id().to_string(), result)
            });
        }
        match tokio::time::timeout(RAFT_HANG_GUARD, changes.join_next()).await {
            Ok(Some(Ok((_, Ok(_))))) => {}
            Ok(Some(Ok((node, Err(error))))) => {
                panic!("{node} stopped while waiting for a raft leader: {error}")
            }
            Ok(Some(Err(join))) => panic!("role-change wait failed: {join}"),
            Ok(None) => panic!("wait_leader called with no live member"),
            Err(_) => panic!(
                "no live member changed raft role, leader, or term in {RAFT_HANG_GUARD:?} (term {term}, leaders {leaders:?})"
            ),
        }
    }
}

/// Wait until `member` finishes a replica-backfill pass after `seen`.
///
/// Fails when the member finishes no pass for [`RAFT_HANG_GUARD`]: its
/// backfill task stopped, not slowed down.
async fn wait_backfill_pass(member: &Member, seen: u64) {
    match tokio::time::timeout(RAFT_HANG_GUARD, member.handle.wait_backfill_pass(seen)).await {
        Ok(Ok(_)) => {}
        Ok(Err(error)) => panic!(
            "{} stopped before finishing a backfill pass: {error}",
            member.handle.node_id()
        ),
        Err(_) => panic!(
            "{} finished no backfill pass in {RAFT_HANG_GUARD:?} (passes {seen})",
            member.handle.node_id()
        ),
    }
}

/// Wait until async task `task` on `member` has finished, then return the
/// `GET /_tasks/{task}` body, which must report it completed.
///
/// #3496: this used to poll that GET every 20 ms against a 5 s wall-clock
/// deadline, which a starved box missed 5 times in 120. The wait now ends
/// when the task registry records the task's result
/// (`TaskRegistry::wait_finished`). [`RAFT_HANG_GUARD`] is a hang guard.
async fn wait_task_completed(member: &Member, task: &str) -> Value {
    match tokio::time::timeout(RAFT_HANG_GUARD, member.state.tasks.wait_finished(task)).await {
        Ok(Some(_)) => {}
        Ok(None) => panic!("task {task} ended without storing a result"),
        Err(_) => panic!("task {task} did not finish in {RAFT_HANG_GUARD:?}"),
    }
    let (status, body) = get(&member.app, &format!("/_tasks/{task}")).await;
    assert!(
        status.is_success() && body.get("completed").and_then(|v| v.as_bool()) == Some(true),
        "task {task} finished but GET /_tasks does not report it completed: {status} {body}"
    );
    body
}

/// The highest raft log index any of `members` has applied.
///
/// A metadata change that answered 200 was applied on the member that
/// proposed it before its waiter completed (`ClusterHandle::applied_index`),
/// so this index covers every change acknowledged so far.
fn applied_target(members: &[Member]) -> u64 {
    members
        .iter()
        .map(|member| member.handle.applied_index())
        .max()
        .unwrap_or(0)
}

/// Wait until `member` has applied every metadata change the ring has
/// acknowledged so far. Returns the index it waited for.
///
/// #3469 follow-up: this used to poll the member's HTTP state against a 5 s
/// wall-clock deadline, which a starved runner missed 2 times in 40 at load
/// 38-120. Raft progress is what the member needs; the wait now ends on it.
async fn wait_applied(members: &[Member], member: &Member) -> u64 {
    let target = applied_target(members);
    match tokio::time::timeout(RAFT_HANG_GUARD, member.handle.wait_applied(target)).await {
        Ok(Ok(_)) => target,
        Ok(Err(error)) => panic!(
            "{} stopped before applying raft index {target}: {error}",
            member.handle.node_id()
        ),
        Err(_) => panic!(
            "{} made no raft progress to index {target} (applied {})",
            member.handle.node_id(),
            member.handle.applied_index()
        ),
    }
}

/// GET `path` on `member` once it has applied every acknowledged change, and
/// require `want`. No retry: a metadata GET reads what raft applied.
async fn wait_status(members: &[Member], member: &Member, path: &str, want: StatusCode) -> Value {
    let target = wait_applied(members, member).await;
    let (status, body) = get(&member.app, path).await;
    assert_eq!(
        status,
        want,
        "GET {path} on {} after applying raft index {target}: {body}",
        member.handle.node_id()
    );
    body
}

/// Like [`wait_status`], requiring a success whose body contains `needle`.
async fn wait_body_contains(
    members: &[Member],
    member: &Member,
    path: &str,
    needle: &str,
) -> Value {
    let target = wait_applied(members, member).await;
    let (status, body) = get(&member.app, path).await;
    assert!(
        status.is_success() && body.to_string().contains(needle),
        "GET {path} on {} after applying raft index {target} has no {needle}: {status} {body}",
        member.handle.node_id()
    );
    body
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn index_metadata_propagates_and_a_new_leader_still_commits() {
    let members = ring(true).await;
    let mut dead = [false, false, false];
    let leader = wait_leader(&members, &dead).await;
    let follower = (0..3).find(|i| *i != leader).expect("a follower");

    let (status, body) = put_json(
        &members[follower].app,
        "/orders",
        json!({
            "mappings": { "properties": { "title": { "type": "text" } } }
        }),
    )
    .await;
    assert!(status.is_success(), "create from follower: {status} {body}");

    for member in &members {
        wait_status(&members, member, "/orders", StatusCode::OK).await;
        let mapping = wait_status(&members, member, "/orders/_mapping", StatusCode::OK).await;
        assert!(
            mapping.to_string().contains("title"),
            "mapping did not propagate: {mapping}"
        );
    }

    let (status, body) = put_json(
        &members[follower].app,
        "/orders/_settings",
        json!({ "index": { "number_of_replicas": "2" } }),
    )
    .await;
    assert!(status.is_success(), "settings: {status} {body}");
    for member in &members {
        wait_body_contains(&members, member, "/orders/_settings", "number_of_replicas").await;
    }

    let (status, body) = put_json(
        &members[follower].app,
        "/orders/_doc/1",
        json!({ "title": "routed" }),
    )
    .await;
    assert!(status.is_success(), "document write: {status} {body}");
    for member in &members {
        let (status, body) = get(&member.app, "/orders/_doc/1").await;
        assert!(
            status.is_success(),
            "document is readable on every member: {status} {body}"
        );
    }
    let owners = members
        .iter()
        .filter(|member| member.engine.owns_shard("orders", "1"))
        .count();
    assert_eq!(owners, 1, "the document has one primary owner");

    let (status, body) = delete(&members[follower].app, "/orders").await;
    assert!(status.is_success(), "delete: {status} {body}");
    for member in &members {
        wait_status(&members, member, "/orders", StatusCode::NOT_FOUND).await;
    }

    let _ = members[leader].shutdown.send(true);
    dead[leader] = true;
    let next = wait_leader(&members, &dead).await;
    assert_ne!(next, leader);
    let proposer = (0..3).find(|i| !dead[*i] && *i != next).unwrap_or(next);
    let (status, body) = put_json(&members[proposer].app, "/tickets", json!({})).await;
    assert!(
        status.is_success(),
        "create after leader change: {status} {body}"
    );
    for (i, member) in members.iter().enumerate() {
        if dead[i] {
            continue;
        }
        wait_status(&members, member, "/tickets", StatusCode::OK).await;
    }

    for member in &members {
        let _ = member.shutdown.send(true);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_ring_with_no_leader_does_not_create_the_index() {
    let members = ring(false).await;
    let (status, body) = put_json_once(&members[0].app, "/orders", json!({})).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    let (status, _) = get(&members[0].app, "/orders").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, body) = put_json_once(
        &members[0].app,
        "/orders/_doc/1",
        json!({ "title": "no leader" }),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    let (status, _) = get(&members[0].app, "/orders/_doc/1").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = get(&members[1].app, "/orders").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cluster_disabled_create_stays_on_the_node_that_received_it() {
    async fn lone() -> (Router, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = xerj_common::config::Config::default();
        config.server.data_dir = dir.path().to_string_lossy().into_owned();
        let metrics = xerj_common::metrics::Metrics::new().expect("metrics");
        let engine = xerj_engine::Engine::new(config.clone()).expect("engine");
        assert!(!engine.has_cluster());
        let state = xerj_api::state::AppState::new(config, engine, metrics);
        (xerj_api::router::build_es_compat_router(state), dir)
    }

    let (a, _dir_a) = lone().await;
    let (b, _dir_b) = lone().await;
    let (status, body) = put_json(&a, "/local", json!({})).await;
    assert!(status.is_success(), "{status} {body}");
    let (status, _) = get(&a, "/local").await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = get(&b, "/local").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, body) = put_json(&a, "/local/_doc/1", json!({ "title": "here" })).await;
    assert!(
        status.is_success(),
        "single-node document write: {status} {body}"
    );
    let (status, _) = get(&a, "/local/_doc/1").await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = get(&b, "/local/_doc/1").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, body) = post_json(
        &a,
        "/local/_search",
        json!({ "query": { "match_all": {} }, "size": 10 }),
    )
    .await;
    assert!(status.is_success(), "single-node search: {status} {body}");
    assert_eq!(
        body.pointer("/hits/total/value").and_then(|v| v.as_u64()),
        Some(1),
        "single-node search total: {body}"
    );

    let (status, body) = put_json(
        &a,
        "/solo",
        json!({ "settings": { "index": { "number_of_replicas": 1 } } }),
    )
    .await;
    assert!(status.is_success(), "single-node create: {status} {body}");
    let (status, body) = put_json(&a, "/solo/_doc/1", json!({ "title": "solo" })).await;
    assert!(status.is_success(), "single-node write: {status} {body}");
    let (status, _) = get(&b, "/solo/_doc/1").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = get(&a, "/.xerj_replica_solo_0/_doc/1").await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "single-node mode does not open a replica store"
    );
    let (status, body) = post_json(
        &a,
        "/solo/_search",
        json!({ "query": { "match_all": {} }, "size": 10 }),
    )
    .await;
    assert!(status.is_success(), "{status} {body}");
    assert_eq!(
        body.pointer("/hits/total/value").and_then(|v| v.as_u64()),
        Some(1),
        "single-node search stays one document: {body}"
    );

    let (status, body) = post_ndjson(
        &a,
        "/local/_bulk",
        "{\"index\":{\"_id\":\"b1\"}}\n{\"title\":\"bulk\"}\n",
    )
    .await;
    assert!(status.is_success(), "single-node bulk: {status} {body}");
    assert_eq!(
        body.pointer("/errors").and_then(|v| v.as_bool()),
        Some(false),
        "{body}"
    );
    let (status, got) = get(&a, "/local/_doc/b1").await;
    assert_eq!(status, StatusCode::OK, "{got}");
    let (status, _) = get(&b, "/local/_doc/b1").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, body) = post_json(
        &a,
        "/local/_update/b1",
        json!({ "doc": { "title": "patched" } }),
    )
    .await;
    assert!(status.is_success(), "single-node update: {status} {body}");
    let (status, got) = get(&a, "/local/_doc/b1").await;
    assert_eq!(status, StatusCode::OK, "{got}");
    assert_eq!(
        got.pointer("/_source/title").and_then(|v| v.as_str()),
        Some("patched")
    );
    let (status, _) = get(&b, "/local/_doc/b1").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = get(&a, "/.xerj_replica_local_0/_doc/b1").await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "single-node bulk and update do not open a replica store"
    );

    let (status, body) = post_json(
        &a,
        "/local/_update_by_query",
        json!({
            "query": { "ids": { "values": ["b1"] } },
            "script": { "source": "ctx._source.title = 'ubq'" }
        }),
    )
    .await;
    assert!(
        status.is_success(),
        "single-node update_by_query: {status} {body}"
    );
    assert_eq!(
        body.get("updated").and_then(|v| v.as_u64()),
        Some(1),
        "{body}"
    );
    let (status, got) = get(&a, "/local/_doc/b1").await;
    assert_eq!(status, StatusCode::OK, "{got}");
    assert_eq!(
        got.pointer("/_source/title").and_then(|v| v.as_str()),
        Some("ubq")
    );
    let (status, got) = get(&a, "/local/_doc/1").await;
    assert_eq!(status, StatusCode::OK, "{got}");
    assert_eq!(
        got.pointer("/_source/title").and_then(|v| v.as_str()),
        Some("here"),
        "an ids query on one node still leaves the other document: {got}"
    );
    let (status, _) = get(&b, "/local/_doc/b1").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = get(&a, "/.xerj_replica_local_0/_doc/b1").await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "single-node update_by_query does not open a replica store"
    );
}

/// `_delete_by_query` with no cluster handle stays on the node that accepted
/// it. The runner does not fit a 2 MiB debug worker once it is under the
/// router, so this test sizes its own stacks. The HTTP result is the
/// single-node runner: one document deleted, the other left in place, and
/// no replica store.
#[test]
fn cluster_disabled_delete_by_query_stays_on_the_node_that_received_it() {
    std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_stack_size(8 * 1024 * 1024)
                .enable_all()
                .build()
                .expect("runtime")
                .block_on(
                    cluster_disabled_delete_by_query_stays_on_the_node_that_received_it_inner(),
                )
        })
        .expect("spawn")
        .join()
        .expect("test thread panicked");
}

async fn cluster_disabled_delete_by_query_stays_on_the_node_that_received_it_inner() {
    async fn lone() -> (Router, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = xerj_common::config::Config::default();
        config.server.data_dir = dir.path().to_string_lossy().into_owned();
        let metrics = xerj_common::metrics::Metrics::new().expect("metrics");
        let engine = xerj_engine::Engine::new(config.clone()).expect("engine");
        assert!(!engine.has_cluster());
        let state = xerj_api::state::AppState::new(config, engine, metrics);
        (xerj_api::router::build_es_compat_router(state), dir)
    }

    let (a, _dir_a) = lone().await;
    let (b, _dir_b) = lone().await;
    let (status, body) = put_json(&a, "/local", json!({})).await;
    assert!(status.is_success(), "{status} {body}");
    let (status, body) = put_json(&a, "/local/_doc/1", json!({ "title": "here" })).await;
    assert!(status.is_success(), "{status} {body}");
    let (status, body) = put_json(&a, "/local/_doc/b1", json!({ "title": "bulk" })).await;
    assert!(status.is_success(), "{status} {body}");

    let (status, body) = post_json(
        &a,
        "/local/_delete_by_query",
        json!({ "query": { "ids": { "values": ["b1"] } } }),
    )
    .await;
    assert!(
        status.is_success(),
        "single-node delete_by_query: {status} {body}"
    );
    assert_eq!(
        body.get("deleted").and_then(|v| v.as_u64()),
        Some(1),
        "{body}"
    );
    let (status, _) = get(&a, "/local/_doc/b1").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, got) = get(&a, "/local/_doc/1").await;
    assert_eq!(status, StatusCode::OK, "{got}");
    assert_eq!(
        got.pointer("/_source/title").and_then(|v| v.as_str()),
        Some("here"),
        "an ids query on one node still leaves the other document: {got}"
    );
    let (status, _) = get(&b, "/local/_doc/1").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = get(&b, "/local/_doc/b1").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = get(&a, "/.xerj_replica_local_0/_doc/b1").await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "single-node delete_by_query does not open a replica store"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_acknowledged_write_is_on_the_replica_and_readable_after_the_primary_stops() {
    let members = ring(true).await;
    let dead = [false, false, false];
    let _leader = wait_leader(&members, &dead).await;

    let (status, body) = put_json(
        &members[0].app,
        "/orders",
        json!({ "settings": { "index": { "number_of_replicas": 1 } } }),
    )
    .await;
    assert!(status.is_success(), "create: {status} {body}");
    for member in &members {
        wait_status(&members, member, "/orders", StatusCode::OK).await;
    }
    wait_replica_stores(&members).await;

    let mut placed = None;
    for n in 0..64 {
        let id = format!("r{n}");
        let primary = members
            .iter()
            .position(|member| member.engine.owns_shard("orders", &id));
        let Some(primary) = primary else {
            continue;
        };
        let (shard, _) = members[primary]
            .engine
            .primary_of("orders", &id)
            .ok()
            .flatten()
            .expect("primary placement");
        let replicas = members[primary].engine.replica_nodes("orders", shard);
        assert_eq!(replicas.len(), 1, "one replica for shard {shard}");
        let replica = members
            .iter()
            .position(|member| member.handle.node_id() == replicas[0])
            .expect("replica is a member");
        assert_ne!(replica, primary);
        placed = Some((id, primary, replica, shard));
        break;
    }
    let (id, primary, replica, shard) = placed.expect("an id with a primary and a replica");
    let writer = (0..3)
        .find(|n| *n != primary)
        .expect("a non-primary writer");
    let other = (0..3)
        .find(|n| *n != primary && *n != replica)
        .expect("a third member");

    let (status, body) = put_json(
        &members[writer].app,
        &format!("/orders/_doc/{id}"),
        json!({ "title": "copied" }),
    )
    .await;
    assert!(status.is_success(), "write: {status} {body}");

    let on_primary = members[primary]
        .engine
        .get_index("orders")
        .expect("primary index")
        .get_document(&id)
        .await
        .expect("primary get");
    assert!(on_primary.is_some(), "primary stores the document");

    let store = xerj_cluster::replica_index_name("orders", shard).expect("store name");
    let on_replica = members[replica]
        .engine
        .get_index(&store)
        .expect("replica store")
        .get_document(&id)
        .await
        .expect("replica get");
    assert_eq!(
        on_replica
            .as_ref()
            .and_then(|doc| doc.get("title"))
            .and_then(|v| v.as_str()),
        Some("copied"),
        "replica stores the acknowledged write: {on_replica:?}"
    );
    let mixed = members[replica]
        .engine
        .get_index("orders")
        .expect("user index")
        .get_document(&id)
        .await
        .expect("user get");
    assert!(
        mixed.is_none(),
        "the replica copy is not written into the user index"
    );
    assert!(
        members[other].engine.get_index(&store).is_err(),
        "a node that is not the replica does not open {store}"
    );

    let (status, body) = post_json(
        &members[other].app,
        "/orders/_search",
        json!({ "query": { "match_all": {} }, "size": 10 }),
    )
    .await;
    assert!(status.is_success(), "search: {status} {body}");
    assert_eq!(
        body.pointer("/hits/total/value").and_then(|v| v.as_u64()),
        Some(1),
        "a live primary search must not count the replica: {body}"
    );

    members[primary].handle.clear_shard_handler();

    let (status, body) = get(&members[other].app, &format!("/orders/_doc/{id}")).await;
    assert!(
        status.is_success(),
        "GET after the primary stops: {status} {body}"
    );
    assert_eq!(
        body.pointer("/_source/title").and_then(|v| v.as_str()),
        Some("copied"),
        "{body}"
    );

    let (status, body) = post_json(
        &members[other].app,
        "/orders/_search",
        json!({ "query": { "match_all": {} }, "size": 10 }),
    )
    .await;
    assert!(
        status.is_success(),
        "search after the primary stops: {status} {body}"
    );
    assert_eq!(
        body.pointer("/hits/total/value").and_then(|v| v.as_u64()),
        Some(1),
        "{body}"
    );
    let hit_index = body.pointer("/hits/hits/0/_index").and_then(|v| v.as_str());
    assert_eq!(
        hit_index,
        Some("orders"),
        "hits keep the user index name: {body}"
    );

    let (status, body) = put_json(
        &members[other].app,
        &format!("/orders/_doc/{id}"),
        json!({ "title": "again" }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "a write still needs the primary: {status} {body}"
    );

    for member in &members {
        let _ = member.shutdown.send(true);
    }
}

/// Every placed replica of `orders` that is in `members` has its replica
/// store open, i.e. that member applied the create (#3469).
///
/// `GET /orders` answering 200 on a member does not mean every member's
/// replica stores exist yet. A replicated write that reaches a replica before
/// then gets `shard_not_ready`; the primary retries that for a wall-clock
/// `OWNER_READY_WAIT` (2 s), and on a loaded box gives up, marks the replica
/// stale, and acknowledges with the other copies. A test that then reads the
/// write off that replica fails. Waiting for the stores is the state those
/// tests assume. The bound is a hang guard.
async fn wait_replica_stores(members: &[Member]) {
    let mut polls = 0u32;
    loop {
        let missing: Vec<String> = members
            .iter()
            .flat_map(|planner| {
                members.iter().flat_map(move |owner| {
                    planner
                        .engine
                        .shards_owned_by("orders", owner.handle.node_id())
                })
            })
            .collect::<std::collections::BTreeSet<u32>>()
            .into_iter()
            .flat_map(|shard| {
                members
                    .iter()
                    .flat_map(|planner| planner.engine.placed_replica_nodes("orders", shard))
                    .collect::<std::collections::BTreeSet<String>>()
                    .into_iter()
                    .filter_map(move |node| {
                        let member = members.iter().find(|m| m.handle.node_id() == node)?;
                        let store = xerj_cluster::replica_index_name("orders", shard)?;
                        member
                            .engine
                            .get_index(&store)
                            .is_err()
                            .then(|| format!("{node}:{store}"))
                    })
            })
            .collect();
        if missing.is_empty() {
            return;
        }
        polls += 1;
        assert!(polls < 1_500, "replica stores never opened: {missing:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Wait until every member's in-sync set for `shard` is `want`.
///
/// A member's in-sync set changes only when its raft runner applies a
/// `SetShardInSync` entry, so the check re-runs each time any member applies
/// a new entry, instead of on a 20 ms timer against a 5 s deadline (#3469
/// follow-up). The applied indexes are read before the check: an entry
/// applied in between still ends the wait that follows.
async fn wait_in_sync(members: &[Member], shard: u32, want: &[String]) {
    let mut want = want.to_vec();
    want.sort();
    want.dedup();
    let observed = || -> Vec<Vec<String>> {
        members
            .iter()
            .map(|member| member.engine.replica_nodes("orders", shard))
            .collect()
    };
    let converged = tokio::time::timeout(RAFT_HANG_GUARD, async {
        loop {
            let seen: Vec<u64> = members
                .iter()
                .map(|member| member.handle.applied_index())
                .collect();
            let ready = members.iter().all(|member| {
                let mut got = member.engine.replica_nodes("orders", shard);
                got.sort();
                got == want
            });
            if ready {
                return;
            }
            let mut next = tokio::task::JoinSet::new();
            for (member, applied) in members.iter().zip(seen) {
                let handle = member.handle.clone();
                next.spawn(async move { handle.wait_applied(applied + 1).await });
            }
            let first = next.join_next().await.expect("one member");
            if let Ok(Err(error)) = first {
                panic!(
                    "a member stopped while in-sync for shard {shard} was {:?} (wanted {want:?}): {error}",
                    observed()
                );
            }
            next.abort_all();
        }
    })
    .await;
    if converged.is_err() {
        panic!(
            "in-sync for shard {shard} stayed {:?}, wanted {want:?}",
            observed()
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_quorum_of_copies_acks_when_one_of_two_replicas_does_not() {
    let members = ring(true).await;
    let dead = [false, false, false];
    let _leader = wait_leader(&members, &dead).await;

    let (status, body) = put_json(
        &members[0].app,
        "/orders",
        json!({ "settings": { "index": { "number_of_replicas": 2 } } }),
    )
    .await;
    assert!(status.is_success(), "create: {status} {body}");
    for member in &members {
        wait_status(&members, member, "/orders", StatusCode::OK).await;
    }
    wait_replica_stores(&members).await;

    let mut placed = None;
    for n in 0..64 {
        let id = format!("q{n}");
        let primary = members
            .iter()
            .position(|member| member.engine.owns_shard("orders", &id));
        let Some(primary) = primary else {
            continue;
        };
        let (shard, _) = members[primary]
            .engine
            .primary_of("orders", &id)
            .ok()
            .flatten()
            .expect("primary placement");
        let replicas = members[primary]
            .engine
            .placed_replica_nodes("orders", shard);
        if replicas.len() != 2 {
            continue;
        }
        let replica_at = |id: &str| {
            members
                .iter()
                .position(|member| member.handle.node_id() == id)
                .expect("replica is a member")
        };
        let replica_a = replica_at(&replicas[0]);
        let replica_b = replica_at(&replicas[1]);
        assert_ne!(replica_a, primary);
        assert_ne!(replica_b, primary);
        assert_ne!(replica_a, replica_b);
        placed = Some((id, primary, replica_a, replica_b, shard));
        break;
    }
    let (id, primary, replica_a, replica_b, shard) =
        placed.expect("an id whose shard has two replicas");
    let writer = (0..3)
        .find(|n| *n != primary)
        .expect("a non-primary writer");

    members[replica_a].handle.clear_shard_handler();
    members[replica_b].handle.clear_shard_handler();
    let (status, body) = put_json(
        &members[writer].app,
        &format!("/orders/_doc/{id}"),
        json!({ "title": "refused" }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "the primary alone is not a quorum of three copies: {status} {body}"
    );
    assert_eq!(
        body.pointer("/error/type").and_then(|v| v.as_str()),
        Some("replica_not_acknowledged"),
        "{body}"
    );

    // Neither replica confirmed a write the primary applied, so both left
    // the in-sync set before the 503 returned.
    wait_in_sync(&members, shard, &[]).await;

    members[replica_b]
        .handle
        .set_shard_handler(std::sync::Arc::new(ApiShardHandler::new(
            members[replica_b].state.clone(),
        )));
    // Backfill copies the refused write onto replica_b and publishes it
    // again. Until then the primary has no in-sync replica to make a quorum.
    let live_id = members[replica_b].handle.node_id().to_string();
    wait_in_sync(&members, shard, std::slice::from_ref(&live_id)).await;

    let (status, body) = put_json(
        &members[writer].app,
        &format!("/orders/_doc/{id}"),
        json!({ "title": "copied" }),
    )
    .await;
    assert!(
        status.is_success(),
        "primary plus one replica is a quorum of three copies: {status} {body}"
    );

    let on_primary = members[primary]
        .engine
        .get_index("orders")
        .expect("primary index")
        .get_document(&id)
        .await
        .expect("primary get");
    assert_eq!(
        on_primary
            .as_ref()
            .and_then(|doc| doc.get("title"))
            .and_then(|v| v.as_str()),
        Some("copied")
    );

    let store = xerj_cluster::replica_index_name("orders", shard).expect("store name");
    let on_live = members[replica_b]
        .engine
        .get_index(&store)
        .expect("live replica store")
        .get_document(&id)
        .await
        .expect("live replica get");
    assert_eq!(
        on_live
            .as_ref()
            .and_then(|doc| doc.get("title"))
            .and_then(|v| v.as_str()),
        Some("copied"),
        "the replica that confirmed has the write: {on_live:?}"
    );
    // The handler on this replica stays cleared. Restoring it would let
    // document backfill copy the write and put the replica back in the
    // in-sync set. That path is covered by
    // `a_replica_dropped_from_the_in_sync_set_copies_the_missed_write_and_rejoins`.
    let on_stale = members[replica_a]
        .engine
        .get_index(&store)
        .expect("stale replica store")
        .get_document(&id)
        .await
        .expect("stale replica get");
    assert!(
        on_stale.is_none(),
        "the replica that did not confirm does not have the document: {on_stale:?}"
    );

    wait_in_sync(&members, shard, &[live_id]).await;
    assert_eq!(
        members[primary]
            .engine
            .placed_replica_nodes("orders", shard)
            .len(),
        2,
        "placement stays at the create-time replica count"
    );

    members[primary].handle.clear_shard_handler();
    let (status, body) = get(&members[replica_a].app, &format!("/orders/_doc/{id}")).await;
    assert!(
        status.is_success(),
        "GET uses the in-sync replica, not the stale one: {status} {body}"
    );
    assert_eq!(
        body.pointer("/_source/title").and_then(|v| v.as_str()),
        Some("copied"),
        "a read after the primary stops uses the replica that confirmed: {body}"
    );

    let (status, body) = post_json(
        &members[replica_a].app,
        "/orders/_search",
        json!({ "query": { "match_all": {} }, "size": 10 }),
    )
    .await;
    assert!(status.is_success(), "search: {status} {body}");
    assert_eq!(
        body.pointer("/hits/total/value").and_then(|v| v.as_u64()),
        Some(1),
        "{body}"
    );
    assert_eq!(
        body.pointer("/hits/hits/0/_source/title")
            .and_then(|v| v.as_str()),
        Some("copied"),
        "{body}"
    );
    assert_eq!(
        body.pointer("/hits/hits/0/_index").and_then(|v| v.as_str()),
        Some("orders"),
        "{body}"
    );

    for member in &members {
        let _ = member.shutdown.send(true);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_document_is_stored_on_its_shard_owner_and_search_sees_it_from_any_member() {
    let members = ring(true).await;
    let dead = [false, false, false];
    let _leader = wait_leader(&members, &dead).await;

    let (status, body) = put_json(&members[0].app, "/orders", json!({})).await;
    assert!(status.is_success(), "create: {status} {body}");
    for member in &members {
        wait_status(&members, member, "/orders", StatusCode::OK).await;
        let targets = member.engine.shard_search_targets("orders");
        assert_eq!(
            targets.len(),
            3,
            "create installs one primary on each member"
        );
        for shard in 0..3 {
            let store = xerj_cluster::replica_index_name("orders", shard).expect("name");
            assert!(
                member.engine.get_index(&store).is_err(),
                "number_of_replicas defaults to 0, so {store} is not created"
            );
        }
    }

    let mut owner_of: Vec<(String, usize)> = Vec::new();
    for i in 0..48 {
        let id = format!("d{i}");
        if let Some(owner) = members
            .iter()
            .position(|member| member.engine.owns_shard("orders", &id))
        {
            if !owner_of.iter().any(|(_, seen)| *seen == owner) {
                owner_of.push((id, owner));
            }
        }
        if owner_of.len() == 3 {
            break;
        }
    }
    assert_eq!(
        owner_of.len(),
        3,
        "expected the plan to place some id on each member"
    );

    for (id, _) in &owner_of {
        let writer = (owner_of[0].1 + 1) % 3;
        let (status, body) = put_json(
            &members[writer].app,
            &format!("/orders/_doc/{id}"),
            json!({ "title": id }),
        )
        .await;
        assert!(status.is_success(), "write {id}: {status} {body}");
    }

    for (id, owner) in &owner_of {
        for (i, member) in members.iter().enumerate() {
            let (status, body) = get(&member.app, &format!("/orders/_doc/{id}")).await;
            assert!(
                status.is_success(),
                "GET {id} on member {i}: {status} {body}"
            );
            let local = member
                .engine
                .get_index("orders")
                .expect("index")
                .get_document(id)
                .await
                .expect("local get");
            if i == *owner {
                assert!(local.is_some(), "owner stores {id}");
            } else {
                assert!(local.is_none(), "non-owner does not store {id}");
            }
        }
    }

    let reader = (owner_of[0].1 + 2) % 3;
    let (status, body) = post_json(
        &members[reader].app,
        "/orders/_search",
        json!({ "query": { "match_all": {} }, "size": 20 }),
    )
    .await;
    assert!(status.is_success(), "search: {status} {body}");
    let hits = body
        .pointer("/hits/hits")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let ids: Vec<&str> = hits
        .iter()
        .filter_map(|hit| hit.get("_id").and_then(|v| v.as_str()))
        .collect();
    for (id, _) in &owner_of {
        assert!(ids.contains(&id.as_str()), "search missed {id} in {ids:?}");
    }
    let total = body.pointer("/hits/total/value").and_then(|v| v.as_u64());
    assert_eq!(total, Some(owner_of.len() as u64), "merged total: {body}");

    let (status, body) = post_json(
        &members[reader].app,
        "/orders/_search",
        json!({ "size": 0, "aggs": { "titles": { "terms": { "field": "title" } } } }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "aggregations are not merged: {body}"
    );

    let (id, owner) = &owner_of[0];
    let deleter = (*owner + 1) % 3;
    let (status, body) = delete(&members[deleter].app, &format!("/orders/_doc/{id}")).await;
    assert!(status.is_success(), "delete: {status} {body}");
    for member in &members {
        let (status, _) = get(&member.app, &format!("/orders/_doc/{id}")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
    let still = members[*owner]
        .engine
        .get_index("orders")
        .expect("index")
        .get_document(id)
        .await
        .expect("local get");
    assert!(still.is_none(), "delete reached the owner");

    for member in &members {
        let _ = member.shutdown.send(true);
    }
}

/// Wait for a member's runner task to exit after its shutdown watch was set.
///
/// The runner races the shutdown watch against each step
/// (`ClusterRunner::run`), so the join is the event: it resolves on the
/// runner's next poll. It was a 5 s wall-clock join (left by #3516), which a
/// runner starved at load 100+ can miss while still stopping correctly.
/// [`RAFT_HANG_GUARD`] only catches a runner that never exits.
async fn join_runner(member: &mut Member) {
    let Some(task) = member.runner.take() else {
        return;
    };
    match tokio::time::timeout(RAFT_HANG_GUARD, task).await {
        Ok(Ok(())) => {}
        Ok(Err(join)) => panic!("{} runner task failed: {join}", member.handle.node_id()),
        Err(_) => panic!(
            "{} runner did not exit in {RAFT_HANG_GUARD:?} after shutdown",
            member.handle.node_id()
        ),
    }
}

/// Stop one member and release its data directory.
///
/// The shard handler is cleared first, so a document write during shutdown
/// cannot land on this replica. The runner is joined before the engine is
/// dropped: the engine holds `node.lock`, and a later `Engine::new` on the
/// same directory refuses to open while that lock is held.
async fn shutdown_member(mut member: Member) -> tempfile::TempDir {
    member.handle.clear_shard_handler();
    let _ = member.shutdown.send(true);
    join_runner(&mut member).await;
    drop(member.app);
    drop(member.state);
    drop(member.engine);
    drop(member.handle);
    member._dir
}

async fn shutdown_and_keep(members: Vec<Member>) -> Vec<tempfile::TempDir> {
    let mut dirs = Vec::with_capacity(members.len());
    for mut member in members {
        let _ = member.shutdown.send(true);
        join_runner(&mut member).await;
        // ApiShardHandler holds AppState, which holds Engine, which holds
        // this handle. The engine's data-dir node.lock stays taken until
        // that cycle breaks, so a later Engine::new on the same directory
        // sees this process as another running node.
        member.handle.clear_shard_handler();
        drop(member.app);
        drop(member.state);
        drop(member.engine);
        drop(member.handle);
        dirs.push(member._dir);
    }
    dirs
}

/// Same ring as [`ring`], but each member opens `{data_dir}/_raft` and
/// replays the committed prefix before the runner starts.
async fn durable_ring(dirs: Vec<tempfile::TempDir>) -> Vec<Member> {
    let bus = InMemoryBus::new();
    let ids = ["n1", "n2", "n3"];
    let mut members = Vec::new();
    for (id, dir) in ids.into_iter().zip(dirs) {
        let mut config = xerj_common::config::Config::default();
        config.server.data_dir = dir.path().to_string_lossy().into_owned();
        let metrics = xerj_common::metrics::Metrics::new().expect("metrics");
        let engine = open_engine_when_unlocked(&config).await;
        let state = xerj_api::state::AppState::new(config, engine, metrics);

        let peers: Vec<String> = ids
            .iter()
            .filter(|peer| **peer != id)
            .map(|peer| (*peer).to_string())
            .collect();
        let transport = InMemoryTransport::new(id.to_string(), bus.clone()).await;
        let raft_dir = xerj_cluster::raft_log::raft_storage_dir(dir.path());
        let mut node =
            ClusterNode::with_storage(id.to_string(), peers, Box::new(transport), &raft_dir)
                .expect("open raft log");
        node.set_applier(std::sync::Arc::new(EngineMetadataApplier {
            engine: std::sync::Arc::clone(&state.engine),
        }));
        let handle = node.handle();
        state.engine.attach_cluster(handle.clone());
        handle.set_shard_handler(std::sync::Arc::new(ApiShardHandler::new(state.clone())));
        node.replay_committed().await;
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
            _node: None,
            runner: Some(task),
            _dir: dir,
        });
    }
    members
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restart_reloads_the_shard_plan_and_still_routes_the_document() {
    let dirs = (0..3)
        .map(|_| tempfile::tempdir().expect("tempdir"))
        .collect();
    let members = durable_ring(dirs).await;
    let dead = [false, false, false];
    let _leader = wait_leader(&members, &dead).await;

    let (status, body) = put_json(&members[0].app, "/orders", json!({})).await;
    assert!(status.is_success(), "create: {status} {body}");
    for member in &members {
        wait_status(&members, member, "/orders", StatusCode::OK).await;
    }
    let (status, body) = put_json(
        &members[0].app,
        "/orders/_doc/1",
        json!({ "title": "kept" }),
    )
    .await;
    assert!(status.is_success(), "write: {status} {body}");

    let owner = members
        .iter()
        .position(|member| member.engine.owns_shard("orders", "1"))
        .expect("one primary");
    let owner_id = members[owner].handle.node_id().to_string();
    let other = (0..3).find(|i| *i != owner).expect("a non-owner");
    assert_eq!(
        members[other]
            .engine
            .route_write("orders", "1")
            .ok()
            .flatten()
            .as_deref(),
        Some(owner_id.as_str()),
        "before restart the non-owner forwards"
    );
    let (status, body) = post_json(&members[owner].app, "/orders/_refresh", json!({})).await;
    assert!(
        status.is_success(),
        "refresh before restart: {status} {body}"
    );

    let dirs = shutdown_and_keep(members).await;
    let members = durable_ring(dirs).await;

    assert!(
        members[owner].engine.owns_shard("orders", "1"),
        "replay must put the primary back on {owner_id}"
    );
    assert_eq!(
        members[other]
            .engine
            .route_write("orders", "1")
            .ok()
            .flatten()
            .as_deref(),
        Some(owner_id.as_str()),
        "restart must not treat the index as unassigned"
    );
    let (status, body) = get(&members[other].app, "/orders/_doc/1").await;
    assert!(
        status.is_success(),
        "GET from a non-owner after restart: {status} {body}"
    );

    let _leader = wait_leader(&members, &dead).await;
    let (status, body) = put_json(
        &members[other].app,
        "/orders/_doc/2",
        json!({ "title": "after" }),
    )
    .await;
    assert!(status.is_success(), "write after restart: {status} {body}");
    for member in &members {
        let (status, body) = get(&member.app, "/orders/_doc/2").await;
        assert!(
            status.is_success(),
            "doc 2 readable after restart: {status} {body}"
        );
    }

    for member in &members {
        let _ = member.shutdown.send(true);
    }
}

/// Open the engine once the previous one on this directory has let go of
/// `node.lock`. A stopped member's aborted backfill task drops its engine
/// `Arc` at its next await, so a reopen waits for that state, not for a
/// fixed sleep (#3469). The bound is a hang guard.
async fn open_engine_when_unlocked(config: &xerj_common::config::Config) -> xerj_engine::Engine {
    let dir = std::path::Path::new(&config.server.data_dir);
    let mut polls = 0u32;
    while xerj_engine::data_dir_lock_held(dir) {
        polls += 1;
        assert!(polls < 3_000, "{} kept node.lock", dir.display());
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    xerj_engine::Engine::new(config.clone()).expect("engine")
}

async fn open_durable_member(
    id: &str,
    ids: &[&str],
    bus: &InMemoryBus,
    dir: tempfile::TempDir,
    snapshot_every: u64,
) -> Member {
    let mut config = xerj_common::config::Config::default();
    config.server.data_dir = dir.path().to_string_lossy().into_owned();
    let metrics = xerj_common::metrics::Metrics::new().expect("metrics");
    let engine = open_engine_when_unlocked(&config).await;
    let state = xerj_api::state::AppState::new(config, engine, metrics);
    let peers: Vec<String> = ids
        .iter()
        .filter(|peer| **peer != id)
        .map(|peer| (*peer).to_string())
        .collect();
    let transport = InMemoryTransport::new(id.to_string(), bus.clone()).await;
    let raft_dir = xerj_cluster::raft_log::raft_storage_dir(dir.path());
    let mut node = ClusterNode::with_storage(id.to_string(), peers, Box::new(transport), &raft_dir)
        .expect("open raft log");
    node.set_snapshot_every(snapshot_every);
    node.set_applier(std::sync::Arc::new(EngineMetadataApplier {
        engine: std::sync::Arc::clone(&state.engine),
    }));
    let handle = node.handle();
    state.engine.attach_cluster(handle.clone());
    handle.set_shard_handler(std::sync::Arc::new(ApiShardHandler::new(state.clone())));
    node.replay_committed().await;
    let engine = std::sync::Arc::clone(&state.engine);
    let (shutdown, shutdown_rx) = watch::channel(false);
    let mut runner = ClusterRunner::new(node, Duration::from_millis(5), shutdown_rx);
    let task = tokio::spawn(async move {
        runner.run().await;
    });
    let app = xerj_api::router::build_es_compat_router(state.clone());
    Member {
        app,
        state,
        engine,
        shutdown,
        handle,
        _node: None,
        runner: Some(task),
        _dir: dir,
    }
}

/// Wait until `member` has applied every acknowledged change and compacted
/// its log into a snapshot. Compaction runs in the same apply pass, and the
/// view shows it at the end of that pass, so after the raft wait the loop
/// only covers the rest of one pass; the deadline is the hang guard.
async fn wait_compacted(members: &[Member], member: &Member) {
    wait_applied(members, member).await;
    let deadline = Instant::now() + RAFT_HANG_GUARD;
    loop {
        if member.handle.snapshot_index() >= 1 && member.handle.log_len() == 0 {
            return;
        }
        if Instant::now() > deadline {
            panic!(
                "{} log was not compacted: snapshot={} log_len={}",
                member.handle.node_id(),
                member.handle.snapshot_index(),
                member.handle.log_len()
            );
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The create is compacted out of both running members' logs before the
/// third member starts. That member still gets the index, and a document
/// written afterwards is readable from a member that was already up.
///
/// Both, not only the current leader: if leadership moves to a member that
/// has not compacted yet, it sends the create as log entries and n3 never
/// needs the snapshot (seen once in 40 runs at load ~60).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_late_member_installs_a_compacted_create_and_routes_a_later_write() {
    let ids = ["n1", "n2", "n3"];
    let bus = InMemoryBus::new();
    let mut members = Vec::new();
    for id in ["n1", "n2"] {
        let dir = tempfile::tempdir().expect("tempdir");
        members.push(open_durable_member(id, &ids, &bus, dir, 1).await);
    }
    let dead = [false, false];
    let _leader = wait_leader(&members, &dead).await;

    let (status, body) = put_json(
        &members[0].app,
        "/orders",
        json!({ "mappings": { "properties": { "title": { "type": "text" } } } }),
    )
    .await;
    assert!(status.is_success(), "create: {status} {body}");
    for member in &members {
        wait_compacted(&members, member).await;
        assert_eq!(
            member.handle.log_len(),
            0,
            "the create must not still be an AppendEntries payload"
        );
    }

    let dir = tempfile::tempdir().expect("tempdir");
    members.push(open_durable_member("n3", &ids, &bus, dir, 64).await);
    let mapping = wait_body_contains(&members, &members[2], "/orders/_mapping", "title").await;
    assert!(
        mapping.to_string().contains("title"),
        "n3 must apply the compacted create: {mapping}"
    );
    // The create is only in the leader's snapshot, and n3 has applied it.
    assert!(
        members[2].handle.snapshot_index() >= 1,
        "n3 did not install the snapshot: snapshot={} log_len={}",
        members[2].handle.snapshot_index(),
        members[2].handle.log_len()
    );

    let (status, body) = put_json(
        &members[2].app,
        "/orders/_mapping",
        json!({ "properties": { "note": { "type": "keyword" } } }),
    )
    .await;
    assert!(
        status.is_success(),
        "mapping after snapshot: {status} {body}"
    );
    for member in &members {
        wait_body_contains(&members, member, "/orders/_mapping", "note").await;
    }

    let (status, body) = put_json(
        &members[2].app,
        "/orders/_doc/1",
        json!({ "title": "after" }),
    )
    .await;
    assert!(
        status.is_success(),
        "write from the late member: {status} {body}"
    );
    for member in &members {
        let (status, body) = get(&member.app, "/orders/_doc/1").await;
        assert!(
            status.is_success(),
            "doc readable on {}: {status} {body}",
            member.handle.node_id()
        );
    }

    for member in &members {
        let _ = member.shutdown.send(true);
    }
}

async fn replica_title(member: &Member, shard: u32, id: &str) -> Option<String> {
    let store = xerj_cluster::replica_index_name("orders", shard)?;
    let Ok(idx) = member.engine.get_index(&store) else {
        return None;
    };
    idx.get_document(id)
        .await
        .expect("replica get")
        .and_then(|doc| {
            doc.get("title")
                .and_then(|value| value.as_str())
                .map(str::to_string)
        })
}

/// Wait until `member`'s replica copy of `id` on `shard` has title `want`.
///
/// #3496: the copy arrives by backfill, which runs off the raft step and
/// has no log index. This used to poll every 20 ms against a 10 s
/// wall-clock deadline (9 failures in 120 at load 53-154). It now re-reads
/// after each backfill pass the member finishes, under the pass and hang
/// guards.
async fn wait_replica_title(member: &Member, shard: u32, id: &str, want: Option<&str>) {
    let first = member.handle.backfill_passes();
    loop {
        let seen = member.handle.backfill_passes();
        let got = replica_title(member, shard, id).await;
        if got.as_deref() == want {
            return;
        }
        assert!(
            seen - first < BACKFILL_PASS_GUARD,
            "replica title of {id} on shard {shard} stayed {got:?} after {} backfill passes, wanted {want:?}",
            seen - first
        );
        wait_backfill_pass(member, seen).await;
    }
}

/// n3 is in the configured membership and is not started until after the
/// documents exist. Its replica store is created empty by the create entry.
/// Backfill then copies the primary's live set, including a delete that
/// landed before n3 started, and publishes n3 into the in-sync set.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_late_member_copies_documents_written_before_it_joined() {
    let ids = ["n1", "n2", "n3"];
    let bus = InMemoryBus::new();
    let mut members = Vec::new();
    for id in ["n1", "n2"] {
        let dir = tempfile::tempdir().expect("tempdir");
        members.push(open_durable_member(id, &ids, &bus, dir, 64).await);
    }
    let _leader = wait_leader(&members, &[false, false]).await;

    let (status, body) = put_json(
        &members[0].app,
        "/orders",
        json!({
            "settings": { "index": { "number_of_replicas": 2 } },
            "mappings": { "properties": { "title": { "type": "text" } } }
        }),
    )
    .await;
    assert!(status.is_success(), "create: {status} {body}");
    for member in &members {
        wait_status(&members, member, "/orders", StatusCode::OK).await;
    }
    wait_replica_stores(&members).await;

    let mut keep: Option<(String, u32, String, Vec<String>)> = None;
    let mut gone_id = None;
    for n in 0..256 {
        let id = format!("b{n}");
        let Some((shard, owner)) = members[0].engine.primary_of("orders", &id).ok().flatten()
        else {
            continue;
        };
        if owner == "n3" {
            continue;
        }
        let replicas = members[0].engine.placed_replica_nodes("orders", shard);
        if !replicas.iter().any(|replica| replica == "n3") {
            continue;
        }
        if keep.is_none() {
            keep = Some((id, shard, owner, replicas));
            continue;
        }
        if keep
            .as_ref()
            .is_some_and(|(_, shard0, _, _)| *shard0 == shard)
        {
            gone_id = Some(id);
            break;
        }
    }
    let (keep_id, shard, owner, replicas) = keep.expect("a shard whose replica list includes n3");
    let gone_id = gone_id.expect("a second id on that shard");
    let live: Vec<String> = replicas.into_iter().filter(|id| id != "n3").collect();
    assert_eq!(live.len(), 1, "one replica is up while n3 is stopped");

    let (status, body) = put_json(
        &members[0].app,
        &format!("/orders/_doc/{keep_id}"),
        json!({ "title": "kept" }),
    )
    .await;
    assert!(status.is_success(), "write kept: {status} {body}");
    let (status, body) = put_json(
        &members[0].app,
        &format!("/orders/_doc/{gone_id}"),
        json!({ "title": "gone" }),
    )
    .await;
    assert!(status.is_success(), "write gone: {status} {body}");
    let (status, body) = delete(&members[0].app, &format!("/orders/_doc/{gone_id}")).await;
    assert!(status.is_success(), "delete gone: {status} {body}");
    wait_in_sync(&members, shard, &live).await;

    let live_member = members
        .iter()
        .find(|member| member.handle.node_id() == live[0])
        .expect("live replica");
    assert_eq!(
        replica_title(live_member, shard, &keep_id).await.as_deref(),
        Some("kept"),
        "the replica that acked the write has the document before n3 starts"
    );

    let dir = tempfile::tempdir().expect("tempdir");
    members.push(open_durable_member("n3", &ids, &bus, dir, 64).await);
    let late = members.len() - 1;
    wait_replica_title(&members[late], shard, &keep_id, Some("kept")).await;
    let gone = replica_title(&members[late], shard, &gone_id).await;
    assert!(
        gone.is_none(),
        "a document deleted before n3 joined is not copied: {gone:?}"
    );
    let on_user = members[late]
        .engine
        .get_index("orders")
        .expect("user index")
        .get_document(&keep_id)
        .await
        .expect("user get");
    assert!(
        on_user.is_none(),
        "the backfill writes the replica store, not the user index: {on_user:?}"
    );
    let mut want = live.clone();
    want.push("n3".to_string());
    wait_in_sync(&members, shard, &want).await;

    let primary_at = members
        .iter()
        .position(|member| member.handle.node_id() == owner)
        .expect("primary");
    let live_at = members
        .iter()
        .position(|member| member.handle.node_id() == live[0])
        .expect("live replica");
    members[primary_at].handle.clear_shard_handler();
    members[live_at].handle.clear_shard_handler();
    let (status, body) = get(&members[late].app, &format!("/orders/_doc/{keep_id}")).await;
    assert!(
        status.is_success(),
        "GET uses the copy backfill put on n3: {status} {body}"
    );
    assert_eq!(
        body.pointer("/_source/title")
            .and_then(|value| value.as_str()),
        Some("kept"),
        "{body}"
    );

    members[primary_at]
        .handle
        .set_shard_handler(std::sync::Arc::new(ApiShardHandler::new(
            members[primary_at].state.clone(),
        )));
    members[live_at]
        .handle
        .set_shard_handler(std::sync::Arc::new(ApiShardHandler::new(
            members[live_at].state.clone(),
        )));
    let _leader = wait_leader(&members, &[false, false, false]).await;
    let (status, body) = put_json(
        &members[late].app,
        &format!("/orders/_doc/{keep_id}"),
        json!({ "title": "after" }),
    )
    .await;
    assert!(
        status.is_success(),
        "write after n3 is in sync: {status} {body}"
    );
    assert_eq!(
        replica_title(&members[late], shard, &keep_id)
            .await
            .as_deref(),
        Some("after"),
        "the in-sync replica receives the next write"
    );
    assert!(
        members[primary_at]
            .engine
            .replica_nodes("orders", shard)
            .iter()
            .any(|id| id == "n3"),
        "the write did not drop n3 from the in-sync set"
    );

    for member in &members {
        let _ = member.shutdown.send(true);
    }
}

/// A replica that missed an acknowledged write is out of the in-sync set.
/// When it answers again it copies the primary's live document and rejoins.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_dropped_from_the_in_sync_set_copies_the_missed_write_and_rejoins() {
    let members = ring(true).await;
    let _leader = wait_leader(&members, &[false, false, false]).await;

    let (status, body) = put_json(
        &members[0].app,
        "/orders",
        json!({ "settings": { "index": { "number_of_replicas": 2 } } }),
    )
    .await;
    assert!(status.is_success(), "create: {status} {body}");
    for member in &members {
        wait_status(&members, member, "/orders", StatusCode::OK).await;
    }
    wait_replica_stores(&members).await;

    let mut placed = None;
    for n in 0..64 {
        let id = format!("f{n}");
        let Some(primary) = members
            .iter()
            .position(|member| member.engine.owns_shard("orders", &id))
        else {
            continue;
        };
        let (shard, _) = members[primary]
            .engine
            .primary_of("orders", &id)
            .ok()
            .flatten()
            .expect("placement");
        let replicas = members[primary]
            .engine
            .placed_replica_nodes("orders", shard);
        if replicas.len() != 2 {
            continue;
        }
        let at = |node: &str| {
            members
                .iter()
                .position(|member| member.handle.node_id() == node)
                .expect("replica is a member")
        };
        placed = Some((id, primary, at(&replicas[0]), at(&replicas[1]), shard));
        break;
    }
    let (id, primary, replica_a, replica_b, shard) = placed.expect("a shard with two replicas");

    let (status, body) = put_json(
        &members[primary].app,
        &format!("/orders/_doc/{id}"),
        json!({ "title": "first" }),
    )
    .await;
    assert!(status.is_success(), "first write: {status} {body}");
    assert_eq!(
        replica_title(&members[replica_a], shard, &id)
            .await
            .as_deref(),
        Some("first")
    );
    assert_eq!(
        replica_title(&members[replica_b], shard, &id)
            .await
            .as_deref(),
        Some("first")
    );

    members[replica_a].handle.clear_shard_handler();
    let (status, body) = put_json(
        &members[primary].app,
        &format!("/orders/_doc/{id}"),
        json!({ "title": "second" }),
    )
    .await;
    assert!(
        status.is_success(),
        "primary plus the live replica is a quorum: {status} {body}"
    );
    assert_eq!(
        replica_title(&members[replica_a], shard, &id)
            .await
            .as_deref(),
        Some("first"),
        "the replica that missed the write still has the previous copy"
    );
    let live_id = members[replica_b].handle.node_id().to_string();
    wait_in_sync(&members, shard, std::slice::from_ref(&live_id)).await;

    members[replica_a]
        .handle
        .set_shard_handler(std::sync::Arc::new(ApiShardHandler::new(
            members[replica_a].state.clone(),
        )));
    wait_replica_title(&members[replica_a], shard, &id, Some("second")).await;
    let mut want = vec![live_id, members[replica_a].handle.node_id().to_string()];
    wait_in_sync(&members, shard, &want).await;
    want.sort();
    assert_eq!(
        {
            let mut got = members[primary].engine.replica_nodes("orders", shard);
            got.sort();
            got
        },
        want
    );

    for member in &members {
        let _ = member.shutdown.send(true);
    }
}

fn position_of(members: &[Member], id: &str) -> usize {
    members
        .iter()
        .position(|member| member.handle.node_id() == id)
        .unwrap_or_else(|| panic!("member {id} is not in this ring"))
}

async fn index_sources(member: &Member, index: &str) -> BTreeMap<String, Value> {
    let Ok(idx) = member.engine.get_index(index) else {
        return BTreeMap::new();
    };
    let mut out = BTreeMap::new();
    for id in idx.live_document_ids() {
        match idx.get_document(&id).await {
            Ok(Some(doc)) => {
                out.insert(id, doc);
            }
            Ok(None) => {}
            Err(err) => panic!("get {index}/{id}: {err}"),
        }
    }
    out
}

/// Live documents on the primary for one shard, keyed by id.
async fn primary_shard_sources(primary: &Member, shard: u32) -> BTreeMap<String, Value> {
    let mut out = index_sources(primary, "orders").await;
    out.retain(|id, _| {
        primary
            .engine
            .primary_of("orders", id)
            .ok()
            .flatten()
            .is_some_and(|(doc_shard, _)| doc_shard == shard)
    });
    out
}

async fn replica_sources(replica: &Member, shard: u32) -> BTreeMap<String, Value> {
    let Some(store) = xerj_cluster::replica_index_name("orders", shard) else {
        return BTreeMap::new();
    };
    index_sources(replica, &store).await
}

/// Wait until `replica_id` holds the primary's live documents for `shard`
/// and the in-sync set includes it.
///
/// The in-sync bit is read before the stores. Publishing the replica while
/// its copy still differs fails this wait instead of being papered over by
/// a later copy.
///
/// #3496: refill runs as the replica's backfill pass, off the raft step.
/// This used to poll every 20 ms against a 15 s wall-clock deadline (5
/// failures in 120 at load 53-154). It now re-checks after each backfill
/// pass the replica finishes, under the pass and hang guards.
async fn wait_refilled(primary: &Member, replica: &Member, shard: u32, replica_id: &str) {
    let first = replica.handle.backfill_passes();
    loop {
        let seen = replica.handle.backfill_passes();
        let in_sync = primary
            .engine
            .replica_nodes("orders", shard)
            .iter()
            .any(|id| id == replica_id);
        let want = primary_shard_sources(primary, shard).await;
        let got = replica_sources(replica, shard).await;
        if in_sync && got != want {
            panic!(
                "replica {replica_id} is in the in-sync set for shard {shard} before its documents match the primary\n primary={want:?}\n replica={got:?}"
            );
        }
        if in_sync && got == want {
            assert!(
                !want.is_empty(),
                "refill compared two empty stores on shard {shard}"
            );
            return;
        }
        assert!(
            seen - first < BACKFILL_PASS_GUARD,
            "replica {replica_id} shard {shard} was not refilled and published after {} backfill passes\n in_sync={in_sync}\n primary={want:?}\n replica={got:?}",
            seen - first
        );
        wait_backfill_pass(replica, seen).await;
    }
}

struct ShardCase {
    primary_id: String,
    replica_a: String,
    replica_b: String,
    shard: u32,
    keep: String,
    change: String,
    drop_id: String,
    fresh: String,
}

/// Four document ids on one shard that has two replicas. Nothing is written.
fn shard_case(members: &[Member]) -> ShardCase {
    let mut found: Option<(String, u32)> = None;
    let mut ids = Vec::new();
    for n in 0..512 {
        let id = format!("r{n}");
        let Some((shard, owner)) = members[0].engine.primary_of("orders", &id).ok().flatten()
        else {
            continue;
        };
        let replicas = members[0].engine.placed_replica_nodes("orders", shard);
        if replicas.len() != 2 {
            continue;
        }
        match &found {
            None => {
                found = Some((owner, shard));
                ids.push((id, replicas));
            }
            Some((owner0, shard0)) if owner == *owner0 && shard == *shard0 => {
                ids.push((id, replicas));
            }
            _ => continue,
        }
        if ids.len() == 4 {
            break;
        }
    }
    assert_eq!(ids.len(), 4, "need four ids on one replicated shard");
    let replicas = ids[0].1.clone();
    let (primary_id, shard) = found.expect("shard");
    ShardCase {
        primary_id,
        replica_a: replicas[0].clone(),
        replica_b: replicas[1].clone(),
        shard,
        keep: ids[0].0.clone(),
        change: ids[1].0.clone(),
        drop_id: ids[2].0.clone(),
        fresh: ids[3].0.clone(),
    }
}

async fn create_replicated_orders(members: &[Member]) {
    let (status, body) = put_json(
        &members[0].app,
        "/orders",
        json!({
            "settings": { "index": { "number_of_replicas": 2 } },
            "mappings": { "properties": { "title": { "type": "text" } } }
        }),
    )
    .await;
    assert!(status.is_success(), "create: {status} {body}");
    for member in members {
        wait_status(members, member, "/orders", StatusCode::OK).await;
    }
    wait_replica_stores(members).await;
}

async fn put_title(app: &Router, id: &str, title: &str) {
    let (status, body) = put_json(
        app,
        &format!("/orders/_doc/{id}"),
        json!({ "title": title }),
    )
    .await;
    assert!(status.is_success(), "write {id}: {status} {body}");
}

fn restore_handler(member: &Member) {
    member
        .handle
        .set_shard_handler(std::sync::Arc::new(ApiShardHandler::new(
            member.state.clone(),
        )));
}

/// The replica misses an insert, an update, and a delete. When it can answer
/// again its store matches the primary, and only then is it in the in-sync set.
///
/// `bus` set drops the replica process and opens the same data directory
/// after the missed writes. `None` clears the shard handler and puts it
/// back, the in-process stand-in for a member that stopped answering.
async fn refill_after_missed_writes(mut members: Vec<Member>, bus: Option<&InMemoryBus>) {
    let case = shard_case(&members);
    put_title(&members[0].app, &case.keep, "kept").await;
    put_title(&members[0].app, &case.change, "v1").await;
    put_title(&members[0].app, &case.drop_id, "gone").await;

    let replica_a_at = position_of(&members, &case.replica_a);
    let replica_b_at = position_of(&members, &case.replica_b);
    for (id, title) in [
        (case.keep.as_str(), "kept"),
        (case.change.as_str(), "v1"),
        (case.drop_id.as_str(), "gone"),
    ] {
        assert_eq!(
            replica_title(&members[replica_a_at], case.shard, id)
                .await
                .as_deref(),
            Some(title),
            "{id} should be on the replica before it drops out"
        );
        assert_eq!(
            replica_title(&members[replica_b_at], case.shard, id)
                .await
                .as_deref(),
            Some(title)
        );
    }

    let held = if let Some(bus) = bus {
        let dir = shutdown_member(members.remove(replica_a_at)).await;
        let _leader = wait_leader(&members, &[false, false]).await;
        Some((bus, dir))
    } else {
        members[replica_a_at].handle.clear_shard_handler();
        None
    };

    put_title(&members[0].app, &case.change, "v2").await;
    let (status, body) = delete(&members[0].app, &format!("/orders/_doc/{}", case.drop_id)).await;
    assert!(status.is_success(), "delete: {status} {body}");
    put_title(&members[0].app, &case.fresh, "new").await;

    let replica_b_at = position_of(&members, &case.replica_b);
    wait_in_sync(&members, case.shard, std::slice::from_ref(&case.replica_b)).await;
    assert_eq!(
        replica_title(&members[replica_b_at], case.shard, &case.change)
            .await
            .as_deref(),
        Some("v2"),
        "the replica that stayed up has the update"
    );
    assert!(
        replica_title(&members[replica_b_at], case.shard, &case.drop_id)
            .await
            .is_none(),
        "the replica that stayed up dropped the deleted document"
    );
    assert_eq!(
        replica_title(&members[replica_b_at], case.shard, &case.fresh)
            .await
            .as_deref(),
        Some("new")
    );
    if held.is_none() {
        let stale = position_of(&members, &case.replica_a);
        assert_eq!(
            replica_title(&members[stale], case.shard, &case.change)
                .await
                .as_deref(),
            Some("v1"),
            "the replica that missed the write still has the previous copy"
        );
        assert_eq!(
            replica_title(&members[stale], case.shard, &case.drop_id)
                .await
                .as_deref(),
            Some("gone"),
            "the deleted document is still on the replica that missed it"
        );
        assert!(
            replica_title(&members[stale], case.shard, &case.fresh)
                .await
                .is_none(),
            "the inserted document is not on the replica that missed it"
        );
    }

    if let Some((bus, dir)) = held {
        // `open_durable_member` waits for the stopped engine to release
        // `node.lock` (its aborted backfill task holds it until its next await).
        members.push(open_durable_member(&case.replica_a, &["n1", "n2", "n3"], bus, dir, 64).await);
    } else {
        restore_handler(&members[position_of(&members, &case.replica_a)]);
    }

    let primary_at = position_of(&members, &case.primary_id);
    let replica_a_at = position_of(&members, &case.replica_a);
    wait_refilled(
        &members[primary_at],
        &members[replica_a_at],
        case.shard,
        &case.replica_a,
    )
    .await;
    // `wait_refilled` reads the primary's in-sync set. A GET on the refilled
    // replica routes by that node's own copy, which raft applies there later
    // (`cluster_apply` SetShardInSync); until it lands, the GET below finds
    // no ready copy and answers 503 shard_not_ready. Wait for every member.
    wait_in_sync(
        &members,
        case.shard,
        &[case.replica_a.clone(), case.replica_b.clone()],
    )
    .await;
    let on_user = members[replica_a_at]
        .engine
        .get_index("orders")
        .expect("user index")
        .get_document(&case.fresh)
        .await
        .expect("user get");
    assert!(
        on_user.is_none(),
        "refill writes the replica store, not the user index: {on_user:?}"
    );

    members[primary_at].handle.clear_shard_handler();
    let replica_b_at = position_of(&members, &case.replica_b);
    members[replica_b_at].handle.clear_shard_handler();
    for (id, title) in [
        (case.keep.as_str(), "kept"),
        (case.change.as_str(), "v2"),
        (case.fresh.as_str(), "new"),
    ] {
        let (status, body) = get(&members[replica_a_at].app, &format!("/orders/_doc/{id}")).await;
        assert!(
            status.is_success(),
            "GET {id} uses the refilled replica: {status} {body}"
        );
        assert_eq!(
            body.pointer("/_source/title")
                .and_then(|value| value.as_str()),
            Some(title),
            "{body}"
        );
    }
    let (status, body) = get(
        &members[replica_a_at].app,
        &format!("/orders/_doc/{}", case.drop_id),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "the document deleted while the replica was out is not served from it: {body}"
    );

    restore_handler(&members[primary_at]);
    restore_handler(&members[replica_b_at]);
    let dead = vec![false; members.len()];
    let _leader = wait_leader(&members, &dead).await;
    put_title(&members[replica_a_at].app, &case.change, "v3").await;
    assert_eq!(
        replica_title(&members[replica_a_at], case.shard, &case.change)
            .await
            .as_deref(),
        Some("v3"),
        "once the replica is in sync it receives the next write"
    );
    assert!(
        members[primary_at]
            .engine
            .replica_nodes("orders", case.shard)
            .iter()
            .any(|id| id == &case.replica_a),
        "the write did not drop the refilled replica from the in-sync set"
    );

    for member in &members {
        let _ = member.shutdown.send(true);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dropped_replica_is_refilled_to_the_primary_live_set_before_it_rejoins() {
    let members = ring(true).await;
    let _leader = wait_leader(&members, &[false, false, false]).await;
    create_replicated_orders(&members).await;
    refill_after_missed_writes(members, None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restarted_replica_is_refilled_to_the_primary_live_set_before_it_rejoins() {
    let ids = ["n1", "n2", "n3"];
    let bus = InMemoryBus::new();
    let mut members = Vec::new();
    for id in ids {
        let dir = tempfile::tempdir().expect("tempdir");
        members.push(open_durable_member(id, &ids, &bus, dir, 64).await);
    }
    let _leader = wait_leader(&members, &[false, false, false]).await;
    create_replicated_orders(&members).await;
    refill_after_missed_writes(members, Some(&bus)).await;
}

fn bulk_item(body: &Value, at: usize) -> &Value {
    let item = body
        .pointer(&format!("/items/{at}"))
        .unwrap_or_else(|| panic!("bulk response has no item {at}: {body}"));
    item.as_object()
        .and_then(|obj| obj.values().next())
        .unwrap_or_else(|| panic!("bulk item {at} has no action: {item}"))
}

async fn user_source(member: &Member, id: &str) -> Option<Value> {
    member
        .engine
        .get_index("orders")
        .expect("orders is open")
        .get_document(id)
        .await
        .expect("get")
}

async fn replica_source(member: &Member, shard: u32, id: &str) -> Option<Value> {
    let store = xerj_cluster::replica_index_name("orders", shard).expect("store name");
    member
        .engine
        .get_index(&store)
        .unwrap_or_else(|_| panic!("replica store {store} is not open"))
        .get_document(id)
        .await
        .expect("replica get")
}

/// `_bulk` and `_update` accepted by a node that does not own the id are
/// applied on the primary and copied onto the in-sync replica. The receiving
/// node's user index does not keep them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bulk_and_update_from_a_non_owner_write_the_primary_and_the_replica() {
    let members = ring(true).await;
    let _leader = wait_leader(&members, &[false, false, false]).await;

    let (status, body) = put_json(
        &members[0].app,
        "/orders",
        json!({
            "settings": { "index": { "number_of_replicas": 1 } },
            "mappings": { "properties": { "title": { "type": "text" } } }
        }),
    )
    .await;
    assert!(status.is_success(), "create: {status} {body}");
    for member in &members {
        wait_status(&members, member, "/orders", StatusCode::OK).await;
    }
    wait_replica_stores(&members).await;

    let mut placed: Vec<(String, usize, usize, u32)> = Vec::new();
    for n in 0..128 {
        let id = format!("b{n}");
        let Some(primary) = members
            .iter()
            .position(|member| member.engine.owns_shard("orders", &id))
        else {
            continue;
        };
        let (shard, _) = members[primary]
            .engine
            .primary_of("orders", &id)
            .ok()
            .flatten()
            .expect("placement");
        let replicas = members[primary].engine.replica_nodes("orders", shard);
        if replicas.len() != 1 {
            continue;
        }
        let Some(replica) = members
            .iter()
            .position(|member| member.handle.node_id() == replicas[0])
        else {
            continue;
        };
        if placed.iter().any(|(_, owner, _, _)| *owner == primary) {
            continue;
        }
        placed.push((id, primary, replica, shard));
        if placed.len() == 2 {
            break;
        }
    }
    assert_eq!(placed.len(), 2, "two primaries: {placed:?}");
    let (id_a, primary_a, replica_a, shard_a) = placed[0].clone();
    let (id_b, primary_b, replica_b, shard_b) = placed[1].clone();
    assert_ne!(primary_a, primary_b);
    let writer = (0..3)
        .find(|n| *n != primary_a && *n != primary_b)
        .expect("a node that owns neither id");

    let bulk = format!(
        "{{\"index\":{{\"_index\":\"orders\",\"_id\":\"{id_a}\"}}}}\n\
         {{\"title\":\"bulk\",\"n\":1}}\n\
         {{\"create\":{{\"_index\":\"orders\",\"_id\":\"{id_b}\"}}}}\n\
         {{\"title\":\"other\"}}\n\
         {{\"update\":{{\"_index\":\"orders\",\"_id\":\"{id_a}\"}}}}\n\
         {{\"doc\":{{\"via\":\"bulk-update\"}}}}\n\
         {{\"index\":{{\"_index\":\"orders\"}}}}\n\
         {{\"title\":\"auto\"}}\n"
    );
    let (status, body) = post_ndjson(&members[writer].app, "/_bulk", &bulk).await;
    assert!(status.is_success(), "bulk from non-owner: {status} {body}");
    assert_eq!(
        body.pointer("/errors").and_then(|v| v.as_bool()),
        Some(false),
        "{body}"
    );
    assert_eq!(
        bulk_item(&body, 0).get("result").and_then(|v| v.as_str()),
        Some("created"),
        "{body}"
    );
    assert_eq!(
        bulk_item(&body, 1).get("result").and_then(|v| v.as_str()),
        Some("created"),
        "{body}"
    );
    assert_eq!(
        bulk_item(&body, 2).get("result").and_then(|v| v.as_str()),
        Some("updated"),
        "bulk update merged on the primary: {body}"
    );
    let auto_id = bulk_item(&body, 3)
        .get("_id")
        .and_then(|v| v.as_str())
        .unwrap_or_else(|| panic!("auto id: {body}"))
        .to_string();
    assert!(!auto_id.is_empty());

    let on_primary = user_source(&members[primary_a], &id_a).await;
    assert_eq!(
        on_primary
            .as_ref()
            .and_then(|doc| doc.get("via"))
            .and_then(|v| v.as_str()),
        Some("bulk-update"),
        "primary has the bulk update: {on_primary:?}"
    );
    let on_replica = replica_source(&members[replica_a], shard_a, &id_a).await;
    assert_eq!(
        on_replica
            .as_ref()
            .and_then(|doc| doc.get("title"))
            .and_then(|v| v.as_str()),
        Some("bulk"),
        "replica copied the bulk update: {on_replica:?}"
    );
    assert_eq!(
        on_replica
            .as_ref()
            .and_then(|doc| doc.get("via"))
            .and_then(|v| v.as_str()),
        Some("bulk-update")
    );
    for (at, member) in members.iter().enumerate() {
        if at == primary_a {
            continue;
        }
        assert!(
            user_source(member, &id_a).await.is_none(),
            "node {at} user index stored {id_a}"
        );
    }
    let on_b = replica_source(&members[replica_b], shard_b, &id_b).await;
    assert_eq!(
        on_b.as_ref()
            .and_then(|doc| doc.get("title"))
            .and_then(|v| v.as_str()),
        Some("other"),
        "create in the same bulk reached the other primary's replica: {on_b:?}"
    );
    assert!(
        user_source(&members[writer], &id_b).await.is_none(),
        "the receiver stored {id_b}"
    );

    let mut holders = Vec::new();
    for (at, member) in members.iter().enumerate() {
        if user_source(member, &auto_id).await.is_some() {
            holders.push(at);
        }
    }
    assert_eq!(
        holders,
        vec![members
            .iter()
            .position(|member| member.engine.owns_shard("orders", &auto_id))
            .expect("auto-id has a primary")],
        "an id assigned before routing has one user-index copy"
    );
    let auto_primary = holders[0];
    let (auto_shard, _) = members[auto_primary]
        .engine
        .primary_of("orders", &auto_id)
        .ok()
        .flatten()
        .expect("auto placement");
    let auto_replicas = members[auto_primary]
        .engine
        .replica_nodes("orders", auto_shard);
    assert_eq!(auto_replicas.len(), 1);
    let auto_replica = members
        .iter()
        .position(|member| member.handle.node_id() == auto_replicas[0])
        .expect("auto replica");
    let auto_copy = replica_source(&members[auto_replica], auto_shard, &auto_id).await;
    assert_eq!(
        auto_copy
            .as_ref()
            .and_then(|doc| doc.get("title"))
            .and_then(|v| v.as_str()),
        Some("auto"),
        "{auto_copy:?}"
    );

    let overwrite = format!(
        "{{\"index\":{{\"_index\":\"orders\",\"_id\":\"{id_a}\"}}}}\n\
         {{\"title\":\"from-primary\",\"n\":1}}\n"
    );
    let (status, body) = post_ndjson(&members[primary_a].app, "/orders/_bulk", &overwrite).await;
    assert!(status.is_success(), "bulk on the primary: {status} {body}");
    assert_eq!(
        body.pointer("/errors").and_then(|v| v.as_bool()),
        Some(false),
        "{body}"
    );
    let on_replica = replica_source(&members[replica_a], shard_a, &id_a).await;
    assert_eq!(
        on_replica
            .as_ref()
            .and_then(|doc| doc.get("title"))
            .and_then(|v| v.as_str()),
        Some("from-primary"),
        "a bulk the primary itself accepts is still copied: {on_replica:?}"
    );

    let (status, body) = post_json(
        &members[writer].app,
        &format!("/orders/_update/{id_a}"),
        json!({ "doc": { "extra": "yes", "n": 2 } }),
    )
    .await;
    assert!(
        status.is_success(),
        "update from non-owner: {status} {body}"
    );
    assert_eq!(
        body.get("result").and_then(|v| v.as_str()),
        Some("updated"),
        "{body}"
    );
    let on_primary = user_source(&members[primary_a], &id_a)
        .await
        .expect("primary");
    assert_eq!(
        on_primary.get("extra").and_then(|v| v.as_str()),
        Some("yes"),
        "{on_primary}"
    );
    assert_eq!(on_primary.get("n").and_then(|v| v.as_u64()), Some(2));
    let on_replica = replica_source(&members[replica_a], shard_a, &id_a)
        .await
        .expect("replica");
    assert_eq!(
        on_replica.get("extra").and_then(|v| v.as_str()),
        Some("yes")
    );
    assert_eq!(
        on_replica.get("title").and_then(|v| v.as_str()),
        Some("from-primary")
    );
    assert!(user_source(&members[writer], &id_a).await.is_none());

    let (status, body) = post_json(
        &members[writer].app,
        &format!("/orders/_update/{id_a}"),
        json!({ "script": { "source": "ctx._source.title = 'scripted'" } }),
    )
    .await;
    assert!(
        status.is_success(),
        "scripted update from non-owner: {status} {body}"
    );
    let on_primary = user_source(&members[primary_a], &id_a)
        .await
        .expect("primary");
    assert_eq!(
        on_primary.get("title").and_then(|v| v.as_str()),
        Some("scripted"),
        "the script ran where the document is: {on_primary}"
    );
    assert_eq!(
        on_primary.get("extra").and_then(|v| v.as_str()),
        Some("yes")
    );
    let on_replica = replica_source(&members[replica_a], shard_a, &id_a)
        .await
        .expect("replica");
    assert_eq!(
        on_replica.get("title").and_then(|v| v.as_str()),
        Some("scripted"),
        "{on_replica}"
    );

    let deletion = format!("{{\"delete\":{{\"_index\":\"orders\",\"_id\":\"{id_b}\"}}}}\n");
    let (status, body) = post_ndjson(&members[writer].app, "/_bulk", &deletion).await;
    assert!(status.is_success(), "bulk delete: {status} {body}");
    assert_eq!(
        body.pointer("/errors").and_then(|v| v.as_bool()),
        Some(false),
        "{body}"
    );
    assert!(user_source(&members[primary_b], &id_b).await.is_none());
    assert!(
        replica_source(&members[replica_b], shard_b, &id_b)
            .await
            .is_none(),
        "the replica still has the deleted document"
    );
    let (status, body) = get(&members[writer].app, &format!("/orders/_doc/{id_b}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    members[primary_a].handle.clear_shard_handler();
    let (status, body) = get(&members[writer].app, &format!("/orders/_doc/{id_a}")).await;
    assert!(
        status.is_success(),
        "GET after the primary stops reads the copy: {status} {body}"
    );
    assert_eq!(
        body.pointer("/_source/title").and_then(|v| v.as_str()),
        Some("scripted"),
        "{body}"
    );
    let again = format!(
        "{{\"index\":{{\"_index\":\"orders\",\"_id\":\"{id_a}\"}}}}\n\
         {{\"title\":\"no-primary\"}}\n"
    );
    let (status, body) = post_ndjson(&members[writer].app, "/_bulk", &again).await;
    assert!(status.is_success(), "bulk HTTP status: {status} {body}");
    assert_eq!(
        body.pointer("/errors").and_then(|v| v.as_bool()),
        Some(true),
        "{body}"
    );
    assert_eq!(
        bulk_item(&body, 0).get("status").and_then(|v| v.as_u64()),
        Some(503),
        "a bulk write still needs the primary: {body}"
    );
    let on_replica = replica_source(&members[replica_a], shard_a, &id_a)
        .await
        .expect("replica");
    assert_eq!(
        on_replica.get("title").and_then(|v| v.as_str()),
        Some("scripted"),
        "the refused bulk did not change the copy: {on_replica}"
    );

    for member in &members {
        let _ = member.shutdown.send(true);
    }
}

/// `_update_by_query` accepted by a node that owns neither document updates
/// every primary and copies the new source onto the in-sync replica.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn update_by_query_from_a_non_owner_updates_every_primary_and_replica() {
    let members = ring(true).await;
    let _leader = wait_leader(&members, &[false, false, false]).await;

    let (status, body) = put_json(
        &members[0].app,
        "/orders",
        json!({
            "settings": { "index": { "number_of_replicas": 1 } },
            "mappings": { "properties": { "title": { "type": "text" } } }
        }),
    )
    .await;
    assert!(status.is_success(), "create: {status} {body}");
    for member in &members {
        wait_status(&members, member, "/orders", StatusCode::OK).await;
    }
    wait_replica_stores(&members).await;

    let mut placed: Vec<(String, usize, usize, u32)> = Vec::new();
    for n in 0..128 {
        let id = format!("u{n}");
        let Some(primary) = members
            .iter()
            .position(|member| member.engine.owns_shard("orders", &id))
        else {
            continue;
        };
        let (shard, _) = members[primary]
            .engine
            .primary_of("orders", &id)
            .ok()
            .flatten()
            .expect("placement");
        let replicas = members[primary].engine.replica_nodes("orders", shard);
        if replicas.len() != 1 {
            continue;
        }
        let Some(replica) = members
            .iter()
            .position(|member| member.handle.node_id() == replicas[0])
        else {
            continue;
        };
        if placed.iter().any(|(_, owner, _, _)| *owner == primary) {
            continue;
        }
        placed.push((id, primary, replica, shard));
        if placed.len() == 2 {
            break;
        }
    }
    assert_eq!(placed.len(), 2, "two primaries: {placed:?}");
    let (id_a, primary_a, replica_a, shard_a) = placed[0].clone();
    let (id_b, primary_b, replica_b, shard_b) = placed[1].clone();
    assert_ne!(primary_a, primary_b);
    assert_ne!(replica_a, replica_b);
    let writer = (0..3)
        .find(|n| *n != primary_a && *n != primary_b)
        .expect("a node that owns neither id");

    let (status, body) = put_json(
        &members[writer].app,
        &format!("/orders/_doc/{id_a}"),
        json!({ "title": "alpha" }),
    )
    .await;
    assert!(status.is_success(), "index {id_a}: {status} {body}");
    let (status, body) = put_json(
        &members[writer].app,
        &format!("/orders/_doc/{id_b}"),
        json!({ "title": "beta" }),
    )
    .await;
    assert!(status.is_success(), "index {id_b}: {status} {body}");
    assert_eq!(
        user_source(&members[primary_a], &id_a)
            .await
            .expect("primary a")
            .get("title")
            .and_then(|v| v.as_str()),
        Some("alpha")
    );
    assert!(
        user_source(&members[writer], &id_a).await.is_none(),
        "the receiver stored {id_a}"
    );

    let (status, body) = post_json(
        &members[writer].app,
        "/orders/_update_by_query",
        json!({
            "query": { "match_all": {} },
            "script": { "source": "ctx._source.title = 'all'" }
        }),
    )
    .await;
    assert!(
        status.is_success(),
        "update_by_query from non-owner: {status} {body}"
    );
    assert_eq!(
        body.get("updated").and_then(|v| v.as_u64()),
        Some(2),
        "{body}"
    );
    assert_eq!(
        body.get("failures")
            .and_then(|v| v.as_array())
            .map(|items| items.len()),
        Some(0),
        "{body}"
    );
    assert_eq!(
        user_source(&members[primary_a], &id_a)
            .await
            .expect("primary a")
            .get("title")
            .and_then(|v| v.as_str()),
        Some("all")
    );
    assert_eq!(
        user_source(&members[primary_b], &id_b)
            .await
            .expect("primary b")
            .get("title")
            .and_then(|v| v.as_str()),
        Some("all")
    );
    assert_eq!(
        replica_source(&members[replica_a], shard_a, &id_a)
            .await
            .expect("replica a")
            .get("title")
            .and_then(|v| v.as_str()),
        Some("all")
    );
    assert_eq!(
        replica_source(&members[replica_b], shard_b, &id_b)
            .await
            .expect("replica b")
            .get("title")
            .and_then(|v| v.as_str()),
        Some("all")
    );
    assert!(user_source(&members[writer], &id_a).await.is_none());
    assert!(user_source(&members[writer], &id_b).await.is_none());
    let (status, got) = get(&members[writer].app, &format!("/orders/_doc/{id_a}")).await;
    assert!(
        status.is_success(),
        "GET after update_by_query: {status} {got}"
    );
    assert_eq!(
        got.pointer("/_source/title").and_then(|v| v.as_str()),
        Some("all"),
        "{got}"
    );

    let (status, body) = post_json(
        &members[writer].app,
        "/orders/_update_by_query",
        json!({
            "query": { "ids": { "values": [id_a] } },
            "script": { "source": "ctx._source.title = 'only-a'" }
        }),
    )
    .await;
    assert!(status.is_success(), "ids update_by_query: {status} {body}");
    assert_eq!(
        body.get("updated").and_then(|v| v.as_u64()),
        Some(1),
        "{body}"
    );
    assert_eq!(
        user_source(&members[primary_a], &id_a)
            .await
            .expect("primary a")
            .get("title")
            .and_then(|v| v.as_str()),
        Some("only-a")
    );
    assert_eq!(
        replica_source(&members[replica_a], shard_a, &id_a)
            .await
            .expect("replica a")
            .get("title")
            .and_then(|v| v.as_str()),
        Some("only-a")
    );
    assert_eq!(
        user_source(&members[primary_b], &id_b)
            .await
            .expect("primary b")
            .get("title")
            .and_then(|v| v.as_str()),
        Some("all"),
        "the other shard stays as it was"
    );

    let (status, body) = post_json(
        &members[writer].app,
        "/orders/_update_by_query",
        json!({
            "query": { "match_all": {} },
            "max_docs": 1,
            "script": { "source": "ctx._source.title = 'capped'" }
        }),
    )
    .await;
    assert!(
        status.is_success(),
        "max_docs update_by_query: {status} {body}"
    );
    assert_eq!(
        body.get("updated").and_then(|v| v.as_u64()),
        Some(1),
        "max_docs is one budget for the index, not one per shard: {body}"
    );
    let title_a = user_source(&members[primary_a], &id_a)
        .await
        .expect("primary a")
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let title_b = user_source(&members[primary_b], &id_b)
        .await
        .expect("primary b")
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let capped = [&title_a, &title_b]
        .iter()
        .filter(|title| title.as_str() == "capped")
        .count();
    assert_eq!(capped, 1, "titles {title_a} {title_b}");
    assert_eq!(
        replica_source(&members[replica_a], shard_a, &id_a)
            .await
            .expect("replica a")
            .get("title")
            .and_then(|v| v.as_str()),
        Some(title_a.as_str())
    );
    assert_eq!(
        replica_source(&members[replica_b], shard_b, &id_b)
            .await
            .expect("replica b")
            .get("title")
            .and_then(|v| v.as_str()),
        Some(title_b.as_str())
    );

    let (status, body) = post_json(
        &members[writer].app,
        "/orders/_update_by_query?wait_for_completion=false",
        json!({
            "query": { "match_all": {} },
            "script": { "source": "ctx._source.title = 'async'" }
        }),
    )
    .await;
    assert!(
        status.is_success(),
        "async update_by_query: {status} {body}"
    );
    let task = body
        .get("task")
        .and_then(|v| v.as_str())
        .unwrap_or_else(|| panic!("task id: {body}"))
        .to_string();
    let completed = wait_task_completed(&members[writer], &task).await;
    assert_eq!(
        completed
            .pointer("/response/updated")
            .and_then(|v| v.as_u64()),
        Some(2),
        "{completed}"
    );
    assert_eq!(
        user_source(&members[primary_a], &id_a)
            .await
            .expect("primary a")
            .get("title")
            .and_then(|v| v.as_str()),
        Some("async")
    );
    assert_eq!(
        replica_source(&members[replica_b], shard_b, &id_b)
            .await
            .expect("replica b")
            .get("title")
            .and_then(|v| v.as_str()),
        Some("async")
    );

    members[primary_a].handle.clear_shard_handler();
    let (status, body) = post_json(
        &members[writer].app,
        "/orders/_update_by_query",
        json!({
            "query": { "match_all": {} },
            "script": { "source": "ctx._source.title = 'down'" }
        }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "a primary that does not answer refuses before writing: {body}"
    );
    assert_eq!(
        user_source(&members[primary_a], &id_a)
            .await
            .expect("primary a")
            .get("title")
            .and_then(|v| v.as_str()),
        Some("async"),
        "the down primary was not written"
    );
    assert_eq!(
        replica_source(&members[replica_a], shard_a, &id_a)
            .await
            .expect("replica a")
            .get("title")
            .and_then(|v| v.as_str()),
        Some("async"),
        "the refused update did not change the copy"
    );
    assert_eq!(
        user_source(&members[primary_b], &id_b)
            .await
            .expect("primary b")
            .get("title")
            .and_then(|v| v.as_str()),
        Some("async"),
        "a later primary is not written once an earlier one cannot be checked"
    );
    assert_eq!(
        replica_source(&members[replica_b], shard_b, &id_b)
            .await
            .expect("replica b")
            .get("title")
            .and_then(|v| v.as_str()),
        Some("async")
    );

    for member in &members {
        let _ = member.shutdown.send(true);
    }
}

fn restore_shard_handler(member: &Member) {
    member
        .handle
        .set_shard_handler(std::sync::Arc::new(ApiShardHandler::new(
            member.state.clone(),
        )));
}

async fn index_titled(app: &Router, id: &str, title: &str) {
    let (status, body) = put_json(
        app,
        &format!("/orders/_doc/{id}"),
        json!({ "title": title }),
    )
    .await;
    assert!(status.is_success(), "index {id}: {status} {body}");
}

/// `_delete_by_query` accepted by a node that owns neither document deletes
/// on every primary and copies each delete onto the in-sync replica.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delete_by_query_from_a_non_owner_deletes_on_every_primary_and_replica() {
    let members = ring(true).await;
    let _leader = wait_leader(&members, &[false, false, false]).await;

    let (status, body) = put_json(
        &members[0].app,
        "/orders",
        json!({
            "settings": { "index": { "number_of_replicas": 1 } },
            "mappings": { "properties": { "title": { "type": "text" } } }
        }),
    )
    .await;
    assert!(status.is_success(), "create: {status} {body}");
    for member in &members {
        wait_status(&members, member, "/orders", StatusCode::OK).await;
    }
    wait_replica_stores(&members).await;

    let mut placed: Vec<(String, usize, usize, u32)> = Vec::new();
    for n in 0..128 {
        let id = format!("d{n}");
        let Some(primary) = members
            .iter()
            .position(|member| member.engine.owns_shard("orders", &id))
        else {
            continue;
        };
        let (shard, _) = members[primary]
            .engine
            .primary_of("orders", &id)
            .ok()
            .flatten()
            .expect("placement");
        let replicas = members[primary].engine.replica_nodes("orders", shard);
        if replicas.len() != 1 {
            continue;
        }
        let Some(replica) = members
            .iter()
            .position(|member| member.handle.node_id() == replicas[0])
        else {
            continue;
        };
        if placed.iter().any(|(_, owner, _, _)| *owner == primary) {
            continue;
        }
        placed.push((id, primary, replica, shard));
        if placed.len() == 2 {
            break;
        }
    }
    assert_eq!(placed.len(), 2, "two primaries: {placed:?}");
    let (id_a, primary_a, replica_a, shard_a) = placed[0].clone();
    let (id_b, primary_b, replica_b, shard_b) = placed[1].clone();
    assert_ne!(primary_a, primary_b);
    assert_ne!(replica_a, replica_b);
    let writer = (0..3)
        .find(|n| *n != primary_a && *n != primary_b)
        .expect("a node that owns neither id");

    index_titled(&members[writer].app, &id_a, "alpha").await;
    index_titled(&members[writer].app, &id_b, "beta").await;
    assert!(
        user_source(&members[writer], &id_a).await.is_none(),
        "the receiver stored {id_a}"
    );

    let (status, body) = post_json(
        &members[writer].app,
        "/orders/_delete_by_query",
        json!({ "query": { "match_all": {} } }),
    )
    .await;
    assert!(
        status.is_success(),
        "delete_by_query from non-owner: {status} {body}"
    );
    assert_eq!(
        body.get("deleted").and_then(|v| v.as_u64()),
        Some(2),
        "{body}"
    );
    assert_eq!(
        body.get("failures")
            .and_then(|v| v.as_array())
            .map(|items| items.len()),
        Some(0),
        "{body}"
    );
    assert!(user_source(&members[primary_a], &id_a).await.is_none());
    assert!(user_source(&members[primary_b], &id_b).await.is_none());
    assert!(replica_source(&members[replica_a], shard_a, &id_a)
        .await
        .is_none());
    assert!(replica_source(&members[replica_b], shard_b, &id_b)
        .await
        .is_none());
    assert!(user_source(&members[writer], &id_a).await.is_none());
    assert!(user_source(&members[writer], &id_b).await.is_none());
    let (status, got) = get(&members[writer].app, &format!("/orders/_doc/{id_a}")).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "GET after delete_by_query: {status} {got}"
    );

    members[primary_a].handle.clear_shard_handler();
    let (status, got) = get(&members[writer].app, &format!("/orders/_doc/{id_a}")).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a primary that is down still does not serve a copy the delete removed: {status} {got}"
    );
    restore_shard_handler(&members[primary_a]);

    index_titled(&members[writer].app, &id_a, "alpha").await;
    index_titled(&members[writer].app, &id_b, "beta").await;
    let (status, body) = post_json(
        &members[writer].app,
        "/orders/_delete_by_query",
        json!({ "query": { "ids": { "values": [id_a] } } }),
    )
    .await;
    assert!(status.is_success(), "ids delete_by_query: {status} {body}");
    assert_eq!(
        body.get("deleted").and_then(|v| v.as_u64()),
        Some(1),
        "{body}"
    );
    assert!(user_source(&members[primary_a], &id_a).await.is_none());
    assert!(replica_source(&members[replica_a], shard_a, &id_a)
        .await
        .is_none());
    assert_eq!(
        user_source(&members[primary_b], &id_b)
            .await
            .expect("primary b")
            .get("title")
            .and_then(|v| v.as_str()),
        Some("beta"),
        "the other shard stays"
    );
    assert_eq!(
        replica_source(&members[replica_b], shard_b, &id_b)
            .await
            .expect("replica b")
            .get("title")
            .and_then(|v| v.as_str()),
        Some("beta")
    );

    index_titled(&members[writer].app, &id_a, "alpha").await;
    let (status, body) = post_json(
        &members[writer].app,
        "/orders/_delete_by_query",
        json!({ "query": { "match": { "title": "alpha" } } }),
    )
    .await;
    assert!(
        status.is_success(),
        "match delete_by_query: {status} {body}"
    );
    assert_eq!(
        body.get("deleted").and_then(|v| v.as_u64()),
        Some(1),
        "a non-ids query still deletes on the owning primary: {body}"
    );
    assert!(user_source(&members[primary_a], &id_a).await.is_none());
    assert!(replica_source(&members[replica_a], shard_a, &id_a)
        .await
        .is_none());
    assert_eq!(
        user_source(&members[primary_b], &id_b)
            .await
            .expect("primary b")
            .get("title")
            .and_then(|v| v.as_str()),
        Some("beta")
    );
    assert_eq!(
        replica_source(&members[replica_b], shard_b, &id_b)
            .await
            .expect("replica b")
            .get("title")
            .and_then(|v| v.as_str()),
        Some("beta")
    );

    index_titled(&members[writer].app, &id_a, "alpha").await;
    let (status, body) = post_json(
        &members[writer].app,
        "/orders/_delete_by_query",
        json!({ "query": { "match_all": {} }, "max_docs": 1 }),
    )
    .await;
    assert!(
        status.is_success(),
        "max_docs delete_by_query: {status} {body}"
    );
    assert_eq!(
        body.get("deleted").and_then(|v| v.as_u64()),
        Some(1),
        "max_docs is one budget for the index, not one per shard: {body}"
    );
    let left_a = user_source(&members[primary_a], &id_a).await.is_some();
    let left_b = user_source(&members[primary_b], &id_b).await.is_some();
    assert_eq!(
        left_a as u8 + left_b as u8,
        1,
        "exactly one primary still has its document"
    );
    assert_eq!(
        replica_source(&members[replica_a], shard_a, &id_a)
            .await
            .is_some(),
        left_a,
        "replica a matches the primary"
    );
    assert_eq!(
        replica_source(&members[replica_b], shard_b, &id_b)
            .await
            .is_some(),
        left_b,
        "replica b matches the primary"
    );

    index_titled(&members[writer].app, &id_a, "async").await;
    index_titled(&members[writer].app, &id_b, "async").await;
    let (status, body) = post_json(
        &members[writer].app,
        "/orders/_delete_by_query?wait_for_completion=false",
        json!({ "query": { "match_all": {} } }),
    )
    .await;
    assert!(
        status.is_success(),
        "async delete_by_query: {status} {body}"
    );
    let task = body
        .get("task")
        .and_then(|v| v.as_str())
        .unwrap_or_else(|| panic!("task id: {body}"))
        .to_string();
    let completed = wait_task_completed(&members[writer], &task).await;
    assert_eq!(
        completed
            .pointer("/response/deleted")
            .and_then(|v| v.as_u64()),
        Some(2),
        "{completed}"
    );
    assert!(user_source(&members[primary_a], &id_a).await.is_none());
    assert!(user_source(&members[primary_b], &id_b).await.is_none());
    assert!(replica_source(&members[replica_a], shard_a, &id_a)
        .await
        .is_none());
    assert!(replica_source(&members[replica_b], shard_b, &id_b)
        .await
        .is_none());

    index_titled(&members[writer].app, &id_a, "stay").await;
    index_titled(&members[writer].app, &id_b, "stay").await;
    members[primary_a].handle.clear_shard_handler();
    let (status, body) = post_json(
        &members[writer].app,
        "/orders/_delete_by_query",
        json!({ "query": { "match_all": {} } }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "a primary that does not answer refuses before writing: {body}"
    );
    assert_eq!(
        user_source(&members[primary_a], &id_a)
            .await
            .expect("primary a")
            .get("title")
            .and_then(|v| v.as_str()),
        Some("stay"),
        "the down primary was not deleted"
    );
    assert_eq!(
        replica_source(&members[replica_a], shard_a, &id_a)
            .await
            .expect("replica a")
            .get("title")
            .and_then(|v| v.as_str()),
        Some("stay")
    );
    assert_eq!(
        user_source(&members[primary_b], &id_b)
            .await
            .expect("primary b")
            .get("title")
            .and_then(|v| v.as_str()),
        Some("stay"),
        "a later primary is not deleted once an earlier one cannot be checked"
    );
    assert_eq!(
        replica_source(&members[replica_b], shard_b, &id_b)
            .await
            .expect("replica b")
            .get("title")
            .and_then(|v| v.as_str()),
        Some("stay")
    );

    for member in &members {
        let _ = member.shutdown.send(true);
    }
}

fn native_app(member: &Member) -> Router {
    xerj_api::router::build_native_router(member.state.clone())
}

fn title_of(doc: &Value) -> Option<&str> {
    doc.get("title").and_then(Value::as_str)
}

/// `POST /v1/indices/{name}/docs`, native `_bulk`, and
/// `DELETE /v1/indices/{name}/docs/{id}` accepted by a node that owns
/// neither id land on the primaries and the in-sync replicas. The
/// receiver's user index does not keep them. A primary that does not
/// answer refuses the write.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn native_doc_writes_from_a_non_owner_hit_the_primary_and_the_replica() {
    let members = ring(true).await;
    let _leader = wait_leader(&members, &[false, false, false]).await;

    let (status, body) = put_json(
        &members[0].app,
        "/orders",
        json!({
            "settings": { "index": { "number_of_replicas": 1 } },
            "mappings": { "properties": { "title": { "type": "text" } } }
        }),
    )
    .await;
    assert!(status.is_success(), "create: {status} {body}");
    for member in &members {
        wait_status(&members, member, "/orders", StatusCode::OK).await;
    }
    wait_replica_stores(&members).await;

    let mut placed: Vec<(String, usize, usize, u32)> = Vec::new();
    for n in 0..128 {
        let id = format!("n{n}");
        let Some(primary) = members
            .iter()
            .position(|member| member.engine.owns_shard("orders", &id))
        else {
            continue;
        };
        let (shard, _) = members[primary]
            .engine
            .primary_of("orders", &id)
            .ok()
            .flatten()
            .expect("placement");
        let replicas = members[primary].engine.replica_nodes("orders", shard);
        if replicas.len() != 1 {
            continue;
        }
        let Some(replica) = members
            .iter()
            .position(|member| member.handle.node_id() == replicas[0])
        else {
            continue;
        };
        if placed.iter().any(|(_, owner, _, _)| *owner == primary) {
            continue;
        }
        placed.push((id, primary, replica, shard));
        if placed.len() == 2 {
            break;
        }
    }
    assert_eq!(placed.len(), 2, "two primaries: {placed:?}");
    let (id_a, primary_a, replica_a, shard_a) = placed[0].clone();
    let (id_b, primary_b, replica_b, shard_b) = placed[1].clone();
    assert_ne!(primary_a, primary_b);
    let writer = (0..3)
        .find(|n| *n != primary_a && *n != primary_b)
        .expect("a node that owns neither id");
    let native = native_app(&members[writer]);

    let (status, body) = post_json(
        &native,
        "/v1/indices/orders/docs",
        json!({ "_id": id_a, "title": "alpha" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "native index: {status} {body}");
    assert_eq!(
        body.pointer("/data/id").and_then(Value::as_str),
        Some(id_a.as_str())
    );
    assert_eq!(
        body.pointer("/data/result").and_then(Value::as_str),
        Some("created")
    );
    assert!(
        body.pointer("/data/seq_no")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            >= 1,
        "native seq_no is the engine sequence, not the ES wire value: {body}"
    );
    assert!(body
        .get("request_id")
        .and_then(Value::as_str)
        .is_some_and(|id| !id.is_empty()));
    assert!(
        user_source(&members[writer], &id_a).await.is_none(),
        "the receiver stored {id_a}"
    );
    assert_eq!(
        title_of(
            &user_source(&members[primary_a], &id_a)
                .await
                .expect("primary a")
        ),
        Some("alpha")
    );
    assert_eq!(
        title_of(
            &replica_source(&members[replica_a], shard_a, &id_a)
                .await
                .expect("replica a")
        ),
        Some("alpha")
    );
    let (status, got) = get(&members[writer].app, &format!("/orders/_doc/{id_a}")).await;
    assert_eq!(status, StatusCode::OK, "ES get of a native write: {got}");
    assert_eq!(
        got.pointer("/_source/title").and_then(Value::as_str),
        Some("alpha")
    );

    let first_seq = body
        .pointer("/data/seq_no")
        .and_then(Value::as_u64)
        .unwrap();
    let (status, body) = post_json(
        &native,
        "/v1/indices/orders/docs",
        json!({ "_id": id_a, "title": "beta" }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "native update: {status} {body}"
    );
    assert_eq!(
        body.pointer("/data/result").and_then(Value::as_str),
        Some("updated")
    );
    assert!(
        body.pointer("/data/seq_no")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            > first_seq,
        "an update advances seq_no: {body}"
    );
    assert_eq!(
        title_of(
            &replica_source(&members[replica_a], shard_a, &id_a)
                .await
                .expect("replica a")
        ),
        Some("beta")
    );

    let (status, body) = post_json(
        &native,
        "/v1/indices/orders/docs",
        json!([
            { "_id": id_a, "title": "array" },
            { "_id": id_b, "title": "array-b" }
        ]),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "native array: {status} {body}");
    assert_eq!(
        body.pointer("/data/indexed").and_then(Value::as_u64),
        Some(2),
        "{body}"
    );
    assert_eq!(
        title_of(
            &user_source(&members[primary_a], &id_a)
                .await
                .expect("primary a")
        ),
        Some("array")
    );
    assert_eq!(
        title_of(
            &user_source(&members[primary_b], &id_b)
                .await
                .expect("primary b")
        ),
        Some("array-b")
    );
    assert_eq!(
        title_of(
            &replica_source(&members[replica_b], shard_b, &id_b)
                .await
                .expect("replica b")
        ),
        Some("array-b")
    );
    assert!(user_source(&members[writer], &id_b).await.is_none());

    let (status, body) = post_json(
        &native,
        "/v1/indices/orders/docs/_bulk",
        json!({ "docs": [{ "_id": id_b, "title": "bulk" }] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "native bulk: {status} {body}");
    assert_eq!(
        body.pointer("/data/indexed").and_then(Value::as_u64),
        Some(1),
        "{body}"
    );
    assert_eq!(
        body.pointer("/data/errors").and_then(Value::as_bool),
        Some(false),
        "{body}"
    );
    assert_eq!(
        title_of(
            &user_source(&members[primary_b], &id_b)
                .await
                .expect("primary b")
        ),
        Some("bulk")
    );
    assert_eq!(
        title_of(
            &replica_source(&members[replica_b], shard_b, &id_b)
                .await
                .expect("replica b")
        ),
        Some("bulk")
    );

    let (status, body) = delete(&native, &format!("/v1/indices/orders/docs/{id_a}")).await;
    assert_eq!(status, StatusCode::OK, "native delete: {status} {body}");
    assert_eq!(
        body.pointer("/data/result").and_then(Value::as_str),
        Some("deleted")
    );
    assert!(user_source(&members[primary_a], &id_a).await.is_none());
    assert!(replica_source(&members[replica_a], shard_a, &id_a)
        .await
        .is_none());
    assert_eq!(
        title_of(
            &user_source(&members[primary_b], &id_b)
                .await
                .expect("primary b")
        ),
        Some("bulk")
    );
    let (status, got) = get(&members[writer].app, &format!("/orders/_doc/{id_a}")).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "ES get after native delete: {got}"
    );

    let (status, body) = delete(&native, &format!("/v1/indices/orders/docs/{id_a}")).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "a second delete of a missing document stays the native 200: {status} {body}"
    );

    members[primary_b].handle.clear_shard_handler();
    let (status, body) = post_json(
        &native,
        "/v1/indices/orders/docs",
        json!({ "_id": id_b, "title": "down" }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "a primary that does not answer is a native error: {status} {body}"
    );
    assert!(
        body.get("data").is_none(),
        "the error is not the success envelope: {body}"
    );
    assert!(
        body.get("error").and_then(Value::as_str).is_some(),
        "{body}"
    );
    assert!(user_source(&members[writer], &id_b).await.is_none());
    assert_eq!(
        title_of(
            &user_source(&members[primary_b], &id_b)
                .await
                .expect("primary b")
        ),
        Some("bulk"),
        "the down primary was not written"
    );
    assert_eq!(
        title_of(
            &replica_source(&members[replica_b], shard_b, &id_b)
                .await
                .expect("replica b")
        ),
        Some("bulk")
    );
    restore_shard_handler(&members[primary_b]);

    for member in &members {
        let _ = member.shutdown.send(true);
    }
}

/// Native document writes with no cluster handle stay on the node that
/// accepted them and do not open a replica store.
#[tokio::test]
async fn cluster_disabled_native_doc_stays_on_the_node_that_received_it() {
    async fn lone() -> (Router, Router, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = xerj_common::config::Config::default();
        config.server.data_dir = dir.path().to_string_lossy().into_owned();
        let metrics = xerj_common::metrics::Metrics::new().expect("metrics");
        let engine = xerj_engine::Engine::new(config.clone()).expect("engine");
        assert!(!engine.has_cluster());
        let state = xerj_api::state::AppState::new(config, engine, metrics);
        let native = xerj_api::router::build_native_router(state.clone());
        let es = xerj_api::router::build_es_compat_router(state);
        (es, native, dir)
    }

    let (es_a, native_a, _dir_a) = lone().await;
    let (es_b, _native_b, _dir_b) = lone().await;
    let (status, body) = put_json(&es_a, "/local", json!({})).await;
    assert!(status.is_success(), "{status} {body}");

    let (status, body) = post_json(
        &native_a,
        "/v1/indices/local/docs",
        json!({ "_id": "1", "title": "here" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{status} {body}");
    assert_eq!(body.pointer("/data/id").and_then(Value::as_str), Some("1"));
    assert_eq!(
        body.pointer("/data/result").and_then(Value::as_str),
        Some("created")
    );
    let (status, got) = get(&es_a, "/local/_doc/1").await;
    assert_eq!(status, StatusCode::OK, "{got}");
    assert_eq!(
        got.pointer("/_source/title").and_then(Value::as_str),
        Some("here")
    );
    let (status, _) = get(&es_b, "/local/_doc/1").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = get(&es_a, "/.xerj_replica_local_0/_doc/1").await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "single-node native ingest does not open a replica store"
    );

    let (status, body) = delete(&native_a, "/v1/indices/local/docs/1").await;
    assert_eq!(status, StatusCode::OK, "{status} {body}");
    assert_eq!(
        body.pointer("/data/result").and_then(Value::as_str),
        Some("deleted")
    );
    let (status, _) = get(&es_a, "/local/_doc/1").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// With one replica, a write the replica does not confirm is refused, but the
/// primary has already applied it. The replica must leave the in-sync set
/// before the 503 returns, or it is never backfilled and a failover serves
/// a copy that is missing those documents.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_that_misses_a_refused_write_leaves_the_in_sync_set_and_is_backfilled() {
    const DOCS: usize = 200;
    let members = ring(true).await;
    let _leader = wait_leader(&members, &[false, false, false]).await;

    let (status, body) = put_json(
        &members[0].app,
        "/orders",
        json!({ "settings": { "index": { "number_of_replicas": 1 } } }),
    )
    .await;
    assert!(status.is_success(), "create: {status} {body}");
    for member in &members {
        wait_status(&members, member, "/orders", StatusCode::OK).await;
    }
    wait_replica_stores(&members).await;

    let mut target = None;
    for n in 0..64 {
        let id = format!("s{n}");
        let Some(primary) = members
            .iter()
            .position(|member| member.engine.owns_shard("orders", &id))
        else {
            continue;
        };
        let (shard, _) = members[primary]
            .engine
            .primary_of("orders", &id)
            .ok()
            .flatten()
            .expect("placement");
        let replicas = members[primary]
            .engine
            .placed_replica_nodes("orders", shard);
        if replicas.len() != 1 {
            continue;
        }
        target = Some((primary, position_of(&members, &replicas[0]), shard));
        break;
    }
    let (primary, replica, shard) = target.expect("a shard with one replica");
    let other = (0..3)
        .find(|n| *n != primary && *n != replica)
        .expect("a third member");
    let replica_id = members[replica].handle.node_id().to_string();

    let mut ids = Vec::new();
    let mut n = 0;
    while ids.len() < DOCS {
        let id = format!("doc{n}");
        n += 1;
        if members[primary]
            .engine
            .primary_of("orders", &id)
            .ok()
            .flatten()
            .is_some_and(|(doc_shard, _)| doc_shard == shard)
        {
            ids.push(id);
        }
    }

    members[replica].handle.clear_shard_handler();
    for id in &ids {
        let (status, body) = put_json(
            &members[primary].app,
            &format!("/orders/_doc/{id}"),
            json!({ "title": id }),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::SERVICE_UNAVAILABLE,
            "primary alone is not a quorum of two copies: {status} {body}"
        );
        assert_eq!(
            body.pointer("/error/type").and_then(|v| v.as_str()),
            Some("replica_not_acknowledged"),
            "{body}"
        );
    }
    assert_eq!(
        primary_shard_sources(&members[primary], shard).await.len(),
        DOCS,
        "the primary applied every refused write"
    );

    for at in [primary, replica, other] {
        let in_sync = members[at].engine.replica_nodes("orders", shard);
        assert!(
            !in_sync.iter().any(|id| id == &replica_id),
            "member {at} still lists {replica_id} in sync for shard {shard} after it missed {DOCS} writes: {in_sync:?}"
        );
    }
    assert!(
        replica_sources(&members[replica], shard).await.len() < DOCS,
        "the replica that refused copies does not have them"
    );

    restore_handler(&members[replica]);
    wait_refilled(&members[primary], &members[replica], shard, &replica_id).await;
    assert_eq!(
        replica_sources(&members[replica], shard).await.len(),
        DOCS,
        "backfill copied every document the primary kept"
    );
    wait_in_sync(&members, shard, std::slice::from_ref(&replica_id)).await;

    members[primary].handle.clear_shard_handler();
    let (status, body) = post_json(
        &members[other].app,
        "/orders/_search",
        json!({ "query": { "match_all": {} }, "size": 0 }),
    )
    .await;
    assert!(
        status.is_success(),
        "search after the primary stops: {status} {body}"
    );
    assert_eq!(
        body.pointer("/hits/total/value").and_then(|v| v.as_u64()),
        Some(DOCS as u64),
        "failover search total: {body}"
    );
    for id in &ids {
        let (status, body) = get(&members[other].app, &format!("/orders/_doc/{id}")).await;
        assert!(
            status.is_success(),
            "GET {id} after the primary stops: {status} {body}"
        );
    }

    for member in &members {
        let _ = member.shutdown.send(true);
    }
}

// ── Primary promotion (#3760) ──────────────────────────────────────────────

/// Where one shard of `orders` lives in a three-member ring at
/// `number_of_replicas: 1`.
struct StoppedPrimary {
    /// Index in the ring of the member that is primary of `shard`. In
    /// [`ring_with_a_stopped_primary`] its raft runner and shard handler stop.
    primary: usize,
    /// The one in-sync replica of the shard.
    replica: usize,
    /// The third member: neither the primary nor the replica of the shard.
    other: usize,
    shard: u32,
    /// Every one of the 100 written documents that lives on `shard`.
    on_shard: Vec<String>,
}

impl StoppedPrimary {
    fn live(&self) -> [usize; 2] {
        [self.replica, self.other]
    }
}

const DOCS_BEFORE_STOP: usize = 100;

fn original_title(n: usize) -> String {
    format!("title {n}")
}

/// A running ring with `orders` created at `number_of_replicas: 1` and 100
/// documents written and replicated. The shard is the one the first member is
/// primary of. Nothing is stopped.
async fn ring_with_replicated_orders(failover_ms: u64) -> (Vec<Member>, StoppedPrimary) {
    let members = ring_with_failover(true, failover_ms).await;
    let dead = [false, false, false];
    let _leader = wait_leader(&members, &dead).await;

    let (status, body) = put_json(
        &members[0].app,
        "/orders",
        json!({ "settings": { "index": { "number_of_replicas": 1 } } }),
    )
    .await;
    assert!(status.is_success(), "create: {status} {body}");
    for member in &members {
        wait_status(&members, member, "/orders", StatusCode::OK).await;
    }
    wait_replica_stores(&members).await;

    for n in 0..DOCS_BEFORE_STOP {
        let writer = n % members.len();
        let (status, body) = put_json(
            &members[writer].app,
            &format!("/orders/_doc/d{n}"),
            json!({ "title": original_title(n) }),
        )
        .await;
        assert!(status.is_success(), "write d{n}: {status} {body}");
    }

    let primary = 0;
    let primary_id = members[primary].handle.node_id().to_string();
    let shards = members[primary]
        .engine
        .shards_owned_by("orders", &primary_id);
    assert_eq!(shards.len(), 1, "one primary per member: {shards:?}");
    let shard = shards[0];
    let replicas = members[primary].engine.replica_nodes("orders", shard);
    assert_eq!(replicas.len(), 1, "one replica for shard {shard}");
    let replica = position_of(&members, &replicas[0]);
    let other = (0..members.len())
        .find(|n| *n != primary && *n != replica)
        .expect("a third member");
    let on_shard: Vec<String> = (0..DOCS_BEFORE_STOP)
        .map(|n| format!("d{n}"))
        .filter(|id| {
            members[other]
                .engine
                .primary_of("orders", id)
                .ok()
                .flatten()
                .is_some_and(|(doc_shard, _)| doc_shard == shard)
        })
        .collect();
    assert!(!on_shard.is_empty(), "no document landed on shard {shard}");
    let store = xerj_cluster::replica_index_name("orders", shard).expect("store name");
    assert!(
        members[replica].engine.get_index(&store).is_ok(),
        "the replica holds its copy"
    );
    (
        members,
        StoppedPrimary {
            primary,
            replica,
            other,
            shard,
            on_shard,
        },
    )
}

/// [`ring_with_replicated_orders`], then the first member's raft runner and
/// shard handler stop.
async fn ring_with_a_stopped_primary(failover_ms: u64) -> (Vec<Member>, StoppedPrimary) {
    let (mut members, stopped) = ring_with_replicated_orders(failover_ms).await;
    members[stopped.primary].handle.clear_shard_handler();
    let _ = members[stopped.primary].shutdown.send(true);
    join_runner(&mut members[stopped.primary]).await;
    let mut dead = [false, false, false];
    dead[stopped.primary] = true;
    let _leader = wait_leader(&members, &dead).await;
    (members, stopped)
}

/// Wait until every live member routes `shard` of `orders` to `want`.
///
/// A member's routing changes only when its raft runner applies an entry, so
/// the check re-runs each time any live member applies a new one, as in
/// [`wait_in_sync`]. The promoted member changes its routing last, after its
/// replica copy is in the user index, so this also means the documents are
/// there. [`RAFT_HANG_GUARD`] is a hang guard. A caller that expects no
/// promotion wraps this in its own timeout.
async fn wait_promoted(members: &[Member], live: &[usize], shard: u32, want: &str) {
    let primaries = || -> Vec<Option<String>> {
        live.iter()
            .map(|i| members[*i].engine.shard_primary("orders", shard))
            .collect()
    };
    let promoted = tokio::time::timeout(RAFT_HANG_GUARD, async {
        loop {
            let seen: Vec<u64> = live
                .iter()
                .map(|i| members[*i].handle.applied_index())
                .collect();
            if primaries().iter().all(|got| got.as_deref() == Some(want)) {
                return;
            }
            let mut next = tokio::task::JoinSet::new();
            for (i, applied) in live.iter().zip(seen) {
                let handle = members[*i].handle.clone();
                next.spawn(async move { handle.wait_applied(applied + 1).await });
            }
            let first = next.join_next().await.expect("one live member");
            if let Ok(Err(error)) = first {
                panic!(
                    "a live member stopped while shard {shard} was served by {:?} (wanted {want}): {error}",
                    primaries()
                );
            }
            next.abort_all();
        }
    })
    .await;
    if promoted.is_err() {
        panic!("shard {shard} stayed on {:?}, wanted {want}", primaries());
    }
}

/// `count` ids that route to `shard`, found through `member`'s routing table.
fn fresh_ids_on_shard(member: &Member, shard: u32, count: usize) -> Vec<String> {
    let ids: Vec<String> = (0..4_096)
        .map(|n| format!("fresh{n}"))
        .filter(|id| {
            member
                .engine
                .primary_of("orders", id)
                .ok()
                .flatten()
                .is_some_and(|(doc_shard, _)| doc_shard == shard)
        })
        .take(count)
        .collect();
    assert_eq!(ids.len(), count, "ids routing to shard {shard}");
    ids
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_in_sync_replica_is_promoted_when_its_primary_node_stops() {
    let (members, stopped) = ring_with_a_stopped_primary(1_000).await;
    let live = stopped.live();
    let promoted_id = members[stopped.replica].handle.node_id().to_string();
    let store = xerj_cluster::replica_index_name("orders", stopped.shard).expect("store name");

    wait_promoted(&members, &live, stopped.shard, &promoted_id).await;
    for i in live {
        wait_applied(&members, &members[i]).await;
        assert!(
            members[i]
                .engine
                .replica_nodes("orders", stopped.shard)
                .is_empty(),
            "the new primary left the in-sync list on {}",
            members[i].handle.node_id()
        );
        assert!(
            members[i]
                .engine
                .placed_replica_nodes("orders", stopped.shard)
                .is_empty(),
            "the new primary left the replica list on {}",
            members[i].handle.node_id()
        );
    }
    assert!(
        members[stopped.replica].engine.get_index(&store).is_err(),
        "the promoted member dropped its replica store"
    );
    for id in &stopped.on_shard {
        assert!(
            user_source(&members[stopped.replica], id).await.is_some(),
            "{id} was copied into the promoted member's user index"
        );
    }

    // Writes and updates to the shard succeed, from the new primary and
    // through a member that only forwards.
    let fresh = fresh_ids_on_shard(&members[stopped.other], stopped.shard, 4);
    for (n, id) in fresh.iter().enumerate() {
        let writer = live[n % 2];
        let (status, body) = put_json(
            &members[writer].app,
            &format!("/orders/_doc/{id}"),
            json!({ "title": format!("after {n}") }),
        )
        .await;
        assert!(
            status.is_success(),
            "write {id} on shard {} through {}: {status} {body}",
            stopped.shard,
            members[writer].handle.node_id()
        );
    }
    let updated = &stopped.on_shard[0];
    let updated_n: usize = updated[1..].parse().expect("document number");
    for writer in live {
        let (status, body) = post_json(
            &members[writer].app,
            &format!("/orders/_update/{updated}"),
            json!({ "doc": { "extra": members[writer].handle.node_id() } }),
        )
        .await;
        assert!(
            status.is_success(),
            "update {updated} through {}: {status} {body}",
            members[writer].handle.node_id()
        );
    }

    // Every document is readable from every live member and was not lost.
    for i in live {
        for n in 0..DOCS_BEFORE_STOP {
            let id = format!("d{n}");
            let (status, body) = get(&members[i].app, &format!("/orders/_doc/{id}")).await;
            assert!(
                status.is_success(),
                "GET {id} on {} after the promotion: {status} {body}",
                members[i].handle.node_id()
            );
            assert_eq!(
                body.pointer("/_source/title").and_then(Value::as_str),
                Some(original_title(n).as_str()),
                "{id} on {}: {body}",
                members[i].handle.node_id()
            );
        }
        let (status, body) = get(&members[i].app, &format!("/orders/_doc/{updated}")).await;
        assert!(status.is_success(), "GET {updated}: {status} {body}");
        assert_eq!(
            body.pointer("/_source/title").and_then(Value::as_str),
            Some(original_title(updated_n).as_str()),
            "an update keeps the copied document's fields: {body}"
        );
        assert!(
            body.pointer("/_source/extra").is_some(),
            "{updated} on {} has the update: {body}",
            members[i].handle.node_id()
        );
        for (k, id) in fresh.iter().enumerate() {
            let (status, body) = get(&members[i].app, &format!("/orders/_doc/{id}")).await;
            assert!(status.is_success(), "GET {id}: {status} {body}");
            assert_eq!(
                body.pointer("/_source/title").and_then(Value::as_str),
                Some(format!("after {k}").as_str()),
                "{body}"
            );
        }
    }

    // A search counts each document once: the promoted member's user index
    // holds its own shard and the promoted one, and nothing is read twice.
    let want = DOCS_BEFORE_STOP + fresh.len();
    for i in live {
        wait_applied(&members, &members[i]).await;
        let (status, body) = post_json(
            &members[i].app,
            "/orders/_search",
            json!({ "query": { "match_all": {} }, "size": 500 }),
        )
        .await;
        assert!(status.is_success(), "search on member {i}: {status} {body}");
        assert_eq!(
            body.pointer("/hits/total/value").and_then(Value::as_u64),
            Some(want as u64),
            "total on member {i}: {body}"
        );
        let hit_ids: Vec<&str> = body
            .pointer("/hits/hits")
            .and_then(Value::as_array)
            .expect("hits")
            .iter()
            .filter_map(|hit| hit.get("_id").and_then(Value::as_str))
            .collect();
        let unique: std::collections::BTreeSet<&str> = hit_ids.iter().copied().collect();
        assert_eq!(hit_ids.len(), want, "hits on member {i}: {hit_ids:?}");
        assert_eq!(
            unique.len(),
            want,
            "a document came back twice on member {i}"
        );
    }

    // The old primary's view of the shard cannot count the new primary toward
    // a quorum: a replica copy is refused, and nothing is stored.
    let stale = "stale-copy";
    let copy = xerj_cluster::ShardOp::IndexDoc {
        index: "orders".to_string(),
        id: stale.to_string(),
        source_json: json!({ "title": "stale" }).to_string(),
        op: "index".to_string(),
        if_seq_no: None,
        if_primary_term: None,
        version: None,
        version_type: None,
        replica: true,
        shard: stopped.shard,
    };
    let result = members[stopped.other]
        .handle
        .shard_call(&promoted_id, copy)
        .await
        .expect("the promoted member answers");
    assert_eq!(result.status, 409, "{}", result.body);
    assert!(
        result.body.contains("shard_primary_moved"),
        "{}",
        result.body
    );
    let delete = xerj_cluster::ShardOp::DeleteDoc {
        index: "orders".to_string(),
        id: stopped.on_shard[0].clone(),
        if_seq_no: None,
        if_primary_term: None,
        replica: true,
        shard: stopped.shard,
    };
    let result = members[stopped.other]
        .handle
        .shard_call(&promoted_id, delete)
        .await
        .expect("the promoted member answers");
    assert_eq!(result.status, 409, "{}", result.body);
    assert!(
        result.body.contains("shard_primary_moved"),
        "{}",
        result.body
    );
    assert!(user_source(&members[stopped.replica], stale)
        .await
        .is_none());
    assert!(
        user_source(&members[stopped.replica], &stopped.on_shard[0])
            .await
            .is_some(),
        "a refused delete copy removes nothing"
    );
    let (status, _) = get(
        &members[stopped.other].app,
        &format!("/orders/_doc/{stale}"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    for member in &members {
        let _ = member.shutdown.send(true);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_failover_the_shard_is_not_promoted_and_writes_still_fail() {
    let (members, stopped) = ring_with_a_stopped_primary(0).await;
    let live = stopped.live();
    let primary_id = members[stopped.primary].handle.node_id().to_string();
    let replica_id = members[stopped.replica].handle.node_id().to_string();

    // Three times the window the other test is promoted within.
    let promoted = tokio::time::timeout(
        Duration::from_secs(3),
        wait_promoted(&members, &live, stopped.shard, &replica_id),
    )
    .await;
    assert!(promoted.is_err(), "nothing proposes a promotion by default");
    for i in live {
        assert_eq!(
            members[i]
                .engine
                .shard_primary("orders", stopped.shard)
                .as_deref(),
            Some(primary_id.as_str()),
            "{} still routes the shard to the stopped primary",
            members[i].handle.node_id()
        );
        assert_eq!(
            members[i].engine.replica_nodes("orders", stopped.shard),
            vec![replica_id.clone()]
        );
    }
    let store = xerj_cluster::replica_index_name("orders", stopped.shard).expect("store name");
    assert!(
        members[stopped.replica].engine.get_index(&store).is_ok(),
        "the replica keeps its store"
    );

    let fresh = fresh_ids_on_shard(&members[stopped.other], stopped.shard, 1);
    let (status, body) = put_json(
        &members[stopped.other].app,
        &format!("/orders/_doc/{}", fresh[0]),
        json!({ "title": "no primary" }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "a write still needs the primary: {status} {body}"
    );

    for member in &members {
        let _ = member.shutdown.send(true);
    }
}

/// Run one forwarded shard operation on `to` from `from` and return the result.
async fn shard_call(
    members: &[Member],
    from: usize,
    to: usize,
    op: xerj_cluster::ShardOp,
) -> xerj_cluster::ShardResult {
    let to_id = members[to].handle.node_id().to_string();
    members[from]
        .handle
        .shard_call(&to_id, op)
        .await
        .unwrap_or_else(|err| panic!("shard call to {to_id}: {err}"))
}

/// While a replica node copies its store into the index it is about to own,
/// the index is half full and members that already applied the move forward
/// the shard's primary operations to it. It refuses those with the retryable
/// `shard_not_ready`, reads the shard from the frozen replica copy, refuses
/// replica copies, and leaves its other shard alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_filling_its_index_from_a_replica_store_fences_the_shard() {
    use xerj_cluster::ShardOp;

    let (members, placed) = ring_with_replicated_orders(0).await;
    let (replica, other, shard) = (placed.replica, placed.other, placed.shard);
    let id = placed.on_shard[0].clone();
    let own_shard = members[replica]
        .engine
        .shards_owned_by("orders", members[replica].handle.node_id());
    assert_eq!(own_shard.len(), 1, "the replica is primary of one shard");
    let own_id = (0..4_096)
        .map(|n| format!("own{n}"))
        .find(|id| {
            members[replica]
                .engine
                .primary_of("orders", id)
                .ok()
                .flatten()
                .is_some_and(|(doc_shard, _)| doc_shard == own_shard[0])
        })
        .expect("an id on the replica's own shard");

    let is_retryable = |result: &xerj_cluster::ShardResult| {
        result.status == 503 && result.body.contains("shard_not_ready")
    };
    let fence = members[replica].engine.begin_promotion("orders", shard);

    let index_doc = |id: &str, replica_copy: bool| ShardOp::IndexDoc {
        index: "orders".to_string(),
        id: id.to_string(),
        source_json: json!({ "title": "during" }).to_string(),
        op: "index".to_string(),
        if_seq_no: None,
        if_primary_term: None,
        version: None,
        version_type: None,
        replica: replica_copy,
        shard,
    };
    let result = shard_call(&members, other, replica, index_doc(&id, false)).await;
    assert!(is_retryable(&result), "index: {result:?}");
    let result = shard_call(
        &members,
        other,
        replica,
        ShardOp::DeleteDoc {
            index: "orders".to_string(),
            id: id.clone(),
            if_seq_no: None,
            if_primary_term: None,
            replica: false,
            shard: 0,
        },
    )
    .await;
    assert!(is_retryable(&result), "delete: {result:?}");
    let result = shard_call(
        &members,
        other,
        replica,
        ShardOp::UpdateDoc {
            index: "orders".to_string(),
            id: id.clone(),
            body_json: json!({ "doc": { "title": "during" } }).to_string(),
            params_json: "{}".to_string(),
        },
    )
    .await;
    assert!(is_retryable(&result), "update: {result:?}");
    let result = shard_call(
        &members,
        other,
        replica,
        ShardOp::Bulk {
            body: format!("{{\"index\":{{\"_index\":\"orders\",\"_id\":\"{id}\"}}}}\n{{\"title\":\"during\"}}\n"),
            default_index: None,
            require_alias: None,
            default_pipeline: None,
            default_source_req_json: None,
        },
    )
    .await;
    assert!(is_retryable(&result), "bulk: {result:?}");
    let result = shard_call(
        &members,
        other,
        replica,
        ShardOp::UpdateByQuery {
            index: "orders".to_string(),
            query_json: json!({ "match_all": {} }).to_string(),
            script_source: None,
            script_params_json: None,
            pipeline: None,
            max_docs: None,
            scroll_size: 100,
            check_only: false,
        },
    )
    .await;
    assert!(is_retryable(&result), "update_by_query: {result:?}");
    let result = shard_call(
        &members,
        other,
        replica,
        ShardOp::DeleteByQuery {
            index: "orders".to_string(),
            query_json: json!({ "match_all": {} }).to_string(),
            max_docs: None,
            scroll_size: 100,
            check_only: false,
        },
    )
    .await;
    assert!(is_retryable(&result), "delete_by_query: {result:?}");
    let result = shard_call(
        &members,
        other,
        replica,
        ShardOp::Search {
            index: "orders".to_string(),
            body_json: json!({ "query": { "match_all": {} } }).to_string(),
            params_json: "{}".to_string(),
        },
    )
    .await;
    assert!(is_retryable(&result), "search: {result:?}");

    // A read of the shard is answered from the frozen replica copy, which has
    // the document; the user index on this member does not.
    let get = ShardOp::GetDoc {
        index: "orders".to_string(),
        id: id.clone(),
        source: None,
        source_includes: None,
        source_excludes: None,
        replica: false,
        shard: 0,
    };
    let result = shard_call(&members, other, replica, get).await;
    assert_eq!(result.status, 200, "get: {result:?}");
    assert!(result.body.contains("title"), "get: {result:?}");
    assert!(
        user_source(&members[replica], &id).await.is_none(),
        "the user index on the replica does not hold {id} yet"
    );

    // A replica copy is refused, and the shard this member already owns is
    // not fenced.
    let result = shard_call(&members, other, replica, index_doc(&id, true)).await;
    assert_eq!(result.status, 409, "{result:?}");
    assert!(result.body.contains("shard_primary_moved"), "{result:?}");
    let result = shard_call(&members, other, replica, index_doc(&own_id, false)).await;
    assert!(
        (200..300).contains(&result.status),
        "a write to the member's own shard: {result:?}"
    );

    // Dropping the fence lifts every refusal.
    drop(fence);
    let result = shard_call(&members, other, replica, index_doc(&id, true)).await;
    assert!(
        (200..300).contains(&result.status),
        "a replica copy after the fence: {result:?}"
    );
    let result = shard_call(
        &members,
        other,
        replica,
        ShardOp::Search {
            index: "orders".to_string(),
            body_json: json!({ "query": { "match_all": {} } }).to_string(),
            params_json: "{}".to_string(),
        },
    )
    .await;
    assert_eq!(result.status, 200, "search after the fence: {result:?}");

    for member in &members {
        let _ = member.shutdown.send(true);
    }
}

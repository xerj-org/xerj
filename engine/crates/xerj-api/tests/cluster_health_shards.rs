//! `/_cluster/health` on a ring is shard-aware.
//!
//! Before this, cluster mode reused the single-node accounting: every
//! configured replica was "unassigned", so a healthy 3-node ring with
//! `number_of_replicas: 1` answered yellow, and a stopped primary was never
//! red. Health now reads each planned shard's primary, placed replicas and
//! in-sync set, and probes every member (`ShardOp::Ping`):
//!
//! - all copies live and in sync: green;
//! - a replica's node stopped, or the replica fell out of the in-sync set
//!   after missing a write: yellow;
//! - a primary's node stopped: red.
//!
//! `wait_for_status` re-evaluates until its `timeout` in cluster mode, so a
//! caller waiting for green after a member returns gets green once the
//! backfill republishes the replica, and a red ring answers 408 only after
//! the timeout has run.

use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use tokio::sync::watch;
use tower::ServiceExt;
use xerj_api::cluster_shard::ApiShardHandler;
use xerj_cluster::node::in_memory::{InMemoryBus, InMemoryTransport};
use xerj_cluster::raft::ClusterCommand;
use xerj_cluster::runner::ClusterRunner;
use xerj_cluster::{ClusterHandle, ClusterNode};
use xerj_engine::EngineMetadataApplier;

struct Member {
    app: Router,
    native: Router,
    state: xerj_api::state::AppState,
    engine: std::sync::Arc<xerj_engine::Engine>,
    shutdown: watch::Sender<bool>,
    handle: ClusterHandle,
    _runner: tokio::task::JoinHandle<()>,
    _dir: tempfile::TempDir,
}

impl Member {
    /// Stand-in for the member stopping: shard calls to it now fail.
    fn stop_serving(&self) {
        self.handle.clear_shard_handler();
    }

    /// The member serves shard calls again.
    fn resume_serving(&self) {
        self.handle
            .set_shard_handler(std::sync::Arc::new(ApiShardHandler::new(
                self.state.clone(),
            )));
    }
}

const IDS: [&str; 3] = ["n1", "n2", "n3"];

/// Hang guard for raft and replica-store waits, not a timing budget.
const HANG_GUARD: Duration = Duration::from_secs(120);

async fn ring() -> Vec<Member> {
    let bus = InMemoryBus::new();
    let mut members = Vec::new();
    for id in IDS {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = xerj_common::config::Config::default();
        config.server.data_dir = dir.path().to_string_lossy().into_owned();
        let metrics = xerj_common::metrics::Metrics::new().expect("metrics");
        let engine = xerj_engine::Engine::new(config.clone()).expect("engine");
        let state = xerj_api::state::AppState::new(config, engine, metrics);
        let peers: Vec<String> = IDS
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
        let native = xerj_api::router::build_native_router(state.clone());
        members.push(Member {
            app,
            native,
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

async fn get(app: &Router, path: &str) -> (StatusCode, Value) {
    send(
        app,
        Request::get(path).body(Body::empty()).expect("request"),
    )
    .await
}

async fn put_json(app: &Router, path: &str, body: Value) -> (StatusCode, Value) {
    let req = Request::put(path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .expect("request");
    send(app, req).await
}

async fn wait_leader(members: &[Member]) -> usize {
    let deadline = Instant::now() + HANG_GUARD;
    loop {
        let leaders: Vec<usize> = members
            .iter()
            .enumerate()
            .filter(|(_, member)| member.handle.is_leader())
            .map(|(i, _)| i)
            .collect();
        if leaders.len() == 1 {
            return leaders[0];
        }
        assert!(Instant::now() < deadline, "no single raft leader");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Every member has applied the create of `index` and opened each replica
/// store the plan places on it. Health is meaningless before that.
async fn wait_planned(members: &[Member], index: &str) {
    let deadline = Instant::now() + HANG_GUARD;
    loop {
        let ready = members.iter().all(|m| {
            let Some(copies) = m.engine.cluster_shard_copies(index) else {
                return false;
            };
            copies.iter().all(|c| {
                c.placed_replicas.iter().all(|r| {
                    let Some(holder) = members.iter().find(|h| h.handle.node_id() == r) else {
                        return false;
                    };
                    let store = xerj_cluster::replica_index_name(index, c.shard).expect("name");
                    holder.engine.get_index(&store).is_ok()
                })
            })
        });
        if ready {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{index} never planned everywhere"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn u(body: &Value, key: &str) -> u64 {
    body.get(key)
        .and_then(Value::as_u64)
        .unwrap_or_else(|| panic!("{key} missing in {body}"))
}

fn create_with_replicas(name: &str, plan: &[(u32, &str, &[&str])]) -> ClusterCommand {
    let plan: Vec<Value> = plan
        .iter()
        .map(|(shard, node, replicas)| {
            json!({ "shard": shard, "node_id": node, "replicas": replicas })
        })
        .collect();
    let envelope = json!({
        "v": 1,
        "kind": "index_create",
        "schema": xerj_common::types::Schema::empty(),
        "settings": {},
        "mappings": null,
        "index_settings": null,
        "aliases": null,
        "shard_plan": plan,
    });
    ClusterCommand::CreateIndex {
        name: name.to_string(),
        schema_json: envelope.to_string(),
    }
}

/// A healthy ring with one replica per shard is green, on every member.
/// On main this answered yellow: the single-node rule "every configured
/// replica is unassigned" was applied to a ring that had placed them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_healthy_replicated_ring_is_green_on_every_member() {
    let members = ring().await;
    wait_leader(&members).await;
    let (status, body) = put_json(
        &members[0].app,
        "/orders",
        json!({ "settings": { "index": { "number_of_replicas": 1 } } }),
    )
    .await;
    assert!(status.is_success(), "create: {status} {body}");
    wait_planned(&members, "orders").await;

    for member in &members {
        let (status, body) = get(&member.app, "/_cluster/health").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["status"],
            "green",
            "{}: {body}",
            member.handle.node_id()
        );
        assert_eq!(u(&body, "number_of_nodes"), 3, "{body}");
        assert_eq!(
            u(&body, "active_primary_shards"),
            3,
            "one primary per member: {body}"
        );
        assert_eq!(
            u(&body, "active_shards"),
            6,
            "primaries + one replica each: {body}"
        );
        assert_eq!(u(&body, "unassigned_shards"), 0, "{body}");
        assert!(body.get("xerj_unreachable_nodes").is_none(), "{body}");

        let (status, body) = get(&member.app, "/_cluster/health/orders?level=shards").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let idx = &body["indices"]["orders"];
        assert_eq!(idx["status"], "green", "{body}");
        assert_eq!(u(idx, "number_of_shards"), 3, "{body}");
        assert_eq!(u(idx, "number_of_replicas"), 1, "{body}");
        for shard in ["0", "1", "2"] {
            assert_eq!(idx["shards"][shard]["primary_active"], true, "{body}");
            assert_eq!(u(&idx["shards"][shard], "active_shards"), 2, "{body}");
        }

        let (status, body) = get(&member.native, "/v1/cluster/health").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let data = body.get("data").unwrap_or(&body);
        assert_eq!(data["status"], "green", "native: {body}");
        assert_eq!(u(data, "active_shards"), 6, "native: {body}");
        assert_eq!(u(data, "number_of_nodes"), 3, "native: {body}");
    }

    // A wait for green on a green ring answers at once, not after the timeout.
    let started = Instant::now();
    let (status, body) = get(
        &members[1].app,
        "/_cluster/health?wait_for_status=green&timeout=20s",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["timed_out"], false, "{body}");
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );

    for member in &members {
        let _ = member.shutdown.send(true);
    }
}

/// A stopped replica node turns the ring yellow; a write it misses takes it
/// out of the in-sync set; when it returns, `wait_for_status=green` waits
/// for the backfill to republish it. A stopped primary node turns it red,
/// and a wait for yellow then times out with 408 only after its timeout.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stopped_replica_is_yellow_and_a_stopped_primary_is_red() {
    let members = ring().await;
    let leader = wait_leader(&members).await;
    // n3 holds only replicas, so stopping it cannot lose a primary.
    // Two replicas per shard: a write acknowledges with one of them
    // (replica_quorum_acks(2) == 1), so a write survives n3 being down.
    members[leader]
        .handle
        .propose(create_with_replicas(
            "orders",
            &[(0, "n1", &["n2", "n3"]), (1, "n2", &["n1", "n3"])],
        ))
        .await
        .expect("create");
    wait_planned(&members, "orders").await;

    let (status, body) = get(&members[0].app, "/_cluster/health").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "green", "{body}");
    assert_eq!(u(&body, "active_primary_shards"), 2, "{body}");
    assert_eq!(u(&body, "active_shards"), 6, "{body}");

    // ── n3 (replicas only) stops: yellow, its two copies unassigned.
    members[2].stop_serving();
    for observer in &members[..2] {
        let (status, body) = get(&observer.app, "/_cluster/health").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "yellow", "{body}");
        assert_eq!(u(&body, "active_primary_shards"), 2, "{body}");
        assert_eq!(u(&body, "active_shards"), 4, "{body}");
        assert_eq!(u(&body, "unassigned_shards"), 2, "{body}");
        assert_eq!(u(&body, "unassigned_primary_shards"), 0, "{body}");
        assert_eq!(u(&body, "number_of_nodes"), 2, "{body}");
        assert_eq!(body["xerj_unreachable_nodes"], json!(["n3"]), "{body}");
    }

    // A write to shard 0 while n3 is down acknowledges with n2 and takes n3
    // out of shard 0's in-sync set on every member.
    let id = (0..256)
        .map(|n| format!("d{n}"))
        .find(|id| matches!(members[0].engine.primary_of("orders", id), Ok(Some((0, _)))))
        .expect("an id on shard 0");
    let (status, body) = put_json(
        &members[1].app,
        &format!("/orders/_doc/{id}"),
        json!({ "title": "missed by n3" }),
    )
    .await;
    assert!(
        status.is_success(),
        "write while n3 is down: {status} {body}"
    );
    let deadline = Instant::now() + HANG_GUARD;
    while !members
        .iter()
        .all(|m| m.engine.replica_nodes("orders", 0) == vec!["n2".to_string()])
    {
        assert!(
            Instant::now() < deadline,
            "n3 never left shard 0's in-sync set"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // n3 returns. It is live but still out of sync for shard 0 until the
    // backfill copies the missed write; a wait for green waits for that.
    members[2].resume_serving();
    let (status, body) = get(
        &members[0].app,
        "/_cluster/health?wait_for_status=green&timeout=60s",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "green after n3 returns: {body}");
    assert_eq!(body["status"], "green", "{body}");
    assert_eq!(body["timed_out"], false, "{body}");
    assert_eq!(u(&body, "active_shards"), 6, "{body}");
    let mut in_sync = members[0].engine.replica_nodes("orders", 0);
    in_sync.sort();
    assert_eq!(in_sync, vec!["n2", "n3"], "backfill republished n3");

    // The in-sync set alone decides a replica: drop n3 from shard 1's set on
    // this observer while every member is live, and it is yellow.
    members[0]
        .engine
        .set_shard_in_sync("orders", 1, &["n1".to_string()]);
    let (_, body) = get(&members[0].app, "/_cluster/health/orders?level=shards").await;
    assert_eq!(body["status"], "yellow", "{body}");
    assert_eq!(
        body["indices"]["orders"]["shards"]["1"]["status"], "yellow",
        "{body}"
    );
    assert_eq!(
        u(
            &body["indices"]["orders"]["shards"]["1"],
            "unassigned_shards"
        ),
        1,
        "{body}"
    );
    assert_eq!(
        body["indices"]["orders"]["shards"]["0"]["status"], "green",
        "{body}"
    );
    members[0]
        .engine
        .set_shard_in_sync("orders", 1, &["n1".to_string(), "n3".to_string()]);

    // ── n1 (primary of shard 0, replica of shard 1) stops: red.
    members[0].stop_serving();
    let (status, body) = get(&members[1].app, "/_cluster/health?level=shards").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "red", "{body}");
    assert_eq!(u(&body, "active_primary_shards"), 1, "{body}");
    assert_eq!(u(&body, "unassigned_primary_shards"), 1, "{body}");
    // shard 0: primary down, n2 + n3 replicas live; shard 1: primary + n3
    // live, n1 replica down.
    assert_eq!(u(&body, "active_shards"), 4, "{body}");
    assert_eq!(u(&body, "unassigned_shards"), 2, "{body}");
    let shards = &body["indices"]["orders"]["shards"];
    assert_eq!(shards["0"]["primary_active"], false, "{body}");
    assert_eq!(shards["0"]["status"], "red", "{body}");
    assert_eq!(shards["1"]["status"], "yellow", "{body}");

    let (_, native) = get(&members[1].native, "/v1/cluster/health").await;
    let data = native.get("data").unwrap_or(&native);
    assert_eq!(data["status"], "red", "native: {native}");
    assert_eq!(u(data, "unassigned_primary_shards"), 1, "native: {native}");
    assert_eq!(data["unreachable_nodes"], json!(["n1"]), "native: {native}");

    // An unmet wait is re-evaluated until the timeout, then answers 408.
    let started = Instant::now();
    let (status, body) = get(
        &members[1].app,
        "/_cluster/health?wait_for_status=yellow&timeout=400ms",
    )
    .await;
    assert_eq!(status, StatusCode::REQUEST_TIMEOUT, "{body}");
    assert_eq!(body["timed_out"], true, "{body}");
    assert_eq!(body["status"], "red", "{body}");
    assert!(
        started.elapsed() >= Duration::from_millis(400),
        "answered after {:?}, before the timeout",
        started.elapsed()
    );

    // n1 returns: shard 0's primary is back and the ring is green again.
    members[0].resume_serving();
    let (status, body) = get(
        &members[1].app,
        "/_cluster/health?wait_for_status=green&timeout=60s",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "green", "{body}");

    for member in &members {
        let _ = member.shutdown.send(true);
    }
}

/// A member that answers shard calls but does not hold a copy (its store
/// failed to open on restart, or it has not applied the create) is not an
/// active copy. Before, any answer to the probe counted: a ring whose
/// primary store had failed to open on its node reported green on every
/// other member while each write to that shard failed, and a replica store
/// that failed to open made its own node report a red, unassigned primary.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reachable_member_without_the_copy_is_not_active() {
    let members = ring().await;
    let leader = wait_leader(&members).await;
    members[leader]
        .handle
        .propose(create_with_replicas(
            "orders",
            &[(0, "n1", &["n2", "n3"]), (1, "n2", &["n1", "n3"])],
        ))
        .await
        .expect("create");
    wait_planned(&members, "orders").await;
    let (_, body) = get(&members[0].app, "/_cluster/health").await;
    assert_eq!(body["status"], "green", "{body}");

    // ── n3's replica store of shard 0 fails to open; n3 still answers.
    let replica0 = xerj_cluster::replica_index_name("orders", 0).expect("name");
    members[2]
        .engine
        .fail_store_for_test(&replica0, "simulated open failure");
    for member in &members {
        let (status, body) = get(&member.app, "/_cluster/health/orders?level=shards").await;
        let me = member.handle.node_id();
        assert_eq!(status, StatusCode::OK, "{me}: {body}");
        assert_eq!(body["status"], "yellow", "{me}: {body}");
        assert_eq!(
            u(&body, "number_of_nodes"),
            3,
            "{me}: n3 is reachable: {body}"
        );
        assert_eq!(u(&body, "active_primary_shards"), 2, "{me}: {body}");
        assert_eq!(u(&body, "active_shards"), 5, "{me}: {body}");
        assert_eq!(u(&body, "unassigned_shards"), 1, "{me}: {body}");
        assert_eq!(u(&body, "unassigned_primary_shards"), 0, "{me}: {body}");
        let shards = &body["indices"]["orders"]["shards"];
        assert_eq!(shards["0"]["status"], "yellow", "{me}: {body}");
        assert_eq!(shards["1"]["status"], "green", "{me}: {body}");
    }
    // Unfiltered, the failed `.xerj_replica_*` store on n3 is a missing
    // replica of `orders`, not a red primary of its own.
    let (_, body) = get(&members[2].app, "/_cluster/health").await;
    assert_eq!(body["status"], "yellow", "n3 unfiltered: {body}");
    assert_eq!(
        u(&body, "unassigned_primary_shards"),
        0,
        "n3 unfiltered: {body}"
    );
    assert_eq!(u(&body, "unassigned_shards"), 1, "n3 unfiltered: {body}");
    let (_, native) = get(&members[2].native, "/v1/cluster/health").await;
    let data = native.get("data").unwrap_or(&native);
    assert_eq!(data["status"], "yellow", "native on n3: {native}");

    // ── n2's primary store (shard 1) fails to open; n2 still answers.
    members[1]
        .engine
        .fail_store_for_test("orders", "simulated open failure");
    for observer in [&members[0], &members[2]] {
        let me = observer.handle.node_id();
        let (status, body) = get(&observer.app, "/_cluster/health/orders?level=shards").await;
        assert_eq!(status, StatusCode::OK, "{me}: {body}");
        assert_eq!(body["status"], "red", "{me}: {body}");
        assert_eq!(u(&body, "number_of_nodes"), 3, "{me}: {body}");
        assert_eq!(u(&body, "active_primary_shards"), 1, "{me}: {body}");
        assert_eq!(u(&body, "unassigned_primary_shards"), 1, "{me}: {body}");
        let shards = &body["indices"]["orders"]["shards"];
        assert_eq!(shards["1"]["primary_active"], false, "{me}: {body}");
        assert_eq!(shards["1"]["status"], "red", "{me}: {body}");
        assert!(body.get("xerj_unreachable_nodes").is_none(), "{me}: {body}");

        let (_, native) = get(&observer.native, "/v1/cluster/health").await;
        let data = native.get("data").unwrap_or(&native);
        assert_eq!(data["status"], "red", "native on {me}: {native}");
        assert_eq!(
            u(data, "unassigned_primary_shards"),
            1,
            "native on {me}: {native}"
        );
    }

    for member in &members {
        let _ = member.shutdown.send(true);
    }
}

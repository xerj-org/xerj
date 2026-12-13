//! Primary failover on a 3-node in-process ring.
//!
//! With `primary_failover_timeout` set, the Raft leader moves the shard
//! primaries of a member that stopped to an in-sync replica. The promoted
//! node adopts its replica copy into the primary store, every member routes
//! the shard to it, and writes to that shard succeed again. Every document
//! acknowledged before the stop is still readable.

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
use xerj_cluster::{ClusterCommand, ClusterHandle, ClusterNode, ShardHandler, ShardOp};
use xerj_engine::EngineMetadataApplier;

/// Hang guard for raft progress, not a timing budget.
const HANG_GUARD: Duration = Duration::from_secs(60);

/// Failover timeout used by the ring. Well above the 5 ms test tick and the
/// 150-300 ms election timeout, so a live member is never promoted away.
const FAILOVER: Duration = Duration::from_millis(1_000);

struct Member {
    app: Router,
    state: xerj_api::state::AppState,
    engine: std::sync::Arc<xerj_engine::Engine>,
    shutdown: watch::Sender<bool>,
    handle: ClusterHandle,
    runner: Option<tokio::task::JoinHandle<()>>,
    _dir: tempfile::TempDir,
}

async fn ring(failover: Option<Duration>) -> Vec<Member> {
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
        node.set_primary_failover_timeout(failover);
        let handle = node.handle();
        state.engine.attach_cluster(handle.clone());
        handle.set_shard_handler(std::sync::Arc::new(ApiShardHandler::new(state.clone())));
        let engine = std::sync::Arc::clone(&state.engine);
        let (shutdown, shutdown_rx) = watch::channel(false);
        let mut runner = ClusterRunner::new(node, Duration::from_millis(5), shutdown_rx);
        let task = tokio::spawn(async move { runner.run().await });
        let app = xerj_api::router::build_es_compat_router(state.clone());
        members.push(Member {
            app,
            state,
            engine,
            shutdown,
            handle,
            runner: Some(task),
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

/// A 503 that only says raft has not committed a metadata change yet
/// (an election is running). Retried, as a client would.
fn raft_not_acknowledged(status: StatusCode, body: &Value) -> bool {
    let text = body.to_string();
    status == StatusCode::SERVICE_UNAVAILABLE
        && (text.contains("no elected raft leader")
            || text.contains("timed out waiting for the metadata change")
            || text.contains("raft leadership changed"))
}

async fn put_json(app: &Router, path: &str, body: Value) -> (StatusCode, Value) {
    for _ in 0..500 {
        let req = Request::builder()
            .method("PUT")
            .uri(path)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .expect("request");
        let (status, body) = send(app, req).await;
        if raft_not_acknowledged(status, &body) {
            tokio::time::sleep(Duration::from_millis(20)).await;
            continue;
        }
        return (status, body);
    }
    panic!("raft never acknowledged PUT {path}");
}

async fn get(app: &Router, path: &str) -> (StatusCode, Value) {
    send(
        app,
        Request::get(path).body(Body::empty()).expect("request"),
    )
    .await
}

async fn post_json(app: &Router, path: &str, body: Value) -> (StatusCode, Value) {
    let req = Request::builder()
        .method("POST")
        .uri(path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .expect("request");
    send(app, req).await
}

fn leader(members: &[Member], dead: &[bool]) -> Option<usize> {
    let leaders: Vec<usize> = (0..members.len())
        .filter(|i| !dead[*i] && members[*i].handle.is_leader())
        .collect();
    (leaders.len() == 1).then(|| leaders[0])
}

async fn wait_leader(members: &[Member], dead: &[bool]) -> usize {
    tokio::time::timeout(HANG_GUARD, async {
        loop {
            if let Some(found) = leader(members, dead) {
                return found;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("a raft leader")
}

/// Every placed replica store of `orders` is open on its member.
async fn wait_replica_stores(members: &[Member]) {
    tokio::time::timeout(HANG_GUARD, async {
        loop {
            let ready = (0..3u32).all(|shard| {
                members[0]
                    .engine
                    .placed_replica_nodes("orders", shard)
                    .iter()
                    .all(|node| {
                        let member = members
                            .iter()
                            .find(|m| m.handle.node_id() == node)
                            .expect("replica is a member");
                        let store = xerj_cluster::replica_index_name("orders", shard).unwrap();
                        member.engine.get_index(&store).is_ok()
                    })
            });
            if ready {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("replica stores open");
}

/// Stop a member the way a crashed process stops: its Raft runner ends (so
/// it sends and answers nothing) and it serves no shard calls.
async fn stop(member: &mut Member) {
    member.handle.clear_shard_handler();
    let _ = member.shutdown.send(true);
    if let Some(runner) = member.runner.take() {
        runner.await.expect("runner join");
    }
}

/// Wait until every live member routes `shard` to a node other than `from`.
async fn wait_promoted(members: &[Member], dead: &[bool], shard: u32, from: &str) -> String {
    let result = tokio::time::timeout(HANG_GUARD, async {
        loop {
            let owners: Vec<Option<String>> = (0..members.len())
                .filter(|i| !dead[*i])
                .map(|i| members[i].engine.shard_primary("orders", shard))
                .collect();
            let first = owners[0].clone();
            if owners.iter().all(|o| o == &first) {
                if let Some(owner) = first.filter(|o| o != from) {
                    return owner;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    match result {
        Ok(owner) => owner,
        Err(_) => panic!(
            "shard {shard} was never moved off the stopped primary {from}: owners {:?}",
            (0..members.len())
                .filter(|i| !dead[*i])
                .map(|i| members[i].engine.shard_primary("orders", shard))
                .collect::<Vec<_>>()
        ),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn writes_resume_on_a_promoted_replica_after_the_primary_node_stops() {
    let mut members = ring(Some(FAILOVER)).await;
    let mut dead = [false, false, false];
    let leader_at = wait_leader(&members, &dead).await;

    let (status, body) = put_json(
        &members[leader_at].app,
        "/orders",
        json!({ "settings": { "index": { "number_of_replicas": 1 } } }),
    )
    .await;
    assert!(status.is_success(), "create: {status} {body}");
    tokio::time::timeout(HANG_GUARD, async {
        while members
            .iter()
            .any(|m| m.engine.get_index("orders").is_err())
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("orders on every member");
    wait_replica_stores(&members).await;

    // 100 acknowledged documents, written through every member in turn.
    let ids: Vec<String> = (0..100).map(|n| format!("d{n}")).collect();
    for (n, id) in ids.iter().enumerate() {
        let (status, body) = put_json(
            &members[n % 3].app,
            &format!("/orders/_doc/{id}"),
            json!({ "title": format!("doc {id}"), "n": n }),
        )
        .await;
        assert!(status.is_success(), "write {id}: {status} {body}");
    }

    // Stop a member that is a shard primary but not the raft leader.
    let victim = (0..3).find(|i| *i != leader_at).expect("a follower");
    let victim_id = members[victim].handle.node_id().to_string();
    let shards = members[leader_at]
        .engine
        .shards_owned_by("orders", &victim_id);
    assert_eq!(shards.len(), 1, "the victim owns one primary: {shards:?}");
    let shard = shards[0];
    let replica_id = members[leader_at].engine.replica_nodes("orders", shard)[0].clone();
    let on_shard: Vec<&String> = ids
        .iter()
        .filter(|id| {
            members[leader_at]
                .engine
                .primary_of("orders", id)
                .ok()
                .flatten()
                == Some((shard, victim_id.clone()))
        })
        .collect();
    assert!(!on_shard.is_empty(), "some documents live on shard {shard}");

    stop(&mut members[victim]).await;
    dead[victim] = true;

    let promoted = wait_promoted(&members, &dead, shard, &victim_id).await;
    assert_eq!(
        promoted, replica_id,
        "the in-sync replica of shard {shard} is promoted"
    );
    let promoted_at = members
        .iter()
        .position(|m| m.handle.node_id() == promoted)
        .expect("promoted member");
    // The copy runs off the Raft loop; the shard is fenced until it is done.
    tokio::time::timeout(HANG_GUARD, async {
        while members[promoted_at].engine.shard_adopting("orders", shard) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("adoption finished");
    let store = xerj_cluster::replica_index_name("orders", shard).expect("store");
    assert!(
        members[promoted_at].engine.get_index(&store).is_err(),
        "the adopted replica store is dropped"
    );
    assert!(
        !members[promoted_at]
            .engine
            .placed_replica_nodes("orders", shard)
            .contains(&promoted),
        "the promoted node is not its own replica"
    );

    // A write to the promoted shard from each live member succeeds.
    let live: Vec<usize> = (0..3).filter(|i| !dead[*i]).collect();
    let fresh: Vec<String> = (0..10_000)
        .map(|n| format!("new{n}"))
        .filter(|id| {
            members[live[0]]
                .engine
                .primary_of("orders", id)
                .ok()
                .flatten()
                .map(|(s, _)| s)
                == Some(shard)
        })
        .take(live.len())
        .collect();
    for (writer, id) in live.iter().zip(&fresh) {
        let (status, body) = put_json(
            &members[*writer].app,
            &format!("/orders/_doc/{id}"),
            json!({ "title": "after failover" }),
        )
        .await;
        assert!(
            status.is_success(),
            "write to promoted shard {shard} via {}: {status} {body}",
            members[*writer].handle.node_id()
        );
    }
    // An update of a document acknowledged before the stop also succeeds.
    let old = on_shard[0];
    let (status, body) = put_json(
        &members[live[0]].app,
        &format!("/orders/_doc/{old}"),
        json!({ "title": "rewritten" }),
    )
    .await;
    assert!(status.is_success(), "rewrite {old}: {status} {body}");

    // Every acknowledged document is readable from every live member.
    for member in live.iter().map(|i| &members[*i]) {
        for id in &ids {
            let (status, body) = get(&member.app, &format!("/orders/_doc/{id}")).await;
            assert_eq!(
                status,
                StatusCode::OK,
                "GET {id} via {} after failover: {body}",
                member.handle.node_id()
            );
        }
        let (status, body) = get(&member.app, &format!("/orders/_doc/{old}")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body.pointer("/_source/title").and_then(Value::as_str),
            Some("rewritten")
        );
    }

    // Search counts each document once: the adopted copy is in the primary
    // store, and no replica store is searched for a live primary.
    let (status, body) = post_json(
        &members[live[0]].app,
        "/orders/_search",
        json!({ "query": { "match_all": {} }, "size": 0 }),
    )
    .await;
    assert!(status.is_success(), "search: {status} {body}");
    assert_eq!(
        body.pointer("/hits/total/value").and_then(Value::as_u64),
        Some((ids.len() + fresh.len()) as u64),
        "{body}"
    );

    // A replica copy that the old primary might still send is refused by the
    // new primary.
    let handler = ApiShardHandler::new(members[promoted_at].state.clone());
    let refused = handler
        .handle(ShardOp::IndexDoc {
            index: "orders".to_string(),
            id: on_shard[0].clone(),
            source_json: json!({ "title": "stale" }).to_string(),
            op: "index".to_string(),
            if_seq_no: None,
            if_primary_term: None,
            version: None,
            version_type: None,
            replica: true,
            shard,
        })
        .await;
    assert_eq!(refused.status, 409, "{}", refused.body);
    assert!(
        refused.body.contains("shard_primary_moved"),
        "{}",
        refused.body
    );

    for member in &members {
        let _ = member.shutdown.send(true);
    }
}

/// Finding 3 of the #3761 review: with two replicas, an old primary that
/// applied the move only while its write was in flight must not acknowledge
/// the write. The in-flight window is held open with the shard's
/// `replica_sync_lock` on the old primary, which the write takes after it
/// has applied the document locally and before it copies.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_primary_moved_while_a_write_is_in_flight_does_not_acknowledge_it() {
    let members = ring(None).await;
    let dead = [false, false, false];
    let leader_at = wait_leader(&members, &dead).await;
    let (status, body) = put_json(
        &members[leader_at].app,
        "/orders",
        json!({ "settings": { "index": { "number_of_replicas": 2 } } }),
    )
    .await;
    assert!(status.is_success(), "create: {status} {body}");
    tokio::time::timeout(HANG_GUARD, async {
        while members
            .iter()
            .any(|m| m.engine.get_index("orders").is_err())
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("orders on every member");
    wait_replica_stores(&members).await;

    let old_at = (0..3).find(|i| *i != leader_at).expect("a follower");
    let old_id = members[old_at].handle.node_id().to_string();
    let shard = members[old_at].engine.shards_owned_by("orders", &old_id)[0];
    let id = (0..10_000)
        .map(|n| format!("x{n}"))
        .find(|id| {
            members[old_at]
                .engine
                .primary_of("orders", id)
                .ok()
                .flatten()
                == Some((shard, old_id.clone()))
        })
        .expect("an id on the old primary's shard");
    let new_primary = members[old_at].engine.replica_nodes("orders", shard)[0].clone();
    assert_eq!(
        members[old_at].engine.replica_nodes("orders", shard).len(),
        2
    );

    let lock = members[old_at].engine.replica_sync_lock("orders", shard);
    let guard = lock.clone().lock_owned().await;
    let app = members[old_at].app.clone();
    let path = format!("/orders/_doc/{id}");
    let write = tokio::spawn(async move {
        let req = Request::builder()
            .method("PUT")
            .uri(path)
            .header("content-type", "application/json")
            .body(Body::from(json!({ "title": "in flight" }).to_string()))
            .expect("request");
        send(&app, req).await
    });
    // The old primary has applied the document and waits for the lock.
    let user_index = members[old_at].engine.get_index("orders").expect("orders");
    tokio::time::timeout(HANG_GUARD, async {
        while user_index.get_document(&id).await.ok().flatten().is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the write reached the old primary");

    let effect = members[leader_at]
        .handle
        .propose(ClusterCommand::AssignShard {
            index: "orders".to_string(),
            shard,
            node_id: new_primary.clone(),
        })
        .await
        .expect("move committed");
    assert_eq!(effect, xerj_cluster::ApplyEffect::Applied);
    tokio::time::timeout(HANG_GUARD, async {
        while members[old_at]
            .engine
            .shard_primary("orders", shard)
            .as_deref()
            != Some(new_primary.as_str())
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the old primary applied the move");
    drop(guard);

    let (status, body) = tokio::time::timeout(HANG_GUARD, write)
        .await
        .expect("write finished")
        .expect("write task");
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "a write the moved primary could not hand over is not acknowledged: {body}"
    );
    assert!(body.to_string().contains("shard_primary_moved"), "{body}");

    for member in &members {
        let _ = member.shutdown.send(true);
    }
}

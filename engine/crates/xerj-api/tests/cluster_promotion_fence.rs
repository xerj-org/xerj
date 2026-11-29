//! The promotion window on the promoted node, without a Raft ring.
//!
//! The engine has no cluster handle, so its routing id is `local`. The plan
//! puts `orders` shard 0 on `n1` with `local` as its replica, and the
//! replica store holds the acknowledged documents. Applying the
//! `AssignShard` that promotes `local` is then exactly what the promoted
//! member does when the entry commits. The adoption hold keeps the copy
//! from running, so the window between the route flip and the end of the
//! copy can be observed.

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use xerj_api::cluster_shard::ApiShardHandler;
use xerj_cluster::{ShardAssignment, ShardHandler, ShardOp, ShardResult};

const HANG_GUARD: Duration = Duration::from_secs(30);

struct Node {
    engine: Arc<xerj_engine::Engine>,
    handler: ApiShardHandler,
    store: String,
    _dir: tempfile::TempDir,
}

fn node(replicas: &[&str], mapping: Option<serde_json::Value>) -> Node {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = xerj_common::config::Config::default();
    config.server.data_dir = dir.path().to_string_lossy().into_owned();
    let metrics = xerj_common::metrics::Metrics::new().expect("metrics");
    let engine = xerj_engine::Engine::new(config.clone()).expect("engine");
    let state = xerj_api::state::AppState::new(config, engine, metrics);
    let engine = Arc::clone(&state.engine);
    let store = xerj_cluster::replica_index_name("orders", 0).expect("store name");
    engine
        .create_index("orders", xerj_common::types::Schema::default())
        .expect("orders");
    if let Some(mapping) = mapping {
        engine
            .put_index_mapping("orders", mapping)
            .expect("orders mapping");
    }
    engine
        .create_index(&store, xerj_common::types::Schema::default())
        .expect("replica store");
    engine.install_shard_plan(
        "orders",
        &[ShardAssignment {
            shard: 0,
            node_id: "n1".to_string(),
            replicas: replicas.iter().map(|r| r.to_string()).collect(),
        }],
    );
    Node {
        engine,
        handler: ApiShardHandler::new(state),
        store,
        _dir: dir,
    }
}

fn index_op(id: &str, source: serde_json::Value, op: &str, replica: bool) -> ShardOp {
    ShardOp::IndexDoc {
        index: "orders".to_string(),
        id: id.to_string(),
        source_json: source.to_string(),
        op: op.to_string(),
        if_seq_no: None,
        if_primary_term: None,
        version: None,
        version_type: None,
        replica,
        shard: 0,
    }
}

fn get_op(id: &str) -> ShardOp {
    ShardOp::GetDoc {
        index: "orders".to_string(),
        id: id.to_string(),
        source: None,
        source_includes: None,
        source_excludes: None,
        replica: false,
        shard: 0,
    }
}

fn search_op() -> ShardOp {
    ShardOp::Search {
        index: "orders".to_string(),
        body_json: json!({ "query": { "match_all": {} }, "size": 0 }).to_string(),
        params_json: "{}".to_string(),
    }
}

fn not_ready(result: &ShardResult) -> bool {
    result.status == 503 && result.body.contains("shard_not_ready")
}

/// Ten documents the old primary `n1` copied onto this replica.
async fn seed_replica(node: &Node) {
    for n in 0..10 {
        let copied = node
            .handler
            .handle(index_op(
                &format!("d{n}"),
                json!({ "title": format!("doc {n}"), "n": n }),
                "index",
                true,
            ))
            .await;
        assert!(
            (200..300).contains(&copied.status),
            "replica copy d{n}: {} {}",
            copied.status,
            copied.body
        );
    }
}

async fn wait_adopted(node: &Node) {
    tokio::time::timeout(HANG_GUARD, async {
        while node.engine.shard_adopting("orders", 0) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("adoption finished");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_promoted_shard_is_fenced_until_its_replica_copy_is_adopted() {
    let node = node(&["local"], None);
    seed_replica(&node).await;

    let hold = Arc::new(tokio::sync::Semaphore::new(0));
    node.engine.set_adoption_hold(Some(Arc::clone(&hold)));

    // The apply returns while the copy is still held: the Raft loop that
    // applies this entry is not stalled for the length of the copy.
    let applied = tokio::time::timeout(
        Duration::from_secs(5),
        node.engine.apply_shard_assignment("orders", 0, "local"),
    )
    .await
    .expect("apply returned while the adoption copy is held");
    assert_eq!(applied, Ok(()));
    assert_eq!(
        node.engine.shard_primary("orders", 0).as_deref(),
        Some("local")
    );
    assert!(node.engine.shard_adopting("orders", 0));

    // A GET of an acknowledged document reads the frozen replica copy, not
    // the half-filled user index.
    let got = node.handler.handle(get_op("d3")).await;
    assert_eq!(got.status, 200, "GET d3 while adopting: {}", got.body);

    // A create of an existing id is not accepted as new, and a write cannot
    // land that the copy would then overwrite.
    let create = node
        .handler
        .handle(index_op("d3", json!({ "title": "dup" }), "create", false))
        .await;
    assert!(
        not_ready(&create),
        "create while adopting: {} {}",
        create.status,
        create.body
    );
    let write = node
        .handler
        .handle(index_op("d4", json!({ "title": "v2" }), "index", false))
        .await;
    assert!(
        not_ready(&write),
        "index while adopting: {} {}",
        write.status,
        write.body
    );
    let delete = node
        .handler
        .handle(ShardOp::DeleteDoc {
            index: "orders".to_string(),
            id: "d5".to_string(),
            if_seq_no: None,
            if_primary_term: None,
            replica: false,
            shard: 0,
        })
        .await;
    assert!(
        not_ready(&delete),
        "delete while adopting: {} {}",
        delete.status,
        delete.body
    );
    let bulk = node
        .handler
        .handle(ShardOp::Bulk {
            body: format!(
                "{}\n{}\n",
                json!({ "index": { "_index": "orders", "_id": "d6" } }),
                json!({ "title": "bulk" })
            ),
            default_index: None,
            require_alias: None,
            default_pipeline: None,
            default_source_req_json: None,
        })
        .await;
    assert!(
        not_ready(&bulk),
        "bulk while adopting: {} {}",
        bulk.status,
        bulk.body
    );

    // A search would under-count the shard.
    let search = node.handler.handle(search_op()).await;
    assert!(
        not_ready(&search),
        "search while adopting: {} {}",
        search.status,
        search.body
    );

    // A copy from the old primary is refused, so it cannot be accepted
    // after the copy enumerated the store and then lost with the store.
    let late_copy = node
        .handler
        .handle(index_op("d7", json!({ "title": "late" }), "index", true))
        .await;
    assert_eq!(late_copy.status, 409, "{}", late_copy.body);

    hold.add_permits(1);
    wait_adopted(&node).await;
    assert!(node.engine.get_index(&node.store).is_err(), "store dropped");

    let got = node.handler.handle(get_op("d3")).await;
    assert_eq!(got.status, 200, "GET d3 after adoption: {}", got.body);
    let create = node
        .handler
        .handle(index_op("d3", json!({ "title": "dup" }), "create", false))
        .await;
    assert_eq!(
        create.status, 409,
        "create of an adopted id: {}",
        create.body
    );
    let write = node
        .handler
        .handle(index_op("d4", json!({ "title": "v2" }), "index", false))
        .await;
    assert_eq!(write.status, 200, "update after adoption: {}", write.body);
    let search = node.handler.handle(search_op()).await;
    assert_eq!(search.status, 200, "{}", search.body);
    let body: serde_json::Value = serde_json::from_str(&search.body).expect("json");
    assert_eq!(
        body.pointer("/hits/total/value").and_then(|v| v.as_u64()),
        Some(10),
        "{body}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_adoption_keeps_the_shard_fenced_and_the_store_on_disk() {
    let node = node(&["local"], None);
    seed_replica(&node).await;
    let hold = Arc::new(tokio::sync::Semaphore::new(0));
    node.engine.set_adoption_hold(Some(Arc::clone(&hold)));
    assert_eq!(
        node.engine
            .apply_shard_assignment("orders", 0, "local")
            .await,
        Ok(())
    );
    // The user index going away under the copy makes the adoption fail.
    node.engine
        .delete_index("orders")
        .await
        .expect("drop orders");
    hold.add_permits(1);
    let reason = tokio::time::timeout(HANG_GUARD, async {
        loop {
            if let Some(reason) = node.engine.shard_adoption_failure("orders", 0) {
                return reason;
            }
            assert!(
                node.engine.shard_adopting("orders", 0),
                "the fence came down although the copy cannot succeed"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("adoption failed");
    assert!(reason.contains("not open"), "{reason}");

    // The store stays for the adoption a restart runs, and no primary write
    // is served in between, so that second adoption cannot revert one.
    assert!(node.engine.shard_adopting("orders", 0));
    assert!(node.engine.get_index(&node.store).is_ok(), "store kept");
    let write = node
        .handler
        .handle(index_op("d4", json!({ "title": "v2" }), "index", false))
        .await;
    assert!(
        not_ready(&write) && write.body.contains("still being adopted"),
        "write after a failed adoption: {} {}",
        write.status,
        write.body
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_promotion_to_a_replica_that_left_the_in_sync_set_is_not_applied() {
    let node = node(&["local", "n3"], None);
    node.engine
        .set_shard_in_sync("orders", 0, &["n3".to_string()]);

    let refused = node
        .engine
        .apply_shard_assignment("orders", 0, "local")
        .await;
    assert!(refused.is_err(), "{refused:?}");
    assert_eq!(
        node.engine.shard_primary("orders", 0).as_deref(),
        Some("n1")
    );
    assert!(!node.engine.shard_adopting("orders", 0));
    assert!(node.engine.get_index(&node.store).is_ok());

    // The replica that is in sync can still take it.
    assert_eq!(
        node.engine.apply_shard_assignment("orders", 0, "n3").await,
        Ok(())
    );
    assert_eq!(
        node.engine.shard_primary("orders", 0).as_deref(),
        Some("n3")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_primary_op_for_a_shard_this_node_does_not_own_is_not_served() {
    // `n1` is the primary in this node's table. Another member that already
    // applied a move to `local` would send primary operations here.
    let node = node(&["local"], None);
    seed_replica(&node).await;

    let got = node.handler.handle(get_op("d3")).await;
    assert!(not_ready(&got), "GET: {} {}", got.status, got.body);
    let create = node
        .handler
        .handle(index_op("d3", json!({ "title": "dup" }), "create", false))
        .await;
    assert!(
        not_ready(&create),
        "create: {} {}",
        create.status,
        create.body
    );
    assert!(
        node.engine
            .get_index("orders")
            .expect("orders")
            .get_document("d3")
            .await
            .expect("read")
            .is_none(),
        "nothing was written to the user index"
    );
}

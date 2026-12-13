//! End-to-end cluster integration tests for issue #1170 follow-up items:
//! 1. `wait_for_active_shards` on `PUT /{index}`
//! 2. Cross-shard aggregation merging in `fanout_search`
//! 3. Replacement replica placement after primary promotion
//! 4. Raft membership changes (`AddNode` / `RemoveNode`) triggering shard re-placement
//! 5. Shard relocation between nodes via `POST /_cluster/reroute` (`move`)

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

const HANG_GUARD: Duration = Duration::from_secs(60);

struct Member {
    app: Router,
    engine: std::sync::Arc<xerj_engine::Engine>,
    shutdown: watch::Sender<bool>,
    handle: ClusterHandle,
    runner: Option<tokio::task::JoinHandle<()>>,
    _dir: tempfile::TempDir,
}

async fn start_member(
    id: &str,
    peers: Vec<String>,
    bus: InMemoryBus,
    failover: Option<Duration>,
) -> Member {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = xerj_common::config::Config::default();
    config.server.data_dir = dir.path().to_string_lossy().into_owned();
    let metrics = xerj_common::metrics::Metrics::new().expect("metrics");
    let engine = xerj_engine::Engine::new(config.clone()).expect("engine");
    let state = xerj_api::state::AppState::new(config, engine, metrics);
    let transport = InMemoryTransport::new(id.to_string(), bus).await;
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
    let app = xerj_api::router::build_es_compat_router(state);
    Member {
        app,
        engine,
        shutdown,
        handle,
        runner: Some(task),
        _dir: dir,
    }
}

async fn ring_with(ids: &[&str], failover: Option<Duration>) -> (InMemoryBus, Vec<Member>) {
    let bus = InMemoryBus::new();
    let mut members = Vec::new();
    for id in ids {
        let peers: Vec<String> = ids
            .iter()
            .filter(|peer| **peer != *id)
            .map(|peer| (*peer).to_string())
            .collect();
        members.push(start_member(id, peers, bus.clone(), failover).await);
    }
    (bus, members)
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
        let (status, resp) = send(app, req).await;
        if raft_not_acknowledged(status, &resp) {
            tokio::time::sleep(Duration::from_millis(20)).await;
            continue;
        }
        return (status, resp);
    }
    panic!("raft never acknowledged PUT {path}");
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

async fn get(app: &Router, path: &str) -> (StatusCode, Value) {
    send(
        app,
        Request::get(path).body(Body::empty()).expect("request"),
    )
    .await
}

async fn wait_leader(members: &[Member]) -> usize {
    tokio::time::timeout(HANG_GUARD, async {
        loop {
            let leaders: Vec<usize> = (0..members.len())
                .filter(|i| members[*i].handle.is_leader())
                .collect();
            if leaders.len() == 1 {
                return leaders[0];
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("single raft leader")
}

async fn wait_open_all(members: &[Member], index: &str) {
    tokio::time::timeout(HANG_GUARD, async {
        while members.iter().any(|m| m.engine.get_index(index).is_err()) {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{index} never opened on all members"));
}

async fn stop(member: &mut Member) {
    member.handle.clear_shard_handler();
    let _ = member.shutdown.send(true);
    if let Some(runner) = member.runner.take() {
        runner.await.expect("runner join");
    }
}

async fn propose_retrying(handle: &ClusterHandle, cmd: ClusterCommand) -> ApplyEffect {
    for _ in 0..500 {
        match handle.propose(cmd.clone()).await {
            Ok(effect) => return effect,
            Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    }
    panic!("proposal never committed: {cmd:?}");
}

// ── Item 1: wait_for_active_shards on PUT /{index} ──────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn create_index_honours_wait_for_active_shards_in_cluster_and_single_node() {
    let (_bus, members) = ring_with(&["n1", "n2", "n3"], None).await;
    let leader = wait_leader(&members).await;

    // Invalid parameter values are refused with 400 before creating anything.
    let (status, body) = put_json(
        &members[leader].app,
        "/bad-idx?wait_for_active_shards=-1",
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"]["type"], "illegal_argument_exception");
    assert!(members[leader].engine.get_index("bad-idx").is_err());

    let (status, body) = put_json(
        &members[leader].app,
        "/bad-idx2?wait_for_active_shards=all&timeout=notaduration",
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(members[leader].engine.get_index("bad-idx2").is_err());

    // Healthy 3-node cluster with number_of_replicas=1: wait_for_active_shards=all succeeds.
    let (status, body) = put_json(
        &members[leader].app,
        "/ok-idx?wait_for_active_shards=all&timeout=10s",
        json!({ "settings": { "index": { "number_of_replicas": 1 } } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["acknowledged"], true);
    assert_eq!(body["shards_acknowledged"], true, "{body}");

    // Take one follower's shard handler offline so 3 active copies cannot be met.
    let down = (0..3).find(|i| *i != leader).unwrap();
    members[down].handle.clear_shard_handler();

    let (status, body) = put_json(
        &members[leader].app,
        "/short-idx?wait_for_active_shards=3&timeout=250ms",
        json!({ "settings": { "index": { "number_of_replicas": 2 } } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["acknowledged"], true);
    assert_eq!(
        body["shards_acknowledged"], false,
        "missing copy must report shards_acknowledged: false: {body}"
    );

    for m in &members {
        let _ = m.shutdown.send(true);
    }

    // Single-node mode: default stays shards_acknowledged=true, asking for 2 returns false immediately.
    let dir = tempfile::tempdir().expect("tempdir");
    let mut cfg = xerj_common::config::Config::default();
    cfg.server.data_dir = dir.path().to_string_lossy().into_owned();
    let metrics = xerj_common::metrics::Metrics::new().expect("metrics");
    let engine = xerj_engine::Engine::new(cfg.clone()).expect("engine");
    let state = xerj_api::state::AppState::new(cfg, engine, metrics);
    let solo = xerj_api::router::build_es_compat_router(state);

    let (status, body) = put_json(&solo, "/solo-default", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["shards_acknowledged"], true);

    let (status, body) = put_json(&solo, "/solo-one?wait_for_active_shards=1", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["shards_acknowledged"], true);

    let (status, body) = put_json(&solo, "/solo-two?wait_for_active_shards=2", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["acknowledged"], true);
    assert_eq!(body["shards_acknowledged"], false, "{body}");
}

// ── Item 2: Cross-shard aggregation merging in fanout_search ────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fanout_search_merges_all_aggregation_types_across_shards() {
    let (_bus, members) = ring_with(&["n1", "n2", "n3"], None).await;
    let leader = wait_leader(&members).await;

    let (status, body) = put_json(
        &members[leader].app,
        "/metrics",
        json!({
            "mappings": {
                "properties": {
                    "category": { "type": "keyword" },
                    "user": { "type": "keyword" },
                    "price": { "type": "double" },
                    "ts": { "type": "date" }
                }
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    wait_open_all(&members, "metrics").await;

    // 12 documents with known values distributed across all 3 shards.
    let docs = vec![
        ("d0", "books", "u1", 10.0, "2025-01-01T00:00:00Z"),
        ("d1", "books", "u2", 20.0, "2025-01-01T12:00:00Z"),
        ("d2", "books", "u1", 30.0, "2025-01-02T00:00:00Z"),
        ("d3", "music", "u3", 40.0, "2025-01-02T06:00:00Z"),
        ("d4", "music", "u2", 50.0, "2025-01-02T18:00:00Z"),
        ("d5", "music", "u4", 60.0, "2025-01-03T00:00:00Z"),
        ("d6", "music", "u1", 70.0, "2025-01-03T08:00:00Z"),
        ("d7", "games", "u5", 80.0, "2025-01-03T16:00:00Z"),
        ("d8", "games", "u2", 90.0, "2025-01-01T06:00:00Z"),
        ("d9", "toys", "u3", 100.0, "2025-01-02T12:00:00Z"),
        ("d10", "books", "u4", 110.0, "2025-01-03T20:00:00Z"),
        ("d11", "music", "u5", 120.0, "2025-01-01T18:00:00Z"),
    ];
    let mut shard_set = std::collections::HashSet::new();
    for (i, (id, cat, user, price, ts)) in docs.iter().enumerate() {
        if let Ok(Some((s, _))) = members[0].engine.primary_of("metrics", id) {
            shard_set.insert(s);
        }
        let (st, resp) = put_json(
            &members[i % 3].app,
            &format!("/metrics/_doc/{id}?refresh=true"),
            json!({ "category": cat, "user": user, "price": price, "ts": ts }),
        )
        .await;
        assert!(st.is_success(), "index {id}: {st} {resp}");
    }
    assert!(
        shard_set.len() >= 2,
        "docs must span multiple shards: {shard_set:?}"
    );

    let query = json!({
        "size": 0,
        "aggs": {
            "by_cat": {
                "terms": { "field": "category", "size": 2 },
                "aggs": {
                    "cat_sum": { "sum": { "field": "price" } },
                    "cat_avg": { "avg": { "field": "price" } }
                }
            },
            "total_price": { "sum": { "field": "price" } },
            "min_price": { "min": { "field": "price" } },
            "max_price": { "max": { "field": "price" } },
            "price_count": { "value_count": { "field": "price" } },
            "avg_price": { "avg": { "field": "price" } },
            "price_stats": { "stats": { "field": "price" } },
            "price_ext": { "extended_stats": { "field": "price", "sigma": 2.0 } },
            "price_hist": { "histogram": { "field": "price", "interval": 50 } },
            "by_day": { "date_histogram": { "field": "ts", "calendar_interval": "1d" } },
            "unique_users": { "cardinality": { "field": "user" } }
        }
    });

    let (status, resp) = post_json(&members[1].app, "/metrics/_search", query).await;
    assert_eq!(status, StatusCode::OK, "fanout aggs failed: {resp}");
    assert!(
        !resp.to_string().contains("__xy_"),
        "internal tracking fields must not leak: {resp}"
    );
    assert_eq!(resp["hits"]["total"]["value"], 12);

    let aggs = &resp["aggregations"];
    // Values are 10, 20, ..., 120 -> sum = 780, avg = 65, count = 12, min = 10, max = 120
    assert_eq!(aggs["total_price"]["value"], 780.0);
    assert_eq!(aggs["min_price"]["value"], 10.0);
    assert_eq!(aggs["max_price"]["value"], 120.0);
    assert_eq!(aggs["price_count"]["value"], 12);
    assert_eq!(aggs["avg_price"]["value"], 65.0);

    // stats
    assert_eq!(aggs["price_stats"]["count"], 12);
    assert_eq!(aggs["price_stats"]["sum"], 780.0);
    assert_eq!(aggs["price_stats"]["min"], 10.0);
    assert_eq!(aggs["price_stats"]["max"], 120.0);
    assert_eq!(aggs["price_stats"]["avg"], 65.0);

    // extended_stats: for 10,20,...,120:
    // sum_of_squares = 100 * (12*13*25/6) = 65000
    // variance_pop = 65000/12 - 65^2 = 5416.666666... - 4225 = 1191.666666...
    // variance_sample = (1191.666666... * 12) / 11 = 1300.0
    let ext = &aggs["price_ext"];
    assert_eq!(ext["count"], 12);
    assert_eq!(ext["sum"], 780.0);
    assert_eq!(ext["avg"], 65.0);
    assert!((ext["sum_of_squares"].as_f64().unwrap() - 65000.0).abs() < 1e-6);
    assert!((ext["variance"].as_f64().unwrap() - (14300.0 / 12.0)).abs() < 1e-6);
    assert!((ext["variance_sampling"].as_f64().unwrap() - 1300.0).abs() < 1e-6);

    // terms (size=2): music(5: 40+50+60+70+120=340, avg=68), books(4: 10+20+30+110=170, avg=42.5)
    // trimmed: games(2) + toys(1) => sum_other_doc_count == 3
    let cats = aggs["by_cat"]["buckets"].as_array().unwrap();
    assert_eq!(cats.len(), 2, "trimmed to size=2: {cats:?}");
    assert_eq!(cats[0]["key"], "music");
    assert_eq!(cats[0]["doc_count"], 5);
    assert_eq!(cats[0]["cat_sum"]["value"], 340.0);
    assert_eq!(cats[0]["cat_avg"]["value"], 68.0);
    assert_eq!(cats[1]["key"], "books");
    assert_eq!(cats[1]["doc_count"], 4);
    assert_eq!(cats[1]["cat_sum"]["value"], 170.0);
    assert_eq!(cats[1]["cat_avg"]["value"], 42.5);
    assert_eq!(aggs["by_cat"]["sum_other_doc_count"], 3);

    // histogram interval 50: [0..50)=4 (10,20,30,40), [50..100)=5 (50,60,70,80,90), [100..150)=3 (100,110,120)
    let hb = aggs["price_hist"]["buckets"].as_array().unwrap();
    let hist_counts: Vec<(f64, u64)> = hb
        .iter()
        .map(|b| (b["key"].as_f64().unwrap(), b["doc_count"].as_u64().unwrap()))
        .collect();
    assert_eq!(hist_counts, vec![(0.0, 4), (50.0, 5), (100.0, 3)]);

    // date_histogram 1d: 2025-01-01=4, 2025-01-02=4, 2025-01-03=4
    let dhb = aggs["by_day"]["buckets"].as_array().unwrap();
    assert_eq!(dhb.len(), 3, "{dhb:?}");
    for b in dhb {
        assert_eq!(b["doc_count"], 4, "each day has 4 docs: {dhb:?}");
    }

    // cardinality: 5 distinct users (u1..u5)
    assert_eq!(aggs["unique_users"]["value"], 5);

    for m in &members {
        let _ = m.shutdown.send(true);
    }
}

// ── Item 3: Replacement replica placed and synced after primary promotion ───

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn primary_promotion_replaces_under_replicated_replica_on_live_member() {
    let (_bus, mut members) =
        ring_with(&["n1", "n2", "n3"], Some(Duration::from_millis(800))).await;
    let leader = wait_leader(&members).await;

    let (status, body) = put_json(
        &members[leader].app,
        "/orders",
        json!({ "settings": { "index": { "number_of_replicas": 1 } } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    wait_open_all(&members, "orders").await;

    for i in 0..24 {
        let (st, resp) = put_json(
            &members[i % 3].app,
            &format!("/orders/_doc/doc-{i}"),
            json!({ "n": i }),
        )
        .await;
        assert!(st.is_success(), "write doc-{i}: {st} {resp}");
    }

    // Stop a follower owning shard `s`.
    let victim = (0..3).find(|i| *i != leader).unwrap();
    let victim_id = members[victim].handle.node_id().to_string();
    let shard = members[leader].engine.shards_owned_by("orders", &victim_id)[0];
    let promoted_id = members[leader].engine.replica_nodes("orders", shard)[0].clone();
    let survivor_id = members
        .iter()
        .map(|m| m.handle.node_id().to_string())
        .find(|id| id != &victim_id && id != &promoted_id)
        .expect("third live member");
    let survivor_idx = members
        .iter()
        .position(|m| m.handle.node_id() == survivor_id)
        .unwrap();

    stop(&mut members[victim]).await;

    // Wait for promotion to `promoted_id` AND automatic replacement replica on `survivor_id`
    // to catch up and join the in-sync set.
    tokio::time::timeout(HANG_GUARD, async {
        loop {
            let primary = members[survivor_idx].engine.shard_primary("orders", shard);
            let in_sync = members[survivor_idx].engine.replica_nodes("orders", shard);
            if primary.as_deref() == Some(promoted_id.as_str()) && in_sync.contains(&survivor_id) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("replacement replica placed and backfilled after primary promotion");

    // Verify the replacement replica store on `survivor_idx` holds the shard's documents!
    let store = xerj_cluster::replica_index_name("orders", shard).unwrap();
    let replica_idx = members[survivor_idx]
        .engine
        .get_index(&store)
        .expect("replacement replica store open");
    assert!(
        !replica_idx.live_document_ids().is_empty(),
        "replacement replica must contain backfilled documents"
    );

    for m in &members {
        let _ = m.shutdown.send(true);
    }
}

// ── Item 4: Raft membership changes (RemoveNode / AddNode) re-place shards ──

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remove_node_and_add_node_trigger_shard_replacement() {
    let (bus, mut members) = ring_with(&["n1", "n2", "n3"], None).await;
    let leader = wait_leader(&members).await;

    let (status, body) = put_json(
        &members[leader].app,
        "/orders",
        json!({ "settings": { "index": { "number_of_replicas": 1 } } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    wait_open_all(&members, "orders").await;

    for i in 0..18 {
        let (st, resp) = put_json(
            &members[i % 3].app,
            &format!("/orders/_doc/m-{i}"),
            json!({ "n": i }),
        )
        .await;
        assert!(st.is_success(), "write m-{i}: {st} {resp}");
    }

    // Remove a follower node `victim`.
    let victim = (0..3).find(|i| *i != leader).unwrap();
    let victim_id = members[victim].handle.node_id().to_string();
    let orphaned_shard = members[leader].engine.shards_owned_by("orders", &victim_id)[0];

    let effect = propose_retrying(
        &members[leader].handle,
        ClusterCommand::RemoveNode {
            node_id: victim_id.clone(),
        },
    )
    .await;
    assert_eq!(effect, ApplyEffect::Applied);
    stop(&mut members[victim]).await;

    let survivors: Vec<usize> = (0..3).filter(|i| *i != victim).collect();
    tokio::time::timeout(HANG_GUARD, async {
        loop {
            let ok = survivors.iter().all(|&i| {
                let m = &members[i];
                !m.handle.members().contains(&victim_id)
                    && m.engine.shard_primary("orders", orphaned_shard).as_deref()
                        != Some(victim_id.as_str())
                    && !m.engine.shard_adopting("orders", orphaned_shard)
                    && (0..3u32).all(|s| {
                        let reps = m.engine.replica_nodes("orders", s);
                        reps.len() == 1 && !reps.contains(&victim_id)
                    })
            });
            if ok {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("RemoveNode re-placed orphaned primaries and replicas onto surviving nodes");

    // All 18 documents remain readable and searchable on surviving nodes.
    let (st, search) = post_json(
        &members[survivors[0]].app,
        "/orders/_search",
        json!({ "query": { "match_all": {} }, "size": 0 }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{search}");
    assert_eq!(search["hits"]["total"]["value"], 18, "{search}");

    // Now create an index with number_of_replicas=2 on the 2-node cluster (capped at 1 replica),
    // then add a brand-new node `n4` and verify `n4` immediately receives the under-replicated shards!
    let cur_leader = survivors
        .iter()
        .copied()
        .find(|&i| members[i].handle.is_leader())
        .unwrap_or(survivors[0]);
    let (st, body) = put_json(
        &members[cur_leader].app,
        "/catalog",
        json!({ "settings": { "index": { "number_of_replicas": 2 } } }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    for &i in &survivors {
        tokio::time::timeout(HANG_GUARD, async {
            while members[i].engine.get_index("catalog").is_err() {
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("catalog open on survivor");
    }
    for i in 0..8 {
        let (st, resp) = put_json(
            &members[cur_leader].app,
            &format!("/catalog/_doc/c-{i}"),
            json!({ "n": i }),
        )
        .await;
        assert!(st.is_success(), "write c-{i}: {st} {resp}");
    }
    assert_eq!(
        members[cur_leader]
            .engine
            .placed_replica_nodes("catalog", 0)
            .len(),
        1
    );

    let survivor_ids: Vec<String> = survivors
        .iter()
        .map(|&i| members[i].handle.node_id().to_string())
        .collect();
    let n4 = start_member("n4", survivor_ids, bus.clone(), None).await;
    let effect = propose_retrying(
        &members[cur_leader].handle,
        ClusterCommand::AddNode {
            node_id: "n4".to_string(),
            address: "127.0.0.1:9394".to_string(),
        },
    )
    .await;
    assert_eq!(effect, ApplyEffect::Applied);

    // Wait for n4 to receive the log, open `catalog` + replica stores, backfill, and join in-sync.
    tokio::time::timeout(HANG_GUARD, async {
        loop {
            let n4_in_sync = (0..2u32).all(|s| {
                members[cur_leader]
                    .engine
                    .replica_nodes("catalog", s)
                    .iter()
                    .any(|id| id == "n4")
            });
            if n4_in_sync && n4.handle.members().contains(&"n4".to_string()) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("AddNode placed under-replicated shards on n4 and backfilled them into sync");

    let _ = n4.shutdown.send(true);
    for m in &members {
        let _ = m.shutdown.send(true);
    }
}

// ── Item 5: Shard relocation via POST /_cluster/reroute (`move`) ────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cluster_reroute_move_relocates_primary_and_replica_safely() {
    let (_bus, members) = ring_with(&["n1", "n2", "n3"], None).await;
    let leader = wait_leader(&members).await;

    let (status, body) = put_json(
        &members[leader].app,
        "/orders",
        json!({ "settings": { "index": { "number_of_replicas": 1 } } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    wait_open_all(&members, "orders").await;

    for i in 0..30 {
        let (st, resp) = put_json(
            &members[i % 3].app,
            &format!("/orders/_doc/r-{i}?refresh=true"),
            json!({ "title": format!("item {i}"), "n": i }),
        )
        .await;
        assert!(st.is_success(), "write r-{i}: {st} {resp}");
    }

    // Pick shard 0: find its primary, its replica, and the 3rd node that holds neither.
    let shard = 0u32;
    let from_node = members[leader]
        .engine
        .shard_primary("orders", shard)
        .expect("primary");
    let rep_node = members[leader].engine.replica_nodes("orders", shard)[0].clone();
    let to_node = members
        .iter()
        .map(|m| m.handle.node_id().to_string())
        .find(|id| id != &from_node && id != &rep_node)
        .expect("third node");

    // dry_run validates without mutating.
    let (st, resp) = post_json(
        &members[leader].app,
        "/_cluster/reroute?dry_run=true&explain=true",
        json!({
            "commands": [{
                "move": { "index": "orders", "shard": shard, "from_node": from_node, "to_node": to_node }
            }]
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{resp}");
    assert_eq!(resp["dry_run"], true);
    assert_eq!(
        members[leader]
            .engine
            .shard_primary("orders", shard)
            .as_deref(),
        Some(from_node.as_str()),
        "dry_run must not change ownership"
    );

    // Invalid move to a node that already holds a copy is refused with 400.
    let (st, resp) = post_json(
        &members[leader].app,
        "/_cluster/reroute",
        json!({
            "commands": [{
                "move": { "index": "orders", "shard": shard, "from_node": from_node, "to_node": rep_node }
            }]
        }),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{resp}");

    // Execute real primary relocation: from_node -> to_node.
    let (st, resp) = post_json(
        &members[leader].app,
        "/_cluster/reroute?explain=true",
        json!({
            "commands": [{
                "move": { "index": "orders", "shard": shard, "from_node": from_node, "to_node": to_node }
            }]
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "primary move failed: {resp}");
    assert_eq!(resp["acknowledged"], true);

    // Wait for every member to apply the relocation and finish adoption/retirement.
    tokio::time::timeout(HANG_GUARD, async {
        loop {
            let done = members.iter().all(|m| {
                m.engine.shard_primary("orders", shard).as_deref() == Some(to_node.as_str())
                    && !m.engine.shard_adopting("orders", shard)
            });
            if done {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("primary relocation settled on all members");

    // Every document is readable from every member and search counts exact 30 (no duplicates!).
    for m in &members {
        for i in 0..30 {
            let (st, doc) = get(&m.app, &format!("/orders/_doc/r-{i}")).await;
            assert_eq!(
                st,
                StatusCode::OK,
                "GET r-{i} on {}: {doc}",
                m.handle.node_id()
            );
        }
        let (st, search) = post_json(
            &m.app,
            "/orders/_search",
            json!({ "query": { "match_all": {} }, "size": 0 }),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{search}");
        assert_eq!(
            search["hits"]["total"]["value"], 30,
            "relocation must neither lose nor duplicate documents: {search}"
        );
    }

    // Now relocate the replica of shard 0 from `rep_node` to `from_node`.
    let (st, resp) = post_json(
        &members[leader].app,
        "/_cluster/reroute",
        json!({
            "commands": [{
                "move": { "index": "orders", "shard": shard, "from_node": rep_node, "to_node": from_node }
            }]
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "replica move failed: {resp}");

    tokio::time::timeout(HANG_GUARD, async {
        loop {
            let done = members.iter().all(|m| {
                m.engine.replica_nodes("orders", shard) == vec![from_node.clone()]
                    && m.engine.placed_replica_nodes("orders", shard) == vec![from_node.clone()]
            });
            if done {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("replica relocation settled on all members");

    // The retired replica's store on `rep_node` must be dropped.
    let rep_idx = members
        .iter()
        .position(|m| m.handle.node_id() == rep_node)
        .unwrap();
    let store = xerj_cluster::replica_index_name("orders", shard).unwrap();
    assert!(
        members[rep_idx].engine.get_index(&store).is_err(),
        "retired replica store must be dropped"
    );

    for m in &members {
        let _ = m.shutdown.send(true);
    }
}

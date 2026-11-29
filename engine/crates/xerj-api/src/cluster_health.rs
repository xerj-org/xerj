//! Shard-aware cluster health for a node that is part of a Raft ring.
//!
//! Single-node health (no cluster handle attached) does not use this module:
//! there every configured replica is unassigned by construction, and
//! `es_compat::cluster_health_inner` keeps that behaviour byte-identical.
//!
//! In cluster mode an index created through the replicated shard plan has a
//! primary and placed replicas per shard (`ShardRouter`), and an in-sync set
//! that shrinks when a replica misses an acknowledged write. Health reads
//! those, plus one probe per member:
//!
//! - a primary is **active** when its node answers the probe *and* reports
//!   the index open;
//! - a replica is **active** when it is in the in-sync set, its node answers,
//!   *and* that node reports the replica store open;
//! - every other configured copy is **unassigned**.
//!
//! Status follows Elasticsearch's definition (read for semantics only, ES is
//! licence-incompatible and nothing is copied): red when any primary is not
//! active, yellow when every primary is active but some replica is not,
//! green otherwise.
//!
//! The probe is [`ShardOp::Ping`] over the same shard RPC path documents
//! use. It names the stores the plan expects on that member, and the member
//! answers with the ones it has open ([`xerj_engine::Engine::serves_store`]).
//! An answer alone only means the member's shard RPC handler is up, which
//! is what `number_of_nodes` counts; a copy counts as active only when its
//! store is in the answer, so a store that failed to open, or a create the
//! member has not applied yet, is unassigned. It is not a Raft membership
//! signal: Raft membership is static (no joint consensus yet).
//!
//! Health is the view of the node that answers the request: liveness comes
//! from its own probes and the in-sync set from its own router. During a
//! partition, or while a node's applied log lags, two members can report
//! different statuses at the same moment.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::Duration;

use serde_json::Value;
use xerj_cluster::ShardOp;

use crate::state::AppState;

/// How long one member gets to answer the liveness probe. A member that has
/// stopped is usually refused at once; this bounds a member that hangs.
pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_millis(1_000);

/// Which members answered the probe, and which of the probed stores each
/// one reported open.
#[derive(Debug, Clone, Default)]
pub(crate) struct Liveness {
    live: HashMap<String, bool>,
    open: HashMap<String, HashSet<String>>,
}

impl Liveness {
    pub(crate) fn is_live(&self, node: &str) -> bool {
        self.live.get(node).copied().unwrap_or(false)
    }

    /// `node` answered the probe and reported `store` open: it holds a copy
    /// that can serve now.
    pub(crate) fn has_open(&self, node: &str, store: &str) -> bool {
        self.is_live(node) && self.open.get(node).is_some_and(|s| s.contains(store))
    }

    /// Members that were probed and did not answer, sorted.
    pub(crate) fn unreachable(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .live
            .iter()
            .filter(|(_, live)| !**live)
            .map(|(node, _)| node.clone())
            .collect();
        out.sort();
        out
    }

    /// Members that answered (this node included).
    pub(crate) fn live_count(&self) -> u32 {
        self.live.values().filter(|live| **live).count() as u32
    }
}

/// Health of one shard of a planned index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ShardHealth {
    pub shard: u32,
    pub primary_active: bool,
    pub active_replicas: u32,
    pub unassigned_replicas: u32,
}

impl ShardHealth {
    pub(crate) fn status(&self) -> &'static str {
        if !self.primary_active {
            "red"
        } else if self.unassigned_replicas > 0 {
            "yellow"
        } else {
            "green"
        }
    }
}

/// Health of one index that has a shard plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlannedIndexHealth {
    pub number_of_replicas: u32,
    pub shards: Vec<ShardHealth>,
}

impl PlannedIndexHealth {
    pub(crate) fn number_of_shards(&self) -> u32 {
        self.shards.len() as u32
    }
    pub(crate) fn active_primary_shards(&self) -> u32 {
        self.shards.iter().filter(|s| s.primary_active).count() as u32
    }
    pub(crate) fn active_shards(&self) -> u32 {
        self.active_primary_shards() + self.shards.iter().map(|s| s.active_replicas).sum::<u32>()
    }
    pub(crate) fn unassigned_primary_shards(&self) -> u32 {
        self.number_of_shards() - self.active_primary_shards()
    }
    pub(crate) fn unassigned_replica_shards(&self) -> u32 {
        self.shards.iter().map(|s| s.unassigned_replicas).sum()
    }
    pub(crate) fn status(&self) -> &'static str {
        worst_status(self.shards.iter().map(ShardHealth::status))
    }
}

/// The worst of `statuses` (`red` > `yellow` > `green`); `green` when empty.
pub(crate) fn worst_status<'a>(statuses: impl IntoIterator<Item = &'a str>) -> &'static str {
    let mut worst = "green";
    for status in statuses {
        match status {
            "red" => return "red",
            "yellow" => worst = "yellow",
            _ => {}
        }
    }
    worst
}

/// `0` green, `1` yellow, `2` red, `None` for anything else.
pub(crate) fn status_rank(status: &str) -> Option<u8> {
    match status.trim().to_ascii_lowercase().as_str() {
        "green" => Some(0),
        "yellow" => Some(1),
        "red" => Some(2),
        _ => None,
    }
}

/// `true` for the hidden per-shard replica stores (`.xerj_replica_<index>_<shard>`).
/// They are copies of a user index, accounted as that index's replicas, not
/// indices of their own.
pub(crate) fn is_replica_store(name: &str) -> bool {
    name.starts_with(".xerj_replica_")
}

/// `index.number_of_replicas` as stored in the index settings, if present.
pub(crate) fn configured_replicas(state: &AppState, index: &str) -> Option<u32> {
    state.engine.index_settings.get(index).and_then(|v| {
        v.get("index")
            .and_then(|ix| ix.get("number_of_replicas"))
            .or_else(|| v.get("number_of_replicas"))
            .and_then(|n| match n {
                Value::Number(x) => x.as_u64(),
                Value::String(s) => s.parse::<u64>().ok(),
                _ => None,
            })
            .map(|n| n.min(u32::MAX as u64) as u32)
    })
}

/// The stores the shard plans of `indices` expect on each node: the user
/// index for every primary it holds, the replica store for every placed
/// replica. Every ring member is listed, with no stores when it holds none.
fn expected_stores(
    state: &AppState,
    members: Vec<String>,
    indices: &[String],
) -> BTreeMap<String, BTreeSet<String>> {
    let mut nodes: BTreeMap<String, BTreeSet<String>> =
        members.into_iter().map(|m| (m, BTreeSet::new())).collect();
    for index in indices.iter().filter(|i| !is_replica_store(i)) {
        for copies in state.engine.cluster_shard_copies(index).unwrap_or_default() {
            if let Some(primary) = copies.primary {
                nodes.entry(primary).or_default().insert(index.clone());
            }
            let replica_store = xerj_cluster::replica_index_name(index, copies.shard);
            for replica in copies.placed_replicas {
                let stores = nodes.entry(replica).or_default();
                if let Some(name) = &replica_store {
                    stores.insert(name.clone());
                }
            }
        }
    }
    nodes
}

/// The `open` list of a Ping answer. A body without one reports no store.
fn open_stores_in(body: &str) -> HashSet<String> {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| {
            v.get("open").and_then(Value::as_array).map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
        })
        .unwrap_or_default()
}

/// Probe every ring member, plus any node named by the plans of `indices`,
/// in parallel, asking each which of its planned stores it has open. This
/// node answers for itself without a round trip. `None` when this node has
/// no cluster handle.
pub(crate) async fn probe_members(state: &AppState, indices: &[String]) -> Option<Liveness> {
    let handle = state.engine.cluster_handle()?;
    let me = handle.node_id().to_string();
    let nodes = expected_stores(state, handle.members(), indices);
    let mut live = HashMap::new();
    let mut open = HashMap::new();
    let mut probes = tokio::task::JoinSet::new();
    for (node, stores) in nodes {
        if node == me {
            let mine: HashSet<String> = stores
                .into_iter()
                .filter(|s| state.engine.serves_store(s))
                .collect();
            live.insert(node.clone(), true);
            open.insert(node, mine);
            continue;
        }
        let handle = handle.clone();
        probes.spawn(async move {
            let op = ShardOp::Ping {
                stores: stores.into_iter().collect(),
            };
            let answered = tokio::time::timeout(PROBE_TIMEOUT, handle.shard_call(&node, op)).await;
            match answered {
                Ok(Ok(r)) if (200..300).contains(&r.status) => {
                    (node, true, open_stores_in(&r.body))
                }
                _ => (node, false, HashSet::new()),
            }
        });
    }
    while let Some(joined) = probes.join_next().await {
        if let Ok((node, ok, stores)) = joined {
            live.insert(node.clone(), ok);
            open.insert(node, stores);
        }
    }
    Some(Liveness { live, open })
}

/// Shard-aware health of `index`, or `None` when it has no shard plan.
pub(crate) fn planned_index_health(
    state: &AppState,
    index: &str,
    liveness: &Liveness,
) -> Option<PlannedIndexHealth> {
    let copies = state.engine.cluster_shard_copies(index)?;
    let configured = configured_replicas(state, index);
    let mut number_of_replicas = configured.unwrap_or(0);
    let shards = copies
        .into_iter()
        .map(|c| {
            // An index whose settings do not record a replica count still
            // has the replicas the plan placed.
            let wanted = configured.unwrap_or(c.placed_replicas.len() as u32);
            number_of_replicas = number_of_replicas.max(wanted);
            let primary_active = c
                .primary
                .as_deref()
                .is_some_and(|p| liveness.has_open(p, index));
            let replica_store = xerj_cluster::replica_index_name(index, c.shard);
            let active = c
                .in_sync_replicas
                .iter()
                .filter(|r| {
                    replica_store
                        .as_deref()
                        .is_some_and(|store| liveness.has_open(r, store))
                })
                .count() as u32;
            let active_replicas = active.min(wanted);
            ShardHealth {
                shard: c.shard,
                primary_active,
                active_replicas,
                unassigned_replicas: wanted - active_replicas,
            }
        })
        .collect();
    Some(PlannedIndexHealth {
        number_of_replicas,
        shards,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shard(primary_active: bool, active: u32, unassigned: u32) -> ShardHealth {
        ShardHealth {
            shard: 0,
            primary_active,
            active_replicas: active,
            unassigned_replicas: unassigned,
        }
    }

    #[test]
    fn status_is_red_on_a_dead_primary_and_yellow_on_a_missing_replica() {
        let green = PlannedIndexHealth {
            number_of_replicas: 1,
            shards: vec![shard(true, 1, 0), shard(true, 1, 0)],
        };
        assert_eq!(green.status(), "green");
        assert_eq!(green.active_shards(), 4);
        assert_eq!(green.unassigned_primary_shards(), 0);

        let yellow = PlannedIndexHealth {
            number_of_replicas: 1,
            shards: vec![shard(true, 0, 1), shard(true, 1, 0)],
        };
        assert_eq!(yellow.status(), "yellow");
        assert_eq!(yellow.unassigned_replica_shards(), 1);

        let red = PlannedIndexHealth {
            number_of_replicas: 1,
            shards: vec![shard(false, 1, 0), shard(true, 0, 1)],
        };
        assert_eq!(red.status(), "red");
        assert_eq!(red.active_primary_shards(), 1);
        assert_eq!(red.unassigned_primary_shards(), 1);
        assert_eq!(red.active_shards(), 2);
    }

    #[test]
    fn status_rank_orders_green_yellow_red() {
        assert_eq!(status_rank("green"), Some(0));
        assert_eq!(status_rank(" YELLOW "), Some(1));
        assert_eq!(status_rank("red"), Some(2));
        assert_eq!(status_rank("blue"), None);
        assert_eq!(worst_status(["green", "yellow"]), "yellow");
        assert_eq!(worst_status(["yellow", "red", "green"]), "red");
        assert_eq!(worst_status([]), "green");
    }
}

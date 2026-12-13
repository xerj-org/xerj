//! Cluster metadata store.
//!
//! [`ClusterMetadata`] is the state machine that Raft log entries are applied to.
//! It holds the authoritative cluster-wide view of indices, nodes, and shard
//! assignments — updated only by applying committed [`ClusterCommand`]s in log order.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::raft::ClusterCommand;

// ── Node state ───────────────────────────────────────────────────────────────

/// Life-cycle state of a cluster node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum NodeState {
    /// Actively accepting reads and writes.
    Active,
    /// Gracefully draining — new shards won't be assigned here.
    Draining,
    /// Unreachable or removed from the cluster.
    Down,
}

impl std::fmt::Display for NodeState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NodeState::Active => write!(f, "active"),
            NodeState::Draining => write!(f, "draining"),
            NodeState::Down => write!(f, "down"),
        }
    }
}

// ── Data types ───────────────────────────────────────────────────────────────

/// Information about a data node registered in the cluster.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeInfo {
    /// Unique node identifier (UUID or configured name).
    pub id: String,
    /// `host:port` reachable by other nodes.
    pub address: String,
    /// Current life-cycle state.
    pub state: NodeState,
}

/// Metadata about a single index stored in the cluster.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexMetadata {
    /// Index name.
    pub name: String,
    /// JSON-serialized schema / mapping definition.
    pub schema_json: String,
    /// Number of primary shards.
    pub num_shards: u32,
    /// Desired number of replica copies per primary shard.
    #[serde(default)]
    pub num_replicas: u32,
    /// Unix timestamp (seconds since epoch) of index creation.
    pub created_at: u64,
}

// ── Cluster metadata store ───────────────────────────────────────────────────

/// The replicated cluster state machine.
///
/// Every node in the cluster maintains an identical copy of this structure
/// by applying committed Raft log entries in strict log-index order.
///
/// # Consistency guarantee
///
/// Because entries are applied in commit order and Raft's log-matching property
/// guarantees identical committed prefixes, all live nodes converge to the same
/// `ClusterMetadata` state for any given log index.
#[derive(Debug, Clone, Default)]
pub struct ClusterMetadata {
    /// All indices known to the cluster.
    pub indices: HashMap<String, IndexMetadata>,

    /// All data nodes registered in the cluster.
    pub nodes: HashMap<String, NodeInfo>,

    /// Shard → node assignment table.
    /// Key: `(index_name, shard_number)`, value: `node_id` of the primary.
    pub shard_assignments: HashMap<(String, u32), String>,

    /// Shard → replica node assignments (excluding the primary).
    /// Key: `(index_name, shard_number)`, value: list of replica `node_id`s.
    pub replica_assignments: HashMap<(String, u32), Vec<String>>,

    /// Arbitrary configuration key-value store replicated via Raft.
    pub config: HashMap<String, String>,

    /// Last applied log index (for idempotency checks).
    pub last_applied_index: u64,
}

impl ClusterMetadata {
    /// Create an empty metadata store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Apply a committed [`ClusterCommand`] at `log_index`.
    ///
    /// Commands are idempotent — re-applying the same `log_index` is a no-op.
    /// They must be applied in strictly increasing index order.
    pub fn apply(&mut self, log_index: u64, command: &ClusterCommand) {
        if log_index <= self.last_applied_index {
            warn!(
                log_index,
                last_applied = self.last_applied_index,
                "Ignoring already-applied log entry"
            );
            return;
        }

        let command = command.as_metadata();
        match command {
            ClusterCommand::CreateIndex { name, schema_json } => {
                self.apply_create_index(name, schema_json);
            }
            ClusterCommand::DeleteIndex { name } => {
                self.apply_delete_index(name);
            }
            ClusterCommand::UpdateMapping {
                index,
                mapping_json,
            } => {
                self.apply_update_mapping(index, mapping_json);
            }
            ClusterCommand::AssignShard {
                index,
                shard,
                node_id,
            } => {
                self.apply_assign_shard(index, *shard, node_id);
            }
            ClusterCommand::AddNode { node_id, address } => {
                self.apply_add_node(node_id, address);
            }
            ClusterCommand::RemoveNode { node_id } => {
                self.apply_remove_node(node_id);
            }
            ClusterCommand::UpdateConfig { key, value } => {
                self.apply_update_config(key, value);
            }
            ClusterCommand::UpdateIndexSettings {
                index,
                settings_json,
            } => {
                // The engine applier merges this into the live index. The
                // metadata store keeps the latest body so a reader of the
                // replicated state can see what was last committed.
                info!(index = %index, "Applying UpdateIndexSettings");
                self.config
                    .insert(format!("index_settings:{index}"), settings_json.clone());
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(settings_json) {
                    if val.pointer("/index/number_of_replicas").is_some()
                        || val.get("number_of_replicas").is_some()
                        || val.get("index.number_of_replicas").is_some()
                    {
                        let replicas = crate::shard::number_of_replicas_from_settings(&val);
                        if let Some(meta) = self.indices.get_mut(index) {
                            meta.num_replicas = replicas;
                        }
                    }
                }
            }
            ClusterCommand::SetShardInSync {
                index,
                shard,
                nodes,
            } => {
                let mut nodes = nodes.clone();
                nodes.sort();
                nodes.dedup();
                info!(index = %index, shard, replicas = ?nodes, "Applying SetShardInSync");
                self.config
                    .insert(format!("shard_in_sync:{index}:{shard}"), nodes.join(","));
            }
            ClusterCommand::AssignReplica {
                index,
                shard,
                node_id,
            } => {
                self.apply_assign_replica(index, *shard, node_id);
            }
            ClusterCommand::RemoveReplica {
                index,
                shard,
                node_id,
            } => {
                self.apply_remove_replica(index, *shard, node_id);
            }
            ClusterCommand::RelocateShard {
                index,
                shard,
                from_node,
                to_node,
            } => {
                self.apply_relocate_shard(index, *shard, from_node, to_node);
            }
            ClusterCommand::ClientMetadata { .. } => {
                warn!("nested ClientMetadata wrapper; not applied");
            }
            // A leader's term-start entry carries no metadata.
            ClusterCommand::Noop => {}
        }

        self.last_applied_index = log_index;
    }

    // ── Command handlers ─────────────────────────────────────────────────────

    fn apply_create_index(&mut self, name: &str, schema_json: &str) {
        if self.indices.contains_key(name) {
            warn!(index = %name, "CreateIndex: index already exists, skipping");
            return;
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);

        let num_replicas = serde_json::from_str::<serde_json::Value>(schema_json)
            .ok()
            .map(|v| {
                let from_idx = v
                    .get("index_settings")
                    .map(crate::shard::number_of_replicas_from_settings)
                    .unwrap_or(0);
                let from_settings = v
                    .get("settings")
                    .map(crate::shard::number_of_replicas_from_settings)
                    .unwrap_or(0);
                from_idx.max(from_settings)
            })
            .unwrap_or(0);

        info!(index = %name, "Applying CreateIndex");
        self.indices.insert(
            name.to_string(),
            IndexMetadata {
                name: name.to_string(),
                schema_json: schema_json.to_string(),
                num_shards: 1, // widened by the shard plan below, when one is present
                num_replicas,
                created_at: now,
            },
        );
        // The plan rides in the same log entry as the create, so the index
        // and its owners become visible together. A schema with no plan
        // (older entries, tests) leaves the table empty.
        for assignment in crate::shard::shard_plan_from_schema_json(schema_json) {
            self.apply_assign_shard(name, assignment.shard, &assignment.node_id);
            for replica in assignment.replicas {
                self.apply_assign_replica(name, assignment.shard, &replica);
            }
        }
    }

    fn apply_delete_index(&mut self, name: &str) {
        if self.indices.remove(name).is_none() {
            warn!(index = %name, "DeleteIndex: index not found, skipping");
            return;
        }
        // Clean up shard assignments for this index
        self.shard_assignments.retain(|(idx, _), _| idx != name);
        self.replica_assignments.retain(|(idx, _), _| idx != name);
        let in_sync_prefix = format!("shard_in_sync:{name}:");
        self.config
            .retain(|key, _| !key.starts_with(&in_sync_prefix));
        info!(index = %name, "Applying DeleteIndex");
    }

    fn apply_update_mapping(&mut self, index: &str, mapping_json: &str) {
        if let Some(meta) = self.indices.get_mut(index) {
            info!(index = %index, "Applying UpdateMapping");
            meta.schema_json = mapping_json.to_string();
        } else {
            warn!(index = %index, "UpdateMapping: index not found");
        }
    }

    fn apply_assign_shard(&mut self, index: &str, shard: u32, node_id: &str) {
        info!(index = %index, shard, node = %node_id, "Applying AssignShard");
        let key = (index.to_string(), shard);
        self.shard_assignments
            .insert(key.clone(), node_id.to_string());
        if let Some(replicas) = self.replica_assignments.get_mut(&key) {
            replicas.retain(|r| r != node_id);
        }

        // Update num_shards on the index if needed
        if let Some(meta) = self.indices.get_mut(index) {
            if shard + 1 > meta.num_shards {
                meta.num_shards = shard + 1;
            }
        }
    }

    fn apply_assign_replica(&mut self, index: &str, shard: u32, node_id: &str) {
        let key = (index.to_string(), shard);
        if self.shard_assignments.get(&key).map(String::as_str) == Some(node_id) {
            return;
        }
        info!(index = %index, shard, node = %node_id, "Applying AssignReplica");
        let replicas = self.replica_assignments.entry(key).or_default();
        if !replicas.iter().any(|r| r == node_id) {
            replicas.push(node_id.to_string());
        }
    }

    fn apply_remove_replica(&mut self, index: &str, shard: u32, node_id: &str) {
        info!(index = %index, shard, node = %node_id, "Applying RemoveReplica");
        let key = (index.to_string(), shard);
        if let Some(replicas) = self.replica_assignments.get_mut(&key) {
            replicas.retain(|r| r != node_id);
        }
    }

    fn apply_relocate_shard(&mut self, index: &str, shard: u32, from_node: &str, to_node: &str) {
        if from_node == to_node {
            return;
        }
        let key = (index.to_string(), shard);
        if self.shard_assignments.get(&key).map(String::as_str) == Some(from_node) {
            info!(
                index = %index,
                shard,
                from = %from_node,
                to = %to_node,
                "Applying RelocateShard (primary)"
            );
            self.shard_assignments
                .insert(key.clone(), to_node.to_string());
            if let Some(replicas) = self.replica_assignments.get_mut(&key) {
                replicas.retain(|r| r != to_node);
            }
        } else if self
            .replica_assignments
            .get(&key)
            .is_some_and(|replicas| replicas.iter().any(|r| r == from_node))
        {
            info!(
                index = %index,
                shard,
                from = %from_node,
                to = %to_node,
                "Applying RelocateShard (replica)"
            );
            if let Some(replicas) = self.replica_assignments.get_mut(&key) {
                replicas.retain(|r| r != from_node);
                if self.shard_assignments.get(&key).map(String::as_str) != Some(to_node)
                    && !replicas.iter().any(|r| r == to_node)
                {
                    replicas.push(to_node.to_string());
                }
            }
        } else {
            warn!(
                index = %index,
                shard,
                from = %from_node,
                to = %to_node,
                "RelocateShard: source node does not hold shard, ignoring"
            );
        }
    }

    fn apply_add_node(&mut self, node_id: &str, address: &str) {
        info!(node = %node_id, address, "Applying AddNode");
        self.nodes.insert(
            node_id.to_string(),
            NodeInfo {
                id: node_id.to_string(),
                address: address.to_string(),
                state: NodeState::Active,
            },
        );
        // Make the newly active node immediately eligible for any unowned
        // primaries or under-replicated shards.
        let mut index_names: Vec<String> = self.indices.keys().cloned().collect();
        index_names.sort();
        for index in index_names {
            let (num_shards, desired_replicas) = match self.indices.get(&index) {
                Some(m) => (m.num_shards, m.num_replicas as usize),
                None => continue,
            };
            // Only rebalance indices that already have a shard plan in metadata.
            let has_plan = (0..num_shards).any(|s| {
                self.shard_assignments.contains_key(&(index.clone(), s))
                    || self.replica_assignments.contains_key(&(index.clone(), s))
            });
            if !has_plan {
                continue;
            }
            for shard in 0..num_shards {
                let key = (index.clone(), shard);
                if !self.shard_assignments.contains_key(&key) {
                    self.apply_assign_shard(&index, shard, node_id);
                } else if desired_replicas > 0 {
                    let is_primary =
                        self.shard_assignments.get(&key).map(String::as_str) == Some(node_id);
                    let replicas = self
                        .replica_assignments
                        .get(&key)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);
                    if !is_primary
                        && replicas.len() < desired_replicas
                        && !replicas.iter().any(|r| r == node_id)
                    {
                        self.apply_assign_replica(&index, shard, node_id);
                    }
                }
            }
        }
    }

    fn apply_remove_node(&mut self, node_id: &str) {
        if let Some(info) = self.nodes.get_mut(node_id) {
            info!(node = %node_id, "Applying RemoveNode — marking Down");
            info.state = NodeState::Down;
        } else {
            warn!(node = %node_id, "RemoveNode: node not found");
        }

        let mut surviving: Vec<String> = self
            .nodes
            .values()
            .filter(|n| n.state == NodeState::Active && n.id != node_id)
            .map(|n| n.id.clone())
            .collect();
        surviving.sort();

        // 1. Re-place orphaned primaries held by `node_id`.
        let mut orphaned_primaries: Vec<(String, u32)> = self
            .shard_assignments
            .iter()
            .filter(|(_, owner)| owner.as_str() == node_id)
            .map(|((idx, s), _)| (idx.clone(), *s))
            .collect();
        orphaned_primaries.sort();
        for (index, shard) in orphaned_primaries {
            let key = (index.clone(), shard);
            let promoted = self
                .replica_assignments
                .get(&key)
                .and_then(|reps| {
                    let mut cands: Vec<String> = reps
                        .iter()
                        .filter(|r| surviving.contains(r))
                        .cloned()
                        .collect();
                    cands.sort();
                    cands.into_iter().next()
                })
                .or_else(|| self.least_loaded_node(&index, &surviving, &[]));
            if let Some(target) = promoted {
                self.apply_assign_shard(&index, shard, &target);
            } else {
                self.shard_assignments.remove(&key);
            }
        }

        // 2. Remove `node_id` from all replica lists.
        for replicas in self.replica_assignments.values_mut() {
            replicas.retain(|r| r != node_id);
        }

        // 3. Re-place replacement replicas for any under-replicated shards.
        if !surviving.is_empty() {
            let mut index_names: Vec<String> = self.indices.keys().cloned().collect();
            index_names.sort();
            for index in index_names {
                let (num_shards, desired_replicas) = match self.indices.get(&index) {
                    Some(m) => (m.num_shards, m.num_replicas as usize),
                    None => continue,
                };
                if desired_replicas == 0 {
                    continue;
                }
                for shard in 0..num_shards {
                    let key = (index.clone(), shard);
                    let Some(primary) = self.shard_assignments.get(&key).cloned() else {
                        continue;
                    };
                    loop {
                        let current_replicas = self
                            .replica_assignments
                            .get(&key)
                            .cloned()
                            .unwrap_or_default();
                        if current_replicas.len() >= desired_replicas {
                            break;
                        }
                        let mut exclude = current_replicas;
                        exclude.push(primary.clone());
                        let Some(target) = self.least_loaded_node(&index, &surviving, &exclude)
                        else {
                            break;
                        };
                        self.apply_assign_replica(&index, shard, &target);
                    }
                }
            }
        }
    }

    fn least_loaded_node(
        &self,
        index: &str,
        candidates: &[String],
        exclude: &[String],
    ) -> Option<String> {
        candidates
            .iter()
            .filter(|id| !exclude.iter().any(|e| e == *id))
            .min_by_key(|id| {
                let primaries = self
                    .shard_assignments
                    .iter()
                    .filter(|((idx, _), owner)| idx == index && *owner == *id)
                    .count();
                let replicas = self
                    .replica_assignments
                    .iter()
                    .filter(|((idx, _), reps)| idx == index && reps.iter().any(|r| r == *id))
                    .count();
                (primaries + replicas, (*id).clone())
            })
            .cloned()
    }

    fn apply_update_config(&mut self, key: &str, value: &str) {
        info!(key, value, "Applying UpdateConfig");
        self.config.insert(key.to_string(), value.to_string());
    }

    // ── Query helpers ─────────────────────────────────────────────────────────

    /// Nodes in `Active` state.
    pub fn active_nodes(&self) -> Vec<&NodeInfo> {
        self.nodes
            .values()
            .filter(|n| n.state == NodeState::Active)
            .collect()
    }

    /// Node responsible for a given shard of an index, if assigned.
    pub fn shard_node(&self, index: &str, shard: u32) -> Option<&str> {
        self.shard_assignments
            .get(&(index.to_string(), shard))
            .map(String::as_str)
    }

    /// Replica nodes assigned to a given shard of an index.
    pub fn shard_replicas(&self, index: &str, shard: u32) -> Vec<&str> {
        self.replica_assignments
            .get(&(index.to_string(), shard))
            .map(|reps| reps.iter().map(String::as_str).collect())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::raft::ClusterCommand;

    #[test]
    fn test_create_and_delete_index() {
        let mut meta = ClusterMetadata::new();

        meta.apply(
            1,
            &ClusterCommand::CreateIndex {
                name: "logs".to_string(),
                schema_json: r#"{"properties":{}}"#.to_string(),
            },
        );
        assert!(meta.indices.contains_key("logs"));

        // Duplicate create is a no-op
        meta.apply(
            2,
            &ClusterCommand::CreateIndex {
                name: "logs".to_string(),
                schema_json: "{}".to_string(),
            },
        );
        assert_eq!(
            meta.indices["logs"].schema_json, r#"{"properties":{}}"#,
            "duplicate create should not overwrite schema"
        );

        meta.apply(
            3,
            &ClusterCommand::DeleteIndex {
                name: "logs".to_string(),
            },
        );
        assert!(!meta.indices.contains_key("logs"));
    }

    #[test]
    fn test_add_remove_node() {
        let mut meta = ClusterMetadata::new();

        meta.apply(
            1,
            &ClusterCommand::AddNode {
                node_id: "n1".to_string(),
                address: "10.0.0.1:9200".to_string(),
            },
        );
        assert_eq!(meta.nodes["n1"].state, NodeState::Active);

        meta.apply(
            2,
            &ClusterCommand::RemoveNode {
                node_id: "n1".to_string(),
            },
        );
        assert_eq!(meta.nodes["n1"].state, NodeState::Down);

        assert!(
            meta.active_nodes().is_empty(),
            "no active nodes after removal"
        );
    }

    #[test]
    fn test_shard_assignment() {
        let mut meta = ClusterMetadata::new();

        meta.apply(
            1,
            &ClusterCommand::CreateIndex {
                name: "products".to_string(),
                schema_json: "{}".to_string(),
            },
        );
        meta.apply(
            2,
            &ClusterCommand::AssignShard {
                index: "products".to_string(),
                shard: 0,
                node_id: "n1".to_string(),
            },
        );

        assert_eq!(meta.shard_node("products", 0), Some("n1"));
        assert_eq!(meta.indices["products"].num_shards, 1);
    }

    #[test]
    fn test_idempotent_apply() {
        let mut meta = ClusterMetadata::new();
        let cmd = ClusterCommand::UpdateConfig {
            key: "replica_count".to_string(),
            value: "2".to_string(),
        };

        meta.apply(1, &cmd);
        assert_eq!(meta.config["replica_count"], "2");

        // Re-apply same index — should be a no-op
        meta.apply(1, &cmd);
        assert_eq!(meta.last_applied_index, 1);
    }

    #[test]
    fn test_metadata_apply_from_raft_entries() {
        use crate::raft::{LogEntry, RaftNode};

        let mut node = RaftNode::new("n1".to_string(), vec![]);
        // Force leader
        node.force_election_timeout();
        node.tick();
        assert!(node.is_leader());

        node.propose(ClusterCommand::CreateIndex {
            name: "events".to_string(),
            schema_json: "{}".to_string(),
        })
        .unwrap();

        node.propose(ClusterCommand::AddNode {
            node_id: "n2".to_string(),
            address: "10.0.0.2:9200".to_string(),
        })
        .unwrap();

        let entries: Vec<LogEntry> = node.ready();
        assert_eq!(
            entries.len(),
            3,
            "the leader no-op and two entries should be ready"
        );
        assert_eq!(entries[0].command, ClusterCommand::Noop);

        let mut meta = ClusterMetadata::new();
        for entry in &entries {
            meta.apply(entry.index, &entry.command);
        }

        assert!(
            meta.indices.contains_key("events"),
            "CreateIndex should be applied"
        );
        assert!(meta.nodes.contains_key("n2"), "AddNode should be applied");
    }

    #[test]
    fn test_remove_node_replaces_orphaned_primaries_and_replicas() {
        let mut meta = ClusterMetadata::new();
        for (idx, id) in [(1, "n1"), (2, "n2"), (3, "n3")] {
            meta.apply(
                idx,
                &ClusterCommand::AddNode {
                    node_id: id.into(),
                    address: format!("10.0.0.{idx}:9300"),
                },
            );
        }
        let schema = serde_json::json!({
            "v": 1,
            "kind": "index_create",
            "index_settings": { "index": { "number_of_replicas": 1 } },
            "shard_plan": [
                { "shard": 0, "node_id": "n1", "replicas": ["n2"] },
                { "shard": 1, "node_id": "n2", "replicas": ["n3"] },
                { "shard": 2, "node_id": "n3", "replicas": ["n1"] }
            ]
        })
        .to_string();
        meta.apply(
            4,
            &ClusterCommand::CreateIndex {
                name: "orders".into(),
                schema_json: schema,
            },
        );
        assert_eq!(meta.shard_node("orders", 0), Some("n1"));
        assert_eq!(meta.shard_replicas("orders", 0), vec!["n2"]);

        meta.apply(
            5,
            &ClusterCommand::RemoveNode {
                node_id: "n1".into(),
            },
        );
        // Shard 0's primary moved to its replica n2, and replacement replica placed on n3.
        assert_eq!(meta.shard_node("orders", 0), Some("n2"));
        assert_eq!(meta.shard_replicas("orders", 0), vec!["n3"]);
        // Shard 2 lost replica n1; replacement replica placed on n2.
        assert_eq!(meta.shard_node("orders", 2), Some("n3"));
        assert_eq!(meta.shard_replicas("orders", 2), vec!["n2"]);
        // No shard references removed node n1 anymore.
        for s in 0..3 {
            assert_ne!(meta.shard_node("orders", s), Some("n1"));
            assert!(!meta.shard_replicas("orders", s).contains(&"n1"));
        }
    }

    #[test]
    fn test_add_node_receives_under_replicated_shards() {
        let mut meta = ClusterMetadata::new();
        meta.apply(
            1,
            &ClusterCommand::AddNode {
                node_id: "n1".into(),
                address: "10.0.0.1:9300".into(),
            },
        );
        meta.apply(
            2,
            &ClusterCommand::AddNode {
                node_id: "n2".into(),
                address: "10.0.0.2:9300".into(),
            },
        );
        let schema = serde_json::json!({
            "v": 1,
            "kind": "index_create",
            "index_settings": { "index": { "number_of_replicas": 2 } },
            "shard_plan": [
                { "shard": 0, "node_id": "n1", "replicas": ["n2"] },
                { "shard": 1, "node_id": "n2", "replicas": ["n1"] }
            ]
        })
        .to_string();
        meta.apply(
            3,
            &ClusterCommand::CreateIndex {
                name: "orders".into(),
                schema_json: schema,
            },
        );
        assert_eq!(meta.shard_replicas("orders", 0), vec!["n2"]);

        meta.apply(
            4,
            &ClusterCommand::AddNode {
                node_id: "n3".into(),
                address: "10.0.0.3:9300".into(),
            },
        );
        assert!(meta.shard_replicas("orders", 0).contains(&"n3"));
        assert!(meta.shard_replicas("orders", 1).contains(&"n3"));
    }

    #[test]
    fn test_relocate_shard_primary_and_replica() {
        let mut meta = ClusterMetadata::new();
        let schema = serde_json::json!({
            "v": 1,
            "kind": "index_create",
            "shard_plan": [
                { "shard": 0, "node_id": "n1", "replicas": ["n2"] }
            ]
        })
        .to_string();
        meta.apply(
            1,
            &ClusterCommand::CreateIndex {
                name: "orders".into(),
                schema_json: schema,
            },
        );
        // Relocate primary from n1 to n3
        meta.apply(
            2,
            &ClusterCommand::RelocateShard {
                index: "orders".into(),
                shard: 0,
                from_node: "n1".into(),
                to_node: "n3".into(),
            },
        );
        assert_eq!(meta.shard_node("orders", 0), Some("n3"));
        assert_eq!(meta.shard_replicas("orders", 0), vec!["n2"]);

        // Relocate replica from n2 to n1
        meta.apply(
            3,
            &ClusterCommand::RelocateShard {
                index: "orders".into(),
                shard: 0,
                from_node: "n2".into(),
                to_node: "n1".into(),
            },
        );
        assert_eq!(meta.shard_node("orders", 0), Some("n3"));
        assert_eq!(meta.shard_replicas("orders", 0), vec!["n1"]);
    }
}

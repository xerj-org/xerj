//! Apply committed cluster-metadata commands to the local engine.
//!
//! The HTTP layer proposes. This module runs on the Raft task, after the
//! entry has committed, and materialises the same index create, delete,
//! mapping, or settings change on every member. It must not propose.

use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;
use xerj_cluster::{ApplyEffect, ClusterCommand, MetadataApplier, ProposeError};
use xerj_common::types::{FieldConfig, Schema};

use crate::{Engine, EngineError, Result};

/// What the accepting node resolved for `PUT /{index}` before proposing.
///
/// Templates are evaluated there. Peers create this schema and do not run
/// their own templates, so two nodes with different local templates still
/// converge.
#[derive(Debug, Clone)]
pub struct ReplicatedIndexSpec {
    pub name: String,
    pub schema: Schema,
    pub settings: Value,
    pub mappings: Value,
    pub index_settings: Value,
    pub aliases: Value,
}

/// Engine applier installed on the cluster node before the runner starts.
pub struct EngineMetadataApplier {
    pub engine: Arc<Engine>,
}

#[async_trait::async_trait]
impl MetadataApplier for EngineMetadataApplier {
    async fn apply_metadata(&self, command: &ClusterCommand) -> ApplyEffect {
        apply_committed(&self.engine, command.as_metadata()).await
    }

    async fn backfill_local_replicas(&self) {
        self.engine.backfill_out_of_sync_replicas().await;
    }

    async fn primary_promotions(&self, down: &[String]) -> Vec<ClusterCommand> {
        self.engine.primary_promotions(down)
    }

    async fn replica_replacements(&self, live: &[String], down: &[String]) -> Vec<ClusterCommand> {
        self.engine.replica_replacements(live, down)
    }
}

pub(crate) fn propose_error(err: ProposeError) -> EngineError {
    EngineError::Common(xerj_common::XerjError::cluster_unavailable(err.to_string()))
}

pub(crate) fn effect_result(index: &str, effect: ApplyEffect) -> Result<()> {
    match effect {
        ApplyEffect::Applied => Ok(()),
        ApplyEffect::AlreadyExists => Err(EngineError::Common(
            xerj_common::XerjError::index_already_exists(index),
        )),
        ApplyEffect::NotFound => Err(EngineError::Common(
            xerj_common::XerjError::index_not_found(index),
        )),
        ApplyEffect::Failed(reason) => Err(EngineError::Common(xerj_common::XerjError::internal(
            reason,
        ))),
    }
}

fn is_already_exists(err: &EngineError) -> bool {
    matches!(
        err,
        EngineError::Common(xerj_common::XerjError::IndexAlreadyExists { .. })
    )
}

fn is_not_found(err: &EngineError) -> bool {
    matches!(
        err,
        EngineError::Common(xerj_common::XerjError::IndexNotFound { .. })
    )
}

impl Engine {
    /// Propose an index create and wait until this node has applied it.
    ///
    /// The caller's template is applied once, here. Success means the index
    /// exists on this node and a majority has the log entry. No leader or a
    /// timeout leaves the index uncreated.
    pub async fn replicate_index_create(&self, mut spec: ReplicatedIndexSpec) -> Result<()> {
        self.ensure_cluster_state_writable()?;
        if !crate::index_guard::visible(&spec.name) {
            return Err(EngineError::Common(
                xerj_common::XerjError::index_not_found(&spec.name),
            ));
        }
        let Some(handle) = self.cluster_handle() else {
            return Err(EngineError::Common(xerj_common::XerjError::internal(
                "replicate_index_create called with no cluster handle",
            )));
        };
        spec.schema = self.apply_index_template(&spec.name, spec.schema);
        let mut envelope = serde_json::json!({
            "v": 1,
            "kind": "index_create",
            "schema": spec.schema,
            "settings": spec.settings,
            "mappings": spec.mappings,
            "index_settings": spec.index_settings,
            "aliases": spec.aliases,
        });
        let replicas = xerj_cluster::number_of_replicas_from_settings(&spec.index_settings).max(
            xerj_cluster::number_of_replicas_from_settings(&spec.settings),
        );
        let plan = xerj_cluster::shard_plan(&handle.members(), replicas);
        if !plan.is_empty() {
            envelope["shard_plan"] = serde_json::to_value(&plan)?;
        }
        let schema_json = serde_json::to_string(&envelope)?;
        let effect = handle
            .propose(ClusterCommand::CreateIndex {
                name: spec.name.clone(),
                schema_json,
            })
            .await
            .map_err(propose_error)?;
        effect_result(&spec.name, effect)
    }

    /// Create `name` through the log when this node does not have it yet.
    ///
    /// An `AlreadyExists` commit is success: a concurrent create won, and
    /// this node applied that entry before its own. Used by document
    /// auto-create so a clustered write does not invent a node-local index.
    pub async fn ensure_replicated_index(&self, name: &str) -> Result<()> {
        if self.get_index(name).is_ok() {
            return Ok(());
        }
        // Same template merge as `PUT /{index}` (#2281). Peers apply this
        // spec as given and do not re-read their own templates.
        let (mappings, settings) = self.merge_index_template(name, Value::Null, Value::Null);
        let index_settings = if settings.as_object().is_some_and(|m| !m.is_empty()) {
            settings.clone()
        } else {
            Value::Null
        };
        let spec = ReplicatedIndexSpec {
            name: name.to_string(),
            schema: Schema::empty(),
            settings,
            mappings,
            index_settings,
            aliases: Value::Null,
        };
        match self.replicate_index_create(spec).await {
            Ok(()) => Ok(()),
            Err(e) if is_already_exists(&e) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Ask each primary to copy live documents onto a replica shard this
    /// node holds that is not in the in-sync set.
    ///
    /// One pass. The cluster runner calls it again. A shard that is already
    /// in sync, or whose replica store is not open yet, is skipped. The
    /// primary copies the documents and publishes this node into the in-sync
    /// set. A pass that finds nothing out of sync does not call a peer.
    pub async fn backfill_out_of_sync_replicas(&self) {
        let me = self.routing_node_id();
        for index in self.index_name_list() {
            // Replica stores are hidden indices. The plan lives on the user
            // index, and that is the name the primary copies from.
            if index.starts_with('.') {
                continue;
            }
            for shard in self.local_replica_shards(&index) {
                if self.replica_nodes(&index, shard).iter().any(|id| id == &me) {
                    continue;
                }
                let Some(store) = xerj_cluster::replica_index_name(&index, shard) else {
                    continue;
                };
                if self.get_index(&store).is_err() {
                    continue;
                }
                let Some(primary) = self.shard_primary(&index, shard) else {
                    continue;
                };
                if primary == me {
                    continue;
                }
                let op = xerj_cluster::ShardOp::BackfillReplica {
                    index: index.clone(),
                    shard,
                    replica_id: me.clone(),
                };
                match self.forward_shard(&primary, op).await {
                    Ok(result) if (200..300).contains(&result.status) => {}
                    Ok(result) => {
                        tracing::debug!(
                            index = %index,
                            shard,
                            primary = %primary,
                            status = result.status,
                            body = %result.body,
                            "replica backfill was not applied"
                        );
                    }
                    Err(err) => {
                        tracing::debug!(
                            index = %index,
                            shard,
                            primary = %primary,
                            error = %err,
                            "replica backfill call failed"
                        );
                    }
                }
            }
        }
    }

    /// `AssignShard` commands that move every primary held by a node in
    /// `down` to the first live in-sync replica of that shard.
    ///
    /// Read from this node's routing table, which every member builds from
    /// the same log. Only a replica in the in-sync set is a candidate: a
    /// replica that missed an acknowledged write left that set through the
    /// log before the write was acknowledged. A shard with no live in-sync
    /// replica is not moved, so its writes stay refused rather than losing
    /// acknowledged documents.
    pub fn primary_promotions(&self, down: &[String]) -> Vec<ClusterCommand> {
        let mut commands = Vec::new();
        let router = self.shard_router.read();
        for dead in down {
            for (index, shard) in router.primaries_on(dead) {
                let mut candidates: Vec<String> = router
                    .get_replicas(&index, shard)
                    .into_iter()
                    .filter(|id| id != dead && !down.contains(id))
                    .collect();
                candidates.sort();
                if let Some(node_id) = candidates.into_iter().next() {
                    commands.push(ClusterCommand::AssignShard {
                        index,
                        shard,
                        node_id,
                    });
                } else {
                    tracing::warn!(
                        index = %index,
                        shard,
                        primary = %dead,
                        "shard primary is down and no live in-sync replica can take it"
                    );
                }
            }
        }
        commands
    }

    /// `AssignReplica` commands that place replacement replicas for any
    /// under-replicated shard (`placed_replicas.len() < desired_replicas`)
    /// onto live healthy cluster members that do not already hold the shard.
    ///
    /// Called by the leader's failover loop after primary promotions (or
    /// membership changes) so promoted shards catch up and restore their
    /// configured replication factor.
    pub fn replica_replacements(&self, live: &[String], down: &[String]) -> Vec<ClusterCommand> {
        let mut live_sorted: Vec<String> = live
            .iter()
            .filter(|id| !id.is_empty() && !down.contains(id))
            .cloned()
            .collect();
        live_sorted.sort();
        live_sorted.dedup();
        if live_sorted.is_empty() {
            return Vec::new();
        }
        let mut commands = Vec::new();
        let router = self.shard_router.read();
        for index in router.index_names() {
            if index.starts_with('.') {
                continue;
            }
            let desired = self.desired_replicas(&index) as usize;
            if desired == 0 {
                continue;
            }
            let Some(shards) = router.shard_copies(&index) else {
                continue;
            };
            // Track load across proposed placements in this pass so multiple
            // replacement replicas spread evenly across surviving members.
            let mut copy_counts: std::collections::HashMap<String, usize> = live_sorted
                .iter()
                .map(|id| {
                    let count = router.shards_owned_by(&index, id).len()
                        + router.replica_shards_for(&index, id).len();
                    (id.clone(), count)
                })
                .collect();

            for copies in shards {
                let Some(primary) = copies.primary.as_deref() else {
                    continue;
                };
                if down.iter().any(|d| d == primary) {
                    continue;
                }
                let mut current = copies.placed_replicas.clone();
                while current.len() < desired {
                    let candidate = live_sorted
                        .iter()
                        .filter(|id| id.as_str() != primary && !current.iter().any(|r| r == *id))
                        .min_by_key(|id| {
                            (copy_counts.get(*id).copied().unwrap_or(0), (*id).clone())
                        })
                        .cloned();
                    let Some(node_id) = candidate else {
                        break;
                    };
                    *copy_counts.entry(node_id.clone()).or_insert(0) += 1;
                    current.push(node_id.clone());
                    commands.push(ClusterCommand::AssignReplica {
                        index: index.clone(),
                        shard: copies.shard,
                        node_id,
                    });
                }
            }
        }
        commands
    }

    /// Apply a committed `AssignReplica`: place `node_id` as an out-of-sync
    /// (initializing) replica of `(index, shard)` and, when `node_id` is this
    /// node, open its local hidden replica store so backfill can populate it.
    pub async fn apply_replica_assignment(
        &self,
        index: &str,
        shard: u32,
        node_id: &str,
    ) -> std::result::Result<(), String> {
        if self.shard_primary(index, shard).as_deref() == Some(node_id) {
            return Ok(());
        }
        self.add_out_of_sync_replica(index, shard, node_id);
        if node_id == self.routing_node_id() {
            ensure_one_replica_store(self, index, shard).await?;
        }
        tracing::info!(index = %index, shard, replica = %node_id, "placed replacement/staged replica");
        Ok(())
    }

    /// Apply a committed `RemoveReplica`: drop `node_id` from `(index, shard)`'s
    /// replica tables and delete its local replica store when `node_id` is this node.
    pub async fn apply_remove_replica(
        &self,
        index: &str,
        shard: u32,
        node_id: &str,
    ) -> std::result::Result<(), String> {
        self.remove_placed_replica(index, shard, node_id);
        if node_id == self.routing_node_id() {
            if let Some(store) = xerj_cluster::replica_index_name(index, shard) {
                match self.delete_index_local(&store).await {
                    Ok(()) => {}
                    Err(err) if is_not_found(&err) => {}
                    Err(err) => return Err(format!("removing replica store [{store}]: {err}")),
                }
            }
        }
        tracing::info!(index = %index, shard, replica = %node_id, "removed replica placement");
        Ok(())
    }

    /// Apply a committed `RelocateShard`: switch primary or replica ownership
    /// from `from_node` to `to_node`, adopting the synced replica copy on
    /// `to_node` and retiring `from_node`'s source copy safely.
    pub async fn apply_relocate_shard(
        self: &Arc<Self>,
        index: &str,
        shard: u32,
        from_node: &str,
        to_node: &str,
    ) -> std::result::Result<(), String> {
        if from_node == to_node {
            return Ok(());
        }
        let me = self.routing_node_id();
        let primary = self.shard_primary(index, shard);
        if primary.as_deref() == Some(from_node) {
            self.apply_shard_assignment(index, shard, to_node).await?;
            if from_node == me {
                let key = (index.to_string(), shard);
                if let dashmap::mapref::entry::Entry::Vacant(slot) =
                    self.adopting.entry(key.clone())
                {
                    slot.insert(None);
                    let engine = Arc::clone(self);
                    tokio::spawn(async move {
                        engine.run_retirement(key).await;
                    });
                }
            }
            return Ok(());
        }
        let placed = self.placed_replica_nodes(index, shard);
        if placed.iter().any(|id| id == from_node) {
            if primary.as_deref() != Some(to_node) && !placed.iter().any(|id| id == to_node) {
                self.apply_replica_assignment(index, shard, to_node).await?;
            }
            self.apply_remove_replica(index, shard, from_node).await?;
            return Ok(());
        }
        Err(format!(
            "[{index}] shard {shard} is not held by [{from_node}]"
        ))
    }

    /// Apply a committed `AddNode`: make `node_id` immediately eligible for
    /// unowned primaries or under-replicated shards across all planned indices.
    pub async fn apply_add_node(
        self: &Arc<Self>,
        node_id: &str,
    ) -> std::result::Result<(), String> {
        self.shard_router.write().note_member_added(node_id);
        for index in self.planned_index_names() {
            if index.starts_with('.') {
                continue;
            }
            let desired = self.desired_replicas(&index) as usize;
            let Some(shards) = self.cluster_shard_copies(&index) else {
                continue;
            };
            for copies in shards {
                if copies.primary.is_none() {
                    self.assign_one_shard(&index, copies.shard, node_id);
                } else if desired > 0
                    && copies.placed_replicas.len() < desired
                    && copies.primary.as_deref() != Some(node_id)
                    && !copies.placed_replicas.iter().any(|r| r == node_id)
                {
                    self.apply_replica_assignment(&index, copies.shard, node_id)
                        .await?;
                }
            }
        }
        Ok(())
    }

    /// Apply a committed `RemoveNode`: re-place orphaned primaries and replicas
    /// held by `node_id` onto surviving members deterministically.
    pub async fn apply_remove_node(
        self: &Arc<Self>,
        node_id: &str,
    ) -> std::result::Result<(), String> {
        let me = self.routing_node_id();
        let mut surviving: Vec<String> = {
            let mut router = self.shard_router.write();
            router.note_member_removed(node_id);
            router.replicated_members()
        };
        if surviving.is_empty() {
            surviving = self
                .cluster_handle()
                .map(|h| h.members())
                .unwrap_or_default()
                .into_iter()
                .filter(|id| id != node_id)
                .collect();
        }
        surviving.sort();
        surviving.dedup();

        for index in self.planned_index_names() {
            if index.starts_with('.') {
                continue;
            }
            let desired = self.desired_replicas(&index) as usize;

            // 1. Re-place orphaned primaries held by `node_id`.
            for shard in self.shards_owned_by(&index, node_id) {
                let target = {
                    let router = self.shard_router.read();
                    let in_sync = router.get_replicas(&index, shard);
                    let placed = router.placed_replicas(&index, shard);
                    let pick = |list: &[String]| {
                        let mut cands: Vec<String> = list
                            .iter()
                            .filter(|id| surviving.contains(id))
                            .cloned()
                            .collect();
                        cands.sort();
                        cands.into_iter().next()
                    };
                    pick(&in_sync).or_else(|| pick(&placed)).or_else(|| {
                        surviving
                            .iter()
                            .min_by_key(|id| {
                                (
                                    router.shards_owned_by(&index, id).len()
                                        + router.replica_shards_for(&index, id).len(),
                                    (*id).clone(),
                                )
                            })
                            .cloned()
                    })
                };
                if let Some(new_primary) = target {
                    self.promote_for_node_removal(&index, shard, &new_primary)
                        .await;
                    if node_id == me {
                        let key = (index.clone(), shard);
                        if let dashmap::mapref::entry::Entry::Vacant(slot) =
                            self.adopting.entry(key.clone())
                        {
                            slot.insert(None);
                            let engine = Arc::clone(self);
                            tokio::spawn(async move {
                                engine.run_retirement(key).await;
                            });
                        }
                    }
                } else {
                    self.unassign_shard_primary(&index, shard);
                }
            }

            // 2. Remove orphaned replica placements on `node_id`.
            let replica_shards: Vec<u32> =
                self.shard_router.read().replica_shards_for(&index, node_id);
            for shard in replica_shards {
                self.apply_remove_replica(&index, shard, node_id).await?;
            }

            // 3. Restore desired replication factor onto surviving members.
            if desired > 0 && !surviving.is_empty() {
                if let Some(shards) = self.cluster_shard_copies(&index) {
                    for copies in shards {
                        let Some(primary) = copies.primary.as_deref() else {
                            continue;
                        };
                        let mut placed = copies.placed_replicas.clone();
                        while placed.len() < desired {
                            let next_replica = {
                                let router = self.shard_router.read();
                                surviving
                                    .iter()
                                    .filter(|id| {
                                        id.as_str() != primary && !placed.iter().any(|r| r == *id)
                                    })
                                    .min_by_key(|id| {
                                        (
                                            router.shards_owned_by(&index, id).len()
                                                + router.replica_shards_for(&index, id).len(),
                                            (*id).clone(),
                                        )
                                    })
                                    .cloned()
                            };
                            let Some(target) = next_replica else {
                                break;
                            };
                            placed.push(target.clone());
                            self.apply_replica_assignment(&index, copies.shard, &target)
                                .await?;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Move primary to `node_id` during permanent node removal, adopting any
    /// local replica copy on `me` under the adoption fence.
    async fn promote_for_node_removal(self: &Arc<Self>, index: &str, shard: u32, node_id: &str) {
        let me = self.routing_node_id();
        let previous = self.shard_primary(index, shard);
        let key = (index.to_string(), shard);
        let mut spawn_adoption = false;
        if node_id == me && previous.as_deref() != Some(me.as_str()) {
            let has_store = xerj_cluster::replica_index_name(index, shard)
                .is_some_and(|store| self.get_index(&store).is_ok());
            if has_store {
                if let dashmap::mapref::entry::Entry::Vacant(slot) =
                    self.adopting.entry(key.clone())
                {
                    slot.insert(None);
                    spawn_adoption = true;
                }
            }
        }
        self.assign_one_shard(index, shard, node_id);
        if spawn_adoption {
            let engine = Arc::clone(self);
            tokio::spawn(async move {
                engine.run_adoption(key).await;
            });
        }
    }

    /// Background retirement of a relocated primary shard's documents from
    /// this node's user index so fan-out search never counts them twice.
    async fn run_retirement(self: Arc<Self>, key: (String, u32)) {
        let (index, shard) = (&key.0, key.1);
        let sync = self.replica_sync_lock(index, shard);
        let _guard = sync.lock().await;
        match self.retire_primary_shard(index, shard).await {
            Ok(()) => {
                self.adopting.remove(&key);
            }
            Err(reason) => {
                tracing::error!(
                    index = %index,
                    shard,
                    error = %reason,
                    "relocated primary shard copy was not fully retired"
                );
                self.adopting.remove(&key);
            }
        }
    }

    /// Delete every document in `index` on this node that hashes to `shard`.
    async fn retire_primary_shard(
        &self,
        index: &str,
        shard: u32,
    ) -> std::result::Result<(), String> {
        let Ok(idx) = self.get_index(index) else {
            return Ok(());
        };
        let mut retired = 0usize;
        for id in idx.live_document_ids() {
            let doc_shard = {
                let router = self.shard_router.read();
                router.route(index, &id).shard()
            };
            if doc_shard != shard {
                continue;
            }
            idx.delete_document(&id)
                .await
                .map_err(|err| format!("retiring [{index}] shard {shard} doc [{id}]: {err}"))?;
            retired += 1;
        }
        tracing::info!(
            index = %index,
            shard,
            retired,
            "retired relocated primary shard documents from source node"
        );
        Ok(())
    }

    /// Apply a committed `AssignShard`.
    ///
    /// Every member updates its routing table in the same step. A promotion
    /// target that is a placed replica of the shard but is no longer in its
    /// in-sync set when the entry applies (a `SetShardInSync` that dropped it
    /// landed between the leader's choice and this entry) is refused: the
    /// route does not move on any member, because they all apply the same
    /// log in the same order, and the entry reports `Err`. The leader's
    /// failover task chooses again on its next check.
    ///
    /// When the command makes this node the primary of a shard whose replica
    /// copy it holds, the shard is fenced ([`Engine::shard_adopting`]) and
    /// routed here in this step, and the copy into the user index runs on a
    /// background task, so the Raft loop is not held for the length of the
    /// copy. While the fence is up, primary operations on the shard are
    /// refused with `shard_not_ready` (callers retry), a primary GET reads
    /// the frozen replica copy, and replica copies are refused because the
    /// route already names this node. The fence comes down only after the
    /// replica store is dropped. A copy or drop that fails leaves the fence
    /// up and the store on disk, so this node serves no primary operation
    /// for the shard until a restart replays this entry and adopts again
    /// from the same store; no write can land between the two adoptions.
    pub async fn apply_shard_assignment(
        self: &Arc<Self>,
        index: &str,
        shard: u32,
        node_id: &str,
    ) -> std::result::Result<(), String> {
        let me = self.routing_node_id();
        let previous = self.shard_primary(index, shard);
        if previous.as_deref() != Some(node_id) {
            let router = self.shard_router.read();
            let placed = router.placed_replicas(index, shard);
            let in_sync = router.get_replicas(index, shard);
            if placed.iter().any(|id| id == node_id) && !in_sync.iter().any(|id| id == node_id) {
                return Err(format!(
                    "[{index}] shard {shard} was not moved to [{node_id}]: it is a replica that is no longer in sync (in-sync: {in_sync:?})"
                ));
            }
        }
        let key = (index.to_string(), shard);
        let mut spawn_adoption = false;
        if node_id == me && previous.as_deref() != Some(me.as_str()) {
            let has_store = xerj_cluster::replica_index_name(index, shard)
                .is_some_and(|store| self.get_index(&store).is_ok());
            if has_store {
                if let dashmap::mapref::entry::Entry::Vacant(slot) =
                    self.adopting.entry(key.clone())
                {
                    slot.insert(None);
                    spawn_adoption = true;
                }
            }
        }
        self.assign_one_shard(index, shard, node_id);
        if let Some(previous) = previous.filter(|p| p != node_id) {
            tracing::info!(
                index = %index,
                shard,
                from = %previous,
                to = %node_id,
                "shard primary moved"
            );
        }
        if spawn_adoption {
            let engine = Arc::clone(self);
            tokio::spawn(async move {
                engine.run_adoption(key).await;
            });
        }
        Ok(())
    }

    /// Background half of a promotion: adopt the replica copy, then lift the
    /// fence. On failure the fence stays up (see
    /// [`Engine::apply_shard_assignment`]).
    async fn run_adoption(self: Arc<Self>, key: (String, u32)) {
        let hold = self.adoption_hold.lock().clone();
        if let Some(hold) = hold {
            let _permit = hold.acquire().await;
        }
        let (index, shard) = (&key.0, key.1);
        match self.adopt_replica_copy(index, shard).await {
            Ok(()) => {
                self.adopting.remove(&key);
            }
            Err(reason) => {
                tracing::error!(
                    index = %index,
                    shard,
                    error = %reason,
                    "promoted replica copy was not adopted; this node refuses the shard's primary operations until a restart adopts it again from the replica store"
                );
                if let Some(mut entry) = self.adopting.get_mut(&key) {
                    *entry = Some(reason);
                }
            }
        }
    }

    /// Copy this node's replica store of `index` shard `shard` into the user
    /// index, then drop the replica store. A node with no replica store for
    /// the shard has nothing to adopt.
    async fn adopt_replica_copy(&self, index: &str, shard: u32) -> std::result::Result<(), String> {
        let Some(store) = xerj_cluster::replica_index_name(index, shard) else {
            return Err(format!(
                "replica index name for [{index}] shard {shard} is not a valid index name"
            ));
        };
        let Ok(replica) = self.get_index(&store) else {
            return Ok(());
        };
        let primary = self
            .get_index(index)
            .map_err(|err| format!("promoted primary index [{index}] is not open: {err}"))?;
        let mut copied = 0usize;
        for id in replica.live_document_ids() {
            let source = match replica.get_document(&id).await {
                Ok(Some(source)) => source,
                Ok(None) => continue,
                Err(err) => return Err(format!("reading [{store}] document [{id}]: {err}")),
            };
            primary
                .index_document_with_version(Some(id.clone()), source, None, None)
                .await
                .map_err(|err| {
                    format!("adopting [{store}] document [{id}] into [{index}]: {err}")
                })?;
            copied += 1;
        }
        drop(replica);
        // Dropped before the fence comes down, so that a restart, which
        // replays this `AssignShard`, finds no store and does not copy an
        // older replica state over writes this primary acknowledged later.
        match self.delete_index_local(&store).await {
            Ok(()) => {}
            Err(EngineError::Common(xerj_common::XerjError::IndexNotFound { .. })) => {}
            Err(err) => {
                return Err(format!(
                    "adopted {copied} documents from [{store}] but could not drop it: {err}"
                ))
            }
        }
        tracing::info!(
            index = %index,
            shard,
            copied,
            "promoted replica copy adopted into the primary store"
        );
        Ok(())
    }

    /// Forward one shard operation to `owner`. A failure is not a local write.
    pub async fn forward_shard(
        &self,
        owner: &str,
        op: xerj_cluster::ShardOp,
    ) -> Result<xerj_cluster::ShardResult> {
        let Some(handle) = self.cluster_handle() else {
            return Err(EngineError::Common(xerj_common::XerjError::internal(
                "forward_shard called with no cluster handle",
            )));
        };
        handle.shard_call(owner, op).await.map_err(|err| {
            EngineError::Common(xerj_common::XerjError::cluster_unavailable(err.to_string()))
        })
    }

    /// Propose one index's merged mapping. Callers validate before this.
    pub async fn replicate_mapping(
        &self,
        index: &str,
        mapping: &Value,
        additions: &[FieldConfig],
    ) -> Result<()> {
        self.ensure_cluster_state_writable()?;
        if !crate::index_guard::visible(index) {
            return Err(EngineError::Common(
                xerj_common::XerjError::index_not_found(index),
            ));
        }
        let Some(handle) = self.cluster_handle() else {
            return Err(EngineError::Common(xerj_common::XerjError::internal(
                "replicate_mapping called with no cluster handle",
            )));
        };
        let envelope = serde_json::json!({
            "v": 1,
            "mapping": mapping,
            "add_fields": additions,
        });
        let effect = handle
            .propose(ClusterCommand::UpdateMapping {
                index: index.to_string(),
                mapping_json: serde_json::to_string(&envelope)?,
            })
            .await
            .map_err(propose_error)?;
        effect_result(index, effect)
    }

    /// Propose a `PUT /{index}/_settings` body. Analysis updates are refused
    /// by the handler before this is called. Lifecycle attach stays on the
    /// accepting node; it is not part of the command.
    pub async fn replicate_index_settings(&self, index: &str, body: &Value) -> Result<()> {
        self.ensure_cluster_state_writable()?;
        if !crate::index_guard::visible(index) {
            return Err(EngineError::Common(
                xerj_common::XerjError::index_not_found(index),
            ));
        }
        let Some(handle) = self.cluster_handle() else {
            return Err(EngineError::Common(xerj_common::XerjError::internal(
                "replicate_index_settings called with no cluster handle",
            )));
        };
        let effect = handle
            .propose(ClusterCommand::UpdateIndexSettings {
                index: index.to_string(),
                settings_json: serde_json::to_string(body)?,
            })
            .await
            .map_err(propose_error)?;
        effect_result(index, effect)
    }

    /// Merge a settings body into the display map, then apply block keys.
    ///
    /// Same order as `PUT /{index}/_settings` on a single node: the display
    /// copy updates, `Index::apply_block_settings` updates enforcement, and
    /// the block map is copied back so `GET /_settings` matches.
    pub(crate) async fn apply_user_index_settings(&self, name: &str, body: &Value) -> Result<()> {
        if self.get_index(name).is_err() {
            return Err(EngineError::Common(
                xerj_common::XerjError::index_not_found(name),
            ));
        }
        let inner = body.get("index").cloned().unwrap_or_else(|| body.clone());
        let mut existing = self
            .index_settings
            .get(name)
            .map(|v| v.clone())
            .unwrap_or_else(|| serde_json::json!({ "index": {} }));
        let inner_slot = existing
            .as_object_mut()
            .and_then(|m| m.get_mut("index").and_then(Value::as_object_mut));
        match (inner_slot, inner.as_object()) {
            (Some(existing_inner), Some(new_inner)) => {
                for (k, v) in new_inner {
                    existing_inner.insert(k.clone(), v.clone());
                }
                self.index_settings.insert(name.to_string(), existing);
            }
            _ => {
                self.index_settings
                    .insert(name.to_string(), serde_json::json!({ "index": inner }));
            }
        }
        let idx = self.get_index(name)?;
        idx.apply_block_settings(body).await?;
        self.sync_display_blocks(name).await;
        Ok(())
    }

    /// Copy `index.blocks` from the index's settings file into the display map.
    pub(crate) async fn sync_display_blocks(&self, name: &str) {
        let Ok(idx) = self.get_index(name) else {
            return;
        };
        let blocks = idx
            .get_settings()
            .await
            .pointer("/index/blocks")
            .cloned()
            .filter(|b| b.as_object().is_some_and(|m| !m.is_empty()));
        let mut display = self
            .index_settings
            .get(name)
            .map(|v| v.clone())
            .unwrap_or_else(|| serde_json::json!({ "index": {} }));
        if !display.is_object() {
            display = serde_json::json!({ "index": {} });
        }
        let Some(root) = display.as_object_mut() else {
            return;
        };
        if !root.get("index").is_some_and(Value::is_object) {
            root.insert("index".to_string(), serde_json::json!({}));
        }
        let Some(inner) = root.get_mut("index").and_then(Value::as_object_mut) else {
            return;
        };
        inner.retain(|k, _| !k.starts_with("blocks."));
        match blocks {
            Some(b) => {
                inner.insert("blocks".to_string(), b);
            }
            None => {
                inner.remove("blocks");
            }
        }
        self.index_settings.insert(name.to_string(), display);
    }
}

#[derive(Deserialize)]
struct CreateEnvelope {
    v: u32,
    kind: String,
    schema: Schema,
    settings: Value,
    mappings: Value,
    index_settings: Value,
    aliases: Value,
}

#[derive(Deserialize)]
struct MappingEnvelope {
    v: u32,
    mapping: Value,
    add_fields: Vec<FieldConfig>,
}

async fn apply_committed(engine: &Arc<Engine>, command: &ClusterCommand) -> ApplyEffect {
    match command {
        ClusterCommand::CreateIndex { name, schema_json } => {
            // Install owners before the index is visible. A GET that observes
            // the new index otherwise races a router that is still empty and
            // treats the write as local.
            let plan = xerj_cluster::shard_plan_from_schema_json(schema_json);
            let installed_early = !plan.is_empty() && engine.shard_search_targets(name).is_empty();
            if installed_early {
                engine.install_shard_plan(name, &plan);
            }
            let effect = apply_create(engine, name, schema_json).await;
            if installed_early
                && matches!(effect, ApplyEffect::Failed(_))
                && engine.get_index(name).is_err()
            {
                engine.clear_shard_plan(name);
            }
            effect
        }
        ClusterCommand::DeleteIndex { name } => {
            if let Err(reason) = delete_local_replica_stores(engine, name).await {
                return ApplyEffect::Failed(reason.to_string());
            }
            let effect = apply_delete(engine, name).await;
            engine.clear_shard_plan(name);
            effect
        }
        ClusterCommand::UpdateMapping {
            index,
            mapping_json,
        } => apply_mapping(engine, index, mapping_json).await,
        ClusterCommand::UpdateIndexSettings {
            index,
            settings_json,
        } => apply_settings(engine, index, settings_json).await,
        ClusterCommand::AssignShard {
            index,
            shard,
            node_id,
        } => match engine.apply_shard_assignment(index, *shard, node_id).await {
            Ok(()) => ApplyEffect::Applied,
            Err(reason) => ApplyEffect::Failed(reason),
        },
        ClusterCommand::SetShardInSync {
            index,
            shard,
            nodes,
        } => {
            engine.set_shard_in_sync(index, *shard, nodes);
            ApplyEffect::Applied
        }
        ClusterCommand::AssignReplica {
            index,
            shard,
            node_id,
        } => match engine
            .apply_replica_assignment(index, *shard, node_id)
            .await
        {
            Ok(()) => ApplyEffect::Applied,
            Err(reason) => ApplyEffect::Failed(reason),
        },
        ClusterCommand::RemoveReplica {
            index,
            shard,
            node_id,
        } => match engine.apply_remove_replica(index, *shard, node_id).await {
            Ok(()) => ApplyEffect::Applied,
            Err(reason) => ApplyEffect::Failed(reason),
        },
        ClusterCommand::RelocateShard {
            index,
            shard,
            from_node,
            to_node,
        } => match engine
            .apply_relocate_shard(index, *shard, from_node, to_node)
            .await
        {
            Ok(()) => ApplyEffect::Applied,
            Err(reason) => ApplyEffect::Failed(reason),
        },
        ClusterCommand::AddNode { node_id, .. } => match engine.apply_add_node(node_id).await {
            Ok(()) => ApplyEffect::Applied,
            Err(reason) => ApplyEffect::Failed(reason),
        },
        ClusterCommand::RemoveNode { node_id } => match engine.apply_remove_node(node_id).await {
            Ok(()) => ApplyEffect::Applied,
            Err(reason) => ApplyEffect::Failed(reason),
        },
        // Generic config and no-ops are stored by ClusterMetadata.
        _ => ApplyEffect::Applied,
    }
}

async fn apply_create(engine: &Engine, name: &str, schema_json: &str) -> ApplyEffect {
    let envelope: CreateEnvelope = match serde_json::from_str(schema_json) {
        Ok(envelope) => envelope,
        Err(e) => {
            return ApplyEffect::Failed(format!(
                "index create for [{name}] is not a replicated spec: {e}"
            ))
        }
    };
    if envelope.v != 1 || envelope.kind != "index_create" {
        return ApplyEffect::Failed(format!(
            "index create for [{name}] has unsupported envelope v={} kind={}",
            envelope.v, envelope.kind
        ));
    }
    if engine.get_index(name).is_ok() {
        return match ensure_local_replica_stores(engine, name, &envelope.settings).await {
            Ok(()) => ApplyEffect::AlreadyExists,
            Err(reason) => ApplyEffect::Failed(reason.to_string()),
        };
    }
    if let Err(e) =
        engine.create_index_exact(name, envelope.schema.clone(), envelope.settings.clone())
    {
        return if is_already_exists(&e) {
            match ensure_local_replica_stores(engine, name, &envelope.settings).await {
                Ok(()) => ApplyEffect::AlreadyExists,
                Err(reason) => ApplyEffect::Failed(reason.to_string()),
            }
        } else {
            ApplyEffect::Failed(e.to_string())
        };
    }
    if !envelope.mappings.is_null() {
        if let Err(e) = engine.put_index_mapping(name, envelope.mappings) {
            return ApplyEffect::Failed(e.to_string());
        }
    }
    if !envelope.index_settings.is_null() {
        engine
            .index_settings
            .insert(name.to_string(), envelope.index_settings);
    }
    if let Some(aliases) = envelope.aliases.as_object() {
        for alias in aliases.keys() {
            if let Err(e) = engine.add_alias(alias, name) {
                return ApplyEffect::Failed(e.to_string());
            }
        }
        engine
            .index_alias_metadata
            .insert(name.to_string(), envelope.aliases);
        engine.flush_alias_metadata();
    }
    if let Err(reason) = ensure_local_replica_stores(engine, name, &envelope.settings).await {
        return ApplyEffect::Failed(reason.to_string());
    }
    ApplyEffect::Applied
}

/// Open a hidden replica index on this node for every shard it copies.
///
/// The schema is the user index's schema. `settings` is the create body the
/// primary index was built with, so a custom analyser on that index is the
/// one a failover search uses. Replica placement does not run again: this
/// path calls `create_index_exact`, not the replicated create.
async fn ensure_local_replica_stores(
    engine: &Engine,
    name: &str,
    settings: &Value,
) -> std::result::Result<(), String> {
    let shards = engine.local_replica_shards(name);
    if shards.is_empty() {
        return Ok(());
    }
    let idx = engine
        .get_index(name)
        .map_err(|err| format!("replica store for [{name}]: {err}"))?;
    let schema = idx.schema().await;
    for shard in shards {
        let Some(store) = xerj_cluster::replica_index_name(name, shard) else {
            return Err(format!(
                "replica index name for [{name}] shard {shard} is not a valid index name"
            ));
        };
        if engine.get_index(&store).is_ok() {
            continue;
        }
        engine
            .create_index_exact(&store, schema.clone(), settings.clone())
            .map_err(|err| format!("replica store [{store}]: {err}"))?;
    }
    Ok(())
}

/// Open a single hidden replica index on this node for `(name, shard)`.
async fn ensure_one_replica_store(
    engine: &Engine,
    name: &str,
    shard: u32,
) -> std::result::Result<(), String> {
    let Ok(idx) = engine.get_index(name) else {
        // User index not open yet (e.g. during early replay); CreateIndex will open stores.
        return Ok(());
    };
    let Some(store) = xerj_cluster::replica_index_name(name, shard) else {
        return Err(format!(
            "replica index name for [{name}] shard {shard} is not a valid index name"
        ));
    };
    if engine.get_index(&store).is_ok() {
        return Ok(());
    }
    let schema = idx.schema().await;
    let settings = idx.get_settings().await;
    engine
        .create_index_exact(&store, schema, settings)
        .map_err(|err| format!("replica store [{store}]: {err}"))?;
    Ok(())
}

/// Drop this node's replica stores for `name` while the plan is still installed.
async fn delete_local_replica_stores(
    engine: &Engine,
    name: &str,
) -> std::result::Result<(), String> {
    for shard in engine.local_replica_shards(name) {
        let Some(store) = xerj_cluster::replica_index_name(name, shard) else {
            continue;
        };
        match engine.delete_index_local(&store).await {
            Ok(()) => {}
            Err(err) if is_not_found(&err) => {}
            Err(err) => return Err(format!("removing replica store [{store}]: {err}")),
        }
    }
    Ok(())
}

async fn apply_delete(engine: &Engine, name: &str) -> ApplyEffect {
    match engine.delete_index_local(name).await {
        Ok(()) => ApplyEffect::Applied,
        Err(e) if is_not_found(&e) => ApplyEffect::NotFound,
        Err(e) => ApplyEffect::Failed(e.to_string()),
    }
}

async fn apply_mapping(engine: &Engine, index: &str, mapping_json: &str) -> ApplyEffect {
    let envelope: MappingEnvelope = match serde_json::from_str(mapping_json) {
        Ok(envelope) => envelope,
        Err(e) => {
            return ApplyEffect::Failed(format!(
                "mapping update for [{index}] is not a replicated spec: {e}"
            ))
        }
    };
    if envelope.v != 1 {
        return ApplyEffect::Failed(format!(
            "mapping update for [{index}] has unsupported envelope v={}",
            envelope.v
        ));
    }
    let idx = match engine.get_index(index) {
        Ok(idx) => idx,
        Err(_) => return ApplyEffect::NotFound,
    };
    let current = idx.schema().await;
    let additions: Vec<FieldConfig> = envelope
        .add_fields
        .into_iter()
        .filter(|field| current.field(&field.name).is_none())
        .collect();
    if let Err(e) = idx.add_fields(additions).await {
        return ApplyEffect::Failed(e.to_string());
    }
    match engine.put_index_mapping(index, envelope.mapping) {
        Ok(()) => ApplyEffect::Applied,
        Err(e) => ApplyEffect::Failed(e.to_string()),
    }
}

async fn apply_settings(engine: &Engine, index: &str, settings_json: &str) -> ApplyEffect {
    let body: Value = match serde_json::from_str(settings_json) {
        Ok(body) => body,
        Err(e) => {
            return ApplyEffect::Failed(format!("settings update for [{index}] is not JSON: {e}"))
        }
    };
    match engine.apply_user_index_settings(index, &body).await {
        Ok(()) => ApplyEffect::Applied,
        Err(e) if is_not_found(&e) => ApplyEffect::NotFound,
        Err(e) => ApplyEffect::Failed(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xerj_cluster::ShardAssignment;

    fn test_engine() -> (Arc<Engine>, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = xerj_common::config::Config::default();
        config.server.data_dir = dir.path().to_string_lossy().into_owned();
        let engine = Engine::new(config).expect("engine");
        (Arc::new(engine), dir)
    }

    #[tokio::test]
    async fn replica_replacements_places_copy_after_primary_promotion() {
        let (engine, _dir) = test_engine();
        engine
            .create_index("orders", Schema::empty())
            .expect("create");
        engine.index_settings.insert(
            "orders".to_string(),
            serde_json::json!({ "index": { "number_of_replicas": 1 } }),
        );
        engine.install_shard_plan(
            "orders",
            &[ShardAssignment {
                shard: 0,
                node_id: "n1".to_string(),
                replicas: vec!["n2".to_string()],
            }],
        );
        // Simulate promotion of n2 after n1 dies: n2 is primary, placed replicas is empty.
        engine.assign_one_shard("orders", 0, "n2");
        assert!(engine.placed_replica_nodes("orders", 0).is_empty());

        let cmds =
            engine.replica_replacements(&["n2".to_string(), "n3".to_string()], &["n1".to_string()]);
        assert_eq!(
            cmds,
            vec![ClusterCommand::AssignReplica {
                index: "orders".to_string(),
                shard: 0,
                node_id: "n3".to_string(),
            }]
        );
    }

    #[tokio::test]
    async fn apply_replica_assignment_opens_local_store_and_starts_out_of_sync() {
        let (engine, _dir) = test_engine();
        let me = engine.routing_node_id();
        engine
            .create_index("orders", Schema::empty())
            .expect("create");
        engine.install_shard_plan(
            "orders",
            &[ShardAssignment {
                shard: 0,
                node_id: "n1".to_string(),
                replicas: vec![],
            }],
        );
        engine
            .apply_replica_assignment("orders", 0, &me)
            .await
            .expect("assign replica");
        assert_eq!(engine.placed_replica_nodes("orders", 0), vec![me.clone()]);
        assert!(engine.replica_nodes("orders", 0).is_empty());
        assert_eq!(engine.quorum_replica_count("orders", 0), 0);
        let store = xerj_cluster::replica_index_name("orders", 0).unwrap();
        assert!(engine.get_index(&store).is_ok(), "replica store opened");

        engine
            .apply_remove_replica("orders", 0, &me)
            .await
            .expect("remove replica");
        assert!(engine.placed_replica_nodes("orders", 0).is_empty());
        assert!(engine.get_index(&store).is_err(), "replica store dropped");
    }

    #[tokio::test]
    async fn apply_add_node_places_under_replicated_shards_on_new_member() {
        let (engine, _dir) = test_engine();
        engine
            .create_index("orders", Schema::empty())
            .expect("create");
        engine.index_settings.insert(
            "orders".to_string(),
            serde_json::json!({ "index": { "number_of_replicas": 2 } }),
        );
        engine.install_shard_plan(
            "orders",
            &[ShardAssignment {
                shard: 0,
                node_id: "n1".to_string(),
                replicas: vec!["n2".to_string()],
            }],
        );
        engine.apply_add_node("n3").await.expect("add node");
        let placed = engine.placed_replica_nodes("orders", 0);
        assert!(placed.contains(&"n2".to_string()));
        assert!(placed.contains(&"n3".to_string()));
        // n2 stays in sync while n3 starts out-of-sync (initializing).
        assert_eq!(engine.replica_nodes("orders", 0), vec!["n2".to_string()]);
    }
}

//! Apply committed cluster-metadata commands to the local engine.
//!
//! The HTTP layer proposes. This module runs on the Raft task, after the
//! entry has committed, and materialises the same index create, delete,
//! mapping, or settings change on every member. It must not propose.

use std::sync::Arc;
use std::time::{Duration, Instant};

use dashmap::{DashMap, DashSet};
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

/// Primary-promotion state that lives in memory only.
///
/// Nothing here is replicated or persisted. A restart replays the log, which
/// rebuilds the routing table; this state starts empty.
#[derive(Default)]
pub(crate) struct PromotionState {
    /// Shards whose replica store this node is copying into the user index.
    promoting: DashSet<(String, u32)>,
    /// When this node, as leader, last proposed a promotion for a shard.
    proposed: DashMap<(String, u32), Instant>,
}

/// Holds a shard in [`PromotionState::promoting`] until it is dropped.
#[must_use = "the shard is fenced only while this is held"]
pub struct PromotionFence<'a> {
    state: &'a PromotionState,
    key: (String, u32),
}

impl Drop for PromotionFence<'_> {
    fn drop(&mut self) {
        self.state.promoting.remove(&self.key);
    }
}

impl PromotionState {
    /// Mark `shard` as being filled from its replica store.
    pub(crate) fn begin(&self, index: &str, shard: u32) -> PromotionFence<'_> {
        let key = (index.to_string(), shard);
        self.promoting.insert(key.clone());
        PromotionFence { state: self, key }
    }

    pub(crate) fn is_promoting(&self, index: &str, shard: u32) -> bool {
        !self.promoting.is_empty() && self.promoting.contains(&(index.to_string(), shard))
    }

    pub(crate) fn any_promoting(&self) -> bool {
        !self.promoting.is_empty()
    }

    pub(crate) fn index_promoting(&self, index: &str) -> bool {
        !self.promoting.is_empty() && self.promoting.iter().any(|entry| entry.0 == index)
    }

    /// `true` when no promotion was proposed for this shard in the last
    /// `cooldown`, and records one now.
    ///
    /// A proposal that is refused or times out is not retried every pass: the
    /// same refusal would commit another log entry each time.
    fn claim_proposal(&self, index: &str, shard: u32, cooldown: Duration) -> bool {
        use dashmap::mapref::entry::Entry;
        let now = Instant::now();
        match self.proposed.entry((index.to_string(), shard)) {
            Entry::Occupied(mut last) => {
                if now.saturating_duration_since(*last.get()) < cooldown {
                    return false;
                }
                last.insert(now);
                true
            }
            Entry::Vacant(slot) => {
                slot.insert(now);
                true
            }
        }
    }

    fn forget_proposal(&self, index: &str, shard: u32) {
        self.proposed.remove(&(index.to_string(), shard));
    }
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

    fn primary_failover_enabled(&self) -> bool {
        self.engine.primary_failover_timeout().is_some()
    }

    async fn failover_down_primaries(&self) {
        self.engine.failover_down_primaries().await;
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

    /// As the Raft leader, move each primary held by a silent member to the
    /// first live replica in that shard's in-sync set.
    ///
    /// One pass. The cluster runner calls it again. A member counts as down
    /// after `cluster.primary_failover_timeout_ms` with no Raft message,
    /// measured from the later of its last message and the start of this
    /// node's term (see [`xerj_cluster::ClusterHandle::silent_peers`]). The
    /// pass proposes one [`ClusterCommand::AssignShard`] per affected shard
    /// and waits for each to apply here. A shard whose in-sync set has no
    /// live replica is left alone, and nothing is proposed when failover is
    /// off or this node is not the leader.
    ///
    /// A promotion that was refused or did not commit is not proposed again
    /// for another timeout window. A proposal error ends the pass: the same
    /// error would meet every later shard.
    pub async fn failover_down_primaries(&self) {
        let Some(timeout) = self.primary_failover_timeout() else {
            return;
        };
        let Some(handle) = self.cluster_handle() else {
            return;
        };
        let down = handle.silent_peers(timeout);
        if down.is_empty() {
            return;
        }
        for (index, shard, target) in self.promotion_targets(&down) {
            if !self.promotion.claim_proposal(&index, shard, timeout) {
                continue;
            }
            let command = ClusterCommand::AssignShard {
                index: index.clone(),
                shard,
                node_id: target.clone(),
            };
            match handle.propose(command).await {
                Ok(ApplyEffect::Applied) => {
                    self.promotion.forget_proposal(&index, shard);
                    tracing::info!(
                        index = %index,
                        shard,
                        new_primary = %target,
                        "promoted an in-sync replica after its primary's node went silent"
                    );
                }
                Ok(other) => {
                    tracing::warn!(
                        index = %index,
                        shard,
                        target = %target,
                        effect = ?other,
                        "primary promotion committed but was not applied"
                    );
                }
                Err(err) => {
                    tracing::warn!(
                        index = %index,
                        shard,
                        target = %target,
                        error = %err,
                        "primary promotion was not acknowledged"
                    );
                    break;
                }
            }
        }
    }

    /// `(index, shard, replica)` for every primary on a node in `down` that
    /// has a replica to take it.
    ///
    /// The replica is the first one in the shard's in-sync list that is not
    /// itself down. A shard with none is left out.
    fn promotion_targets(&self, down: &[String]) -> Vec<(String, u32, String)> {
        let router = self.shard_router.read();
        router
            .primaries()
            .into_iter()
            .filter(|(_, _, owner)| down.contains(owner))
            .filter_map(|(index, shard, _)| {
                let target = router
                    .get_replicas(&index, shard)
                    .into_iter()
                    .find(|replica| !down.contains(replica))?;
                Some((index, shard, target))
            })
            .collect()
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

async fn apply_committed(engine: &Engine, command: &ClusterCommand) -> ApplyEffect {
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
        } => apply_assign_shard(engine, index, *shard, node_id).await,
        ClusterCommand::SetShardInSync {
            index,
            shard,
            nodes,
        } => {
            engine.set_shard_in_sync(index, *shard, nodes);
            ApplyEffect::Applied
        }
        // Membership and generic config are stored by ClusterMetadata.
        // They do not change this node's indices.
        _ => ApplyEffect::Applied,
    }
}

/// Apply a committed `AssignShard`.
///
/// Naming one of the shard's placed replicas as primary is a promotion. It
/// only takes effect when that replica is in the shard's in-sync set at this
/// log index: a replica that missed an acknowledged write must not become the
/// primary, so the entry is refused (and refused the same way on every
/// member). On the promoted node the replica store is copied into the user
/// index and dropped before the router names this node; on every other
/// member only the router changes. The new primary leaves the shard's
/// replica and in-sync lists.
///
/// Any other node id is assigned as before. An index with no shard plan here
/// is left alone: its create was deleted, or never planned, and a stray
/// primary row would stop a later create from installing its plan.
async fn apply_assign_shard(
    engine: &Engine,
    index: &str,
    shard: u32,
    node_id: &str,
) -> ApplyEffect {
    if !engine.has_shard_plan(index) {
        return ApplyEffect::NotFound;
    }
    let is_placed_replica = engine
        .placed_replica_nodes(index, shard)
        .iter()
        .any(|id| id == node_id);
    if !is_placed_replica {
        engine.assign_one_shard(index, shard, node_id);
        return ApplyEffect::Applied;
    }
    let in_sync = engine
        .replica_nodes(index, shard)
        .iter()
        .any(|id| id == node_id);
    if !in_sync {
        return ApplyEffect::Failed(format!(
            "replica [{node_id}] of [{index}] shard {shard} is not in sync and was not promoted"
        ));
    }
    if node_id != engine.routing_node_id() {
        engine.promote_shard_replica(index, shard, node_id);
        return ApplyEffect::Applied;
    }
    match promote_local_replica(engine, index, shard).await {
        Ok(()) => ApplyEffect::Applied,
        Err(reason) => {
            tracing::error!(
                index = %index,
                shard,
                error = %reason,
                "promotion committed but this node could not take the shard; it still routes to the old primary"
            );
            ApplyEffect::Failed(reason)
        }
    }
}

/// Copy this node's replica store of `shard` into the user index, drop the
/// store, and only then route the shard to this node.
///
/// Until it finishes, [`Engine::refuses_replica_copies`] is true for the
/// shard, so an old primary that has not applied the move cannot add a copy
/// the store is about to lose, and the shard handler refuses the shard's
/// other primary operations with a retryable `shard_not_ready` (members that
/// applied the move already forward them here) and reads from the store. A
/// failure at any step leaves the router as it was: documents already
/// copied are an upsert of what the store holds, and a retry copies them
/// again. The copy runs on the Raft task, so its length is the length of the
/// shard.
async fn promote_local_replica(
    engine: &Engine,
    index: &str,
    shard: u32,
) -> std::result::Result<(), String> {
    let _fence = engine.begin_promotion(index, shard);
    let store = xerj_cluster::replica_index_name(index, shard).ok_or_else(|| {
        format!("replica index name for [{index}] shard {shard} is not a valid index name")
    })?;
    let source = engine
        .get_index(&store)
        .map_err(|err| format!("replica store [{store}] is not open: {err}"))?;
    let target = engine
        .get_index(index)
        .map_err(|err| format!("index [{index}] is not open: {err}"))?;
    let mut copied = 0usize;
    for id in source.live_document_ids() {
        let doc = match source.get_document(&id).await {
            Ok(Some(doc)) => doc,
            Ok(None) => continue,
            Err(err) => return Err(format!("reading [{store}] document [{id}]: {err}")),
        };
        target
            .index_document_with_version(Some(id.clone()), doc, None, None)
            .await
            .map_err(|err| format!("copying [{id}] from [{store}] into [{index}]: {err}"))?;
        copied += 1;
    }
    match engine.delete_index_local(&store).await {
        Ok(()) => {}
        Err(err) if is_not_found(&err) => {}
        Err(err) => return Err(format!("removing replica store [{store}]: {err}")),
    }
    engine.promote_shard_replica(index, shard, &engine.routing_node_id());
    tracing::info!(
        index = %index,
        shard,
        copied,
        "this node is now the primary: copied the replica store into the index and dropped it"
    );
    Ok(())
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
    use serde_json::json;
    use xerj_cluster::node::in_memory::{InMemoryBus, InMemoryTransport};
    use xerj_cluster::ClusterNode;

    struct Member {
        engine: Arc<Engine>,
        applier: EngineMetadataApplier,
        _node: ClusterNode,
        _dir: tempfile::TempDir,
    }

    /// Cluster member `id` of `n1..n3`, with `orders` created from a
    /// one-replica plan: shard 0 on n1 copied to n2, shard 1 on n2 copied to
    /// n3, shard 2 on n3 copied to n1.
    async fn member(id: &str) -> Member {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = xerj_common::config::Config::default();
        config.server.data_dir = dir.path().to_string_lossy().into_owned();
        let engine = Arc::new(Engine::new(config).expect("engine"));
        let ids = ["n1", "n2", "n3"];
        let peers = ids
            .iter()
            .filter(|peer| **peer != id)
            .map(|peer| (*peer).to_string())
            .collect();
        let transport = InMemoryTransport::new(id.to_string(), InMemoryBus::new()).await;
        let node = ClusterNode::new(id.to_string(), peers, Box::new(transport));
        engine.attach_cluster(node.handle());
        let applier = EngineMetadataApplier {
            engine: Arc::clone(&engine),
        };
        let members: Vec<String> = ids.iter().map(|id| (*id).to_string()).collect();
        let envelope = json!({
            "v": 1,
            "kind": "index_create",
            "schema": serde_json::to_value(Schema::empty()).expect("schema"),
            "settings": { "index": { "number_of_replicas": 1 } },
            "mappings": null,
            "index_settings": null,
            "aliases": null,
            "shard_plan": xerj_cluster::shard_plan(&members, 1),
        });
        let effect = applier
            .apply_metadata(&ClusterCommand::CreateIndex {
                name: "orders".to_string(),
                schema_json: envelope.to_string(),
            })
            .await;
        assert_eq!(effect, ApplyEffect::Applied);
        Member {
            engine,
            applier,
            _node: node,
            _dir: dir,
        }
    }

    async fn assign(member: &Member, shard: u32, node_id: &str) -> ApplyEffect {
        member
            .applier
            .apply_metadata(&ClusterCommand::AssignShard {
                index: "orders".to_string(),
                shard,
                node_id: node_id.to_string(),
            })
            .await
    }

    async fn title(engine: &Engine, index: &str, id: &str) -> Option<String> {
        let doc = engine
            .get_index(index)
            .ok()?
            .get_document(id)
            .await
            .expect("get")?;
        doc.get("title").and_then(Value::as_str).map(str::to_string)
    }

    async fn fill_store(engine: &Engine, store: &str, ids: &[&str]) {
        let store = engine.get_index(store).expect("replica store");
        for id in ids {
            store
                .index_document(
                    Some((*id).to_string()),
                    json!({ "title": format!("t-{id}") }),
                )
                .await
                .expect("index into store");
        }
    }

    #[tokio::test]
    async fn the_promoted_node_copies_its_store_drops_it_and_routes_to_itself() {
        let n2 = member("n2").await;
        let store = ".xerj_replica_orders_0";
        fill_store(&n2.engine, store, &["a", "b", "c"]).await;
        assert_eq!(n2.engine.shard_primary("orders", 0).as_deref(), Some("n1"));
        assert_eq!(n2.engine.replica_nodes("orders", 0), vec!["n2".to_string()]);
        assert!(!n2.engine.refuses_replica_copies("orders", 0));

        assert_eq!(assign(&n2, 0, "n2").await, ApplyEffect::Applied);

        for id in ["a", "b", "c"] {
            assert_eq!(
                title(&n2.engine, "orders", id).await,
                Some(format!("t-{id}")),
                "{id} is in the user index"
            );
        }
        assert!(n2.engine.get_index(store).is_err(), "the store is dropped");
        assert_eq!(n2.engine.shard_primary("orders", 0).as_deref(), Some("n2"));
        assert!(n2.engine.replica_nodes("orders", 0).is_empty());
        assert!(n2.engine.placed_replica_nodes("orders", 0).is_empty());
        assert!(n2.engine.local_replica_shards("orders").is_empty());
        assert_eq!(n2.engine.shards_owned_by("orders", "n2"), vec![0, 1]);
        assert!(
            n2.engine.refuses_replica_copies("orders", 0),
            "the new primary refuses replica copies of the shard"
        );
        assert!(
            !n2.engine.refuses_replica_copies("orders", 2),
            "a shard this node does not own is not fenced"
        );

        // Replaying the committed entry finds the node already primary.
        assert_eq!(assign(&n2, 0, "n2").await, ApplyEffect::Applied);
        assert_eq!(n2.engine.shard_primary("orders", 0).as_deref(), Some("n2"));
    }

    #[tokio::test]
    async fn a_member_that_is_not_promoted_only_re_routes() {
        let n3 = member("n3").await;
        let own_store = ".xerj_replica_orders_1";
        fill_store(&n3.engine, own_store, &["kept"]).await;

        assert_eq!(assign(&n3, 0, "n2").await, ApplyEffect::Applied);

        assert_eq!(n3.engine.shard_primary("orders", 0).as_deref(), Some("n2"));
        assert!(n3.engine.replica_nodes("orders", 0).is_empty());
        assert!(!n3.engine.refuses_replica_copies("orders", 0));
        assert_eq!(
            title(&n3.engine, own_store, "kept").await.as_deref(),
            Some("t-kept"),
            "its own replica store is untouched"
        );
        assert!(title(&n3.engine, "orders", "kept").await.is_none());
    }

    #[tokio::test]
    async fn a_replica_that_is_not_in_sync_is_not_promoted() {
        for id in ["n2", "n3"] {
            let member = member(id).await;
            let effect = member
                .applier
                .apply_metadata(&ClusterCommand::SetShardInSync {
                    index: "orders".to_string(),
                    shard: 0,
                    nodes: Vec::new(),
                })
                .await;
            assert_eq!(effect, ApplyEffect::Applied);

            assert!(matches!(
                assign(&member, 0, "n2").await,
                ApplyEffect::Failed(reason) if reason.contains("not in sync")
            ));
            assert_eq!(
                member.engine.shard_primary("orders", 0).as_deref(),
                Some("n1"),
                "{id} keeps the old primary"
            );
            assert_eq!(
                member.engine.placed_replica_nodes("orders", 0),
                vec!["n2".to_string()]
            );
            assert!(!member.engine.refuses_replica_copies("orders", 0));
        }
    }

    #[tokio::test]
    async fn a_promotion_that_cannot_copy_leaves_the_router_alone_and_the_shard_unfenced() {
        let n2 = member("n2").await;
        n2.engine
            .delete_index_local(".xerj_replica_orders_0")
            .await
            .expect("drop the store");

        assert!(matches!(
            assign(&n2, 0, "n2").await,
            ApplyEffect::Failed(reason) if reason.contains("is not open")
        ));
        assert_eq!(n2.engine.shard_primary("orders", 0).as_deref(), Some("n1"));
        assert_eq!(n2.engine.replica_nodes("orders", 0), vec!["n2".to_string()]);
        assert!(
            !n2.engine.refuses_replica_copies("orders", 0),
            "a failed copy releases the fence"
        );
    }

    #[tokio::test]
    async fn assigning_a_node_that_is_not_a_replica_is_a_plain_assignment() {
        let n2 = member("n2").await;
        assert_eq!(assign(&n2, 0, "n3").await, ApplyEffect::Applied);
        assert_eq!(n2.engine.shard_primary("orders", 0).as_deref(), Some("n3"));
        assert_eq!(
            n2.engine.placed_replica_nodes("orders", 0),
            vec!["n2".to_string()],
            "placement is not changed"
        );

        let effect = n2
            .applier
            .apply_metadata(&ClusterCommand::AssignShard {
                index: "ghost".to_string(),
                shard: 0,
                node_id: "n2".to_string(),
            })
            .await;
        assert_eq!(effect, ApplyEffect::NotFound);
        assert!(!n2.engine.has_shard_plan("ghost"));
        assert!(n2.engine.shard_primary("ghost", 0).is_none());
    }

    #[test]
    fn a_proposal_is_not_repeated_inside_its_cooldown() {
        let state = PromotionState::default();
        let cooldown = Duration::from_secs(60);
        assert!(state.claim_proposal("orders", 0, cooldown));
        assert!(!state.claim_proposal("orders", 0, cooldown));
        assert!(state.claim_proposal("orders", 1, cooldown));
        assert!(state.claim_proposal("other", 0, cooldown));

        state.forget_proposal("orders", 0);
        assert!(state.claim_proposal("orders", 0, cooldown));
        assert!(state.claim_proposal("orders", 0, Duration::ZERO));
    }

    #[test]
    fn the_fence_holds_a_shard_until_it_is_dropped() {
        let state = PromotionState::default();
        assert!(!state.is_promoting("orders", 0));
        assert!(!state.any_promoting());
        {
            let _fence = state.begin("orders", 0);
            assert!(state.is_promoting("orders", 0));
            assert!(!state.is_promoting("orders", 1));
            assert!(state.any_promoting());
            assert!(state.index_promoting("orders"));
            assert!(!state.index_promoting("other"));
        }
        assert!(!state.is_promoting("orders", 0));
        assert!(!state.any_promoting());
        assert!(!state.index_promoting("orders"));
    }

    #[tokio::test]
    async fn a_fenced_shard_names_only_the_documents_that_route_to_it() {
        let n2 = member("n2").await;
        let id_on = |shard: u32| {
            (0..4_096)
                .map(|n| format!("doc{n}"))
                .find(|id| {
                    n2.engine
                        .primary_of("orders", id)
                        .ok()
                        .flatten()
                        .is_some_and(|(doc_shard, _)| doc_shard == shard)
                })
                .expect("an id on the shard")
        };
        let (on_zero, on_one) = (id_on(0), id_on(1));
        assert_eq!(n2.engine.promoting_shard_of("orders", &on_zero), None);
        assert!(!n2.engine.promoting_any());

        let fence = n2.engine.begin_promotion("orders", 0);
        assert_eq!(n2.engine.promoting_shard_of("orders", &on_zero), Some(0));
        assert_eq!(n2.engine.promoting_shard_of("orders", &on_one), None);
        assert_eq!(n2.engine.promoting_shard_of("other", &on_zero), None);
        assert!(n2.engine.promoting_any());
        assert!(n2.engine.promoting_index("orders"));
        assert!(!n2.engine.promoting_index("other"));
        assert!(n2.engine.refuses_replica_copies("orders", 0));

        drop(fence);
        assert_eq!(n2.engine.promoting_shard_of("orders", &on_zero), None);
        assert!(!n2.engine.promoting_any());
        assert!(!n2.engine.refuses_replica_copies("orders", 0));
    }
}

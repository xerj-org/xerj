//! Primary failover: leader-side peer liveness, shard promotion, and
//! replacement replica placement.
//!
//! Off unless [`crate::ClusterNode::set_primary_failover_timeout`] is given a
//! timeout (server config `cluster.primary_failover_timeout_ms`, default 0).
//!
//! The run loop records the last time it received any Raft message from each
//! peer ([`PeerContact`]). A follower answers every leader heartbeat, so on
//! the leader that is a heartbeat-ack clock. The runner's failover task
//! ([`run_primary_failover`]) runs only while this node is the leader. A peer
//! that has sent nothing for the timeout, counted from the later of its last
//! message and the moment this node became leader, is treated as down. The
//! task asks the [`crate::MetadataApplier`] which shard primaries that peer
//! holds and which in-sync replica takes each one, and proposes the
//! resulting `AssignShard` commands through the log. The engine applies them
//! on every member: every node routes the shard to the promoted node, which
//! adopts its replica copy on a background task and refuses the shard's
//! primary operations until that copy is done.
//!
//! After primary promotions (or when new members join), the failover task also
//! asks [`crate::MetadataApplier::replica_replacements`] for any shard whose
//! placed replicas fell below its configured `number_of_replicas`, and proposes
//! `AssignReplica` commands to place replacement copies onto live healthy
//! members that do not already hold the shard.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::watch;
use tracing::{info, warn};

use crate::propose::{ApplyEffect, ClusterHandle, MetadataApplier};
use crate::raft::RaftMessage;

/// Last time this node received a Raft message from each peer.
#[derive(Clone, Default)]
pub struct PeerContact {
    inner: Arc<Mutex<HashMap<String, Instant>>>,
}

impl PeerContact {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record that `peer` sent a message at `at`.
    pub fn record(&self, peer: &str, at: Instant) {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        map.insert(peer.to_string(), at);
    }

    /// Last contact with `peer`, if any.
    pub fn last(&self, peer: &str) -> Option<Instant> {
        let map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        map.get(peer).copied()
    }
}

/// Node id of the member that sent `msg`, when the message names it.
///
/// Shard frames carry no sender and do not count as Raft liveness.
pub fn message_sender(msg: &RaftMessage) -> Option<&str> {
    match msg {
        RaftMessage::AppendEntries { leader_id, .. }
        | RaftMessage::InstallSnapshot { leader_id, .. } => Some(leader_id),
        RaftMessage::RequestVote { candidate_id, .. } => Some(candidate_id),
        RaftMessage::AppendEntriesResponse { from, .. }
        | RaftMessage::RequestVoteResponse { from, .. }
        | RaftMessage::ForwardProposal { from, .. }
        | RaftMessage::ForwardRejected { from, .. }
        | RaftMessage::InstallSnapshotResponse { from, .. } => Some(from),
        RaftMessage::ShardRequest { .. } | RaftMessage::ShardResponse { .. } => None,
    }
}

/// Peers that have been silent for at least `timeout`.
///
/// Silence is measured from the later of the peer's last message and
/// `leader_since`, so a freshly elected leader gives every peer a full
/// timeout before it promotes anything. `me` is never listed.
pub fn silent_peers(
    members: &[String],
    me: &str,
    contact: &PeerContact,
    leader_since: Instant,
    now: Instant,
    timeout: Duration,
) -> Vec<String> {
    let mut down: Vec<String> = members
        .iter()
        .filter(|id| id.as_str() != me)
        .filter(|id| {
            let seen = contact
                .last(id)
                .map_or(leader_since, |at| at.max(leader_since));
            now.saturating_duration_since(seen) >= timeout
        })
        .cloned()
        .collect();
    down.sort();
    down.dedup();
    down
}

/// How often the failover task checks peer liveness.
fn check_interval(timeout: Duration) -> Duration {
    (timeout / 4).clamp(Duration::from_millis(10), Duration::from_millis(250))
}

/// Leader-only loop that promotes an in-sync replica when a primary's node
/// stops answering, and places replacement replicas for under-replicated shards
/// onto live healthy members. Ends when `shutdown` is set or dropped.
pub(crate) async fn run_primary_failover(
    handle: ClusterHandle,
    applier: Arc<dyn MetadataApplier>,
    contact: PeerContact,
    timeout: Duration,
    mut shutdown: watch::Receiver<bool>,
) {
    let me = handle.node_id().to_string();
    let interval = check_interval(timeout);
    // (term, instant this node was first seen leading that term)
    let mut leading: Option<(u64, Instant)> = None;
    loop {
        if *shutdown.borrow() {
            break;
        }
        if handle.is_leader() {
            let term = handle.term();
            let since = match leading {
                Some((t, since)) if t == term => since,
                _ => {
                    let now = Instant::now();
                    leading = Some((term, now));
                    now
                }
            };
            // Re-read membership each cycle so dynamic AddNode/RemoveNode
            // changes are respected immediately.
            let members = handle.members();
            let down = silent_peers(&members, &me, &contact, since, Instant::now(), timeout);
            if !down.is_empty() {
                for command in applier.primary_promotions(&down).await {
                    if !handle.is_leader() {
                        break;
                    }
                    info!(node = %me, down = ?down, command = ?command, "proposing primary promotion");
                    match handle.propose(command.clone()).await {
                        Ok(ApplyEffect::Applied) => {}
                        Ok(other) => {
                            warn!(node = %me, command = ?command, effect = ?other, "primary promotion committed but did not apply cleanly here");
                        }
                        Err(err) => {
                            warn!(node = %me, command = ?command, error = %err, "primary promotion was not committed; will retry");
                            break;
                        }
                    }
                }
            }
            if handle.is_leader() {
                let live: Vec<String> = members
                    .iter()
                    .filter(|id| !down.contains(id))
                    .cloned()
                    .collect();
                for command in applier.replica_replacements(&live, &down).await {
                    if !handle.is_leader() {
                        break;
                    }
                    info!(node = %me, live = ?live, down = ?down, command = ?command, "proposing replacement replica");
                    match handle.propose(command.clone()).await {
                        Ok(ApplyEffect::Applied) => {}
                        Ok(other) => {
                            warn!(node = %me, command = ?command, effect = ?other, "replacement replica committed but did not apply cleanly here");
                        }
                        Err(err) => {
                            warn!(node = %me, command = ?command, error = %err, "replacement replica was not committed; will retry");
                            break;
                        }
                    }
                }
            }
        } else {
            leading = None;
        }
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            _ = tokio::time::sleep(interval) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_peer_is_down_only_after_a_full_timeout_of_silence() {
        let members = ids(&["n1", "n2", "n3"]);
        let contact = PeerContact::new();
        let t0 = Instant::now();
        let timeout = Duration::from_millis(1_000);
        contact.record("n2", t0 + Duration::from_millis(900));
        // n3 never sent anything: measured from leader_since (t0).
        let at = t0 + Duration::from_millis(999);
        assert!(silent_peers(&members, "n1", &contact, t0, at, timeout).is_empty());
        let at = t0 + Duration::from_millis(1_000);
        assert_eq!(
            silent_peers(&members, "n1", &contact, t0, at, timeout),
            ids(&["n3"])
        );
        let at = t0 + Duration::from_millis(1_900);
        assert_eq!(
            silent_peers(&members, "n1", &contact, t0, at, timeout),
            ids(&["n2", "n3"])
        );
    }

    #[test]
    fn a_new_leader_gives_every_peer_a_full_timeout() {
        let members = ids(&["n1", "n2"]);
        let contact = PeerContact::new();
        let t0 = Instant::now();
        contact.record("n2", t0);
        let since = t0 + Duration::from_secs(10);
        let timeout = Duration::from_secs(1);
        let at = since + Duration::from_millis(500);
        assert!(silent_peers(&members, "n1", &contact, since, at, timeout).is_empty());
    }

    #[test]
    fn the_sender_is_read_from_the_message() {
        let msg = RaftMessage::AppendEntriesResponse {
            from: "n2".into(),
            term: 1,
            success: true,
            match_index: 0,
        };
        assert_eq!(message_sender(&msg), Some("n2"));
    }
}

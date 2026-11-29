//! Which peers the leader has stopped hearing from.
//!
//! Every Raft message a node receives records its sender here, with the time
//! it arrived. A leader reads this to decide that a peer is down: one that has
//! sent nothing for a configured window. The record is not replicated and is
//! not part of the Raft state machine. Each node keeps its own, and only the
//! leader acts on it.
//!
//! Silence is measured from the later of the peer's last message and the
//! moment this node became leader. A new leader has heard from nobody yet, and
//! the previous leader's view of the ring says nothing about what this node
//! has received. Counting from the start of the term gives every peer a full
//! window to answer the new leader's first heartbeat.

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Last message time per peer, and when this node's current leadership began.
#[derive(Debug, Default, Clone)]
pub struct PeerLiveness {
    last_message: HashMap<String, Instant>,
    leader_since: Option<Instant>,
}

impl PeerLiveness {
    /// Note that a Raft message from `peer` arrived at `at`.
    pub fn record_message(&mut self, peer: &str, at: Instant) {
        self.last_message.insert(peer.to_string(), at);
    }

    /// Set when this node became leader, or `None` when it is not one.
    pub fn set_leader_since(&mut self, since: Option<Instant>) {
        self.leader_since = since;
    }

    /// Peers among `peers` that have been silent for at least `timeout`.
    ///
    /// Empty unless this node is the leader. A peer that has sent nothing
    /// since this node became leader is measured from that moment.
    pub fn silent_peers(&self, peers: &[String], timeout: Duration, now: Instant) -> Vec<String> {
        let Some(since) = self.leader_since else {
            return Vec::new();
        };
        peers
            .iter()
            .filter(|peer| {
                let last = self
                    .last_message
                    .get(peer.as_str())
                    .map_or(since, |heard| (*heard).max(since));
                now.saturating_duration_since(last) >= timeout
            })
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peers() -> Vec<String> {
        vec!["n2".to_string(), "n3".to_string()]
    }

    #[test]
    fn a_node_that_is_not_leader_reports_nobody_down() {
        let start = Instant::now();
        let mut liveness = PeerLiveness::default();
        liveness.record_message("n2", start);
        let later = start + Duration::from_secs(60);
        assert!(liveness
            .silent_peers(&peers(), Duration::from_secs(1), later)
            .is_empty());
    }

    #[test]
    fn a_peer_is_down_once_it_has_been_silent_for_the_whole_window() {
        let start = Instant::now();
        let mut liveness = PeerLiveness::default();
        liveness.set_leader_since(Some(start));
        liveness.record_message("n2", start + Duration::from_millis(900));
        liveness.record_message("n3", start + Duration::from_millis(100));
        let window = Duration::from_secs(1);

        let early = start + Duration::from_millis(1_099);
        assert!(liveness.silent_peers(&peers(), window, early).is_empty());

        let at_window = start + Duration::from_millis(1_100);
        assert_eq!(
            liveness.silent_peers(&peers(), window, at_window),
            vec!["n3".to_string()]
        );

        let both = start + Duration::from_millis(1_900);
        assert_eq!(liveness.silent_peers(&peers(), window, both), peers());
    }

    #[test]
    fn silence_counts_from_the_start_of_the_term_for_a_peer_heard_before_it() {
        let start = Instant::now();
        let mut liveness = PeerLiveness::default();
        // Heard from both while a different node led. That does not start
        // this node's clock for them.
        liveness.record_message("n2", start);
        liveness.record_message("n3", start);
        let became_leader = start + Duration::from_secs(10);
        liveness.set_leader_since(Some(became_leader));
        let window = Duration::from_secs(1);

        let just_after = became_leader + Duration::from_millis(999);
        assert!(liveness
            .silent_peers(&peers(), window, just_after)
            .is_empty());

        let a_window_later = became_leader + window;
        assert_eq!(
            liveness.silent_peers(&peers(), window, a_window_later),
            peers()
        );
    }

    #[test]
    fn a_peer_never_heard_from_is_measured_from_the_start_of_the_term() {
        let start = Instant::now();
        let mut liveness = PeerLiveness::default();
        liveness.set_leader_since(Some(start));
        let window = Duration::from_secs(1);
        assert!(liveness
            .silent_peers(&peers(), window, start + Duration::from_millis(500))
            .is_empty());
        assert_eq!(
            liveness.silent_peers(&peers(), window, start + window),
            peers()
        );
    }

    #[test]
    fn a_later_message_clears_a_peer_and_stepping_down_clears_everyone() {
        let start = Instant::now();
        let mut liveness = PeerLiveness::default();
        liveness.set_leader_since(Some(start));
        let window = Duration::from_secs(1);
        let late = start + Duration::from_secs(5);
        assert_eq!(liveness.silent_peers(&peers(), window, late), peers());

        liveness.record_message("n2", late);
        assert_eq!(
            liveness.silent_peers(&peers(), window, late + Duration::from_millis(10)),
            vec!["n3".to_string()]
        );

        liveness.set_leader_since(None);
        assert!(liveness.silent_peers(&peers(), window, late).is_empty());
    }
}

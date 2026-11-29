//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//
//! Lease and read-index scenarios (dissertation §6.4, §6.4.1).
#![allow(clippy::expect_used, clippy::panic)]
//!
//! Each test drives one interleaving by hand on a three-node cluster whose
//! clocks advance in lockstep, the bounded drift a lease assumes, then checks
//! lease safety directly: while a leader serves a read from its lease, no node
//! leads a later term with commits the lease holder lacks. A failure here is a
//! stale read the lease served.

use std::collections::{BTreeMap, BTreeSet};

use basisdb_raft::raft::{Config, Effects, Message, Payload, RaftNode, ReadOnly};
use basisdb_raft::{Command, LogIndex, NodeId};

const IDS: [NodeId; 3] = [NodeId(1), NodeId(2), NodeId(3)];
const ELECTION_TIMEOUT: (u64, u64) = (10, 20);
const HEARTBEAT_INTERVAL: u64 = 3;

fn config(id: NodeId) -> Config {
    Config::new(id)
        .with_election_timeout(ELECTION_TIMEOUT.0, ELECTION_TIMEOUT.1)
        .with_heartbeat_interval(HEARTBEAT_INTERVAL)
        .with_parallel_disk_write(false)
        .with_read_only(ReadOnly::LeaseBased)
}

struct Cluster {
    nodes: BTreeMap<NodeId, RaftNode>,
    network: Vec<Message>,
    /// Directed links that lose every message sent on them.
    cut: BTreeSet<(NodeId, NodeId)>,
}

impl Cluster {
    fn new() -> Self {
        let nodes = IDS.iter().map(|&id| (id, RaftNode::new(config(id), &IDS))).collect();
        Self { nodes, network: Vec::new(), cut: BTreeSet::new() }
    }

    /// Send the node's messages, then apply what it committed so reads see it.
    fn absorb(&mut self, id: NodeId, effects: Effects) {
        let cut = &self.cut;
        let sent = effects.messages.into_iter().filter(|m| !cut.contains(&(m.from, m.to)));
        self.network.extend(sent);
        let node = self.nodes.get_mut(&id).expect("node exists");
        let commit = node.commit_index();
        node.advance(commit);
    }

    /// Advance every clock by one tick.
    fn tick(&mut self) {
        for id in IDS {
            let effects = self.nodes.get_mut(&id).expect("node exists").tick();
            self.absorb(id, effects);
        }
    }

    /// Deliver messages matching `pass`, and those they cause, until none
    /// is left. The rest stay in flight.
    fn deliver(&mut self, pass: impl Fn(&Message) -> bool) {
        while let Some(at) = self.network.iter().position(&pass) {
            let message = self.network.remove(at);
            let to = message.to;
            let effects = self.nodes.get_mut(&to).expect("node exists").step(message);
            self.absorb(to, effects);
        }
    }

    fn deliver_all(&mut self) {
        self.deliver(|_| true);
    }

    fn take(&mut self, pick: impl Fn(&Message) -> bool) -> Vec<Message> {
        let (picked, kept) = std::mem::take(&mut self.network).into_iter().partition(pick);
        self.network = kept;
        picked
    }

    /// Run until a leader has committed an entry in its term and every
    /// message is delivered, so the leader holds a lease.
    fn elect(&mut self) -> NodeId {
        for _ in 0..10 * ELECTION_TIMEOUT.1 {
            self.tick();
            self.deliver_all();
            let leader = self.nodes.values().find(|node| node.is_leader());
            if let Some(leader) = leader
                && leader.commit_index() > 0
            {
                return leader.id();
            }
        }
        panic!("no leader within {} ticks", 10 * ELECTION_TIMEOUT.1);
    }

    fn others(leader: NodeId) -> (NodeId, NodeId) {
        let mut rest = IDS.into_iter().filter(|&id| id != leader);
        (rest.next().expect("three nodes"), rest.next().expect("three nodes"))
    }

    /// Serve a read from `id`'s lease: confirmed at once, with no round.
    fn lease_read(&mut self, id: NodeId) -> Option<LogIndex> {
        let node = self.nodes.get_mut(&id).expect("node exists");
        let (read, effects) = node.request_read_index().ok()?;
        (effects.messages.is_empty() && node.read_index_ready(read)).then_some(read.index)
    }

    /// The leader of a term later than `old`'s, with its commit index.
    fn newer_leader(&self, old: NodeId) -> Option<(NodeId, u64, LogIndex)> {
        let old_term = self.nodes[&old].term();
        let newer = self.nodes.values().find(|node| node.is_leader() && node.term() > old_term);
        newer.map(|node| (node.id(), node.term(), node.commit_index()))
    }

    /// Lease safety: a read `old` serves from its lease covers every entry
    /// a leader of a later term has committed.
    fn assert_lease_safe(&mut self, old: NodeId) {
        let old_term = self.nodes[&old].term();
        let newer = self.newer_leader(old);
        let Some(index) = self.lease_read(old) else { return };
        if let Some((leader, term, commit)) = newer {
            assert!(
                index >= commit,
                "stale lease read: {old} served index {index} from its term {old_term} lease \
                 while {leader} leads term {term} with commit {commit}"
            );
        }
    }

    /// The scenario reached its point: a later leader committed past `old`.
    fn assert_newer_leader_committed(&self, old: NodeId) {
        let (leader, term, commit) = self.newer_leader(old).expect("a later term has a leader");
        let old_node = &self.nodes[&old];
        assert!(old_node.is_leader(), "{old} still believes it leads");
        assert!(
            commit > old_node.commit_index(),
            "{leader} of term {term} committed past {old}'s commit {}",
            old_node.commit_index()
        );
    }
}

fn is_read_index_request(message: &Message) -> bool {
    matches!(message.payload, Payload::ReadIndexRequest(_))
}

fn is_timeout_now(message: &Message) -> bool {
    matches!(message.payload, Payload::TimeoutNow)
}

/// A read-index round sent before `TimeoutNow` reaches its quorum
/// after it. The lease it grants overlaps the target's transfer election,
/// whose vote requests skip the voters' recent-leader guard.
#[test]
fn round_sent_before_timeout_now_grants_no_lease() {
    let mut cluster = Cluster::new();
    let old = cluster.elect();
    let (target, other) = Cluster::others(old);

    // A heartbeat starts a round, and the transfer starts before any follower
    // answers it.
    while !cluster.network.iter().any(is_read_index_request) {
        cluster.tick();
    }
    let effects = cluster.nodes.get_mut(&old).expect("leader").transfer_leadership(target);
    let effects = effects.expect("transfer starts");
    assert!(effects.messages.iter().any(is_timeout_now));
    cluster.absorb(old, effects);

    // `other` acknowledges the round, which reaches its quorum.
    cluster.deliver(|m| (m.from, m.to) == (old, other) || (m.from, m.to) == (other, old));
    // The target campaigns and wins with `other`. Nothing reaches `old`.
    cluster.deliver(|m| m.to != old);

    cluster.assert_newer_leader_committed(old);
    cluster.assert_lease_safe(old);
}

/// A read that falls back to a read-index round once the lease is fenced
/// waits for that round's own quorum. A round confirmed before the read began
/// proves nothing about entries a later leader has committed since (§6.4).
#[test]
fn read_waits_for_its_own_round() {
    let mut cluster = Cluster::new();
    let old = cluster.elect();
    let (target, _) = Cluster::others(old);

    // A heartbeat round reaches its quorum, then the leader hands off.
    while !cluster.network.iter().any(is_read_index_request) {
        cluster.tick();
    }
    cluster.deliver_all();
    let effects = cluster.nodes.get_mut(&old).expect("leader").transfer_leadership(target);
    cluster.absorb(old, effects.expect("transfer starts"));
    cluster.deliver(|m| m.to != old);
    cluster.assert_newer_leader_committed(old);
    let (leader, term, commit) = cluster.newer_leader(old).expect("a later term has a leader");

    let node = cluster.nodes.get_mut(&old).expect("node exists");
    let (read, effects) = node.request_read_index().expect("the old leader still leads");
    assert!(!effects.messages.is_empty(), "the fenced lease falls back to a round");
    assert!(
        !node.read_index_ready(read),
        "stale read: {old} reported a read at index {read:?} ready before its own round reached \
         a quorum, while {leader} leads term {term} with commit {commit}"
    );
}

/// After a transfer aborts, a heartbeat round renews the lease, then
/// a delayed `TimeoutNow` starts the target's transfer election inside it.
#[test]
fn delayed_timeout_now_after_abort_finds_no_lease() {
    let mut cluster = Cluster::new();
    let old = cluster.elect();
    let (target, _) = Cluster::others(old);

    let effects = cluster.nodes.get_mut(&old).expect("leader").transfer_leadership(target);
    cluster.absorb(old, effects.expect("transfer starts"));
    let delayed = cluster.take(is_timeout_now);
    assert_eq!(delayed.len(), 1, "the caught-up target is sent TimeoutNow at once");

    // The transfer expires after an election timeout, and the leader takes
    // proposals again.
    for _ in 0..ELECTION_TIMEOUT.1 {
        cluster.tick();
        cluster.deliver_all();
    }
    let proposed = cluster.nodes.get_mut(&old).expect("leader").propose(Command(vec![1]));
    cluster.absorb(old, proposed.expect("the aborted transfer admits proposals").1);
    cluster.deliver_all();

    // A heartbeat round reaches its quorum after the abort.
    while !cluster.network.iter().any(is_read_index_request) {
        cluster.tick();
        cluster.deliver(|m| !is_read_index_request(m));
    }
    cluster.deliver_all();

    cluster.network.extend(delayed);
    cluster.deliver(|m| m.to != old);

    cluster.assert_newer_leader_committed(old);
    cluster.assert_lease_safe(old);
}

/// A follower that acknowledged the lease crashes and restarts. It
/// has lost its record of the leader's contact, so it would vote for a
/// candidate cut off from the leader at once, inside the lease.
#[test]
fn restarted_follower_votes_for_no_one_inside_the_lease() {
    let mut cluster = Cluster::new();
    let old = cluster.elect();
    let (follower, candidate) = Cluster::others(old);
    cluster.cut.extend([(old, candidate), (candidate, old)]);
    cluster.take(|m| m.from == candidate || m.to == candidate);

    // The leader keeps its lease with `follower` alone while the cut-off
    // candidate's election timer runs out. Hold its pre-votes back.
    while !cluster.nodes[&candidate].is_precandidate() {
        cluster.tick();
        cluster.deliver(|m| m.from != candidate);
    }

    let persistent = cluster.nodes[&follower].persistent().clone();
    cluster.nodes.insert(follower, RaftNode::restore(config(follower), persistent));

    cluster.deliver(|m| m.to != old);
    assert!(cluster.lease_read(old).is_some(), "{old} still serves reads from its lease");
    cluster.assert_lease_safe(old);
}

/// Restored nodes refuse votes for a minimum election timeout, which their
/// own election timers already wait out: a cluster restarted at once still
/// elects a leader.
#[test]
fn full_cluster_restart_elects_a_leader() {
    let mut cluster = Cluster::new();
    let old = cluster.elect();
    let term = cluster.nodes[&old].term();

    let restored = IDS.map(|id| (id, cluster.nodes[&id].persistent().clone()));
    for (id, persistent) in restored {
        cluster.nodes.insert(id, RaftNode::restore(config(id), persistent));
    }
    cluster.network.clear();

    let leader = cluster.elect();
    assert!(cluster.nodes[&leader].term() > term, "the restarted cluster elects in a new term");
}

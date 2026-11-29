//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//
//! Elections across membership changes (dissertation §4.1, §4.2.3).
#![allow(clippy::expect_used, clippy::panic)]
//!
//! Each test drives one interleaving by hand on a cluster whose links can be
//! cut and whose nodes can crash, then checks who leads.

use std::collections::{BTreeMap, BTreeSet};

use basisdb_raft::raft::{Config, ConfigChange, Effects, Message, RaftNode};
use basisdb_raft::{Command, NodeId};

const VOTERS: [NodeId; 3] = [NodeId(1), NodeId(2), NodeId(3)];
const ELECTION_TIMEOUT: (u64, u64) = (10, 20);

fn config(id: NodeId) -> Config {
    Config::new(id)
        .with_election_timeout(ELECTION_TIMEOUT.0, ELECTION_TIMEOUT.1)
        .with_heartbeat_interval(3)
        .with_parallel_disk_write(false)
}

struct Cluster {
    nodes: BTreeMap<NodeId, RaftNode>,
    network: Vec<Message>,
    /// Nodes cut off from every other node.
    cut: BTreeSet<NodeId>,
}

impl Cluster {
    fn new(nodes: impl IntoIterator<Item = RaftNode>) -> Self {
        let nodes = nodes.into_iter().map(|node| (node.id(), node)).collect();
        Self { nodes, network: Vec::new(), cut: BTreeSet::new() }
    }

    fn absorb(&mut self, id: NodeId, effects: Effects) {
        let cut = &self.cut;
        let sent = effects.messages.into_iter().filter(|m| !cut.contains(&m.from));
        self.network.extend(sent.filter(|m| !cut.contains(&m.to)));
        if let Some(node) = self.nodes.get_mut(&id) {
            let commit = node.commit_index();
            node.advance(commit);
        }
    }

    fn tick(&mut self) {
        let ids: Vec<NodeId> = self.nodes.keys().copied().collect();
        for id in ids {
            let effects = self.nodes.get_mut(&id).expect("live").tick();
            self.absorb(id, effects);
        }
    }

    /// Deliver every message, and those they cause, to the nodes still live.
    fn deliver_all(&mut self) {
        while let Some(message) = self.network.pop() {
            let to = message.to;
            let Some(node) = self.nodes.get_mut(&to) else { continue };
            let effects = node.step(message);
            self.absorb(to, effects);
        }
    }

    fn leader(&self) -> Option<NodeId> {
        self.nodes.values().find(|node| node.is_leader()).map(RaftNode::id)
    }

    fn elect(&mut self) -> NodeId {
        for _ in 0..10 * ELECTION_TIMEOUT.1 {
            self.tick();
            self.deliver_all();
            if let Some(leader) = self.leader() {
                return leader;
            }
        }
        panic!("no leader within {} ticks", 10 * ELECTION_TIMEOUT.1);
    }

    fn change(&mut self, leader: NodeId, change: &ConfigChange) {
        let node = self.nodes.get_mut(&leader).expect("live");
        let (_, effects) = node.propose_config_change(change).expect("leader accepts");
        self.absorb(leader, effects);
        self.deliver_all();
    }

    fn propose(&mut self, leader: NodeId) {
        let node = self.nodes.get_mut(&leader).expect("live");
        let (_, effects) = node.propose(Command(vec![1])).expect("leader accepts");
        self.absorb(leader, effects);
        self.deliver_all();
    }
}

/// A server just made a voter holds the longest log once the leader
/// crashes, and a voter that never appended the new configuration must
/// elect it. Servers process RPCs without consulting their configuration
/// (§4.1), so that voter grants its vote, and the cluster elects a leader.
#[test]
fn voter_elects_a_server_it_has_not_seen_added() {
    let joining = NodeId(4);
    let mut cluster =
        Cluster::new(VOTERS.iter().chain([&joining]).map(|&id| RaftNode::new(config(id), &VOTERS)));
    let leader = cluster.elect();
    let mut followers = VOTERS.into_iter().filter(|&id| id != leader);
    let (caught_up, lagging) = (followers.next().expect("two"), followers.next().expect("two"));
    cluster.change(leader, &ConfigChange::AddLearner(joining));
    // Heartbeats bring the learner up to the leader's log.
    for _ in 0..ELECTION_TIMEOUT.0 {
        cluster.tick();
        cluster.deliver_all();
    }

    // The new configuration commits on the leader, `caught_up` and `joining`.
    cluster.cut.insert(lagging);
    cluster.change(leader, &ConfigChange::AddVoter(joining));
    // Only `joining` holds the leader's last entry when it crashes.
    cluster.cut.insert(caught_up);
    cluster.propose(leader);
    cluster.nodes.remove(&leader);
    cluster.cut.clear();

    for _ in 0..20 * ELECTION_TIMEOUT.1 {
        cluster.tick();
        cluster.deliver_all();
    }
    assert_eq!(cluster.leader(), Some(joining), "only {joining} holds every entry and can lead");
}

/// A server removed before it learned of its removal hears no more
/// heartbeats, times out and asks for votes in ever higher terms. A leader
/// that holds a quorum ignores those requests (§4.2.3), so it keeps its
/// term and leadership.
#[test]
fn removed_server_does_not_depose_the_leader() {
    let mut cluster =
        Cluster::new(VOTERS.map(|id| RaftNode::new(config(id).with_prevote(false), &VOTERS)));
    let leader = cluster.elect();
    let term = cluster.nodes[&leader].term();
    let removed = VOTERS.into_iter().find(|&id| id != leader).expect("three voters");

    cluster.cut.insert(removed);
    cluster.change(leader, &ConfigChange::RemoveVoter(removed));
    cluster.cut.clear();

    for _ in 0..20 * ELECTION_TIMEOUT.1 {
        cluster.tick();
        cluster.deliver_all();
    }
    assert!(cluster.nodes[&removed].term() > term, "{removed} campaigned in later terms");
    assert_eq!(cluster.leader(), Some(leader), "{leader} still leads");
    assert_eq!(cluster.nodes[&leader].term(), term, "{leader} kept term {term}");
}

//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//
//! Liveness scenarios the simulation's catch-up and settle checks found.
#![allow(clippy::expect_used, clippy::panic)]
//!
//! Each test drives one interleaving by hand, then checks that the cluster
//! makes progress: a follower catches up, or an election succeeds. Delivery
//! is bounded, so a livelock fails an assertion instead of hanging the test.

use std::collections::{BTreeMap, BTreeSet};

use basisdb_raft::raft::{
    Config, Effects, InstallSnapshotRequest, Message, Payload, RaftNode, SnapshotOutcome,
};
use basisdb_raft::{Command, NodeId};

const ELECTION_TIMEOUT: (u64, u64) = (10, 20);
/// Messages delivered per round before the rest wait for the next round.
const ROUND: usize = 1000;
/// Rounds a scenario runs once its fault heals.
const ROUNDS: u64 = 20 * ELECTION_TIMEOUT.1;

fn config(id: NodeId) -> Config {
    Config::new(id)
        .with_election_timeout(ELECTION_TIMEOUT.0, ELECTION_TIMEOUT.1)
        .with_heartbeat_interval(3)
        .with_parallel_disk_write(false)
}

fn ids(count: u64) -> Vec<NodeId> {
    (1..=count).map(NodeId).collect()
}

struct Cluster {
    nodes: BTreeMap<NodeId, RaftNode>,
    network: Vec<Message>,
    /// Every message sent, which a delayed network may deliver again.
    sent: Vec<Message>,
    /// Directed links that lose every message sent on them.
    cut: BTreeSet<(NodeId, NodeId)>,
    /// Snapshot transfers in flight, each the request its data would carry.
    transfers: Vec<Message>,
}

impl Cluster {
    fn new(count: u64, configure: impl Fn(Config) -> Config) -> Self {
        let voters = ids(count);
        let nodes =
            voters.iter().map(|&id| (id, RaftNode::new(configure(config(id)), &voters))).collect();
        Self {
            nodes,
            network: Vec::new(),
            sent: Vec::new(),
            cut: BTreeSet::new(),
            transfers: Vec::new(),
        }
    }

    fn node(&mut self, id: NodeId) -> &mut RaftNode {
        self.nodes.get_mut(&id).expect("live")
    }

    fn absorb(&mut self, id: NodeId, effects: Effects) {
        let term = self.nodes.get(&id).map_or(0, RaftNode::term);
        self.transfers.extend(effects.send_snapshots.into_iter().map(|snapshot| Message {
            from: id,
            to: snapshot.to,
            term,
            payload: Payload::InstallSnapshotRequest(InstallSnapshotRequest {
                meta: snapshot.meta,
            }),
        }));
        self.sent.extend(effects.messages.iter().cloned());
        let cut = &self.cut;
        self.network
            .extend(effects.messages.into_iter().filter(|m| !cut.contains(&(m.from, m.to))));
        if let Some(node) = self.nodes.get_mut(&id) {
            let commit = node.commit_index();
            node.advance(commit);
        }
    }

    fn tick(&mut self, id: NodeId) {
        let effects = self.node(id).tick();
        self.absorb(id, effects);
    }

    fn tick_all(&mut self) {
        let live: Vec<NodeId> = self.nodes.keys().copied().collect();
        for id in live {
            self.tick(id);
        }
    }

    fn step(&mut self, message: Message) {
        let to = message.to;
        let Some(node) = self.nodes.get_mut(&to) else { return };
        let effects = node.step(message);
        self.absorb(to, effects);
    }

    /// Deliver what is in flight, in the order sent, and what that causes,
    /// up to `ROUND` messages, then finish every snapshot transfer.
    fn deliver(&mut self) {
        for _ in 0..ROUND {
            if self.network.is_empty() {
                break;
            }
            let message = self.network.remove(0);
            self.step(message);
        }
        for transfer in std::mem::take(&mut self.transfers) {
            let (from, to) = (transfer.from, transfer.to);
            let reachable = !self.cut.contains(&(from, to)) && self.nodes.contains_key(&to);
            if reachable {
                self.step(transfer);
            }
            let outcome =
                if reachable { SnapshotOutcome::Delivered } else { SnapshotOutcome::Failed };
            if let Some(node) = self.nodes.get_mut(&from) {
                node.report_snapshot(to, outcome);
            }
        }
    }

    fn run(&mut self, rounds: u64) {
        for _ in 0..rounds {
            self.tick_all();
            self.deliver();
        }
    }

    /// Run until a leader has committed an entry and every follower has it.
    fn elect(&mut self) -> NodeId {
        for _ in 0..ROUNDS {
            self.run(1);
            let Some(leader) = self.nodes.values().find(|node| node.is_leader()) else { continue };
            let commit = leader.commit_index();
            if commit > 0 && self.nodes.values().all(|node| node.commit_index() == commit) {
                return leader.id();
            }
        }
        panic!("no leader within {ROUNDS} rounds");
    }

    fn propose(&mut self, leader: NodeId) {
        let (_, effects) = self.node(leader).propose(Command(vec![1])).expect("leader accepts");
        self.absorb(leader, effects);
        self.deliver();
    }

    fn compact(&mut self, id: NodeId) {
        let node = self.node(id);
        let commit = node.commit_index();
        node.compact(commit).expect("applied entries compact");
    }

    fn isolate(&mut self, id: NodeId) {
        let others: Vec<NodeId> = self.nodes.keys().copied().filter(|&other| other != id).collect();
        for other in others {
            self.cut.extend([(id, other), (other, id)]);
        }
    }
}

/// A follower is cut off while the leader's appends to it fill its window,
/// then the leader compacts past them. The appends are lost, so no answer
/// reopens the window, and the entries they carried are gone. The leader
/// must send the follower a snapshot (§5).
#[test]
fn leader_snapshots_a_follower_whose_window_filled() {
    let mut cluster = Cluster::new(3, |config| Config { max_inflight_msgs: 2, ..config });
    let leader = cluster.elect();
    let lagging = ids(3).into_iter().find(|&id| id != leader).expect("three nodes");

    cluster.isolate(lagging);
    for _ in 0..4 {
        cluster.propose(leader);
    }
    cluster.compact(leader);
    cluster.cut.clear();

    cluster.run(ROUNDS);
    let commit = cluster.nodes[&leader].commit_index();
    let caught_up = cluster.nodes[&lagging].commit_index();
    assert_eq!(caught_up, commit, "{lagging} reached the leader's commit {commit}");
}

/// A follower's answers are lost while it appends and commits entries, and
/// it compacts them. A late copy of an old append then reaches it, below
/// its snapshot. Rejecting it would back the leader up to the same append
/// forever, so the follower answers with its commit index, as etcd does.
#[test]
fn follower_answers_an_append_below_its_snapshot() {
    let mut cluster = Cluster::new(3, |config| config);
    let leader = cluster.elect();
    let follower = ids(3).into_iter().find(|&id| id != leader).expect("three nodes");
    let first_append = cluster.sent.len();

    cluster.cut.insert((follower, leader));
    for _ in 0..3 {
        cluster.propose(leader);
    }
    cluster.run(2 * 3);
    cluster.compact(follower);
    let snapshot = cluster.nodes[&follower].persistent().log.snapshot_index();
    let late = cluster.sent[first_append..]
        .iter()
        .find(|m| m.from == leader && m.to == follower)
        .cloned()
        .expect("the leader sent the follower an append");

    cluster.cut.clear();
    cluster.step(late);
    cluster.run(ROUNDS);
    let matched = cluster.nodes[&leader].match_index(follower).expect("leader tracks it");
    assert!(matched >= snapshot, "the leader matched {follower} at {matched}, below {snapshot}");
}

/// With one of four voters down, an election needs every live vote. A
/// pre-candidate that hears a higher-term vote request steps down, and as
/// a follower it must still answer the request, as etcd's `Step` does on a
/// higher term, or no candidate ever gathers a quorum.
#[test]
fn precandidate_answers_the_vote_request_it_steps_down_on() {
    let mut cluster = Cluster::new(4, |config| config);
    let leader = cluster.elect();
    cluster.nodes.remove(&leader);
    let live: Vec<NodeId> = cluster.nodes.keys().copied().collect();
    let (waiting, campaigner, voter) = (live[0], live[1], live[2]);

    // `waiting` becomes a pre-candidate whose own requests are lost.
    while !cluster.nodes[&waiting].is_precandidate() {
        cluster.tick(waiting);
    }
    cluster.network.clear();
    for _ in 0..ELECTION_TIMEOUT.0 {
        cluster.tick(voter);
    }
    while !cluster.nodes[&campaigner].is_precandidate() {
        cluster.tick(campaigner);
    }
    cluster.network.retain(|m| m.from == campaigner);
    cluster.deliver();
    assert!(cluster.nodes[&campaigner].is_leader(), "{campaigner} won with every live vote");
}

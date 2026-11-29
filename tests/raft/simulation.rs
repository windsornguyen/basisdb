//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Deterministic simulation of a three-node Raft cluster.
//!
//! Hegel drives the public `RaftNode` API through every schedule a lossy,
//! reordering network and crashing nodes can produce: messages are delivered
//! in any order, dropped, duplicated or cut by partitions, and nodes crash and
//! restart from the state they last persisted. After every step the cluster is
//! checked against the safety properties of Figure 3.2 of Ongaro's
//! dissertation, plus the follower invariants that broke in practice.

// Hegel's rules take their `TestCase` by value, and node ids are 1..=3.
#![allow(clippy::needless_pass_by_value, clippy::cast_possible_truncation, clippy::expect_used)]

use std::collections::{BTreeMap, BTreeSet};

use hegel::TestCase;
use hegel::generators as gs;

use basisdb_raft::raft::{
    Config, ConfigChange, Effects, Entry, InstallSnapshotRequest, Members, Message, Payload,
    Persistent, RaftNode, ReadOnly, SnapshotOutcome,
};
use basisdb_raft::{Command, LogIndex, NodeId, ReadIndex, Term};

#[path = "simulation/checks.rs"]
mod checks;
#[path = "simulation/lease.rs"]
mod lease;

// Four nodes: the smallest cluster in which two single-server changes can
// yield configurations with disjoint quorums (Ongaro's 2015 raft-dev bug).
const NODES: usize = 4;

// Mirrors basisdb_node::raft_config, so the simulation runs the production policy.
fn config(id: NodeId, read_only: ReadOnly) -> Config {
    let mut config = Config::new(id).with_read_only(read_only);
    config.max_bytes_per_msg = 128 * 1024;
    config.max_inflight_msgs = 16;
    config
}

fn node_id(index: usize) -> NodeId {
    NodeId(index as u64 + 1)
}

/// An entry some node has reported committed, and the term of the node that
/// first reported it. Every leader of a later term must hold the entry.
struct Committed {
    observed_in: Term,
    entry: Entry,
}

/// A read-index request a leader accepted, and the highest index committed
/// anywhere when it was made. A linearizable read must cover that index.
struct PendingRead {
    node: usize,
    read: ReadIndex,
    floor: LogIndex,
}

struct Cluster {
    nodes: Vec<Option<RaftNode>>,
    disks: Vec<Persistent>,
    network: Vec<Message>,
    /// Snapshot transfers in flight, each the request its data would carry.
    snapshots: Vec<Message>,
    cut: BTreeSet<(NodeId, NodeId)>,
    leaders: BTreeMap<Term, NodeId>,
    committed: BTreeMap<LogIndex, Committed>,
    commit_floor: Vec<LogIndex>,
    leader_logs: Vec<Option<(Term, Vec<Entry>)>>,
    reads: Vec<PendingRead>,
    /// Whether each node led after its last step, which decides whether
    /// its next save may follow its sends.
    leading: Vec<bool>,
    /// Nodes whose last save the disk has not yet completed.
    unsynced: BTreeSet<usize>,
    /// Every `TimeoutNow` sent, which the network may deliver again later.
    timeout_nows: Vec<Message>,
    next_command: u64,
    read_only: ReadOnly,
    /// Clocks advance only together, the bounded drift leases assume (§6.4.1).
    lockstep: bool,
    /// Ticks `elapse` has advanced every clock by.
    clock: u64,
    /// When each node last acknowledged a read-index round, by `clock`.
    lease_acks: Vec<Option<u64>>,
}

impl Cluster {
    fn new(read_only: ReadOnly, lockstep: bool) -> Self {
        let voters: Vec<NodeId> = (0..NODES).map(node_id).collect();
        let nodes: Vec<RaftNode> =
            voters.iter().map(|&id| RaftNode::new(config(id, read_only), &voters)).collect();
        Cluster {
            disks: nodes.iter().map(|node| node.persistent().clone()).collect(),
            nodes: nodes.into_iter().map(Some).collect(),
            network: Vec::new(),
            snapshots: Vec::new(),
            cut: BTreeSet::new(),
            leaders: BTreeMap::new(),
            committed: BTreeMap::new(),
            commit_floor: vec![0; NODES],
            leader_logs: vec![None; NODES],
            reads: Vec::new(),
            leading: vec![false; NODES],
            unsynced: BTreeSet::new(),
            timeout_nows: Vec::new(),
            next_command: 0,
            read_only,
            lockstep,
            clock: 0,
            lease_acks: vec![None; NODES],
        }
    }

    fn draw_node(tc: &TestCase) -> usize {
        tc.draw(gs::integers::<usize>().min_value(0).max_value(NODES - 1))
    }

    fn draw_message(&self, tc: &TestCase) -> usize {
        tc.draw(gs::integers::<usize>().min_value(0).max_value(self.network.len() - 1))
    }

    /// Save, send and apply in the order the node runtime does. A node that
    /// led before and after the step sends first, since a leader's appends
    /// may replicate before its own write (§10.2.1), and the write lands in
    /// `complete_disk_write`. Any other step saves first, so no vote or
    /// acknowledgment leaves before it is durable. A leader counts its own
    /// log only once told its write completed. A snapshot becomes a transfer
    /// that `deliver_snapshot` or `fail_snapshot` ends.
    fn absorb(&mut self, index: usize, effects: Effects) {
        let Some(node) = self.nodes[index].as_mut() else { return };
        let parallel = self.leading[index] && node.is_leader();
        self.leading[index] = node.is_leader();
        if effects.persist && !parallel {
            self.disks[index] = node.persistent().clone();
        }
        if effects.persist && node.is_leader() {
            self.unsynced.insert(index);
        }
        self.snapshots.extend(effects.send_snapshots.into_iter().map(|snapshot| Message {
            from: node.id(),
            to: snapshot.to,
            term: node.term(),
            payload: Payload::InstallSnapshotRequest(InstallSnapshotRequest {
                meta: snapshot.meta,
            }),
        }));
        for message in effects.messages {
            if self.cut.contains(&(message.from, message.to)) {
                continue;
            }
            if matches!(message.payload, Payload::TimeoutNow) {
                self.timeout_nows.push(message.clone());
            }
            if matches!(message.payload, Payload::ReadIndexResponse(_)) {
                self.lease_acks[index] = Some(self.clock);
            }
            self.network.push(message);
        }
        let applied = node.committed().map(|entry| entry.index).last();
        if let Some(index) = applied {
            node.advance(index);
        }
        // Config and no-op entries carry no command, so the iterator skips
        // them. Advancing past them is what lets read_index_ready see them
        // applied.
        let commit = node.commit_index();
        node.advance(commit);
        self.check();
    }

    fn draw_snapshot(tc: &TestCase, len: usize) -> usize {
        tc.draw(gs::integers::<usize>().min_value(0).max_value(len - 1))
    }

    fn report_snapshot(&mut self, from: NodeId, to: NodeId, outcome: SnapshotOutcome) {
        let sender = (from.0 - 1) as usize;
        let Some(node) = self.nodes[sender].as_mut() else { return };
        node.report_snapshot(to, outcome);
        self.check();
    }

    fn draw_from(tc: &TestCase, indices: &[usize]) -> usize {
        tc.assume(!indices.is_empty());
        let last = indices.len().saturating_sub(1);
        indices[tc.draw(gs::integers::<usize>().min_value(0).max_value(last))]
    }

    fn crash_node(&mut self, index: usize) {
        // A crashed sender's transfers die with it, and its next boot is no leader to report to.
        self.snapshots.retain(|transfer| transfer.from != node_id(index));
        self.reads.retain(|read| read.node != index);
        self.nodes[index] = None;
        self.commit_floor[index] = 0;
        self.leader_logs[index] = None;
        self.leading[index] = false;
        self.unsynced.remove(&index);
    }

    fn restart_node(&mut self, index: usize) {
        let config = config(node_id(index), self.read_only);
        self.nodes[index] = Some(RaftNode::restore(config, self.disks[index].clone()));
    }
}

// Weights keep the network busy relative to the clock, so leaders hold their
// terms long enough to commit; disruptive events stay rare enough that each
// schedule mixes stable stretches with crashes, partitions and duplicates.
#[hegel::state_machine]
impl Cluster {
    /// Advance one node's clock alone, modelling clock skew.
    #[rule(weight = 1.0)]
    fn tick(&mut self, tc: TestCase) {
        tc.assume(!self.lockstep);
        let index = Self::draw_node(&tc);
        tc.assume(self.nodes[index].is_some());
        let ticks = tc.draw(gs::integers::<u32>().min_value(1).max_value(30));
        for _ in 0..ticks {
            let Some(node) = self.nodes[index].as_mut() else { return };
            let effects = node.tick();
            self.absorb(index, effects);
        }
    }

    /// Advance every live node's clock together, so elections and heartbeats
    /// fire at the production timeouts.
    #[rule(weight = 2.0)]
    fn elapse(&mut self, tc: TestCase) {
        let ticks = tc.draw(gs::integers::<u32>().min_value(1).max_value(30));
        for _ in 0..ticks {
            self.clock += 1;
            for index in 0..NODES {
                let Some(node) = self.nodes[index].as_mut() else { continue };
                let effects = node.tick();
                self.absorb(index, effects);
            }
        }
    }

    #[rule(weight = 8.0)]
    fn deliver(&mut self, tc: TestCase) {
        tc.assume(!self.network.is_empty());
        let count = tc.draw(gs::integers::<usize>().min_value(1).max_value(16));
        for _ in 0..count {
            if self.network.is_empty() {
                return;
            }
            let message = self.network.swap_remove(self.draw_message(&tc));
            let index = (message.to.0 - 1) as usize;
            let Some(node) = self.nodes[index].as_mut() else { continue };
            let effects = node.step(message);
            self.absorb(index, effects);
        }
    }

    #[rule(weight = 1.0)]
    fn duplicate(&mut self, tc: TestCase) {
        tc.assume(!self.network.is_empty());
        let message = self.network[self.draw_message(&tc)].clone();
        self.network.push(message);
    }

    /// Deliver a `TimeoutNow` sent at any earlier point once more, as a
    /// network that delays and duplicates messages can, even after the
    /// transfer that sent it has ended.
    #[rule(weight = 1.0)]
    fn replay_timeout_now(&mut self, tc: TestCase) {
        tc.assume(!self.timeout_nows.is_empty());
        let last = self.timeout_nows.len() - 1;
        let at = tc.draw(gs::integers::<usize>().min_value(0).max_value(last));
        self.network.push(self.timeout_nows[at].clone());
    }

    /// Finish a node's pending disk write and signal it, as the runtime
    /// does after each save (§10.2.1).
    #[rule(weight = 4.0)]
    fn complete_disk_write(&mut self, tc: TestCase) {
        let pending: Vec<usize> = self.unsynced.iter().copied().collect();
        let index = Self::draw_from(&tc, &pending);
        self.unsynced.remove(&index);
        let node = self.nodes[index].as_mut().expect("a crash discards its pending write");
        self.disks[index] = node.persistent().clone();
        let written = node.persistent().log.last_index();
        let effects = node.disk_write_complete(written);
        self.absorb(index, effects);
    }

    /// Finish a snapshot transfer: the follower steps the request its data
    /// carried, then the leader learns the transfer reached it, as the
    /// runtime reports after the follower's reply. A cut link or a crashed
    /// follower fails the transfer instead.
    #[rule(weight = 2.0)]
    fn deliver_snapshot(&mut self, tc: TestCase) {
        tc.assume(!self.snapshots.is_empty());
        let transfer = self.snapshots.swap_remove(Self::draw_snapshot(&tc, self.snapshots.len()));
        let (from, to) = (transfer.from, transfer.to);
        let receiver = (to.0 - 1) as usize;
        let reachable = !self.cut.contains(&(from, to)) && self.nodes[receiver].is_some();
        if reachable {
            let node = self.nodes[receiver].as_mut().expect("checked live");
            let effects = node.step(transfer);
            self.absorb(receiver, effects);
        }
        let outcome = if reachable { SnapshotOutcome::Delivered } else { SnapshotOutcome::Failed };
        self.report_snapshot(from, to, outcome);
    }

    #[rule(weight = 0.5)]
    fn fail_snapshot(&mut self, tc: TestCase) {
        tc.assume(!self.snapshots.is_empty());
        let transfer = self.snapshots.swap_remove(Self::draw_snapshot(&tc, self.snapshots.len()));
        self.report_snapshot(transfer.from, transfer.to, SnapshotOutcome::Failed);
    }

    #[rule(weight = 1.0)]
    fn drop_message(&mut self, tc: TestCase) {
        tc.assume(!self.network.is_empty());
        let at = self.draw_message(&tc);
        self.network.swap_remove(at);
    }

    #[rule(weight = 3.0)]
    fn propose(&mut self, tc: TestCase) {
        let index = Self::draw_node(&tc);
        let Some(node) = self.nodes[index].as_mut() else { return tc.assume(false) };
        tc.assume(node.is_leader());
        let command = Command(self.next_command.to_le_bytes().to_vec());
        self.next_command += 1;
        if let Ok((_, effects)) = node.propose(command) {
            self.absorb(index, effects);
        }
    }

    /// Change membership within the four node ids. One draw in three sets a
    /// random voter set, the other ids as learners, which goes through joint
    /// consensus when more than one voter changes. Otherwise move one server:
    /// promote a learner, else shrink a full cluster, else add a learner.
    #[rule(weight = 0.5)]
    fn reconfigure(&mut self, tc: TestCase) {
        let index = Self::draw_node(&tc);
        let Some(node) = self.nodes[index].as_mut() else { return tc.assume(false) };
        tc.assume(node.is_leader());
        let configuration = node.configuration();
        let voters: Vec<NodeId> = configuration.voters().collect();
        let change = if tc.draw(gs::integers::<u8>().min_value(0).max_value(2)) == 0 {
            // A non-empty subset of the ids, one bit per node.
            let mask = tc.draw(gs::integers::<u32>().min_value(1).max_value((1 << NODES) - 1));
            let (picked, learners): (Vec<usize>, Vec<usize>) =
                (0..NODES).partition(|bit| mask & (1 << bit) != 0);
            let members =
                Members::new(picked.into_iter().map(node_id), learners.into_iter().map(node_id));
            ConfigChange::SetMembers(members.expect("voters and learners are disjoint"))
        } else if let Some(learner) = configuration.learners().next() {
            ConfigChange::AddVoter(learner)
        } else if voters.len() == NODES {
            let at = tc.draw(gs::integers::<usize>().min_value(0).max_value(voters.len() - 1));
            ConfigChange::RemoveVoter(voters[at])
        } else {
            let missing: Vec<NodeId> =
                (0..NODES).map(node_id).filter(|id| !configuration.is_member(*id)).collect();
            tc.assume(!missing.is_empty());
            let at = tc.draw(gs::integers::<usize>().min_value(0).max_value(missing.len() - 1));
            ConfigChange::AddLearner(missing[at])
        };
        if let Ok((_, effects)) = node.propose_config_change(&change) {
            self.absorb(index, effects);
        }
    }

    /// Move leadership from a leader to a drawn voter (§3.10).
    #[rule(weight = 1.0)]
    fn transfer(&mut self, tc: TestCase) {
        let leaders: Vec<usize> = (0..NODES)
            .filter(|&at| self.nodes[at].as_ref().is_some_and(RaftNode::is_leader))
            .collect();
        let index = Self::draw_from(&tc, &leaders);
        let node = self.nodes[index].as_mut().expect("a leader is live");
        let voters: Vec<NodeId> = node.configuration().voters().collect();
        let at = tc.draw(gs::integers::<usize>().min_value(0).max_value(voters.len() - 1));
        if let Ok(effects) = node.transfer_leadership(voters[at]) {
            self.absorb(index, effects);
        }
    }

    #[rule(weight = 1.0)]
    fn read(&mut self, tc: TestCase) {
        let index = Self::draw_node(&tc);
        let Some(node) = self.nodes[index].as_mut() else { return tc.assume(false) };
        tc.assume(node.is_leader());
        if let Ok((read, effects)) = node.request_read_index() {
            let floor = self.committed.keys().max().copied().unwrap_or(0);
            self.reads.push(PendingRead { node: index, read, floor });
            self.absorb(index, effects);
        }
    }

    /// Compact a prefix of what the node has applied, as the runtime does
    /// after writing a snapshot.
    #[rule(weight = 0.5)]
    fn compact(&mut self, tc: TestCase) {
        let index = Self::draw_node(&tc);
        let Some(node) = self.nodes[index].as_mut() else { return tc.assume(false) };
        let snapshot_index = node.persistent().log.snapshot_index();
        tc.assume(node.last_applied() > snapshot_index);
        let through = tc.draw(
            gs::integers::<LogIndex>().min_value(snapshot_index + 1).max_value(node.last_applied()),
        );
        let effects = node.compact(through).expect("an applied, uncompacted index compacts");
        self.absorb(index, effects);
    }

    #[rule(weight = 0.3)]
    fn crash(&mut self, tc: TestCase) {
        let index = Self::draw_node(&tc);
        tc.assume(self.nodes[index].is_some());
        self.crash_node(index);
        self.check();
    }

    #[rule(weight = 1.0)]
    fn restart(&mut self, tc: TestCase) {
        let index = Self::draw_node(&tc);
        tc.assume(self.nodes[index].is_none());
        self.restart_node(index);
        self.check();
    }

    /// Crash a node and restart it before any clock advances, so it loses
    /// the leader contact it may have acknowledged a moment before.
    #[rule(weight = 0.5)]
    fn reboot(&mut self, tc: TestCase) {
        let index = Self::draw_node(&tc);
        tc.assume(self.nodes[index].is_some());
        self.crash_node(index);
        self.restart_node(index);
        self.check();
    }

    /// Restart followers inside a lease, then let another node campaign.
    #[rule(weight = 0.5)]
    fn restart_inside_lease(&mut self, tc: TestCase) {
        tc.assume(self.lockstep);
        self.restart_acked_and_campaign(&tc);
    }

    #[rule(weight = 0.3)]
    fn partition(&mut self, tc: TestCase) {
        let a = node_id(Self::draw_node(&tc));
        let b = node_id(Self::draw_node(&tc));
        tc.assume(a != b);
        self.cut.insert((a, b));
        self.cut.insert((b, a));
    }

    #[rule(weight = 0.5)]
    fn heal(&mut self, _tc: TestCase) {
        self.cut.clear();
    }
}

#[hegel::test]
fn raft_safety(tc: TestCase) {
    hegel::stateful::machine(Cluster::new(ReadOnly::Safe, false)).steps(600).run(tc);
}

/// Lease reads keep Read Index Safety while clocks advance in lockstep.
#[hegel::test]
fn raft_lease_safety(tc: TestCase) {
    hegel::stateful::machine(Cluster::new(ReadOnly::LeaseBased, true)).steps(600).run(tc);
}

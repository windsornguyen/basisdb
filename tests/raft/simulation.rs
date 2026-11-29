//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Deterministic simulation of a four-node Raft cluster.
//!
//! Hegel drives the public `RaftNode` API through every schedule a lossy,
//! reordering network and crashing nodes can produce: messages are delivered
//! in any order, dropped, duplicated or cut by partitions, and nodes crash and
//! restart from the state they last persisted. After every step the cluster is
//! checked against the safety properties of Figure 3.2 of Ongaro's
//! dissertation, plus the follower invariants that broke in practice.

// Hegel's rules take their `TestCase` by value, node ids are 1..=4, the
// statistics are counts far below 2^52, and a livelocked network panics.
#![allow(
    clippy::needless_pass_by_value,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::expect_used,
    clippy::panic
)]

use std::collections::{BTreeMap, BTreeSet};

use hegel::TestCase;
use hegel::generators as gs;

use basisdb_raft::raft::{
    Config, ConfigChange, Entry, Members, Message, Persistent, RaftNode, ReadOnly, SnapshotOutcome,
};
use basisdb_raft::{Command, LogIndex, NodeId, ReadIndex, Term};

#[path = "simulation/checks.rs"]
mod checks;
#[path = "simulation/cluster.rs"]
mod cluster;
#[path = "simulation/lease.rs"]
mod lease;
#[path = "simulation/settle.rs"]
mod settle;
#[path = "simulation/stats.rs"]
mod stats;

use stats::Stats;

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
    /// Ticks every clock has advanced together.
    clock: u64,
    /// When each node last acknowledged a read-index round, by `clock`.
    lease_acks: Vec<Option<u64>>,
    stats: Stats,
}

// Weights keep the network busy relative to the clock, so leaders hold their
// terms long enough to commit, and proposals frequent enough that each term
// commits several entries. Hegel's swarm testing still switches rules off
// for stretches of a case, so `settle` supplies the stable stretches between
// crashes, partitions and duplicates.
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
            self.tick_node(index);
        }
    }

    /// Advance every clock but one by up to a maximum election timeout, as
    /// when one node's clock runs slow: the others can time out and elect
    /// a leader while the slow node still counts its lease (§6.4.1).
    #[rule(weight = 0.5)]
    fn skew(&mut self, tc: TestCase) {
        tc.assume(!self.lockstep);
        let slow = Self::draw_node(&tc);
        let ticks = tc.draw(gs::integers::<u32>().min_value(1).max_value(300));
        for _ in 0..ticks {
            for index in (0..NODES).filter(|&index| index != slow) {
                self.tick_node(index);
            }
        }
    }

    /// Advance every live node's clock together, so elections and heartbeats
    /// fire at the production timeouts.
    #[rule(weight = 2.0)]
    fn elapse(&mut self, tc: TestCase) {
        let ticks = tc.draw(gs::integers::<u32>().min_value(1).max_value(30));
        self.stats.elapsed(ticks);
        for _ in 0..ticks {
            self.tick_all();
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
            let at = self.draw_message(&tc);
            self.deliver_at(at);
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
        self.complete_write(index);
    }

    #[rule(weight = 2.0)]
    fn deliver_snapshot(&mut self, tc: TestCase) {
        tc.assume(!self.snapshots.is_empty());
        let at = Self::draw_snapshot(&tc, self.snapshots.len());
        self.finish_transfer(at);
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
        self.stats.dropped += 1;
    }

    #[rule(weight = 6.0)]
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

    #[rule(weight = 0.2)]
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

    /// Run a stable stretch, then check that it caught every voter up.
    #[rule(weight = 2.0)]
    fn settle(&mut self, tc: TestCase) {
        tc.assume(self.quorum_live());
        self.stabilize();
    }

    #[invariant(always_run)]
    fn observe(&mut self, _tc: TestCase) {
        self.observe_step();
    }
}

#[hegel::test]
fn raft_safety(tc: TestCase) {
    hegel::stateful::machine(Cluster::new(ReadOnly::Safe, false, &tc)).steps(600).run(tc);
}

/// Lease reads keep Read Index Safety while clocks advance in lockstep.
#[hegel::test]
fn raft_lease_safety(tc: TestCase) {
    hegel::stateful::machine(Cluster::new(ReadOnly::LeaseBased, true, &tc)).steps(600).run(tc);
}

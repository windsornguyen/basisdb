//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//
//! Stable stretches. Hegel's swarm testing disables a random subset of rules
//! for stretches of each case, so for long spans nothing delivers messages or
//! advances clocks while crashes and restarts go on, and each restarted node
//! refuses votes for a minimum election timeout. Left to the fault rules, most
//! cases never elect a leader. `settle` heals the network and runs every node
//! fault-free until a leader commits in its own term, so cases reach the
//! multi-term histories that the safety checks need. It then checks
//! liveness: once a quorum is live and the network delivers, every live voter
//! catches up to what the leader committed.

use basisdb_raft::raft::RaftNode;
use basisdb_raft::{LogIndex, NodeId, Term};

use super::{Cluster, config, node_id};

/// Rounds of delivery after which a network that still carries messages is
/// livelocked. Each round delivers everything sent in the one before.
const QUIESCE_ROUNDS: usize = 1000;

impl Cluster {
    pub(super) fn stabilize(&mut self) {
        self.cut.clear();
        let timeout = config(node_id(0), self.read_only).election_timeout.1;
        // Ten maximum election timeouts outlast split votes and the vote
        // refusal of every node restarted just before.
        if !self.run_until(10 * timeout, |cluster| cluster.settled_leader().is_some()) {
            self.stats.unsettled += 1;
            return;
        }
        let leader = self.settled_leader().expect("the stretch ended on a settled leader");
        let (id, term, commit) = (leader.id(), leader.term(), leader.commit_index());
        let entry_term = leader.persistent().log.term_at(commit);
        let voters: Vec<NodeId> = leader.configuration().voters().collect();
        // A live quorum, a network that delivers and no faults: what the
        // leader committed reaches every live voter within a few heartbeats,
        // unless it gives up leadership first.
        let leads = |cluster: &Self| {
            let node = cluster.nodes[(id.0 - 1) as usize].as_ref();
            node.is_some_and(|node| node.is_leader() && node.term() == term)
        };
        let caught_up = |cluster: &Self| cluster.lagging(&voters, commit, entry_term).is_empty();
        self.run_until(5 * timeout, |cluster| caught_up(cluster) || !leads(cluster));
        assert!(
            caught_up(self) || !leads(self),
            "Liveness: {id} committed index {commit} in term {term}, yet after {} fault-free \
             ticks leading a live quorum, live voters {:?} lack it:\n{}",
            5 * timeout,
            self.lagging(&voters, commit, entry_term),
            self.describe()
        );
    }

    /// One line per live node, for a liveness failure to show where each stands.
    fn describe(&self) -> String {
        let line = |node: &RaftNode| {
            let log = &node.persistent().log;
            let role = if node.is_leader() {
                "leader"
            } else if node.is_candidate() {
                "candidate"
            } else if node.is_precandidate() {
                "precandidate"
            } else {
                "follower"
            };
            format!(
                "  {} {role} term {} commit {} log {}..={} (last term {}) {:?}",
                node.id(),
                node.term(),
                node.commit_index(),
                log.snapshot_index(),
                log.last_index(),
                log.last_term(),
                node.configuration()
            )
        };
        self.nodes.iter().flatten().map(line).collect::<Vec<_>>().join("\n")
    }

    /// Whether the live nodes form a quorum of every live node's
    /// configuration, without which no stretch can elect a leader.
    pub(super) fn quorum_live(&self) -> bool {
        let live = |id: NodeId| self.nodes[(id.0 - 1) as usize].is_some();
        let mut nodes = self.nodes.iter().flatten().peekable();
        nodes.peek().is_some() && nodes.all(|node| node.configuration().has_quorum(live))
    }

    /// Quiesce, then advance every live clock by a tick, until `done` holds
    /// or `ticks` have passed.
    fn run_until(&mut self, ticks: u64, done: impl Fn(&Self) -> bool) -> bool {
        for _ in 0..ticks {
            self.quiesce();
            if done(self) {
                return true;
            }
            self.tick_all();
            self.stats.elapsed(1);
        }
        self.quiesce();
        done(self)
    }

    /// Deliver every message in the order sent, finish every disk write and
    /// snapshot transfer, and repeat for what they cause until none is left.
    fn quiesce(&mut self) {
        for _ in 0..QUIESCE_ROUNDS {
            if self.network.is_empty() && self.unsynced.is_empty() && self.snapshots.is_empty() {
                return;
            }
            for message in std::mem::take(&mut self.network) {
                self.step_message(message);
            }
            let pending: Vec<usize> = self.unsynced.iter().copied().collect();
            for index in pending {
                self.complete_write(index);
            }
            for _ in 0..self.snapshots.len() {
                self.finish_transfer(0);
            }
        }
        panic!("Liveness: the network still carries messages after {QUIESCE_ROUNDS} rounds");
    }

    /// The live leader of the newest term, once it has committed an entry of
    /// that term (§3.6.2).
    fn settled_leader(&self) -> Option<&RaftNode> {
        let leaders = self.nodes.iter().flatten().filter(|node| node.is_leader());
        let leader = leaders.max_by_key(|node| node.term())?;
        let log = &leader.persistent().log;
        (log.term_at(leader.commit_index()) == leader.term()).then_some(leader)
    }

    /// The live voters among `voters` whose logs lack the entry of `term`
    /// at `commit`. Log Matching then covers the prefix before it.
    fn lagging(&self, voters: &[NodeId], commit: LogIndex, term: Term) -> Vec<NodeId> {
        let lacks = |id: &&NodeId| {
            let Some(node) = self.nodes[(id.0 - 1) as usize].as_ref() else { return false };
            let log = &node.persistent().log;
            commit >= log.snapshot_index() && log.term_at(commit) != term
        };
        voters.iter().filter(lacks).copied().collect()
    }
}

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
//! multi-term histories that the safety checks need.

use basisdb_raft::NodeId;
use basisdb_raft::raft::RaftNode;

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
        }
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
}

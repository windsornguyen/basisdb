//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//
//! How the simulated cluster steps its nodes, saves their state and moves
//! their messages. The rules and `settle` share these, so a stable stretch
//! runs exactly the code a faulty one does.

use std::collections::{BTreeMap, BTreeSet};

use basisdb_raft::NodeId;
use basisdb_raft::raft::{
    Effects, InstallSnapshotRequest, Message, Payload, RaftNode, ReadOnly, SnapshotOutcome,
};
use hegel::TestCase;
use hegel::generators as gs;

use super::stats::Stats;
use super::{Cluster, NODES, config, node_id};

impl Cluster {
    pub(super) fn new(read_only: ReadOnly, lockstep: bool, tc: &TestCase) -> Self {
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
            stats: Stats::new(tc.clone()),
        }
    }

    pub(super) fn draw_node(tc: &TestCase) -> usize {
        tc.draw(gs::integers::<usize>().min_value(0).max_value(NODES - 1))
    }

    pub(super) fn draw_message(&self, tc: &TestCase) -> usize {
        tc.draw(gs::integers::<usize>().min_value(0).max_value(self.network.len() - 1))
    }

    /// Save, send and apply in the order the node runtime does. A node that
    /// led before and after the step sends first, since a leader's appends
    /// may replicate before its own write (§10.2.1), and the write lands in
    /// `complete_disk_write`. Any other step saves first, so no vote or
    /// acknowledgment leaves before it is durable. A leader counts its own
    /// log only once told its write completed. A snapshot becomes a transfer
    /// that `deliver_snapshot` or `fail_snapshot` ends.
    pub(super) fn absorb(&mut self, index: usize, effects: Effects) {
        let Some(node) = self.nodes[index].as_mut() else { return };
        self.stats.observe_role(index, node);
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
                self.stats.cut += 1;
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

    pub(super) fn draw_snapshot(tc: &TestCase, len: usize) -> usize {
        tc.draw(gs::integers::<usize>().min_value(0).max_value(len - 1))
    }

    pub(super) fn report_snapshot(&mut self, from: NodeId, to: NodeId, outcome: SnapshotOutcome) {
        let sender = (from.0 - 1) as usize;
        let Some(node) = self.nodes[sender].as_mut() else { return };
        node.report_snapshot(to, outcome);
        self.check();
    }

    pub(super) fn draw_from(tc: &TestCase, indices: &[usize]) -> usize {
        tc.assume(!indices.is_empty());
        let last = indices.len().saturating_sub(1);
        indices[tc.draw(gs::integers::<usize>().min_value(0).max_value(last))]
    }

    pub(super) fn crash_node(&mut self, index: usize) {
        // A crashed sender's transfers die with it, and its next boot is no leader to report to.
        self.snapshots.retain(|transfer| transfer.from != node_id(index));
        self.reads.retain(|read| read.node != index);
        self.nodes[index] = None;
        self.commit_floor[index] = 0;
        self.leader_logs[index] = None;
        self.leading[index] = false;
        self.unsynced.remove(&index);
    }

    pub(super) fn restart_node(&mut self, index: usize) {
        let config = config(node_id(index), self.read_only);
        self.nodes[index] = Some(RaftNode::restore(config, self.disks[index].clone()));
    }

    pub(super) fn deliver_at(&mut self, at: usize) {
        let message = self.network.swap_remove(at);
        self.step_message(message);
    }

    /// Step a message on its receiver, if the receiver is up.
    pub(super) fn step_message(&mut self, message: Message) {
        let index = (message.to.0 - 1) as usize;
        let Some(node) = self.nodes[index].as_mut() else {
            self.stats.to_crashed += 1;
            return;
        };
        self.stats.delivered += 1;
        let effects = node.step(message);
        self.absorb(index, effects);
    }

    /// Advance every live node's clock by one tick.
    pub(super) fn tick_all(&mut self) {
        self.clock += 1;
        for index in 0..NODES {
            self.tick_node(index);
        }
    }

    /// Advance one node's clock by one tick, if the node is up.
    pub(super) fn tick_node(&mut self, index: usize) {
        let Some(node) = self.nodes[index].as_mut() else { return };
        let effects = node.tick();
        self.absorb(index, effects);
    }

    /// Finish a node's pending disk write and signal it, as the runtime
    /// does after each save (§10.2.1).
    pub(super) fn complete_write(&mut self, index: usize) {
        self.unsynced.remove(&index);
        let node = self.nodes[index].as_mut().expect("a crash discards its pending write");
        self.disks[index] = node.persistent().clone();
        let written = node.persistent().log.last_index();
        let effects = node.disk_write_complete(written);
        self.absorb(index, effects);
    }

    /// Finish the snapshot transfer at `at`: the follower steps the request
    /// its data carried, then the leader learns the transfer reached it, as
    /// the runtime reports after the follower's reply. A cut link or a
    /// crashed follower fails the transfer instead.
    pub(super) fn finish_transfer(&mut self, at: usize) {
        let transfer = self.snapshots.swap_remove(at);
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
}

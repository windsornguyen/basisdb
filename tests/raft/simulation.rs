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
    Persistent, RaftNode, ReadOnly,
};
use basisdb_raft::{Command, LogIndex, NodeId, Term};

// Four nodes: the smallest cluster in which two single-server changes can
// yield configurations with disjoint quorums (Ongaro's 2015 raft-dev bug).
const NODES: usize = 4;

// Mirrors basisdb_node::raft_config, so the simulation runs the production policy.
fn config(id: NodeId, read_only: ReadOnly) -> Config {
    let mut config = Config::new(id).with_parallel_disk_write(false).with_read_only(read_only);
    config.max_entries_per_msg = 1;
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
    term: Term,
    read_index: LogIndex,
    floor: LogIndex,
}

struct Cluster {
    nodes: Vec<Option<RaftNode>>,
    disks: Vec<Persistent>,
    network: Vec<Message>,
    cut: BTreeSet<(NodeId, NodeId)>,
    leaders: BTreeMap<Term, NodeId>,
    committed: BTreeMap<LogIndex, Committed>,
    commit_floor: Vec<LogIndex>,
    leader_logs: Vec<Option<(Term, Vec<Entry>)>>,
    reads: Vec<PendingRead>,
    next_command: u64,
    read_only: ReadOnly,
    /// Clocks advance only together, the bounded drift leases assume (§6.4.1).
    lockstep: bool,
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
            cut: BTreeSet::new(),
            leaders: BTreeMap::new(),
            committed: BTreeMap::new(),
            commit_floor: vec![0; NODES],
            leader_logs: vec![None; NODES],
            reads: Vec::new(),
            next_command: 0,
            read_only,
            lockstep,
        }
    }

    fn draw_node(tc: &TestCase) -> usize {
        tc.draw(gs::integers::<usize>().min_value(0).max_value(NODES - 1))
    }

    fn draw_message(&self, tc: &TestCase) -> usize {
        tc.draw(gs::integers::<usize>().min_value(0).max_value(self.network.len() - 1))
    }

    /// Persist, send, then apply, in the order the node runtime does. A
    /// snapshot travels as the `InstallSnapshotRequest` the runtime sends
    /// once its data has reached the follower.
    fn absorb(&mut self, index: usize, effects: Effects) {
        let Some(node) = self.nodes[index].as_mut() else { return };
        if effects.persist {
            self.disks[index] = node.persistent().clone();
        }
        let snapshots = effects.send_snapshots.into_iter().map(|snapshot| Message {
            from: node.id(),
            to: snapshot.to,
            term: node.term(),
            payload: Payload::InstallSnapshotRequest(InstallSnapshotRequest {
                meta: snapshot.meta,
            }),
        });
        for message in effects.messages.into_iter().chain(snapshots) {
            if !self.cut.contains(&(message.from, message.to)) {
                self.network.push(message);
            }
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

    fn check(&mut self) {
        for index in 0..NODES {
            self.check_node(index);
        }
        self.check_log_matching();
        self.check_snapshots();
        self.check_reads();
    }

    /// Snapshot Safety (§5): a snapshot holds only committed entries, so
    /// every snapshot ends at a committed index with that entry's term.
    fn check_snapshots(&self) {
        for node in self.nodes.iter().flatten() {
            let log = &node.persistent().log;
            let index = log.snapshot_index();
            if index == 0 {
                continue;
            }
            let committed = self.committed.get(&index);
            assert!(
                committed.is_some_and(|seen| seen.entry.term == log.snapshot_term()),
                "Snapshot Safety: {} snapshot at {index} in term {} is not a committed entry",
                node.id(),
                log.snapshot_term()
            );
        }
    }

    /// Read Index Safety (§6.4): a read the leader serves at its read index
    /// reflects every entry committed before the read began.
    fn check_reads(&mut self) {
        let nodes = &self.nodes;
        self.reads.retain(|read| {
            let Some(node) = nodes[read.node].as_ref() else { return false };
            if !node.is_leader() || node.term() != read.term {
                return false;
            }
            if !node.read_index_ready(read.read_index) {
                return true;
            }
            assert!(
                read.read_index >= read.floor,
                "Read Index Safety: read at {} misses committed index {} on {} in term {}",
                read.read_index,
                read.floor,
                node.id(),
                read.term
            );
            false
        });
    }

    fn check_node(&mut self, index: usize) {
        let Some(node) = self.nodes[index].as_ref() else { return };
        let id = node_id(index);
        let term = node.term();
        let log = &node.persistent().log;

        // Commit monotonicity and bound: a node never takes back a commit
        // within one run of its process, and never commits past its log.
        let commit = node.commit_index();
        assert!(
            commit >= self.commit_floor[index],
            "commit index of {id} fell from {} to {commit} in term {term}",
            self.commit_floor[index]
        );
        assert!(
            commit <= log.last_index(),
            "{id} committed {commit} past its last index {}",
            log.last_index()
        );

        // State Machine Safety: no two nodes commit different entries at one
        // index. Snapshot Safety covers the compacted prefix.
        for at in self.commit_floor[index].max(log.snapshot_index()) + 1..=commit {
            let entry = log.get(at).expect("a committed index within the log has an entry").clone();
            match self.committed.get(&at) {
                Some(seen) => assert_eq!(
                    seen.entry, entry,
                    "State Machine Safety: {id} committed a different entry at index {at} in term {term}"
                ),
                None => {
                    self.committed.insert(at, Committed { observed_in: term, entry });
                }
            }
        }
        self.commit_floor[index] = commit;

        if !node.is_leader() {
            self.leader_logs[index] = None;
            return;
        }

        // Election Safety: at most one leader per term.
        let first = *self.leaders.entry(term).or_insert(id);
        assert_eq!(first, id, "Election Safety: {first} and {id} both led term {term}");

        // Leader Completeness: a leader holds every entry committed before
        // its term, in its log or its snapshot.
        for (at, seen) in &self.committed {
            if seen.observed_in < term && *at > log.snapshot_index() {
                assert_eq!(
                    log.get(*at),
                    Some(&seen.entry),
                    "Leader Completeness: leader {id} of term {term} lacks committed index {at}"
                );
            }
        }

        // Leader Append-Only: a leader never rewrites its log within its term.
        if let Some((led, entries)) = &self.leader_logs[index]
            && *led == term
        {
            for entry in entries.iter().filter(|entry| entry.index > log.snapshot_index()) {
                assert_eq!(
                    log.get(entry.index),
                    Some(entry),
                    "Leader Append-Only: leader {id} rewrote index {} in term {term}",
                    entry.index
                );
            }
        }
        let entries = (log.first_index()..=log.last_index()).filter_map(|at| log.get(at).cloned());
        let entries = entries.collect();
        self.leader_logs[index] = Some((term, entries));
    }

    /// Log Matching: two logs that agree on an index's term agree on every
    /// entry up to it.
    fn check_log_matching(&self) {
        let live: Vec<&RaftNode> = self.nodes.iter().flatten().collect();
        for (position, a) in live.iter().enumerate() {
            for b in &live[position + 1..] {
                let (a_log, b_log) = (&a.persistent().log, &b.persistent().log);
                let first = a_log.first_index().max(b_log.first_index());
                let shared = a_log.last_index().min(b_log.last_index());
                let Some(agreed) =
                    (first..=shared).rev().find(|&at| a_log.term_at(at) == b_log.term_at(at))
                else {
                    continue;
                };
                for at in first..=agreed {
                    assert_eq!(
                        a_log.get(at),
                        b_log.get(at),
                        "Log Matching: {} and {} agree on index {agreed} but differ at {at}",
                        a.id(),
                        b.id()
                    );
                }
            }
        }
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

    /// Move leadership to a drawn voter (§3.10).
    #[rule(weight = 0.3)]
    fn transfer(&mut self, tc: TestCase) {
        let index = Self::draw_node(&tc);
        let Some(node) = self.nodes[index].as_mut() else { return tc.assume(false) };
        tc.assume(node.is_leader());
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
        let term = node.term();
        if let Ok((read_index, effects)) = node.request_read_index() {
            let floor = self.committed.keys().max().copied().unwrap_or(0);
            self.reads.push(PendingRead { node: index, term, read_index, floor });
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
        self.reads.retain(|read| read.node != index);
        self.nodes[index] = None;
        self.commit_floor[index] = 0;
        self.leader_logs[index] = None;
        self.check();
    }

    #[rule(weight = 1.0)]
    fn restart(&mut self, tc: TestCase) {
        let index = Self::draw_node(&tc);
        tc.assume(self.nodes[index].is_none());
        self.nodes[index] = Some(RaftNode::restore(
            config(node_id(index), self.read_only),
            self.disks[index].clone(),
        ));
        self.check();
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

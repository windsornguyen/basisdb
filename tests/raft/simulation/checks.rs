//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//
//! The safety properties the simulation checks after every step.

use basisdb_raft::raft::{RaftNode, ReadOnly};

use super::{Cluster, Committed, NODES, node_id};

impl Cluster {
    pub(super) fn check(&mut self) {
        self.stats.checks += 1;
        for index in 0..NODES {
            self.check_node(index);
        }
        self.check_log_matching();
        self.check_snapshots();
        self.check_reads();
        self.check_leases();
    }

    /// Lease Safety (§6.4.1): once a later term has a leader, no leader of
    /// an earlier term serves a read from its lease. A read the lease does
    /// not cover starts a round, whose messages this probe drops as the
    /// network may.
    fn check_leases(&mut self) {
        if self.read_only != ReadOnly::LeaseBased {
            return;
        }
        let leaders = self.nodes.iter().flatten().filter(|node| node.is_leader());
        let Some(newest) = leaders.map(RaftNode::term).max() else { return };
        for node in self.nodes.iter_mut().flatten() {
            if !node.is_leader() || node.term() == newest {
                continue;
            }
            let Ok((read, effects)) = node.request_read_index() else { continue };
            assert!(
                !effects.messages.is_empty() || !node.read_index_ready(read),
                "Lease Safety: {} serves a lease read in term {} while term {newest} has a leader",
                node.id(),
                node.term()
            );
        }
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
        self.reads.retain(|pending| {
            let Some(node) = nodes[pending.node].as_ref() else { return false };
            if !node.is_leader() || node.term() != pending.read.term {
                return false;
            }
            if !node.read_index_ready(pending.read) {
                return true;
            }
            assert!(
                pending.read.index >= pending.floor,
                "Read Index Safety: read at {} misses committed index {} on {} in term {}",
                pending.read.index,
                pending.floor,
                node.id(),
                pending.read.term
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

//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! State-machine and compaction property tests for `RaftStore`.

#![allow(clippy::needless_pass_by_value)]

use basisdb_wal::WalOptions;
use dedalus_raft::raft::{Entry, EntryPayload, Persistent};
use dedalus_raft::{Command, RaftNode};
use hegel::TestCase;
use hegel::generators as gs;
use tempfile::TempDir;

use crate::incarnation::{MemberId, Slot};
use crate::store::RaftStore;

/// Segments small enough that compactions delete some within a run.
fn options() -> WalOptions {
    WalOptions { segment_size: 16 * 1024, ..WalOptions::default() }
}

fn open(dir: &std::path::Path) -> RaftStore {
    RaftStore::open_with(dir, initial_persistent(), options()).expect("open")
}

fn initial_persistent() -> Persistent {
    let voter = MemberId::first(Slot(0)).node();
    RaftNode::new(crate::raft_config(Slot(0)), &[voter]).persistent().clone()
}

fn assert_persistent_eq(actual: &Persistent, expected: &Persistent, context: &str) {
    assert_eq!(actual.term, expected.term, "{context}: term mismatch");
    assert_eq!(actual.voted_for, expected.voted_for, "{context}: voted_for mismatch");
    assert_eq!(
        actual.bootstrap_config, expected.bootstrap_config,
        "{context}: bootstrap_config mismatch"
    );
    assert_eq!(
        actual.log.snapshot_index(),
        expected.log.snapshot_index(),
        "{context}: snapshot_index mismatch"
    );
    assert_eq!(
        actual.log.snapshot_term(),
        expected.log.snapshot_term(),
        "{context}: snapshot_term mismatch"
    );
    assert_eq!(actual.log.last_index(), expected.log.last_index(), "{context}: last_index");
    let start = expected.log.snapshot_index() + 1;
    let end = expected.log.last_index();
    assert_eq!(actual.log.slice(start, end), expected.log.slice(start, end), "{context}: entries");
}

struct Model {
    dir: TempDir,
    store: Option<RaftStore>,
    /// The reference Raft persistent state after every completed save.
    reference: Persistent,
    /// Staged states waiting for a group-commit `write_all`.
    pending: Vec<Persistent>,
}

impl Model {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let initial = initial_persistent();
        let store = open(&dir.path().join("raft"));
        Self { dir, store: Some(store), reference: initial, pending: Vec::new() }
    }

    fn raft_dir(&self) -> std::path::PathBuf {
        self.dir.path().join("raft")
    }

    fn save_current(&mut self, next: &Persistent) {
        let store = self.store.as_mut().expect("store is open");
        store.save(next).expect("save succeeds");
        self.reference = next.clone();
        assert_persistent_eq(store.persistent(), &self.reference, "in-memory staged state");
    }
}

#[hegel::state_machine]
impl Model {
    #[rule(weight = 3.0)]
    fn bump_term_and_vote(&mut self, tc: TestCase) {
        let mut next = self.reference.clone();
        next.term += tc.draw(gs::integers::<u64>().min_value(1).max_value(3));
        next.voted_for = if tc.draw(gs::booleans()) {
            let slot = tc.draw(gs::integers::<u32>().min_value(0).max_value(3));
            Some(MemberId::first(Slot(slot)).node())
        } else {
            None
        };
        self.save_current(&next);
    }

    #[rule(weight = 6.0)]
    fn append_entries(&mut self, tc: TestCase) {
        let mut next = self.reference.clone();
        if next.term == 0 {
            next.term = 1;
        }
        let count = tc.draw(gs::integers::<u64>().min_value(1).max_value(5));
        let start = next.log.last_index() + 1;
        for offset in 0..count {
            let len = tc.draw(gs::integers::<usize>().min_value(0).max_value(512));
            let fill = tc.draw(gs::integers::<u8>());
            let payload = match tc.draw(gs::integers::<u8>().min_value(0).max_value(3)) {
                0 => EntryPayload::Noop,
                _ => EntryPayload::Command(Command(vec![fill; len])),
            };
            next.log.append(Entry { term: next.term, index: start + offset, payload });
        }
        self.save_current(&next);
    }

    #[rule(weight = 3.0)]
    fn truncate_and_replace_suffix(&mut self, tc: TestCase) {
        let floor = self.reference.log.snapshot_index();
        let last = self.reference.log.last_index();
        tc.assume(last > floor);
        let mut next = self.reference.clone();
        let cut = tc.draw(gs::integers::<u64>().min_value(floor).max_value(last - 1));
        next.log.truncate_after(cut);
        next.term += tc.draw(gs::integers::<u64>().min_value(1).max_value(2));
        let count = tc.draw(gs::integers::<u64>().min_value(0).max_value(4));
        for offset in 1..=count {
            let len = tc.draw(gs::integers::<usize>().min_value(0).max_value(256));
            let byte = tc.draw(gs::integers::<u8>());
            next.log.append(Entry {
                term: next.term,
                index: cut + offset,
                payload: EntryPayload::Command(Command(vec![byte; len])),
            });
        }
        self.save_current(&next);
    }

    #[rule(weight = 3.0)]
    fn compact_log(&mut self, tc: TestCase) {
        let floor = self.reference.log.snapshot_index();
        let last = self.reference.log.last_index();
        tc.assume(last > floor);
        let mut next = self.reference.clone();
        let cut = tc.draw(gs::integers::<u64>().min_value(floor + 1).max_value(last));
        let term = next.log.term_at(cut);
        next.log.truncate_prefix(cut, term);
        self.save_current(&next);
    }

    /// Stage several states in one group commit and persist them via `write_all`.
    #[rule(weight = 3.0)]
    fn group_commit(&mut self, tc: TestCase) {
        let store = self.store.take().expect("store is open");
        let (mut staged, mut wal) = store.split();
        let steps = tc.draw(gs::integers::<usize>().min_value(1).max_value(4));
        let mut current = self.reference.clone();
        let mut records = Vec::new();
        for _ in 0..steps {
            if current.term == 0 {
                current.term = 1;
            }
            if tc.draw(gs::booleans()) && current.log.last_index() > current.log.snapshot_index() {
                let cut = tc.draw(
                    gs::integers::<u64>()
                        .min_value(current.log.snapshot_index() + 1)
                        .max_value(current.log.last_index()),
                );
                let term = current.log.term_at(cut);
                current.log.truncate_prefix(cut, term);
            } else {
                let index = current.log.last_index() + 1;
                let byte = tc.draw(gs::integers::<u8>());
                current.log.append(Entry {
                    term: current.term,
                    index,
                    payload: EntryPayload::Command(Command(vec![byte; 32])),
                });
            }
            records.push(staged.stage(&current).expect("stage succeeds"));
            self.pending.push(current.clone());
        }
        wal.write_all(&records).expect("group write succeeds");
        self.reference = current;
        self.pending.clear();
        assert_persistent_eq(staged.persistent(), &self.reference, "after group commit");
        drop((staged, wal));
        let reopened = open(&self.raft_dir());
        assert_persistent_eq(reopened.persistent(), &self.reference, "reopened after group");
        self.store = Some(reopened);
    }

    /// Close and reopen: recovery starts the log at the last compaction and replays the
    /// segments compactions left.
    #[rule(weight = 3.0)]
    fn reopen(&mut self, _tc: TestCase) {
        drop(self.store.take());
        let reopened = open(&self.raft_dir());
        assert_persistent_eq(reopened.persistent(), &self.reference, "recovered state");
        self.store = Some(reopened);
    }
}

/// Invariant: incremental delta application in `Staged`, group commits, log compactions and
/// the segments compactions delete keep the persisted Raft state identical to full WAL
/// recovery after any sequence of operations. Witness: Hegel drives `RaftStore` over 16 KiB
/// segments through random term bumps, appends, suffix truncations, compactions, group commits
/// and reopens, checking both staged memory and recovered disk state against a model.
#[hegel::test]
fn raft_store_matches_reference_across_deltas_and_compactions(tc: TestCase) {
    hegel::stateful::machine(Model::new()).steps(80).run(tc);
}

/// Invariant: compacting a Raft log whose retained tail after the snapshot exceeds one
/// 64 MiB WAL segment writes records that each fit a segment and reopens with every
/// retained entry intact. Witness: Hegel draws the snapshot cut point, entry size, and
/// tail length totaling past 64 MiB, compacts via `RaftStore::save`, reopens, and
/// compares the full retained suffix.
#[hegel::test(test_cases = 5)]
fn compaction_with_tail_over_segment_size_reopens(tc: TestCase) {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut state = initial_persistent();
    let mut store = RaftStore::open(dir.path(), state.clone()).expect("open");
    state.term = tc.draw(gs::integers::<u64>().min_value(1).max_value(10));
    let prefix = tc.draw(gs::integers::<u64>().min_value(1).max_value(4));
    let command_bytes =
        tc.draw(gs::integers::<usize>().min_value(768 * 1024).max_value(1024 * 1024));
    // Guarantee the retained suffix alone exceeds the default 64 MiB WAL segment size.
    let min_tail = (64 * 1024 * 1024 / command_bytes as u64) + 4;
    let tail = tc.draw(gs::integers::<u64>().min_value(min_tail).max_value(min_tail + 12));
    let total = prefix + tail;
    for index in 1..=total {
        let byte = u8::try_from(index % 251).expect("fits u8");
        state.log.append(Entry {
            term: state.term,
            index,
            payload: EntryPayload::Command(Command(vec![byte; command_bytes])),
        });
        store.save(&state).expect("append saves");
    }
    let snapshot_term = state.log.term_at(prefix);
    state.log.truncate_prefix(prefix, snapshot_term);
    store.save(&state).expect("compaction with tail past 64 MiB succeeds");
    drop(store);

    let reopened = RaftStore::open(dir.path(), initial_persistent()).expect("reopen succeeds");
    assert_persistent_eq(reopened.persistent(), &state, "reopened compacted WAL");
}

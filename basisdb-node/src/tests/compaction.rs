//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Log compaction as the WAL records it.

use anyhow::Result;
use dedalus_raft::raft::{Entry, EntryPayload};
use dedalus_raft::{Command, RaftNode};

use crate::incarnation::{MemberId, Slot};
use crate::store::RaftStore;

/// Entries left after the snapshot, each large enough that together they
/// outgrow one 64 MiB WAL segment once encoded.
const TAIL: u64 = 96;
const COMMAND_BYTES: usize = 1024 * 1024;

/// The invariant: compacting a log whose retained entries outgrow a WAL
/// segment writes a WAL that reopens to the same Raft state. The witness is
/// a log compacted through its first entry with 96 one-MiB commands after
/// it, about 128 MiB once encoded, saved and reopened with every entry intact.
#[test]
fn invariant_compaction_with_a_long_tail_reopens() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let voter = MemberId::first(Slot(0)).node();
    let mut state = RaftNode::new(crate::raft_config(Slot(0)), &[voter]).persistent().clone();
    let mut store = RaftStore::open(dir.path(), state.clone())?;
    state.term = 1;
    for index in 1..=TAIL + 1 {
        let command = Command(vec![u8::MAX; COMMAND_BYTES]);
        state.log.append(Entry { term: 1, index, payload: EntryPayload::Command(command) });
        store.save(&state)?;
    }
    state.log.truncate_prefix(1, 1);
    store.save(&state)?;
    drop(store);

    let reopened = RaftStore::open(dir.path(), state.clone())?;
    let recovered = reopened.persistent();
    assert_eq!((1, TAIL + 1), (recovered.log.snapshot_index(), recovered.log.last_index()));
    assert_eq!(state.log.slice(2, TAIL + 1), recovered.log.slice(2, TAIL + 1));
    Ok(())
}

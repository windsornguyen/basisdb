//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The binary formats of log entries, WAL records and snapshots.

use std::ops::Bound;

use anyhow::{Result, bail};
use basisdb_mvcc::{Compare, CompareResult, Mutation, Op, OrderedF64, Target, Txn, Value};
use basisdb_wal::{RecordKind, Wal, WalOptions};
use dedalus_raft::{RaftNode, SnapshotMeta};

use super::{entry, put_command, registered_client};
use crate::command::{KvCommand, KvEntry, KvState};
use crate::incarnation::{MemberId, Slot};
use crate::snapshot::SnapshotError;
use crate::store::{RaftStore, StoreError};
use crate::txn::{Report, TxnCommand};

const ENTRIES: u64 = 200;
const SPLIT: u64 = 120;

fn document() -> Value {
    let fields = [
        ("null", Value::Null),
        ("bool", Value::Bool(true)),
        ("int", Value::Int(-7)),
        ("float", Value::Float(OrderedF64::new(-0.0))),
        ("str", Value::Str("é\n\"".to_owned())),
        ("list", Value::List(vec![Value::Bytes(vec![0, 255])])),
    ];
    Value::Map(fields.into_iter().map(|(name, value)| (name.to_owned(), value)).collect())
}

/// The `n`th entry of a history that exercises every op, compare and mutation.
fn command(client_id: u64, n: u64) -> KvCommand {
    let key = format!("k/{:03}", n % 17).into_bytes();
    let all = (Bound::Included(b"k/".to_vec()), Bound::Excluded(b"k0".to_vec()));
    let ops = match n % 5 {
        0 => vec![Op::Put { key: key.clone(), value: document() }],
        1 => vec![Op::Atomic { key: key.clone(), mutation: Mutation::Add, param: vec![1; 8] }],
        2 => vec![Op::DeleteRange { keys: (Bound::Included(key.clone()), Bound::Unbounded) }],
        3 => vec![Op::Range { keys: all.clone(), limit: 3 }],
        _ => vec![Op::Put { key: key.clone(), value: Value::Bytes(vec![u8::MAX; 64]) }],
    };
    let compare = Compare { keys: all, target: Target::Mod(n / 2), result: CompareResult::Greater };
    let txn = Txn { compares: vec![compare], success: ops.clone(), failure: ops };
    let reports = vec![Report::default(); txn.success.len()];
    let txn = TxnCommand { txn, success: reports.clone(), failure: reports };
    match n % 4 {
        0 => KvCommand::Txn { client_id, sequence: n, txn },
        1 => KvCommand::Txn { client_id: 0, sequence: 0, txn },
        2 => put_command(client_id, n, false),
        _ => KvCommand::Ingest {
            client_id,
            sequence: n,
            table: "docs".to_owned(),
            lines: vec![format!("{{\"n\":{n}}}")],
        },
    }
}

fn snapshot_bytes(dir: &std::path::Path, meta: &SnapshotMeta, state: &KvState) -> Result<Vec<u8>> {
    crate::snapshot::write(dir, meta, state)?;
    Ok(fs_err::read(dir.join("state"))?)
}

fn meta() -> SnapshotMeta {
    let voter = MemberId::first(Slot(0)).node();
    RaftNode::new(crate::raft_config(Slot(0)), &[voter]).snapshot_meta().clone()
}

/// The invariant: every entry decodes to what was encoded, and a replica
/// restored from a snapshot holds exactly the state of one that applied the
/// whole log. The witness is a 200-entry history of every op, compare,
/// mutation and session kind: each entry re-encodes to its own bytes, and a
/// state restored from a snapshot at entry 120 and then fed the rest writes
/// a snapshot byte for byte equal to the one the full replay writes.
#[test]
fn invariant_binary_formats_round_trip_to_identical_replicas() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut full = KvState::new();
    let client_id = registered_client(&mut full, 1)?;
    let mut restored: Option<KvState> = None;
    for n in 2..=ENTRIES {
        let encoded = postcard::to_stdvec(&entry(command(client_id, n)))?;
        let decoded: KvEntry = postcard::from_bytes(&encoded)?;
        assert_eq!(encoded, postcard::to_stdvec(&decoded)?, "entry {n} did not round-trip");
        let _ = full.apply(n, decoded.clone());
        if let Some(state) = &mut restored {
            let _ = state.apply(n, decoded);
        }
        if n == SPLIT {
            snapshot_bytes(&dir.path().join("split"), &meta(), &full)?;
            let Some((_, state)) = crate::snapshot::read(&dir.path().join("split"))? else {
                bail!("the snapshot at entry {SPLIT} was not written");
            };
            restored = Some(state);
        }
    }
    let Some(restored) = restored else { bail!("no replica was restored") };
    let replayed = snapshot_bytes(&dir.path().join("full"), &meta(), &full)?;
    let rebuilt = snapshot_bytes(&dir.path().join("rebuilt"), &meta(), &restored)?;
    assert!(full.store.bytes() > 0, "the history wrote no key");
    assert_eq!(replayed, rebuilt, "the restored replica diverged");
    Ok(())
}

/// The invariant: state written in an earlier version's JSON format is
/// refused by name, never misread. The witness is a WAL holding a record of
/// the earlier delta kind and a snapshot directory holding the earlier
/// `current` file, each refused with the error naming JSON.
#[test]
fn invariant_json_state_is_refused() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let wal_dir = dir.path().join("raft");
    let mut wal = Wal::open(&wal_dir, WalOptions::default())?;
    wal.append(RecordKind::new(1)?, b"{}")?;
    wal.sync()?;
    drop(wal);
    let initial = RaftNode::new(crate::raft_config(Slot(0)), &[]).persistent().clone();
    let opened = RaftStore::open(&wal_dir, initial);
    assert!(matches!(opened, Err(StoreError::JsonRecord { found: 1 })), "the WAL was misread");

    let snapshot_dir = dir.path().join("snapshot");
    fs_err::create_dir_all(&snapshot_dir)?;
    fs_err::write(snapshot_dir.join("current"), b"{}\n{}")?;
    let read = crate::snapshot::read(&snapshot_dir);
    assert!(matches!(read, Err(SnapshotError::Json { .. })), "the snapshot was misread");
    Ok(())
}

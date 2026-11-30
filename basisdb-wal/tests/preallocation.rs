//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Recovery of preallocated segments, where the file length no longer marks the last record.

use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use basisdb_wal::{Corruption, RecordKind, Result, Wal, WalError, WalOptions};
use fs_err::{self as fs, OpenOptions};

fn segment(dir: &Path, id: u64) -> PathBuf {
    dir.join(format!("{id:020}.wal"))
}

fn kind() -> Result<RecordKind> {
    RecordKind::new(1)
}

fn payloads(wal: &Wal) -> Result<Vec<Vec<u8>>> {
    wal.records()?.map(|stored| stored.map(|stored| stored.record.payload)).collect()
}

fn write_at(path: &Path, bytes: &[u8], offset: u64) -> std::io::Result<()> {
    let file = OpenOptions::new().write(true).open(path)?;
    file.file().write_all_at(bytes, offset)?;
    file.file().sync_all()
}

/// The encoded bytes of one record with `payload`, as the WAL lays them out.
fn encoded(payload: &[u8]) -> anyhow::Result<Vec<u8>> {
    let dir = tempfile::tempdir()?;
    let mut wal = Wal::open(dir.path(), WalOptions::default())?;
    let lsn = wal.append(kind()?, payload)?;
    wal.sync()?;
    drop(wal);
    let bytes = fs::read(segment(dir.path(), lsn.segment_id))?;
    Ok(bytes[..32 + payload.len()].to_vec())
}

/// Invariant: a crash midway through writing a record into preallocated space
/// loses only that unsynced record, and the next append takes its place.
/// Witness: a record whose second sector never reached the disk, after one
/// synced record, recovers as that one record alone, the segment is cut back
/// to it, and a later append is the second record after another reopen.
#[test]
fn invariant_torn_record_in_preallocated_space_is_cut_off() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let mut wal = Wal::open(dir.path(), WalOptions::default())?;
    let synced = wal.append(kind()?, [1; 8])?;
    wal.sync()?;
    drop(wal);
    let path = segment(dir.path(), synced.segment_id);
    assert!(fs::metadata(&path)?.len() > 40, "the segment holds zeros past its record");

    let torn = encoded(&[2; 1000])?;
    write_at(&path, &torn[..472], 40)?;

    let mut wal = Wal::open(dir.path(), WalOptions::default())?;
    assert_eq!(payloads(&wal)?, [vec![1; 8]]);
    assert_eq!(fs::metadata(&path)?.len(), 40);
    let next = wal.append(kind()?, [3; 8])?;
    wal.sync()?;
    drop(wal);
    assert_eq!(next.offset, 40);
    let wal = Wal::open(dir.path(), WalOptions::default())?;
    assert_eq!(payloads(&wal)?, [vec![1; 8], vec![3; 8]]);
    Ok(())
}

/// Invariant: a sealed segment is cut to its records and synced before the next
/// begins, so zeros over its last records are damage, never a crash's leftovers.
/// Witness: segment 0 ends at its second record, and zeros over that record's
/// header make the reopen fail with `SyncedDamage` where they start, where the
/// WAL once read them as the segment's end and dropped the record.
#[test]
fn invariant_sealed_segment_ends_at_its_records() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let options = WalOptions { segment_size: 200, ..WalOptions::default() };
    let mut wal = Wal::open(dir.path(), options.clone())?;
    wal.append(kind()?, [1; 8])?;
    let last = wal.append(kind()?, [2; 8])?;
    let rolled = wal.append(kind()?, [3; 108])?;
    wal.sync()?;
    drop(wal);
    assert_eq!(rolled.segment_id, 1);

    write_at(&segment(dir.path(), 0), &[0; 40], last.offset)?;

    let opened = Wal::open(dir.path(), options).and_then(|wal| payloads(&wal));
    assert!(
        matches!(
            opened,
            Err(WalError::CorruptRecord { lsn, reason: Corruption::SyncedDamage { synced: 80 } })
                if lsn.segment_id == 0 && lsn.offset == 40
        ),
        "{opened:?}"
    );
    Ok(())
}

/// Invariant: a WAL counts its size as recovery does, preallocated zeros
/// included, so a WAL that refuses an append for being full still reopens.
/// Witness: appends to a WAL whose segments end in zeros until it reports `WalFull`, then a
/// reopen succeeds and holds every record that was accepted.
#[test]
fn invariant_full_wal_reopens() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let options = WalOptions { segment_size: 250, max_size: 800, ..WalOptions::default() };
    let mut wal = Wal::open(dir.path(), options.clone())?;
    let mut accepted = Vec::new();
    for value in 0..=u8::MAX {
        match wal.append(kind()?, [value; 60]) {
            Ok(_) => accepted.push(vec![value; 60]),
            Err(WalError::WalFull { .. }) => break,
            Err(error) => return Err(error.into()),
        }
    }
    wal.sync()?;
    drop(wal);
    assert!(accepted.len() >= 6, "the WAL filled after {} records", accepted.len());

    let wal = Wal::open(dir.path(), options)?;
    assert_eq!(payloads(&wal)?, accepted);
    Ok(())
}

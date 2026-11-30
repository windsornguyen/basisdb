//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Segment rotation, one case each, to bisect what the crash property finds.

use std::path::{Path, PathBuf};

use basisdb_wal::{Lsn, RecordKind, Result, Wal, WalOptions};
use fs_err as fs;

const SEGMENT: u64 = 4096;

fn options() -> WalOptions {
    WalOptions { segment_size: SEGMENT, ..WalOptions::default() }
}

fn segment(dir: &Path, id: u64) -> PathBuf {
    dir.join(format!("{id:020}.wal"))
}

fn kind() -> Result<RecordKind> {
    RecordKind::new(1)
}

fn stored(dir: &Path) -> anyhow::Result<Vec<(Lsn, usize)>> {
    let wal = Wal::open(dir, options())?;
    let records = wal.records()?.map(|stored| stored.map(|s| (s.lsn, s.record.payload.len())));
    Ok(records.collect::<Result<_>>()?)
}

/// Invariant: rotation syncs the records the old segment holds, synced or not.
/// Witness: three unsynced records, then one that does not fit, then a sync of the new segment.
#[test]
fn rotation_keeps_an_unsynced_tail() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let mut wal = Wal::open(dir.path(), options())?;
    let mut appended = Vec::new();
    for len in [1000, 1000, 1000, 2000] {
        appended.push((wal.append(kind()?, vec![7; len])?, len));
    }
    wal.sync()?;
    drop(wal);
    assert_eq!(appended[3].0.segment_id, 1);
    assert_eq!(stored(dir.path())?, appended);
    Ok(())
}

/// Invariant: a zero-length record at the end of a sealed segment survives.
/// Witness: the last record before rotation has an empty payload.
#[test]
fn rotation_keeps_an_empty_last_record() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let mut wal = Wal::open(dir.path(), options())?;
    let mut appended = Vec::new();
    for len in [3000, 0, 2000] {
        appended.push((wal.append(kind()?, vec![7; len])?, len));
    }
    wal.sync()?;
    drop(wal);
    assert_eq!(appended[2].0.segment_id, 1);
    assert_eq!(stored(dir.path())?, appended);
    Ok(())
}

/// Invariant: a segment reopened after recovery seals at its records too.
/// Witness: append and sync, reopen, append until rotation, sync, reopen again.
#[test]
fn rotation_after_reopen_keeps_every_record() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let mut appended = Vec::new();
    let mut wal = Wal::open(dir.path(), options())?;
    appended.push((wal.append(kind()?, vec![7; 1500])?, 1500));
    wal.sync()?;
    drop(wal);
    let mut wal = Wal::open(dir.path(), options())?;
    for len in [1500, 2000] {
        appended.push((wal.append(kind()?, vec![7; len])?, len));
    }
    wal.sync()?;
    drop(wal);
    assert_eq!(appended[2].0.segment_id, 1);
    assert_eq!(fs::metadata(segment(dir.path(), 0))?.len(), appended[2].0.offset.max(3064));
    assert_eq!(stored(dir.path())?, appended);
    Ok(())
}

/// Invariant: a power loss right after rotation keeps the sealed segment whole.
/// Witness: rotate, then lose everything written to the new segment.
#[test]
fn power_loss_after_rotation_keeps_the_sealed_segment() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let mut wal = Wal::open(dir.path(), options())?;
    let mut appended = Vec::new();
    for len in [1000, 1000, 1000, 2000] {
        appended.push((wal.append(kind()?, vec![7; len])?, len));
    }
    drop(wal);
    fs::write(segment(dir.path(), 1), [])?;
    assert_eq!(stored(dir.path())?, appended[..3]);
    Ok(())
}

/// Invariant: dropping sealed segments keeps every record after them and the active segment,
/// and the log reopens and appends after them. Witness: eight records two to a segment, a drop
/// before segment 2, a drop that asks for every segment and keeps the active one, and a reopen.
#[test]
fn dropping_sealed_segments_keeps_the_rest() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let mut wal = Wal::open(dir.path(), options())?;
    let mut appended = Vec::new();
    for _ in 0..8 {
        appended.push(wal.append(kind()?, vec![7; 1500])?);
    }
    wal.sync()?;
    assert_eq!(
        vec![0, 0, 1, 1, 2, 2, 3, 3],
        appended.iter().map(|lsn| lsn.segment_id).collect::<Vec<_>>()
    );
    assert_eq!(2, wal.drop_before(2)?);
    assert_eq!(1, wal.drop_before(u64::MAX)?);
    drop(wal);

    let kept: Vec<Lsn> = stored(dir.path())?.into_iter().map(|(lsn, _)| lsn).collect();
    assert_eq!(appended[6..].to_vec(), kept);
    let mut wal = Wal::open(dir.path(), options())?;
    assert!(wal.append(kind()?, vec![7; 1500])? > appended[7]);
    Ok(())
}

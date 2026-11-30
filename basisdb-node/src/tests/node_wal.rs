//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The node WAL that every range shares: crashes within a shared write,
//! segment reclamation and fresh bases.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use basisdb_wal::{Wal, WalOptions};
use dedalus_raft::NodeId;
use dedalus_raft::raft::{Entry, EntryPayload, Persistent};
use fs_err as fs;

use crate::node_wal::NodeWal;
use crate::range::RangeId;
use crate::store::{Record, Staged};

const SECTOR: usize = 512;
const BASE_KIND: u16 = 4;
const RANGES: [RangeId; 3] = [RangeId(1), RangeId(2), RangeId(3)];

/// One range's successive Raft states and the records that bring its WAL to each.
pub(super) struct History {
    pub(super) states: Vec<Persistent>,
    pub(super) records: Vec<Record>,
}

/// `steps` states that append entries, overwrite a conflicting suffix in a
/// later term, and compact, as a range's log does, staged as Raft stages them.
/// Votes differ by `seed`, so no two ranges' histories share a state.
pub(super) fn history(seed: u64, steps: u64) -> Result<History> {
    let mut current = Persistent::default();
    let mut staged = Staged::new(current.clone());
    let (mut states, mut records) = (Vec::new(), Vec::new());
    for step in 1..=steps {
        match step % 6 {
            4 => {
                current.log.truncate_after(current.log.last_index() - 1);
                current.term += 1;
                append(&mut current);
            }
            5 => {
                let (index, term) = (current.log.last_index(), current.log.last_term());
                current.log.install_snapshot(index, term, current.bootstrap_config.clone());
            }
            _ => {
                append(&mut current);
                append(&mut current);
            }
        }
        current.voted_for = Some(NodeId(seed * 1000 + step));
        records.push(staged.stage(&current)?);
        states.push(current.clone());
    }
    Ok(History { states, records })
}

fn append(state: &mut Persistent) {
    let index = state.log.last_index() + 1;
    state.log.append(Entry { term: state.term, index, payload: EntryPayload::Noop });
}

fn initial(ranges: &[RangeId]) -> BTreeMap<RangeId, Persistent> {
    ranges.iter().map(|range| (*range, Persistent::default())).collect()
}

pub(super) fn same(left: &Persistent, right: &Persistent) -> Result<bool> {
    Ok(serde_json::to_value(left)? == serde_json::to_value(right)?)
}

fn segment(dir: &Path, id: u64) -> PathBuf {
    dir.join(format!("{id:020}.wal"))
}

fn segment_ids(dir: &Path) -> Result<Vec<u64>> {
    let mut ids = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().is_some_and(|extension| extension == "wal") {
            let stem = path.file_stem().and_then(|stem| stem.to_str()).unwrap_or_default();
            ids.push(stem.parse()?);
        }
    }
    ids.sort_unstable();
    Ok(ids)
}

/// Each record of a one-segment WAL: its range and where it starts and ends.
fn layout(dir: &Path) -> Result<Vec<(RangeId, usize, usize)>> {
    let wal = Wal::open(dir, WalOptions::default())?;
    let mut records = Vec::new();
    for stored in wal.records()? {
        let stored = stored?;
        let Some((prefix, _)) = stored.record.payload.split_first_chunk::<8>() else {
            bail!("record at {:?} names no range", stored.lsn);
        };
        let start = usize::try_from(stored.lsn.offset)?;
        let end = start + 32 + stored.record.payload.len();
        records.push((RangeId(u64::from_le_bytes(*prefix)), start, end));
    }
    Ok(records)
}

/// The segment of the last base `range` wrote.
fn last_base(dir: &Path, options: &WalOptions, range: RangeId) -> Result<u64> {
    let wal = Wal::open(dir, options.clone())?;
    let mut last = None;
    for stored in wal.records()? {
        let stored = stored?;
        let names = stored.record.payload.get(..8) == Some(&range.0.to_le_bytes()[..]);
        if names && stored.record.kind.get() == BASE_KIND {
            last = Some(stored.lsn.segment_id);
        }
    }
    last.ok_or_else(|| anyhow::anyhow!("range {range} wrote no base"))
}

/// Recover a copy of `bytes` as the only segment, and check every range holds
/// the state of its last record that ends by `valid`.
fn check_crash(
    bytes: &[u8],
    layout: &[(RangeId, usize, usize)],
    histories: &BTreeMap<RangeId, History>,
    valid: usize,
) -> Result<()> {
    let dir = tempfile::tempdir()?;
    fs::write(segment(dir.path(), 0), bytes)?;
    let (_, recovered) = NodeWal::open(dir.path(), WalOptions::default(), initial(&RANGES))?;
    for (range, history) in histories {
        let written = layout.iter().filter(|(of, _, end)| of == range && *end <= valid).count();
        let expected = written
            .checked_sub(1)
            .map_or_else(Persistent::default, |last| history.states[last].clone());
        if !same(&recovered[range], &expected)? {
            bail!("range {range} recovered the wrong state after a crash at byte {valid}");
        }
    }
    Ok(())
}

/// Invariant: a crash at any point of a write that several ranges share
/// leaves each range exactly the state of its last whole record, never a
/// partial record and never another range's.
/// Witness: three ranges write histories of different lengths concurrently,
/// so their records interleave. The segment is then cut short at each record's first byte,
/// inside its header, inside its payload and one byte before its end, and
/// separately has each sector zeroed as an unwritten sector would be; every
/// case recovers each range's state as of its last record before the damage.
#[test]
fn invariant_crash_in_a_shared_write_recovers_each_range_exactly() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let histories: BTreeMap<RangeId, History> = RANGES
        .iter()
        .map(|range| Ok((*range, history(range.0, 8 + 2 * range.0)?)))
        .collect::<Result<_>>()?;
    let (wal, _) = NodeWal::open(dir.path(), WalOptions::default(), initial(&RANGES))?;
    std::thread::scope(|scope| -> Result<()> {
        let mut writers = Vec::new();
        for (range, history) in &histories {
            let range_wal = wal.range(*range)?;
            writers.push(scope.spawn(move || -> Result<()> {
                for record in &history.records {
                    range_wal.write(&range_wal.turn_blocking(), std::slice::from_ref(record))?;
                }
                Ok(())
            }));
        }
        writers.into_iter().try_for_each(|writer| match writer.join() {
            Ok(written) => written,
            Err(_) => bail!("a range writer panicked"),
        })
    })?;
    drop(wal);

    let layout = layout(dir.path())?;
    assert_eq!(layout.len(), 36);
    let bytes = fs::read(segment(dir.path(), 0))?;
    for (_, start, end) in &layout {
        for cut in [*start, start + 1, start + 31, start + (end - start) / 2, end - 1, *end] {
            check_crash(&bytes[..cut], &layout, &histories, cut)?;
        }
    }
    for sector in (0..bytes.len()).step_by(SECTOR) {
        let mut holed = bytes.clone();
        holed.resize(bytes.len() + 4 * SECTOR, 0);
        holed[sector..(sector + SECTOR).min(bytes.len())].fill(0);
        check_crash(&holed, &layout, &histories, sector)?;
    }
    Ok(())
}

/// Invariant: a segment is deleted only once no range's state starts in it,
/// and a range that idles is asked for a fresh base rather than pinning the log.
/// Witness: range 1 writes and compacts while range 2 wrote once into the
/// first of the small segments. Range 2 is asked for a base only once the WAL
/// spans at least three segments, the first still there, and range 1 never
/// is. Once range 2 writes one, the oldest segment left is the one holding the
/// older of the two ranges' latest bases, and both ranges reopen intact.
#[test]
fn invariant_reclaim_spares_a_lagging_range_until_it_rebases() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let options = WalOptions { segment_size: 4096, ..WalOptions::default() };
    let ranges = [RangeId(1), RangeId(2)];
    let (wal, _) = NodeWal::open(dir.path(), options.clone(), initial(&ranges))?;
    let (hot, idle) = (wal.range(ranges[0])?, wal.range(ranges[1])?);
    let mut idle_state = Persistent::default();
    let mut idle_staged = Staged::new(idle_state.clone());
    append(&mut idle_state);
    idle.write(&idle.turn_blocking(), &[idle_staged.stage(&idle_state)?])?;

    let hot_history = history(1, 600)?;
    let mut written = 0;
    while !idle.rebase_asked() && written < hot_history.records.len() {
        hot.write(&hot.turn_blocking(), std::slice::from_ref(&hot_history.records[written]))?;
        written += 1;
    }
    let segments = segment_ids(dir.path())?;
    assert!(segments.len() >= 3, "a base was asked of a WAL spanning {segments:?}");
    assert_eq!(segments.first(), Some(&0), "the idle range's segment was deleted");
    assert!(idle.take_rebase(), "the idle range was not asked for a base");
    assert!(!hot.take_rebase(), "the compacting range was asked for a base");

    idle.write(&idle.turn_blocking(), &[idle_staged.rebase(&idle_state)])?;
    drop((hot, idle, wal));
    let needed = [ranges[0], ranges[1]].map(|range| last_base(dir.path(), &options, range));
    let needed = needed.into_iter().collect::<Result<Vec<_>>>()?.into_iter().min();
    assert_eq!(segment_ids(dir.path())?.first().copied(), needed, "a dead segment survived");

    let (_, recovered) = NodeWal::open(dir.path(), options, initial(&ranges))?;
    assert!(same(&recovered[&ranges[0]], &hot_history.states[written - 1])?);
    assert!(same(&recovered[&ranges[1]], &idle_state)?);
    Ok(())
}

/// Invariant: ranges are asked for bases only when the log holds more garbage
/// than state, so ranges that have not compacted are never made to rewrite it.
/// Witness: eight ranges append deltas that never compact until the WAL spans
/// a dozen small segments; no range is asked for a base and no segment is deleted.
#[test]
fn invariant_uncompacted_ranges_are_never_asked_to_rebase() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let options = WalOptions { segment_size: 4096, ..WalOptions::default() };
    let ranges: Vec<RangeId> = (1..=8).map(RangeId).collect();
    let (wal, _) = NodeWal::open(dir.path(), options, initial(&ranges))?;
    let handles = ranges.iter().map(|range| wal.range(*range)).collect::<Result<Vec<_>, _>>()?;
    let mut states: Vec<Persistent> = ranges.iter().map(|_| Persistent::default()).collect();
    let mut staged: Vec<Staged> = states.iter().cloned().map(Staged::new).collect();
    while segment_ids(dir.path())?.len() < 12 {
        for ((handle, state), staged) in handles.iter().zip(&mut states).zip(&mut staged) {
            append(state);
            handle.write(&handle.turn_blocking(), &[staged.stage(state)?])?;
            assert!(!handle.rebase_asked(), "a range that never compacted was asked for a base");
        }
    }
    assert_eq!(
        segment_ids(dir.path())?.first(),
        Some(&0),
        "a segment every range needs was deleted"
    );
    Ok(())
}

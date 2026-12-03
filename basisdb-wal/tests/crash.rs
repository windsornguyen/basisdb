//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Recovery after power loss and disk damage, against a model of what each sync promised.
//!
//! Hegel appends records of random kinds and sizes across segment rotations and
//! syncs them. A crash drops the `Wal` and rewrites its segments the way a power
//! loss can: each 512-byte sector written since the last completed sync is lost,
//! kept or zeroed, while synced bytes stay. Damage then zeroes or flips a bit in
//! one sector of the synced records. The model holds the records appended, how
//! many a completed sync covered, and each segment's bytes as of that sync. It
//! shares no recovery code with the WAL.

// Hegel's rules take their `TestCase` by value.
#![allow(clippy::needless_pass_by_value, clippy::expect_used)]

use std::ops::Range;
use std::path::{Path, PathBuf};

use basisdb_crypto::{ClusterKey, HEADER_LEN};
use basisdb_wal::{Lsn, Record, RecordKind, StoredRecord, Wal, WalError, WalOptions};
use fs_err as fs;
use hegel::TestCase;
use hegel::generators as gs;
use tempfile::TempDir;

/// Small, so records of a few KiB rotate segments every few appends.
const SEGMENT_SIZE: u64 = 8 * 1024;
/// The unit a disk writes whole, so the unit a power loss keeps or loses.
const SECTOR: usize = 512;
/// The record header's length in `format.rs`.
const HEADER: usize = 32;

fn options() -> WalOptions {
    WalOptions { segment_size: SEGMENT_SIZE, ..WalOptions::default() }
}

fn segment(dir: &Path, id: u64) -> PathBuf {
    dir.join(format!("{id:020}.wal"))
}

fn read(dir: &Path, id: u64) -> Vec<u8> {
    let bytes = fs::read(segment(dir, id)).expect("a segment reads");
    if bytes.starts_with(b"BDBCRYPT") { bytes[HEADER_LEN..].to_vec() } else { bytes }
}

fn write(dir: &Path, id: u64, bytes: &[u8]) {
    let path = segment(dir, id);
    let previous = fs::read(&path).expect("a segment reads");
    let mut raw = if previous.starts_with(b"BDBCRYPT") {
        previous[..HEADER_LEN].to_vec()
    } else {
        Vec::new()
    };
    raw.extend_from_slice(bytes);
    fs::write(path, raw).expect("a segment writes");
}

fn index(offset: u64) -> usize {
    usize::try_from(offset).expect("a segment offset fits in memory")
}

fn draw_in(tc: &TestCase, range: Range<usize>) -> usize {
    tc.draw(gs::integers::<usize>().min_value(range.start).max_value(range.end - 1))
}

/// Sizes from empty to a few KiB, filled with one byte that is often zero, so damage
/// sometimes changes nothing and a damaged record often keeps a zero sector.
fn draw_payload(tc: &TestCase) -> Vec<u8> {
    let max = [16, 200, 1000, 3000][draw_in(tc, 0..4)];
    let len = draw_in(tc, 0..max + 1);
    let fill = if tc.draw(gs::booleans()) { 0 } else { tc.draw(gs::integers::<u8>()) };
    vec![fill; len]
}

/// Each record as its position, kind, length and fill byte, which failures print.
fn summary(records: &[StoredRecord]) -> Vec<(u64, u64, u16, usize, Option<u8>)> {
    records
        .iter()
        .map(|stored| {
            let Lsn { segment_id, offset } = stored.lsn;
            let payload = &stored.record.payload;
            (segment_id, offset, stored.record.kind.get(), payload.len(), payload.first().copied())
        })
        .collect()
}

struct Appended {
    lsn: Lsn,
    record: Record,
    /// How far into its segment the last completed sync reached when the WAL wrote
    /// this record, which its header carries.
    covers: u64,
    tag_len: usize,
}

impl Appended {
    fn end(&self) -> u64 {
        self.lsn.offset
            + u64::try_from(HEADER + self.record.payload.len() + self.tag_len).expect("fits")
    }

    fn header(&self) -> Range<usize> {
        index(self.lsn.offset)..index(self.lsn.offset) + HEADER
    }

    fn holds(&self, segment_id: u64, at: usize) -> bool {
        self.lsn.segment_id == segment_id
            && (index(self.lsn.offset)..index(self.end())).contains(&at)
    }
}

/// What a power loss left, and what reopening must return.
struct Crashed {
    /// Each segment's bytes as the WAL wrote them, before the power loss.
    written: Vec<Vec<u8>>,
    /// How many of the appended records recovery must return.
    required: usize,
    /// The bytes a damage rule changed, to restore after recovery refuses them.
    damage: Option<Damage>,
}

struct Damage {
    segment_id: u64,
    offset: usize,
    before: Vec<u8>,
}

enum Phase {
    Open(Wal),
    Crashed(Crashed),
}

struct Model {
    encrypted: bool,
    seal_before_append: bool,
    phase: Phase,
    dir: TempDir,
    records: Vec<Appended>,
    /// How many of `records` a completed sync covered.
    synced: usize,
    active: u64,
    /// How far into the active segment the last completed sync reached.
    covered: u64,
    /// Each segment's bytes as of its last completed sync, all a power loss must leave.
    durable: Vec<Vec<u8>>,
}

impl Model {
    fn new(encrypted: bool) -> Self {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let wal = open(dir.path(), encrypted).expect("an empty WAL opens");
        let durable = vec![read(dir.path(), 0)];
        Model {
            encrypted,
            seal_before_append: false,
            phase: Phase::Open(wal),
            dir,
            records: Vec::new(),
            synced: 0,
            active: 0,
            covered: 0,
            durable,
        }
    }

    fn active_len(&self) -> u64 {
        let last = self.records.last().filter(|last| last.lsn.segment_id == self.active);
        last.map_or(0, Appended::end)
    }

    /// Rotation syncs the active segment whole before the next one begins.
    fn seal(&mut self) {
        self.durable[index(self.active)] = read(self.dir.path(), self.active);
        self.synced = self.records.len();
        self.active += 1;
        self.covered = 0;
        self.durable.push(Vec::new());
    }

    /// Check what recovery returned and take it as the model, which opening syncs.
    fn recover(&mut self, wal: Wal, required: usize) {
        let found: Vec<StoredRecord> = wal
            .records()
            .expect("a recovered WAL streams")
            .collect::<Result<_, _>>()
            .expect("recovered records read back");
        assert!(
            found.len() >= required,
            "recovery returned {} records where {required} must survive",
            found.len()
        );
        let appended: Vec<StoredRecord> = self.records[..found.len().min(self.records.len())]
            .iter()
            .map(|appended| StoredRecord { lsn: appended.lsn, record: appended.record.clone() })
            .collect();
        assert!(
            found == appended,
            "recovered records are a prefix of those appended\n found: {:?}\n appended: {:?}",
            summary(&found),
            summary(&appended),
        );
        self.records.truncate(found.len());
        self.synced = found.len();
        self.covered = self.active_len();
        self.durable = (0..=self.active).map(|id| read(self.dir.path(), id)).collect();
        self.phase = Phase::Open(wal);
        self.seal_before_append = self.encrypted;
    }
}

/// What a power loss leaves of `now` when `durable` is what the last sync wrote: bytes
/// before `kept` stay, each later sector that changed is lost, kept or zeroed, and
/// growth past `durable` may vanish.
fn lose_power(tc: &TestCase, now: &[u8], durable: &[u8], kept: usize) -> Vec<u8> {
    let grew = now.len() > durable.len();
    let len = if grew && tc.draw(gs::booleans()) { durable.len() } else { now.len() };
    let old = |at: usize| durable.get(at).copied().unwrap_or(0);
    let mut left = now[..len].to_vec();
    for start in (kept / SECTOR * SECTOR..len).step_by(SECTOR) {
        let sector = start.max(kept)..(start + SECTOR).min(len);
        if sector.clone().all(|at| now[at] == old(at)) {
            continue;
        }
        let fate = draw_in(tc, 0..3);
        for at in sector {
            left[at] = [old(at), now[at], 0][fate];
        }
    }
    left
}

/// How many records recovery must return after damage whose first changed byte is
/// `at` in `segment_id`: every synced one, unless the damage hits a synced record that
/// no later surviving header says a sync covered, which recovery cannot tell from a
/// torn write.
fn required(
    records: &[Appended],
    synced: usize,
    segment_id: u64,
    at: usize,
    crashed: &Crashed,
    left: &[u8],
) -> usize {
    let Some(hit) = records.iter().position(|record| record.holds(segment_id, at)) else {
        return synced;
    };
    let cut = records[hit].lsn.offset;
    let written = &crashed.written[index(segment_id)];
    let vouched = records[hit + 1..].iter().any(|later| {
        later.lsn.segment_id == segment_id
            && later.covers > cut
            && left.get(later.header()) == written.get(later.header())
    });
    if hit < synced && !vouched { hit } else { synced }
}

#[hegel::state_machine]
impl Model {
    #[rule(weight = 6.0)]
    fn append(&mut self, tc: TestCase) {
        let Phase::Open(wal) = &mut self.phase else { tc.reject() };
        let kind = RecordKind::new(tc.draw(gs::integers::<u16>().min_value(1).max_value(3)))
            .expect("the kind is not zero");
        let record = Record { kind, payload: draw_payload(&tc) };
        let lsn = wal.append(kind, &record.payload).expect("an append fits");
        let len = self.active_len();
        let tag_len = if self.encrypted { basisdb_crypto::TAG_LEN } else { 0 };
        let encoded = u64::try_from(HEADER + record.payload.len() + tag_len).expect("fits");
        if self.seal_before_append || (len != 0 && len + encoded > SEGMENT_SIZE) {
            self.seal();
            self.seal_before_append = false;
        }
        let expected = Lsn { segment_id: self.active, offset: self.active_len() };
        assert_eq!(lsn, expected, "an append lands right after the last record");
        self.records.push(Appended { lsn, record, covers: self.covered, tag_len });
    }

    #[rule(weight = 2.0)]
    fn sync(&mut self, tc: TestCase) {
        let Phase::Open(wal) = &mut self.phase else { tc.reject() };
        wal.sync().expect("a sync succeeds");
        self.synced = self.records.len();
        self.covered = self.active_len();
        self.durable[index(self.active)] = read(self.dir.path(), self.active);
    }

    /// Drop the WAL and lose power.
    #[rule(weight = 1.0)]
    fn crash(&mut self, tc: TestCase) {
        let Phase::Open(_) = self.phase else { tc.reject() };
        let written: Vec<Vec<u8>> = (0..=self.active).map(|id| read(self.dir.path(), id)).collect();
        for (id, now) in (0..).zip(&written) {
            let kept = if id == self.active { index(self.covered) } else { now.len() };
            let left = lose_power(&tc, now, &self.durable[index(id)], kept);
            write(self.dir.path(), id, &left);
        }
        self.phase = Phase::Crashed(Crashed { written, required: self.synced, damage: None });
    }

    /// Zero or flip a bit in one sector that holds a synced record, as a failing disk can.
    #[rule(weight = 1.0)]
    fn damage(&mut self, tc: TestCase) {
        let Phase::Crashed(crashed) = &mut self.phase else { tc.reject() };
        tc.assume(crashed.damage.is_none() && self.synced > 0);
        let target = &self.records[draw_in(&tc, 0..self.synced)];
        let segment_id = target.lsn.segment_id;
        let mut bytes = read(self.dir.path(), segment_id);
        let sectors = index(target.lsn.offset) / SECTOR..(index(target.end()) - 1) / SECTOR + 1;
        let offset = draw_in(&tc, sectors) * SECTOR;
        let sector = offset..(offset + SECTOR).min(bytes.len());
        let before = bytes[sector.clone()].to_vec();
        if tc.draw(gs::booleans()) {
            bytes[sector].fill(0);
        } else {
            bytes[draw_in(&tc, sector)] ^= 1 << draw_in(&tc, 0..8);
        }
        write(self.dir.path(), segment_id, &bytes);
        let Some(changed) = before.iter().zip(&bytes[offset..]).position(|(a, b)| a != b) else {
            return;
        };
        let at = offset + changed;
        crashed.required = required(&self.records, self.synced, segment_id, at, crashed, &bytes);
        crashed.damage = Some(Damage { segment_id, offset, before });
    }

    /// Recovery keeps every record it must, or refuses only damage, and undoing that
    /// damage then recovers.
    #[rule(weight = 3.0)]
    fn reopen(&mut self, tc: TestCase) {
        let Phase::Crashed(crashed) = &mut self.phase else { tc.reject() };
        let required = crashed.required;
        let damage = crashed.damage.take();
        let refused = match open(self.dir.path(), self.encrypted) {
            Ok(wal) => return self.recover(wal, required),
            Err(error) => error,
        };
        assert!(
            matches!(refused, WalError::CorruptRecord { .. }) && damage.is_some(),
            "recovery refused with {refused}"
        );
        let damage = damage.expect("checked above");
        let mut bytes = read(self.dir.path(), damage.segment_id);
        bytes[damage.offset..damage.offset + damage.before.len()].copy_from_slice(&damage.before);
        write(self.dir.path(), damage.segment_id, &bytes);
        let wal = open(self.dir.path(), self.encrypted).expect("a clean crash recovers");
        self.recover(wal, self.synced);
    }
}

/// Invariant: after a power loss recovery returns a prefix of the records appended that
/// holds every synced one, and after damage to synced bytes it refuses with
/// `CorruptRecord` or still returns them, short only where no surviving header says a
/// sync covered the damage. Witness: Hegel's runs of appends, syncs, crashes, damage
/// and reopens over 8 KiB segments, checked against the model at every reopen.
#[hegel::test]
fn recovery_keeps_every_synced_record(tc: TestCase) {
    hegel::stateful::machine(Model::new(false)).steps(100).run(tc);
}

fn open(dir: &Path, encrypted: bool) -> Result<Wal, WalError> {
    if encrypted {
        let key = ClusterKey::from_bytes(&[7; 32]).expect("a 256-bit key");
        Wal::open_encrypted(dir, options(), key)
    } else {
        Wal::open(dir, options())
    }
}

#[hegel::test]
fn encrypted_recovery_keeps_every_synced_record(tc: TestCase) {
    hegel::stateful::machine(Model::new(true)).steps(100).run(tc);
}

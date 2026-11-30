//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use fs_err::{self as fs, File, OpenOptions};

use crate::error::{Corruption, Result, WalError};
use crate::format::{self, ReadOne};
use crate::record::{Lsn, StoredRecord};

const SEGMENT_SUFFIX: &str = "wal";
const LOCK_FILE: &str = "LOCK";
/// The unit a disk writes whole.
const SECTOR: u64 = 512;
const SECTOR_USIZE: usize = 512;

pub(crate) fn recover(dir: &Path, segment_size: u64) -> Result<(u64, u64)> {
    let mut ids = segment_ids(dir)?;
    if ids.is_empty() {
        let segment_id = 0;
        File::create(segment_path(dir, segment_id))
            .map_err(|source| WalError::io(segment_path(dir, segment_id), source))?;
        sync_dir(dir)?;
        ids.push(segment_id);
    }
    let (last, sealed) = ids.split_last().ok_or(WalError::SegmentIdExhausted)?;
    for segment_id in sealed {
        check_sealed(dir, *segment_id, segment_size)?;
    }
    Ok((*last, recover_last(dir, *last, segment_size)?))
}

/// A sealed segment was synced before the next one began, so any damage in it is corruption.
fn check_sealed(dir: &Path, segment_id: u64, segment_size: u64) -> Result<()> {
    let (scan, physical_len) = scan(dir, segment_id, segment_size)?;
    match scan {
        Scan::End(offset) => ensure_zero(dir, segment_id, offset, physical_len),
        Scan::Damaged(offset, reason) => {
            Err(WalError::CorruptRecord { lsn: Lsn { segment_id, offset }, reason })
        }
    }
}

/// The active segment's valid length, after cutting off its preallocated space and any record a
/// crash left half written. A damaged record with no unwritten sector is corruption, not a crash.
fn recover_last(dir: &Path, segment_id: u64, segment_size: u64) -> Result<u64> {
    let (scan, physical_len) = scan(dir, segment_id, segment_size)?;
    let len = match scan {
        Scan::End(offset) | Scan::Damaged(offset, Corruption::IncompleteRecord) => offset,
        Scan::Damaged(offset, reason) => {
            if !is_torn(dir, segment_id, offset, physical_len)? {
                return Err(WalError::CorruptRecord { lsn: Lsn { segment_id, offset }, reason });
            }
            offset
        }
    };
    if len != physical_len {
        ensure_unsynced(dir, segment_id, len, physical_len)?;
        truncate_segment(dir, segment_id, len)?;
    }
    Ok(len)
}

/// Refuse to cut the log at `cut` when a record past it says a sync had already covered `cut`:
/// the break is then damage to acknowledged records, not a write the crash cut short.
fn ensure_unsynced(dir: &Path, segment_id: u64, cut: u64, physical_len: u64) -> Result<()> {
    let tail = usize::try_from(physical_len - cut).map_err(|_| WalError::SegmentIdExhausted)?;
    let mut bytes = vec![0; tail];
    read_at(dir, segment_id, cut, &mut bytes)?;
    let magic = format::MAGIC.to_le_bytes();
    let starts = memchr::memmem::find_iter(&bytes, &magic);
    match starts.filter_map(|start| format::header_synced(&bytes[start..])).max() {
        Some(synced) if synced > cut => Err(WalError::CorruptRecord {
            lsn: Lsn { segment_id, offset: cut },
            reason: Corruption::SyncedDamage { synced },
        }),
        _ => Ok(()),
    }
}

pub(crate) struct SegmentReader {
    path: PathBuf,
    segment_id: u64,
    segment_size: u64,
    physical_len: u64,
    offset: u64,
    file: File,
}

impl SegmentReader {
    pub(crate) fn open(dir: &Path, segment_id: u64, segment_size: u64) -> Result<Self> {
        let path = segment_path(dir, segment_id);
        let file = File::open(&path).map_err(|source| WalError::io(path.clone(), source))?;
        let physical_len =
            file.metadata().map_err(|source| WalError::io(path.clone(), source))?.len();
        Ok(Self { path, segment_id, segment_size, physical_len, offset: 0, file })
    }

    pub(crate) fn next_record(&mut self) -> Result<Option<StoredRecord>> {
        let lsn = Lsn { segment_id: self.segment_id, offset: self.offset };
        match format::read_one(
            &self.path,
            &mut self.file,
            lsn,
            self.segment_size,
            self.physical_len,
        )? {
            ReadOne::Record { record, next_offset } => {
                self.offset = next_offset;
                Ok(Some(StoredRecord { lsn, record }))
            }
            ReadOne::Eof | ReadOne::Zero => Ok(None),
            ReadOne::Incomplete => {
                Err(WalError::CorruptRecord { lsn, reason: Corruption::IncompleteRecord })
            }
        }
    }
}

pub(crate) fn segment_ids(dir: &Path) -> Result<Vec<u64>> {
    let mut ids = Vec::new();
    for entry in fs::read_dir(dir).map_err(|source| WalError::io(dir.to_path_buf(), source))? {
        let entry = entry.map_err(|source| WalError::io(dir.to_path_buf(), source))?;
        let path = entry.path();
        if path.extension().and_then(std::ffi::OsStr::to_str) == Some(SEGMENT_SUFFIX) {
            ids.push(segment_id(&path)?);
        }
    }
    ids.sort_unstable();
    for (expected, found) in ids.iter().copied().enumerate() {
        let expected = u64::try_from(expected).map_err(|_| WalError::SegmentIdExhausted)?;
        if found != expected {
            return Err(WalError::MissingSegment { expected, found });
        }
    }
    Ok(ids)
}

pub(crate) fn segment_path(dir: &Path, segment_id: u64) -> PathBuf {
    dir.join(format!("{segment_id:020}.wal"))
}

pub(crate) fn open_segment(dir: &Path, segment_id: u64) -> Result<File> {
    let path = segment_path(dir, segment_id);
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|source| WalError::io(path, source))
}

pub(crate) fn create_dir_all(path: &Path) -> Result<()> {
    let mut missing = Vec::new();
    let mut cursor = path;
    while !cursor.try_exists().map_err(|source| WalError::io(cursor.to_path_buf(), source))? {
        missing.push(cursor.to_path_buf());
        cursor = cursor.parent().ok_or(WalError::SegmentIdExhausted)?;
    }
    fs::create_dir_all(path).map_err(|source| WalError::io(path.to_path_buf(), source))?;
    for created in missing.iter().rev() {
        let parent = created.parent().ok_or(WalError::SegmentIdExhausted)?;
        sync_dir(parent)?;
    }
    Ok(())
}

pub(crate) fn lock(dir: &Path) -> Result<File> {
    let path = dir.join(LOCK_FILE);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(&path)
        .map_err(|source| WalError::io(path.clone(), source))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(WalError::Locked { path }),
        Err(std::fs::TryLockError::Error(source)) => Err(WalError::io(path, source)),
    }
}

pub(crate) fn sync_dir(dir: &Path) -> Result<()> {
    File::open(dir)
        .and_then(|file| file.sync_all())
        .map_err(|source| WalError::io(dir.to_path_buf(), source))
}

/// Where a segment's records stop: at its end or an all-zero header, or at a damaged record.
enum Scan {
    End(u64),
    Damaged(u64, Corruption),
}

fn scan(dir: &Path, segment_id: u64, segment_size: u64) -> Result<(Scan, u64)> {
    let path = segment_path(dir, segment_id);
    let mut file = File::open(&path).map_err(|source| WalError::io(path.clone(), source))?;
    let physical_len = file.metadata().map_err(|source| WalError::io(path.clone(), source))?.len();
    let mut offset = 0;
    loop {
        let lsn = Lsn { segment_id, offset };
        let scan = match format::read_one(&path, &mut file, lsn, segment_size, physical_len) {
            Ok(ReadOne::Record { next_offset, .. }) => {
                offset = next_offset;
                continue;
            }
            Ok(ReadOne::Eof | ReadOne::Zero) => Scan::End(offset),
            Ok(ReadOne::Incomplete) => Scan::Damaged(offset, Corruption::IncompleteRecord),
            Err(WalError::CorruptRecord { lsn, reason }) if reason.is_damage() => {
                Scan::Damaged(lsn.offset, reason)
            }
            Err(error) => return Err(error),
        };
        return Ok((scan, physical_len));
    }
}

/// Whether the record at `offset` has a sector no write reached: sectors land whole, so a record
/// the crash cut short keeps the zeros preallocation left, where corruption leaves none.
fn is_torn(dir: &Path, segment_id: u64, offset: u64, physical_len: u64) -> Result<bool> {
    let mut header = [0; format::HEADER_LEN];
    read_at(dir, segment_id, offset, &mut header)?;
    let extent = format::record_extent(&header).min(physical_len - offset);
    let mut record = vec![0; usize::try_from(extent).map_err(|_| WalError::SegmentIdExhausted)?];
    read_at(dir, segment_id, offset, &mut record)?;
    let first = usize::try_from(SECTOR - offset % SECTOR).unwrap_or(record.len()).min(record.len());
    let (head, rest) = record.split_at(first);
    let mut sectors = std::iter::once(head).chain(rest.chunks(SECTOR_USIZE));
    Ok(sectors.any(format::is_zero))
}

/// A sealed segment ends in preallocated zeros, so anything else after its last record is damage.
fn ensure_zero(dir: &Path, segment_id: u64, offset: u64, physical_len: u64) -> Result<()> {
    let tail = usize::try_from(physical_len - offset).map_err(|_| WalError::SegmentIdExhausted)?;
    let mut bytes = vec![0; tail];
    read_at(dir, segment_id, offset, &mut bytes)?;
    if !format::is_zero(&bytes) {
        return Err(WalError::CorruptRecord {
            lsn: Lsn { segment_id, offset },
            reason: Corruption::DataAfterEnd,
        });
    }
    Ok(())
}

fn read_at(dir: &Path, segment_id: u64, offset: u64, buf: &mut [u8]) -> Result<()> {
    let path = segment_path(dir, segment_id);
    let file = File::open(&path).map_err(|source| WalError::io(path.clone(), source))?;
    file.file().read_exact_at(buf, offset).map_err(|source| WalError::io(path, source))
}

fn segment_id(path: &Path) -> Result<u64> {
    let Some(stem) = path.file_stem().and_then(std::ffi::OsStr::to_str) else {
        return Err(WalError::BadSegmentName { path: path.to_path_buf() });
    };
    stem.parse::<u64>().map_err(|_| WalError::BadSegmentName { path: path.to_path_buf() })
}

fn segment_len(dir: &Path, segment_id: u64) -> Result<u64> {
    let path = segment_path(dir, segment_id);
    fs::metadata(&path).map_err(|source| WalError::io(path, source)).map(|meta| meta.len())
}

pub(crate) fn total_len(dir: &Path) -> Result<u64> {
    segment_ids(dir)?.into_iter().try_fold(0_u64, |total, segment_id| {
        total
            .checked_add(segment_len(dir, segment_id)?)
            .ok_or(WalError::WalFull { len: u64::MAX, max_size: u64::MAX })
    })
}

fn truncate_segment(dir: &Path, segment_id: u64, len: u64) -> Result<()> {
    let path = segment_path(dir, segment_id);
    let file = OpenOptions::new()
        .write(true)
        .open(&path)
        .map_err(|source| WalError::io(path.clone(), source))?;
    file.set_len(len).map_err(|source| WalError::io(path.clone(), source))?;
    file.sync_all().map_err(|source| WalError::io(path, source))
}

//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use fs_err::File;
use std::os::unix::fs::FileExt;

use crate::error::{Result, WalError};
use crate::format;
use crate::record::{Lsn, RecordKind, StoredRecord};
use crate::segment::{self, SegmentReader};

const DEFAULT_SEGMENT_SIZE: u64 = 64 * 1024 * 1024;
const DEFAULT_MAX_SIZE: u64 = 4 * 1024 * 1024 * 1024;
/// Zeros written ahead of the records, so a sync of records that land in them changes no metadata.
const PREALLOCATION: u64 = 1024 * 1024;

/// WAL configuration.
#[derive(Debug, Clone)]
pub struct WalOptions {
    /// Maximum byte length of one segment.
    pub segment_size: u64,
    /// Maximum total bytes across all segments.
    pub max_size: u64,
    /// Whether each append reaches stable storage before returning.
    pub sync_on_append: bool,
}

impl Default for WalOptions {
    fn default() -> Self {
        Self {
            segment_size: DEFAULT_SEGMENT_SIZE,
            max_size: DEFAULT_MAX_SIZE,
            sync_on_append: false,
        }
    }
}

/// Append-only segmented WAL.
#[derive(Debug)]
pub struct Wal {
    dir: PathBuf,
    options: WalOptions,
    _lock: File,
    active_id: u64,
    active_len: u64,
    /// Bytes of the active segment the last completed sync covers.
    synced: u64,
    /// Bytes of the active segment on disk, zeros past `active_len`.
    allocated: u64,
    /// Bytes of every segment on disk, preallocated zeros included, as recovery counts them.
    total_len: u64,
    active: File,
    poisoned: bool,
}

/// Streaming WAL records in LSN order.
pub struct Records<'a> {
    dir: &'a Path,
    segment_size: u64,
    segment_ids: std::vec::IntoIter<u64>,
    segment: Option<SegmentReader>,
    done: bool,
}

impl Iterator for Records<'_> {
    type Item = Result<StoredRecord>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        loop {
            if let Some(segment) = &mut self.segment {
                match segment.next_record() {
                    Ok(Some(record)) => return Some(Ok(record)),
                    Ok(None) => self.segment = None,
                    Err(error) => {
                        self.done = true;
                        return Some(Err(error));
                    }
                }
            } else if let Some(segment_id) = self.segment_ids.next() {
                match SegmentReader::open(self.dir, segment_id, self.segment_size) {
                    Ok(segment) => self.segment = Some(segment),
                    Err(error) => {
                        self.done = true;
                        return Some(Err(error));
                    }
                }
            } else {
                self.done = true;
                return None;
            }
        }
    }
}

impl Wal {
    /// Open or create a WAL directory.
    pub fn open(dir: impl AsRef<Path>, options: WalOptions) -> Result<Self> {
        validate_options(&options)?;
        let dir = absolute_path(dir.as_ref())?;
        segment::create_dir_all(&dir)?;
        let lock = segment::lock(&dir)?;
        let (active_id, active_len) = segment::recover(&dir, options.segment_size)?;
        let total_len = segment::total_len(&dir)?;
        if total_len > options.max_size {
            return Err(WalError::WalFull { len: total_len, max_size: options.max_size });
        }
        let active = segment::open_segment(&dir, active_id)?;
        let mut wal = Self {
            dir,
            options,
            _lock: lock,
            active_id,
            active_len,
            synced: 0,
            allocated: active_len,
            total_len,
            active,
            poisoned: false,
        };
        wal.active.seek(SeekFrom::Start(active_len)).map_err(|source| {
            WalError::io(segment::segment_path(&wal.dir, wal.active_id), source)
        })?;
        // Recovery read what the page cache held, which a power loss can still take.
        wal.sync()?;
        Ok(wal)
    }

    /// Append a record and return its LSN.
    pub fn append(&mut self, kind: RecordKind, payload: impl AsRef<[u8]>) -> Result<Lsn> {
        let mut pending = Vec::new();
        let lsn = self.stage(kind, payload.as_ref(), &mut pending)?;
        self.write_pending(&mut pending)?;
        if self.options.sync_on_append {
            self.sync()?;
        }
        Ok(lsn)
    }

    /// Append records in order with one write per segment, and return their LSNs.
    pub fn append_all<P: AsRef<[u8]>>(
        &mut self,
        kind: RecordKind,
        payloads: &[P],
    ) -> Result<Vec<Lsn>> {
        if self.poisoned {
            return Err(WalError::Poisoned);
        }
        let mut pending = Vec::new();
        let mut lsns = Vec::with_capacity(payloads.len());
        for payload in payloads {
            match self.stage(kind, payload.as_ref(), &mut pending) {
                Ok(lsn) => lsns.push(lsn),
                Err(error) => {
                    // Flush records already staged into `active_len` so the file cursor matches it.
                    self.write_pending(&mut pending)?;
                    return Err(error);
                }
            }
        }
        self.write_pending(&mut pending)?;
        if !lsns.is_empty() && self.options.sync_on_append {
            self.sync()?;
        }
        Ok(lsns)
    }

    /// Account for one record and encode it into `pending`, writing what `pending` holds first
    /// when the record rotates to a new segment.
    fn stage(&mut self, kind: RecordKind, payload: &[u8], pending: &mut Vec<u8>) -> Result<Lsn> {
        if self.poisoned {
            return Err(WalError::Poisoned);
        }
        let record_len = format::encoded_len(payload.len())?;
        let record_bytes = u64::try_from(record_len)
            .map_err(|_| WalError::PayloadTooLarge { len: payload.len() })?;
        let next_total = self.total_len.saturating_add(self.growth(record_bytes));
        if next_total > self.options.max_size {
            return Err(WalError::WalFull { len: next_total, max_size: self.options.max_size });
        }
        if self.rotates(record_bytes) {
            self.write_pending(pending)?;
        }
        self.make_room(record_len)?;
        let encoded = format::encode_record(kind, payload, self.synced)?;
        let lsn = Lsn { segment_id: self.active_id, offset: self.active_len };
        let next_len = checked_add_len(self.active_len, encoded.len())?;
        self.allocate(next_len)?;
        pending.extend_from_slice(&encoded);
        self.active_len = next_len;
        Ok(lsn)
    }

    fn write_pending(&mut self, pending: &mut Vec<u8>) -> Result<()> {
        if pending.is_empty() {
            return Ok(());
        }
        write_record(&mut self.active, pending, &mut self.poisoned).map_err(|source| {
            WalError::io(segment::segment_path(&self.dir, self.active_id), source)
        })?;
        pending.clear();
        Ok(())
    }

    /// Whether a record of `record_len` bytes starts a new segment.
    fn rotates(&self, record_len: u64) -> bool {
        self.active_len != 0
            && self.active_len.saturating_add(record_len) > self.options.segment_size
    }

    /// Force pending bytes to stable storage. `sync_data` skips only timestamps, which nothing reads.
    pub fn sync(&mut self) -> Result<()> {
        if self.poisoned {
            return Err(WalError::Poisoned);
        }
        if let Err(source) = self.active.sync_data() {
            self.poisoned = true;
            return Err(WalError::io(segment::segment_path(&self.dir, self.active_id), source));
        }
        self.synced = self.active_len;
        Ok(())
    }

    /// Delete every sealed segment before `segment_id`, oldest first, so a crash midway leaves
    /// the ids contiguous. The active segment is never deleted. Returns how many were deleted.
    pub fn drop_before(&mut self, segment_id: u64) -> Result<usize> {
        let doomed: Vec<u64> = segment::segment_ids(&self.dir)?
            .into_iter()
            .take_while(|id| *id < segment_id.min(self.active_id))
            .collect();
        for id in &doomed {
            let len = segment::segment_len(&self.dir, *id)?;
            let path = segment::segment_path(&self.dir, *id);
            fs_err::remove_file(&path).map_err(|source| WalError::io(path, source))?;
            self.total_len = self.total_len.saturating_sub(len);
        }
        if !doomed.is_empty() {
            segment::sync_dir(&self.dir)?;
        }
        Ok(doomed.len())
    }

    /// Stream every valid record in LSN order.
    pub fn records(&self) -> Result<Records<'_>> {
        if self.poisoned {
            return Err(WalError::Poisoned);
        }
        Ok(Records {
            dir: &self.dir,
            segment_size: self.options.segment_size,
            segment_ids: segment::segment_ids(&self.dir)?.into_iter(),
            segment: None,
            done: false,
        })
    }

    fn make_room(&mut self, record_len: usize) -> Result<()> {
        let record_len = u64::try_from(record_len).map_err(|_| WalError::RecordTooLarge {
            len: u64::MAX,
            segment_size: self.options.segment_size,
        })?;
        if record_len > self.options.segment_size {
            return Err(WalError::RecordTooLarge {
                len: record_len,
                segment_size: self.options.segment_size,
            });
        }
        if self.rotates(record_len) {
            // A sealed segment ends at its records, so recovery reads any zeros inside it as damage.
            if let Err(source) = self.active.set_len(self.active_len) {
                self.poisoned = true;
                return Err(WalError::io(segment::segment_path(&self.dir, self.active_id), source));
            }
            self.total_len -= self.allocated - self.active_len;
            self.allocated = self.active_len;
            self.sync()?;
            let active_id = self.active_id.checked_add(1).ok_or(WalError::SegmentIdExhausted)?;
            let active = segment::open_segment(&self.dir, active_id)?;
            segment::sync_dir(&self.dir)?;
            self.active_id = active_id;
            self.active = active;
            self.active_len = 0;
            self.synced = 0;
            self.allocated = 0;
        }
        Ok(())
    }

    /// Bytes a record of `record_len` adds on disk past the active segment's allocated zeros.
    fn growth(&self, record_len: u64) -> u64 {
        let end = self.active_len.saturating_add(record_len);
        if self.active_len != 0 && end > self.options.segment_size {
            record_len
        } else {
            end.saturating_sub(self.allocated)
        }
    }

    /// Zero-fill the active segment past `len`, a chunk at a time, up to the segment size.
    fn allocate(&mut self, len: u64) -> Result<()> {
        if len <= self.allocated {
            return Ok(());
        }
        let room = self.options.max_size.saturating_sub(self.total_len);
        let target = self.allocated.saturating_add(PREALLOCATION.min(room));
        let target = target.min(self.options.segment_size).max(len);
        let segment_size = self.options.segment_size;
        let zeros = usize::try_from(target - self.allocated)
            .map_err(|_| WalError::RecordTooLarge { len: target, segment_size })?;
        let zeros = vec![0; zeros];
        self.active.file().write_all_at(&zeros, self.allocated).map_err(|source| {
            WalError::io(segment::segment_path(&self.dir, self.active_id), source)
        })?;
        self.total_len += target - self.allocated;
        self.allocated = target;
        Ok(())
    }
}

/// Write `bytes`, poisoning the log on failure: the segment may now end in a partial record.
fn write_record(writer: &mut impl Write, bytes: &[u8], poisoned: &mut bool) -> std::io::Result<()> {
    if let Err(error) = writer.write_all(bytes) {
        *poisoned = true;
        return Err(error);
    }
    Ok(())
}

fn validate_options(options: &WalOptions) -> Result<()> {
    if options.segment_size < format::HEADER_LEN_U64 || options.max_size < format::HEADER_LEN_U64 {
        Err(WalError::SegmentTooSmall {
            segment_size: options.segment_size.min(options.max_size),
            header_len: format::HEADER_LEN,
        })
    } else {
        Ok(())
    }
}

fn absolute_path(path: &Path) -> Result<PathBuf> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        std::env::current_dir()
            .map(|current| current.join(path))
            .map_err(|source| WalError::io(PathBuf::from("."), source))
    }
}

fn checked_add_len(offset: u64, len: usize) -> Result<u64> {
    offset
        .checked_add(
            u64::try_from(len)
                .map_err(|_| WalError::RecordTooLarge { len: u64::MAX, segment_size: u64::MAX })?,
        )
        .ok_or(WalError::RecordTooLarge { len: u64::MAX, segment_size: u64::MAX })
}

#[cfg(test)]
mod tests {
    use std::io::{self, Write};

    use super::write_record;

    struct PartialWriter(bool);

    impl Write for PartialWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.0 {
                Err(io::Error::other("disk write failed"))
            } else {
                self.0 = true;
                Ok(bytes.len().min(1))
            }
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn invariant_partial_write_invalidates_handle() {
        let mut writer = PartialWriter(false);
        let mut poisoned = false;

        assert!(write_record(&mut writer, &[1, 2], &mut poisoned).is_err());
        assert!(poisoned);
    }
}

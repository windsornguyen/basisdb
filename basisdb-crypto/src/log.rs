//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::FileExt;
use std::path::Path;

use fs_err::{File, OpenOptions};

use crate::{AuthenticatedCipher, ClusterKey, Error, HEADER_LEN, TAG_LEN};

/// A WAL file exposing logical offsets while retaining raw unwritten sectors.
///
/// The caller owns the directory lock. After truncation or reopening an encrypted
/// file, seal it and start a new file before appending different bytes.
#[derive(Debug)]
pub struct LogFile {
    file: File,
    cipher: Option<AuthenticatedCipher>,
    position: u64,
}

impl LogFile {
    /// Publish a complete, synced header before the filename becomes visible.
    pub fn create(path: &Path, key: Option<&ClusterKey>) -> io::Result<Self> {
        if path.try_exists()? {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, "WAL segment exists"));
        }
        let encryption =
            key.map(AuthenticatedCipher::create).transpose().map_err(io::Error::other)?;
        let temp = path.with_extension("creating");
        let mut file = File::create(&temp)?;
        if let Some((_, header)) = encryption {
            file.write_all(&header)?;
        }
        file.sync_all()?;
        fs_err::rename(&temp, path)?;
        Self::open(path, key)
    }

    /// Open an existing file without creating or repairing a header.
    pub fn open(path: &Path, key: Option<&ClusterKey>) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        let cipher = if let Some(key) = key {
            let mut header = [0; HEADER_LEN];
            file.file().read_exact_at(&mut header, 0)?;
            Some(AuthenticatedCipher::open(key, &header).map_err(io::Error::other)?)
        } else {
            let mut magic = [0; 8];
            if file.metadata()?.len() >= 8 {
                file.file().read_exact_at(&mut magic, 0)?;
                if &magic == b"BDBCRYPT" {
                    return Err(io::Error::other(Error::MissingKey));
                }
            }
            None
        };
        Ok(Self { file, cipher, position: 0 })
    }

    /// Header bytes charged to physical capacity but excluded from LSN offsets.
    pub fn prefix(&self) -> u64 {
        if self.cipher.is_some() { HEADER_LEN as u64 } else { 0 }
    }

    /// Length excluding the encryption header.
    pub fn len(&self) -> io::Result<u64> {
        self.file
            .metadata()?
            .len()
            .checked_sub(self.prefix())
            .ok_or_else(|| io::Error::other(Error::Corruption))
    }

    /// Whether there are no WAL bytes after the header.
    pub fn is_empty(&self) -> io::Result<bool> {
        Ok(self.len()? == 0)
    }

    /// Inspect physical sectors at a logical WAL offset before decryption.
    pub fn read_raw_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        self.file.file().read_exact_at(buf, self.physical(offset)?)
    }

    /// Read raw record bytes at a logical offset.
    pub fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        self.read_raw_at(buf, offset)?;
        Ok(())
    }

    /// Read a complete record header, retaining raw zero markers for unwritten space.
    pub fn read_header(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let start = self.position;
        let mut len = 0;
        while len < buf.len() {
            let offset =
                start.checked_add(len as u64).ok_or_else(|| io::Error::other(Error::Offset))?;
            match self.file.file().read_at(&mut buf[len..], self.physical(offset)?) {
                Ok(0) => break,
                Ok(read) => len += read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        self.position =
            start.checked_add(len as u64).ok_or_else(|| io::Error::other(Error::Offset))?;
        Ok(len)
    }

    /// Extra bytes charged to each encrypted record.
    pub fn tag_len(&self) -> usize {
        if self.cipher.is_some() { TAG_LEN } else { 0 }
    }

    /// Seal a record before writing it once at its append offset.
    pub fn seal_record(&self, offset: u64, aad: &[u8], payload: &mut Vec<u8>) -> Result<(), Error> {
        if let Some(cipher) = &self.cipher {
            cipher.seal(3, offset, aad, payload)?;
        }
        Ok(())
    }

    /// Verify a record before exposing any payload bytes.
    pub fn unseal_record(
        &self,
        offset: u64,
        aad: &[u8],
        payload: &mut Vec<u8>,
    ) -> Result<(), Error> {
        if let Some(cipher) = &self.cipher {
            cipher.unseal(3, offset, aad, payload)?;
        }
        Ok(())
    }

    /// Preallocate raw zeros without consuming any cipher counters.
    pub fn allocate(&self, offset: u64, zeros: &[u8]) -> io::Result<()> {
        self.file.file().write_all_at(zeros, self.physical(offset)?)
    }

    /// Trim preallocation or a torn tail before sealing the segment.
    pub fn set_len(&self, len: u64) -> io::Result<()> {
        self.file.set_len(self.physical(len)?)
    }

    /// Sync WAL bytes.
    pub fn sync_data(&self) -> io::Result<()> {
        self.file.sync_data()
    }

    /// Sync bytes and file length before sealing a segment.
    pub fn sync_all(&self) -> io::Result<()> {
        self.file.sync_all()
    }

    fn physical(&self, offset: u64) -> io::Result<u64> {
        offset.checked_add(self.prefix()).ok_or_else(|| io::Error::other(Error::Offset))
    }
}

impl Read for LogFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let len = self.file.file().read_at(buf, self.physical(self.position)?)?;
        self.position += len as u64;
        Ok(len)
    }
}

impl Write for LogFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let bytes = buf;
        let next = self
            .position
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| io::Error::other(Error::Offset))?;
        self.file.file().write_all_at(bytes, self.physical(self.position)?)?;
        self.position = next;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

impl Seek for LogFile {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        self.position = match from {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::End(offset) => self.len()?.checked_add_signed(offset),
            SeekFrom::Current(offset) => self.position.checked_add_signed(offset),
        }
        .ok_or_else(|| io::Error::other(Error::Offset))?;
        Ok(self.position)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preallocated_sectors_stay_raw_zeros() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("0.wal");
        let key = ClusterKey::from_bytes(&[3; 32]).unwrap();
        let mut file = LogFile::create(&path, Some(&key)).unwrap();
        file.allocate(0, &[0; 4096]).unwrap();
        file.write_all(&[17; 1024]).unwrap();
        file.sync_all().unwrap();
        let mut raw = [0; 512];
        file.read_raw_at(&mut raw, 0).unwrap();
        assert_eq!(raw, [17; 512]);
        file.read_exact_at(&mut raw, 0).unwrap();
        assert_eq!(raw, [17; 512]);
        file.read_raw_at(&mut raw, 1024).unwrap();
        assert_eq!(raw, [0; 512]);
        assert_eq!(file.len().unwrap(), 4096);
        file.set_len(1024).unwrap();
        assert_eq!(file.len().unwrap(), 1024);
        assert!(LogFile::open(&path, None).is_err());
        assert!(LogFile::create(&path, Some(&key)).is_err());
    }
}

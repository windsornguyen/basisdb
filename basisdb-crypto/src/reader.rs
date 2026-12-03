//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::FileExt;
use std::path::Path;

use fs_err::File;

use crate::{ClusterKey, Error, FileCipher, HEADER_LEN, Layout, TRAILER};

/// A seekable file exposing plaintext offsets and bounded encrypted range reads.
#[derive(Debug)]
pub struct Reader {
    file: File,
    encrypted: Option<(FileCipher, Layout)>,
    len: u64,
    position: u64,
}

impl Reader {
    /// Open with a required cluster key, or open a plaintext file when no key is configured.
    pub fn open(path: &Path, key: Option<&ClusterKey>) -> io::Result<Self> {
        let file = File::open(path)?;
        let physical = file.metadata()?.len();
        let encrypted = if let Some(key) = key {
            if physical < HEADER_LEN as u64 + TRAILER {
                return Err(io::Error::other(Error::Corruption));
            }
            let mut header = [0; HEADER_LEN];
            file.file().read_exact_at(&mut header, 0)?;
            let cipher = FileCipher::open(key, &header).map_err(io::Error::other)?;
            let mut trailer = [0; 16];
            file.file().read_exact_at(&mut trailer, physical - TRAILER)?;
            let layout = Layout::open(&cipher, physical, &trailer).map_err(io::Error::other)?;
            Some((cipher, layout))
        } else {
            let mut magic = [0; 8];
            if physical >= 8 {
                file.file().read_exact_at(&mut magic, 0)?;
                if &magic == b"BDBCRYPT" {
                    return Err(io::Error::other(Error::MissingKey));
                }
            }
            None
        };
        let len = encrypted.as_ref().map_or(physical, |(_, layout)| layout.len);
        Ok(Self { file, encrypted, len, position: 0 })
    }

    /// Logical byte length.
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Whether the plaintext file is empty.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Read at a logical offset without changing the sequential position.
    pub fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        let len = self.len.saturating_sub(offset).min(buf.len() as u64);
        let len = usize::try_from(len).map_err(io::Error::other)?;
        if len == 0 {
            return Ok(0);
        }
        if let Some((cipher, layout)) = &self.encrypted {
            let range = offset..offset + len as u64;
            let physical = layout.range(&range).map_err(io::Error::other)?;
            let size = usize::try_from(physical.end - physical.start).map_err(io::Error::other)?;
            let mut raw = vec![0; size];
            self.file.file().read_exact_at(&mut raw, physical.start)?;
            let plain = layout.decode(cipher, range, &raw).map_err(io::Error::other)?;
            buf[..len].copy_from_slice(&plain);
        } else {
            self.file.file().read_exact_at(&mut buf[..len], offset)?;
        }
        Ok(len)
    }

    /// Read a complete extent, rejecting reads past the logical end.
    pub fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        if self.read_at(buf, offset)? != buf.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "encrypted file extent is truncated",
            ));
        }
        Ok(())
    }
}

impl Read for Reader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let len = self.read_at(buf, self.position)?;
        self.position += len as u64;
        Ok(len)
    }
}

impl Seek for Reader {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let position = match from {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::End(offset) => self.len.checked_add_signed(offset),
            SeekFrom::Current(offset) => self.position.checked_add_signed(offset),
        }
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "file seek overflow"))?;
        self.position = position;
        Ok(position)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Encoder;

    #[test]
    fn seeks_and_positioned_reads_use_plaintext_offsets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let key = ClusterKey::from_bytes(&[3; 32]).unwrap();
        let (cipher, header) = FileCipher::create(&key).unwrap();
        let plain = vec![31; 12_345];
        let mut encoder = Encoder::new(cipher);
        let mut raw = header.to_vec();
        raw.extend(encoder.push(&plain).unwrap());
        raw.extend(encoder.finish().unwrap());
        fs_err::write(&path, raw).unwrap();
        assert!(Reader::open(&path, None).is_err());
        let mut reader = Reader::open(&path, Some(&key)).unwrap();
        assert_eq!(reader.len(), plain.len() as u64);
        reader.seek(SeekFrom::End(-10)).unwrap();
        let mut tail = Vec::new();
        reader.read_to_end(&mut tail).unwrap();
        assert_eq!(tail, plain[plain.len() - 10..]);
        assert!(reader.seek(SeekFrom::Start(0)).is_ok());
        assert!(reader.seek(SeekFrom::Current(-1)).is_err());
        let mut bytes = [0; 4099];
        reader.read_exact_at(&mut bytes, 4095).unwrap();
        assert_eq!(bytes.as_slice(), &plain[4095..8194]);
        fs_err::write(&path, &plain).unwrap();
        assert!(Reader::open(&path, Some(&key)).is_err());
        assert_eq!(Reader::open(&path, None).unwrap().len(), plain.len() as u64);
    }
}

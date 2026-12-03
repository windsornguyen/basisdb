//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

use std::io::{self, Write};
use std::path::Path;

use fs_err::File;

use crate::{AuthenticatedCipher, ClusterKey, Encoder, Error};

/// An append-only file writer that encrypts before bytes reach the filesystem.
#[derive(Debug)]
pub struct Writer {
    file: File,
    encoder: Option<Encoder>,
    poisoned: bool,
}

impl Writer {
    /// Create a new file with fresh key material, or a plaintext file without a key.
    pub fn create(path: &Path, key: Option<&ClusterKey>) -> io::Result<Self> {
        let encryption =
            key.map(AuthenticatedCipher::create).transpose().map_err(io::Error::other)?;
        let mut file = File::create(path)?;
        let encoder = if let Some((cipher, header)) = encryption {
            file.write_all(&header)?;
            Some(Encoder::new(cipher))
        } else {
            None
        };
        Ok(Self { file, encoder, poisoned: false })
    }

    /// Seal the file before the caller syncs it and publishes its pathname.
    pub fn finish(mut self) -> io::Result<File> {
        self.check()?;
        if let Some(encoder) = self.encoder.take() {
            self.file.write_all(&encoder.finish().map_err(io::Error::other)?)?;
        }
        self.file.flush()?;
        Ok(self.file)
    }

    fn check(&self) -> io::Result<()> {
        if self.poisoned {
            return Err(io::Error::other(Error::Corruption));
        }
        Ok(())
    }

    fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.check()?;
        if let Some(encoder) = &mut self.encoder {
            let encrypted = encoder.push(bytes).map_err(io::Error::other)?;
            self.file.write_all(&encrypted)
        } else {
            self.file.write_all(bytes)
        }
    }
}

impl Write for Writer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if let Err(error) = self.append(bytes) {
            self.poisoned = true;
            return Err(error);
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.check()?;
        if let Err(error) = self.file.flush() {
            self.poisoned = true;
            return Err(error);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Reader;
    use std::io::Read;

    #[test]
    fn every_new_file_gets_fresh_ciphertext() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let key = ClusterKey::from_bytes(&[7; 32]).unwrap();
        let mut previous = Vec::new();
        for _ in 0..3 {
            let mut writer = Writer::create(&path, Some(&key)).unwrap();
            for _ in 0..100 {
                writer.write_all(&[17; 100]).unwrap();
            }
            writer.finish().unwrap().sync_all().unwrap();
            let raw = fs_err::read(&path).unwrap();
            assert_ne!(raw, previous);
            assert!(!raw.windows(32).any(|bytes| bytes == [17; 32]));
            let mut plain = Vec::new();
            Reader::open(&path, Some(&key)).unwrap().read_to_end(&mut plain).unwrap();
            assert_eq!(plain, vec![17; 10_000]);
            previous = raw;
        }
        let mut incomplete = Writer::create(&path, Some(&key)).unwrap();
        incomplete.write_all(&[17; 5000]).unwrap();
        drop(incomplete);
        assert!(Reader::open(&path, Some(&key)).is_err());
    }
}

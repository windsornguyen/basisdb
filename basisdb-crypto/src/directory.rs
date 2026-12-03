//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

use std::io;
use std::path::Path;

use fs_err::{File, OpenOptions};

use crate::{ClusterKey, Error, Reader, Writer};

const MARKER: &str = ".basisdb-encryption";
const LOCK: &str = ".basisdb-encryption.lock";
const TEMP: &str = ".basisdb-encryption.tmp";

/// Validate a directory's key before boot, or initialize encryption on an empty directory.
///
/// Existing plaintext directories require an explicit migration. The shared lock
/// serializes initialization when several replicas use the same run directory.
pub fn prepare_directory(dir: &Path, key: Option<&ClusterKey>) -> io::Result<()> {
    let marker = dir.join(MARKER);
    let Some(key) = key else {
        if marker.try_exists()? || dir.join(TEMP).try_exists()? {
            return Err(io::Error::other(Error::MissingKey));
        }
        return Ok(());
    };
    let absolute = std::path::absolute(dir)?;
    let mut missing = Vec::new();
    let mut current = absolute.as_path();
    while !current.try_exists()? {
        missing.push(current.to_path_buf());
        current = current.parent().ok_or_else(|| io::Error::other(Error::Corruption))?;
    }
    fs_err::create_dir_all(dir)?;
    for created in missing.iter().rev() {
        if let Some(parent) = created.parent() {
            File::open(parent)?.sync_all()?;
        }
        File::open(created)?.sync_all()?;
    }
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(LOCK))?;
    lock.file().lock()?;
    if marker.try_exists()? {
        if !Reader::open(&marker, Some(key))?.is_empty() {
            return Err(io::Error::other(Error::Corruption));
        }
        return Ok(());
    }
    for entry in fs_err::read_dir(dir)? {
        let name = entry?.file_name();
        if name != LOCK && name != TEMP {
            return Err(io::Error::other(Error::Plaintext));
        }
    }
    let temp = dir.join(TEMP);
    Writer::create(&temp, Some(key))?.finish()?.sync_all()?;
    fs_err::rename(temp, marker)?;
    File::open(dir)?.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directories_fail_closed_without_the_original_key() {
        let dir = tempfile::tempdir().unwrap();
        let key = ClusterKey::from_bytes(&[7; 32]).unwrap();
        prepare_directory(dir.path(), None).unwrap();
        prepare_directory(dir.path(), Some(&key)).unwrap();
        prepare_directory(dir.path(), Some(&key)).unwrap();
        assert!(prepare_directory(dir.path(), None).is_err());
        assert!(
            prepare_directory(dir.path(), Some(&ClusterKey::from_bytes(&[8; 32]).unwrap()))
                .is_err()
        );
        let plain = tempfile::tempdir().unwrap();
        fs_err::write(plain.path().join("data"), b"plaintext").unwrap();
        assert!(prepare_directory(plain.path(), Some(&key)).is_err());
        assert!(!plain.path().join(MARKER).exists());
        prepare_directory(plain.path(), None).unwrap();
    }

    #[test]
    fn interrupted_initialization_can_retry_with_fresh_material() {
        let dir = tempfile::tempdir().unwrap();
        fs_err::write(dir.path().join(TEMP), b"incomplete").unwrap();
        assert!(prepare_directory(dir.path(), None).is_err());
        let key = ClusterKey::from_bytes(&[7; 32]).unwrap();
        prepare_directory(dir.path(), Some(&key)).unwrap();
        assert!(!dir.path().join(TEMP).exists());
    }
}

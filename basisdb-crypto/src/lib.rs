#![forbid(unsafe_code)]
#![cfg_attr(test, allow(clippy::unwrap_used))]
//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Encryption at the durable storage boundary.

mod authenticated;
pub use authenticated::{AuthenticatedCipher, TAG_LEN};
mod directory;

pub use directory::prepare_directory;
mod framed;
mod log;

pub use log::LogFile;
mod reader;
mod writer;

pub use writer::Writer;

pub use reader::Reader;

pub use framed::{Encoder, FRAME, Layout, TRAILER};

/// A sector-sized header preserves WAL sector alignment.
pub const HEADER_LEN: usize = 512;

use std::path::Path;

use sha2::{Digest, Sha256};
use thiserror::Error;
use zeroize::Zeroizing;

/// Failures loading keys or interpreting encrypted storage.
#[derive(Debug, Error)]
pub enum Error {
    /// Enabling encryption on existing data requires an explicit migration.
    #[error("plaintext storage requires migration to a new encrypted directory")]
    Plaintext,
    /// Encrypted storage cannot be opened without a configured key.
    #[error("encrypted storage requires a configured cluster key")]
    MissingKey,
    /// The configured key source could not be read.
    #[error("encryption key source is unavailable")]
    KeySource(#[source] std::io::Error),
    /// Cluster keys contain exactly 256 bits.
    #[error("encryption key must contain exactly 32 bytes")]
    KeyLength,
    /// The operating system could not generate key material.
    #[error("encryption randomness is unavailable")]
    Random(#[source] getrandom::Error),
    /// The file header or its checksum is invalid.
    #[error("encrypted storage is corrupt")]
    Corruption,
    /// The supplied cluster key cannot open this file.
    #[error("encrypted storage requires a different cluster key")]
    WrongKey,
    /// A read or write exceeds the cipher's address space.
    #[error("encryption offset is exhausted")]
    Offset,
}

/// A cluster's key-encryption key, never persisted alongside database files.
#[derive(Clone)]
pub struct ClusterKey(Zeroizing<[u8; 32]>);

impl std::fmt::Debug for ClusterKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ClusterKey([redacted])")
    }
}

impl ClusterKey {
    /// Load a raw 32-byte key from the configured mounted secret.
    pub fn load(path: &Path) -> Result<Self, Error> {
        let bytes = Zeroizing::new(fs_err::read(path).map_err(Error::KeySource)?);
        Self::from_bytes(&bytes)
    }

    /// Copy externally supplied key material into zeroizing storage.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
        let key = bytes.try_into().map_err(|_| Error::KeyLength)?;
        Ok(Self(Zeroizing::new(key)))
    }

    /// Identify the required key without storing its secret material.
    pub fn id(&self) -> [u8; 32] {
        let mut hash = Sha256::new();
        hash.update(b"basisdb encryption key\0");
        hash.update(self.0.as_ref());
        hash.finalize().into()
    }
}

#[cfg(test)]
mod tests {
    use super::{ClusterKey, Error};

    #[test]
    fn keys_require_exactly_32_bytes() {
        for len in [0, 16, 31, 33, 64] {
            assert!(matches!(ClusterKey::from_bytes(&vec![7; len]), Err(Error::KeyLength)));
        }
        let key = ClusterKey::from_bytes(&[7; 32]).unwrap();
        assert_eq!(key.id(), key.clone().id());
        assert_ne!(key.id(), ClusterKey::from_bytes(&[8; 32]).unwrap().id());
        assert_eq!(format!("{key:?}"), "ClusterKey([redacted])");
    }

    #[test]
    fn mounted_key_errors_are_typed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key");
        assert!(matches!(ClusterKey::load(&path), Err(Error::KeySource(_))));
        fs_err::write(&path, [1; 31]).unwrap();
        assert!(matches!(ClusterKey::load(&path), Err(Error::KeyLength)));
        fs_err::write(&path, [1; 32]).unwrap();
        assert_eq!(
            ClusterKey::load(&path).unwrap().id(),
            ClusterKey::from_bytes(&[1; 32]).unwrap().id()
        );
    }
}

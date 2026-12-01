//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Typed errors of the engine.

use std::fmt::Display;

use basisdb_mvcc::{Conflict, VersionError};
use thiserror::Error;

use crate::Revision;

/// Why bytes the engine read do not decode. Every read checks its
/// checksums, so a mismatch is reported, never served or skipped.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum Corruption {
    #[error("A block's checksum is {found:#010x}, but its trailer records {expected:#010x}.")]
    Checksum { expected: u32, found: u32 },
    #[error("The file's SHA-256 does not match the one its manifest records.")]
    FileDigest,
    #[error("The bytes end before the {what} they must hold.")]
    Truncated { what: &'static str },
    #[error("The stored key kind {0:#04x} is reserved.")]
    Kind(u8),
    #[error("The stored key has no terminator before its 9-byte suffix.")]
    Terminator,
    #[error("The escaped key holds a 0x00 byte that is not followed by 0xFF.")]
    Escape,
    #[error("The run footer does not begin with the BASISRUN magic.")]
    Magic,
    #[error("The {what} tag {found:#04x} is unknown.")]
    Tag { what: &'static str, found: u8 },
    #[error("A document string is not valid UTF-8.")]
    Utf8,
    #[error("A document nests deeper than {0} levels.")]
    Depth(usize),
    #[error("A varint is longer than 10 bytes.")]
    Varint,
    #[error("A delta folding {folds} writes has no base below it.")]
    FoldedDeltaWithoutBase { folds: u64 },
    #[error("The manifest named {name} holds sequence {found}.")]
    ManifestName { name: String, found: u64 },
    #[error("The manifest has bytes after its checkpoint.")]
    ManifestTrailingBytes,
}

#[derive(Debug, Error)]
pub enum Error {
    #[error(transparent)]
    Conflict(#[from] Conflict),
    #[error(transparent)]
    Version(#[from] VersionError),
    #[error("The object {location} is corrupt. {reason}")]
    Corrupt { location: String, reason: Corruption },
    #[error("Object storage failed on {location}. {source}")]
    Store {
        location: String,
        #[source]
        source: object_store::Error,
    },
    #[error("Manifest {sequence} already exists, so another writer holds this replica's path.")]
    Fenced { sequence: u64 },
    #[error("A manifest commit did not confirm its outcome. Reopen the engine before writing.")]
    CommitUncertain,
    #[error("Manifest {sequence} committed, but older manifests could not be pruned.")]
    PruneFailed {
        sequence: u64,
        #[source]
        source: Box<Error>,
    },
    #[error(
        "A flush through revision {through} must lie between the last flush {flushed} and the \
         last applied revision {applied}."
    )]
    FlushOutOfRange { through: Revision, flushed: Revision, applied: Revision },
    #[error("This flush requires checkpoint state.")]
    CheckpointRequired,
    #[error("Checkpoint revision {through} does not match the applied revision {applied}.")]
    CheckpointOutOfDate { through: Revision, applied: Revision },
    #[error("The received checkpoint precedes the engine's applied revision or watermark.")]
    StaleCheckpoint,
    #[error("A flush through revision {through} is already pending.")]
    FlushPending { through: Revision },
    #[error("The written flush does not belong to this engine's pending flush.")]
    FlushSuperseded,
    #[error("The compaction window {start}..{end} is not a nonempty range of the {runs} runs.")]
    Window { start: usize, end: usize, runs: usize },
    #[error("The compaction's inputs are no longer adjacent runs of the current view.")]
    Superseded,
}

impl Error {
    pub(crate) fn store(location: &(impl Display + ?Sized), source: object_store::Error) -> Error {
        Error::Store { location: location.to_string(), source }
    }

    pub(crate) fn corrupt(location: &(impl Display + ?Sized), reason: Corruption) -> Error {
        Error::Corrupt { location: location.to_string(), reason }
    }
}

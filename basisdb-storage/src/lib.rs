#![forbid(unsafe_code)]
//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The sorted-run engine of `spec/14-storage.md`.
//!
//! An [`Engine`] keeps one range replica's versions in a memtable and in
//! immutable sorted-run files in object storage, named by one manifest. It
//! answers every read the in-memory [`basisdb_mvcc::Store`] answers, with the
//! same results and errors, through the [`Snapshots`] trait both implement.
//! The caller chooses every revision, every flush point and every
//! compaction, so the engine is a deterministic function of that sequence.

mod apply;
mod block;
mod cache;
mod checkpoint;
mod codec;
mod compact;
mod document;
pub mod encryption;
mod engine;
mod error;
mod events;
mod flush;
mod fold;
mod fragments;
pub mod key;
mod manifest;
mod memtable;
mod read;
mod run;
mod snapshots;
mod span;
mod writer;

use basisdb_core::SharedString;
use serde::{Deserialize, Serialize};

pub use checkpoint::RunCheckpoint;
pub use engine::{Engine, EngineOptions, EnginePin, Reader};
pub use error::{Corruption, Error};
pub use flush::{Compacted, Compaction, FrozenFlush, WrittenFlush};
pub use manifest::{FileRef, Manifest};
pub use snapshots::{Snapshot, Snapshots};
pub use span::Span;

/// A commit timestamp as one integer (`spec/02-timestamps.md`). The engine
/// treats it as an opaque ordered `u64`.
pub type Revision = basisdb_mvcc::Version;

/// Storage engine tuning parameters surfaced to higher layers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageOptions {
    /// Human-readable identifier for the backing store.
    pub name: SharedString,
    /// Path to the underlying data directory.
    pub data_dir: SharedString,
}

impl Default for StorageOptions {
    fn default() -> Self {
        Self {
            name: SharedString::literal("default"),
            data_dir: SharedString::literal("/var/lib/basisdb"),
        }
    }
}

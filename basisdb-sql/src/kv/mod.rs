//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The store SQL tables live in: snapshots to read, and transactions to
//! commit. A node serves it from its replicated store, and [`Memory`] serves
//! it in process from the same store type.

pub mod keys;
mod memory;

use basisdb_mvcc::{SharedPin, Txn};

pub use memory::Memory;

/// The store a SQL statement reads and writes.
pub trait Kv: Send + Sync + 'static {
    /// A snapshot that sees every write acknowledged before the call.
    fn snapshot(&self) -> impl Future<Output = Result<SharedPin, KvError>> + Send;

    /// Commits `txn` atomically. `Ok(false)` means a compare failed and
    /// nothing was written.
    fn commit(&self, txn: Txn) -> impl Future<Output = Result<bool, KvError>> + Send;
}

/// A store that cannot read or commit.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum KvError {
    /// Nothing was written, and another node or a later attempt may succeed.
    #[error("{0}")]
    Unavailable(String),
    /// The commit may or may not have applied.
    #[error("The outcome of the commit is unknown: {0}")]
    Ambiguous(String),
    /// The store refused the transaction as too large.
    #[error("{0}")]
    Limit(String),
    #[error("{0}")]
    Internal(String),
}

impl KvError {
    /// The Postgres error code a client sees.
    pub fn sqlstate(&self) -> &'static str {
        match self {
            Self::Unavailable(_) => "57P03",
            Self::Ambiguous(_) => "40003",
            Self::Limit(_) => "54000",
            Self::Internal(_) => "XX000",
        }
    }
}

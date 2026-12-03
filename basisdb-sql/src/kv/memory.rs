//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! An in-process store with no replication: the node's store type, with each
//! commit at the next version.

use std::collections::BTreeSet;
use std::future;
use std::sync::{Arc, Mutex};

use basisdb_columnar::segment::Segment;
use basisdb_mvcc::{Events, Store, Txn};

use super::{Kv, KvError};
use crate::serve::{Catalog, CatalogError};

#[derive(Debug, Default)]
pub struct Memory {
    store: Arc<Store>,
    /// The store takes one applier at a time.
    commit: Mutex<()>,
    /// Yield before each commit, so concurrent statements interleave between
    /// their snapshot and their commit.
    racing: bool,
}

impl Memory {
    pub fn new() -> Self {
        Self::default()
    }

    /// A store whose commits yield first, for tests of concurrent statements.
    pub fn racing() -> Self {
        Self { racing: true, ..Self::default() }
    }
}

impl Kv for Memory {
    fn snapshot(&self) -> impl Future<Output = Result<Box<dyn super::Snapshot>, KvError>> + Send {
        let pin = self.store.pin_shared(self.store.applied());
        future::ready(
            pin.map(|pin| Box::new(pin) as Box<dyn super::Snapshot>)
                .map_err(|e| KvError::Internal(e.to_string())),
        )
    }

    async fn commit(&self, txn: Txn) -> Result<bool, KvError> {
        if self.racing {
            tokio::task::yield_now().await;
        }
        let _applier = self.commit.lock().map_err(|e| KvError::Internal(e.to_string()))?;
        let version = self.store.applied() + 1;
        self.store
            .apply(version, txn, Events::Skip)
            .map(|outcome| outcome.succeeded)
            .map_err(|e| KvError::Internal(e.to_string()))
    }
}

/// An in-process store holds no ingested document tables.
impl Catalog for Memory {
    fn tables(&self) -> impl Future<Output = Result<BTreeSet<String>, CatalogError>> + Send {
        future::ready(Ok(BTreeSet::new()))
    }

    fn scan(&self, table: &str) -> impl Future<Output = Result<Vec<Segment>, CatalogError>> + Send {
        future::ready(Err(CatalogError::Internal(format!("{table} is not a document table"))))
    }
}

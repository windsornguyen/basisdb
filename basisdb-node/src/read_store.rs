//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Read handles that outlive the state guard.

use std::ops::{Bound, RangeInclusive};
use std::sync::Arc;

use basisdb_mvcc::{Event, Exported, KeyRange, KeyValue, Page, Pin, Store, Version};
use basisdb_storage::{EnginePin, Error, Reader, Snapshot, Span};
use connectrpc::ConnectError;

use crate::command::storage_error;

pub(crate) enum ReadStore {
    Memory(Arc<Store>),
    Runs(Reader),
}

pub(crate) enum ReadPin<'a> {
    Memory(Pin<'a>),
    Runs(EnginePin),
}

impl ReadStore {
    pub(crate) fn applied(&self) -> Version {
        match self {
            Self::Memory(store) => store.applied(),
            Self::Runs(store) => store.applied(),
        }
    }

    pub(crate) fn watermark(&self) -> Version {
        match self {
            Self::Memory(store) => store.watermark(),
            Self::Runs(store) => store.watermark(),
        }
    }

    pub(crate) fn bytes(&self) -> u64 {
        match self {
            Self::Memory(store) => store.bytes(),
            Self::Runs(store) => store.bytes(),
        }
    }

    pub(crate) fn pin(&self, at: Version) -> Result<ReadPin<'_>, Error> {
        Ok(match self {
            Self::Memory(store) => ReadPin::Memory(store.pin(at)?),
            Self::Runs(store) => ReadPin::Runs(store.pin(at)?),
        })
    }

    pub(crate) async fn events(
        &self,
        keys: &KeyRange,
        revisions: RangeInclusive<Version>,
    ) -> Result<Vec<Event>, Error> {
        match self {
            Self::Memory(store) => Ok(store.events(keys, revisions)?),
            Self::Runs(store) => store.events(&Span::of(keys), revisions).await,
        }
    }
}

impl Snapshot for ReadPin<'_> {
    fn version(&self) -> Version {
        match self {
            Self::Memory(pin) => pin.version(),
            Self::Runs(pin) => pin.version(),
        }
    }

    async fn get(&self, key: &[u8]) -> Result<Option<KeyValue>, Error> {
        match self {
            Self::Memory(pin) => Ok(pin.get(key)),
            Self::Runs(pin) => pin.get(key).await,
        }
    }

    async fn scan(&self, keys: &KeyRange, limit: usize) -> Result<Page, Error> {
        match self {
            Self::Memory(pin) => Ok(pin.scan(keys, limit)),
            Self::Runs(pin) => pin.scan(&Span::of(keys), limit).await,
        }
    }

    async fn count(&self, keys: &KeyRange) -> Result<usize, Error> {
        match self {
            Self::Memory(pin) => Ok(pin.count(keys)),
            Self::Runs(pin) => pin.count(&Span::of(keys)).await,
        }
    }
}

/// Keys per read of `scan_within`.
const PAGE_KEYS: usize = 128;

impl ReadPin<'_> {
    /// The key-values of `keys`, or `None` once they cost more than
    /// `budget`. It reads a page at a time, so a range past the budget is
    /// given up after one page and never held whole.
    pub(crate) async fn scan_within(
        &self,
        mut keys: KeyRange,
        budget: &mut usize,
    ) -> Result<Option<Vec<KeyValue>>, Error> {
        let mut kvs = Vec::new();
        loop {
            let page = self.scan(&keys, PAGE_KEYS).await?;
            for kv in &page.kvs {
                let Some(left) = budget.checked_sub(kv.result_bytes()) else {
                    return Ok(None);
                };
                *budget = left;
            }
            if let Some(last) = page.kvs.last() {
                keys.0 = Bound::Excluded(last.key.clone());
            }
            kvs.extend(page.kvs);
            if !page.more {
                return Ok(Some(kvs));
            }
        }
    }

    /// Visit the visible records in key order using the MVCC export shape.
    pub(crate) async fn visit(
        &self,
        mut visit: impl FnMut(Exported) -> Result<(), ConnectError> + Send,
    ) -> Result<(), ConnectError> {
        if let Self::Memory(pin) = self {
            return pin.export(pin.version()).try_for_each(visit);
        }
        let mut keys = (Bound::Unbounded, Bound::Unbounded);
        loop {
            let page = self.scan(&keys, PAGE_KEYS).await.map_err(storage_error)?;
            for KeyValue { key, mod_revision, record } in page.kvs {
                keys.0 = Bound::Excluded(key.clone());
                visit(Exported { key, version: mod_revision, record: Some(record) })?;
            }
            if !page.more {
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Result;
    use basisdb_mvcc::{Events, Op, Txn, Value};
    use basisdb_storage::{Engine, EngineOptions};
    use object_store::memory::InMemory;

    use super::*;
    use crate::command::KvState;

    #[tokio::test]
    async fn run_reads_match_memory_after_flush() -> Result<()> {
        let memory = KvState::new();
        let mut engine =
            Engine::open(Arc::new(InMemory::new()), "replica".into(), EngineOptions::default())
                .await?;
        let txn = Txn {
            success: vec![Op::Put { key: b"k".to_vec(), value: Value::Bytes(b"value".to_vec()) }],
            ..Txn::default()
        };
        memory.store.apply(1, txn.clone(), Events::Skip)?;
        engine.apply(1, txn, Events::Skip).await?;
        engine.flush(1).await?;
        let mut disk = KvState::new();
        disk.runs = Some(engine.reader().clone());

        let mem = memory.read_store();
        let runs = disk.read_store();
        let keys = (Bound::Unbounded, Bound::Unbounded);
        let a = mem.pin(1)?;
        let b = runs.pin(1)?;
        assert_eq!(a.get(b"k").await?, b.get(b"k").await?);
        assert_eq!(a.scan(&keys, 1).await?, b.scan(&keys, 1).await?);
        assert_eq!(a.count(&keys).await?, b.count(&keys).await?);
        assert_eq!(mem.events(&keys, 1..=1).await?, runs.events(&keys, 1..=1).await?);
        let (mut mem_export, mut run_export) = (Vec::new(), Vec::new());
        a.visit(|entry| {
            mem_export.push(entry);
            Ok(())
        })
        .await?;
        b.visit(|entry| {
            run_export.push(entry);
            Ok(())
        })
        .await?;
        assert_eq!(mem_export, run_export);
        assert_eq!(disk.store.bytes(), 0);
        Ok(())
    }
}

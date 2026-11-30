//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The multi-version store contract both the in-memory store and the
//! engine implement, so a node can run on either.

use std::future::ready;
use std::ops::RangeInclusive;

use basisdb_mvcc::{Event, Events, KeyRange, KeyValue, Page, Pin, Store, Txn, TxnOutcome, Version};

use crate::engine::{Engine, EnginePin};
use crate::error::Error;
use crate::span::Span;

/// Versioned reads and writes at caller-chosen revisions. One applier calls
/// `apply` and `compact`, and reads and pins may come from any task at once.
pub trait Snapshots: Send + Sync {
    type Pin<'a>: Snapshot
    where
        Self: 'a;

    fn applied(&self) -> Version;

    fn watermark(&self) -> Version;

    fn apply(
        &mut self,
        version: Version,
        txn: Txn,
        events: Events,
    ) -> impl Future<Output = Result<TxnOutcome, Error>> + Send;

    /// Raise the watermark to `below`.
    fn compact(&mut self, below: Version) -> Result<(), Error>;

    fn get(
        &self,
        key: &[u8],
        at: Version,
    ) -> impl Future<Output = Result<Option<KeyValue>, Error>> + Send;

    fn scan(
        &self,
        keys: &KeyRange,
        at: Version,
        limit: usize,
    ) -> impl Future<Output = Result<Page, Error>> + Send;

    fn events(
        &self,
        keys: &KeyRange,
        versions: RangeInclusive<Version>,
    ) -> impl Future<Output = Result<Vec<Event>, Error>> + Send;

    fn pin(&self, at: Version) -> Result<Self::Pin<'_>, Error>;
}

/// A read at one version that compaction cannot take versions from.
pub trait Snapshot: Send + Sync {
    fn version(&self) -> Version;

    fn get(&self, key: &[u8]) -> impl Future<Output = Result<Option<KeyValue>, Error>> + Send;

    fn scan(
        &self,
        keys: &KeyRange,
        limit: usize,
    ) -> impl Future<Output = Result<Page, Error>> + Send;

    fn count(&self, keys: &KeyRange) -> impl Future<Output = Result<usize, Error>> + Send;
}

impl Snapshots for Store {
    type Pin<'a> = Pin<'a>;

    fn applied(&self) -> Version {
        Store::applied(self)
    }

    fn watermark(&self) -> Version {
        Store::watermark(self)
    }

    fn apply(
        &mut self,
        version: Version,
        txn: Txn,
        events: Events,
    ) -> impl Future<Output = Result<TxnOutcome, Error>> + Send {
        ready(Store::apply(self, version, txn, events).map_err(Error::from))
    }

    fn compact(&mut self, below: Version) -> Result<(), Error> {
        Ok(Store::compact(self, below)?)
    }

    fn get(
        &self,
        key: &[u8],
        at: Version,
    ) -> impl Future<Output = Result<Option<KeyValue>, Error>> + Send {
        ready(Store::get(self, key, at).map_err(Error::from))
    }

    fn scan(
        &self,
        keys: &KeyRange,
        at: Version,
        limit: usize,
    ) -> impl Future<Output = Result<Page, Error>> + Send {
        ready(Store::scan(self, keys, at, limit).map_err(Error::from))
    }

    fn events(
        &self,
        keys: &KeyRange,
        versions: RangeInclusive<Version>,
    ) -> impl Future<Output = Result<Vec<Event>, Error>> + Send {
        ready(Store::events(self, keys, versions).map_err(Error::from))
    }

    fn pin(&self, at: Version) -> Result<Pin<'_>, Error> {
        Ok(Store::pin(self, at)?)
    }
}

impl Snapshot for Pin<'_> {
    fn version(&self) -> Version {
        Pin::version(self)
    }

    fn get(&self, key: &[u8]) -> impl Future<Output = Result<Option<KeyValue>, Error>> + Send {
        ready(Ok(Pin::get(self, key)))
    }

    fn scan(
        &self,
        keys: &KeyRange,
        limit: usize,
    ) -> impl Future<Output = Result<Page, Error>> + Send {
        ready(Ok(Pin::scan(self, keys, limit)))
    }

    fn count(&self, keys: &KeyRange) -> impl Future<Output = Result<usize, Error>> + Send {
        ready(Ok(Pin::count(self, keys)))
    }
}

impl Snapshots for Engine {
    type Pin<'a> = EnginePin;

    fn applied(&self) -> Version {
        self.reader().applied()
    }

    fn watermark(&self) -> Version {
        self.reader().watermark()
    }

    async fn apply(
        &mut self,
        version: Version,
        txn: Txn,
        events: Events,
    ) -> Result<TxnOutcome, Error> {
        Engine::apply(self, version, txn, events).await
    }

    fn compact(&mut self, below: Version) -> Result<(), Error> {
        Engine::compact(self, below)
    }

    async fn get(&self, key: &[u8], at: Version) -> Result<Option<KeyValue>, Error> {
        self.reader().get(key, at).await
    }

    async fn scan(&self, keys: &KeyRange, at: Version, limit: usize) -> Result<Page, Error> {
        self.reader().scan(&Span::of(keys), at, limit).await
    }

    async fn events(
        &self,
        keys: &KeyRange,
        versions: RangeInclusive<Version>,
    ) -> Result<Vec<Event>, Error> {
        self.reader().events(&Span::of(keys), versions).await
    }

    fn pin(&self, at: Version) -> Result<EnginePin, Error> {
        self.reader().pin(at)
    }
}

impl Snapshot for EnginePin {
    fn version(&self) -> Version {
        EnginePin::version(self)
    }

    async fn get(&self, key: &[u8]) -> Result<Option<KeyValue>, Error> {
        EnginePin::get(self, key).await
    }

    async fn scan(&self, keys: &KeyRange, limit: usize) -> Result<Page, Error> {
        EnginePin::scan(self, &Span::of(keys), limit).await
    }

    async fn count(&self, keys: &KeyRange) -> Result<usize, Error> {
        EnginePin::count(self, &Span::of(keys)).await
    }
}

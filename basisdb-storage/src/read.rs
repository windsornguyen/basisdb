//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Reads: the memtable and the runs merged newest first.
//!
//! Every run covers a revision span below the memtable's and below every
//! newer run's, so a point read stops at the first base it meets, and a
//! range tombstone in one source hides only versions in it and older ones.

use std::ops::Bound;
use std::sync::Arc;

use basisdb_mvcc::{KeyValue, Page};

use crate::Revision;
use crate::block::Block;
use crate::codec::Stored;
use crate::error::{Corruption, Error};
use crate::fold::{Version, fold};
use crate::key;
use crate::memtable::Memtable;
use crate::run::{Run, Sequential};
use crate::span::Span;

pub(crate) const MEMTABLE: &str = "memtable";

/// The sources a read consults, fixed for the read's duration. Holding a
/// view keeps its files readable after a swap retires them.
#[derive(Debug, Clone)]
pub(crate) struct View {
    /// Newest first. The first is the one applies write.
    pub(crate) memtables: Vec<Arc<Memtable>>,
    /// Newest first.
    pub(crate) runs: Vec<Arc<Run>>,
}

pub(crate) fn decode_version(
    location: &str,
    stored: &[u8],
    value: &[u8],
) -> Result<Version, Error> {
    let decode = || -> Result<Version, Corruption> {
        let decoded = key::decode(stored)?;
        Ok(Version { revision: decoded.revision, stored: Stored::decode(decoded.kind, value)? })
    };
    decode().map_err(|reason| Error::corrupt(location, reason))
}

impl View {
    /// The memtable applies write.
    pub(crate) fn active(&self) -> &Arc<Memtable> {
        &self.memtables[0]
    }

    /// The newest range tombstone at or below `at` covering `key`, 0 for none.
    pub(crate) async fn cover(&self, user_key: &[u8], at: Revision) -> Result<Revision, Error> {
        let mut hidden = self.cover_memtables(user_key, at);
        for run in &self.runs {
            hidden = hidden.max(run.cover(user_key, at).await?);
        }
        Ok(hidden)
    }

    fn cover_memtables(&self, user_key: &[u8], at: Revision) -> Revision {
        self.memtables.iter().map(|memtable| memtable.cover(user_key, at)).max().unwrap_or(0)
    }

    pub(crate) async fn get(
        &self,
        user_key: &[u8],
        at: Revision,
    ) -> Result<Option<KeyValue>, Error> {
        let chain = self.collect_chain(user_key, at).await?;
        fold(user_key, &chain).map_err(|reason| Error::corrupt(MEMTABLE, reason))
    }

    /// The key's visible versions at or below `at`, newest first, down to a base.
    async fn collect_chain(&self, user_key: &[u8], at: Revision) -> Result<Vec<Version>, Error> {
        let mut chain = Vec::new();
        let mut hidden = self.cover_memtables(user_key, at);
        for memtable in &self.memtables {
            for (stored, value) in memtable.read_versions(user_key, at) {
                if take(&mut chain, decode_version(MEMTABLE, &stored, &value)?, hidden) {
                    return Ok(chain);
                }
            }
        }
        for run in &self.runs {
            let (oldest, newest) = run.file.timestamps;
            if oldest > at {
                continue;
            }
            hidden = hidden.max(run.cover(user_key, at).await?);
            if hidden > newest {
                break;
            }
            let location = run.file.location.as_str();
            for (stored, value) in run.read_versions(user_key, at).await? {
                if take(&mut chain, decode_version(location, &stored, &value)?, hidden) {
                    return Ok(chain);
                }
            }
        }
        Ok(chain)
    }

    /// The live keys of `span` at `at`, at most `limit` of them.
    pub(crate) async fn scan(
        &self,
        span: &Span,
        at: Revision,
        limit: usize,
    ) -> Result<Page, Error> {
        let mut unbounded = usize::MAX;
        self.scan_within(span, at, limit, &mut unbounded).await
    }

    /// `scan`, cut at the first key-value that `budget` cannot pay for. The
    /// page's bytes leave the budget.
    pub(crate) async fn scan_within(
        &self,
        span: &Span,
        at: Revision,
        limit: usize,
        budget: &mut usize,
    ) -> Result<Page, Error> {
        let mut merged = Merged::new(self, span, at);
        let mut kvs = Vec::new();
        while let Some(kv) = self.next_visible(&mut merged, at).await? {
            let bytes = kv.result_bytes();
            if kvs.len() == limit || bytes > *budget {
                return Ok(Page { kvs, more: true });
            }
            *budget -= bytes;
            kvs.push(kv);
        }
        Ok(Page { kvs, more: false })
    }

    pub(crate) async fn count(&self, span: &Span, at: Revision) -> Result<usize, Error> {
        let mut merged = Merged::new(self, span, at);
        let mut count = 0;
        while self.next_visible(&mut merged, at).await?.is_some() {
            count += 1;
        }
        Ok(count)
    }

    pub(crate) async fn next_visible(
        &self,
        merged: &mut Merged,
        at: Revision,
    ) -> Result<Option<KeyValue>, Error> {
        while let Some((user_key, versions)) = merged.next_key().await? {
            let hidden = self.cover(&user_key, at).await?;
            let mut chain = Vec::new();
            for found in versions {
                if take(&mut chain, found, hidden) {
                    break;
                }
            }
            let visible =
                fold(&user_key, &chain).map_err(|reason| Error::corrupt(MEMTABLE, reason))?;
            if visible.is_some() {
                return Ok(visible);
            }
        }
        Ok(None)
    }
}

/// Add `found` to the chain unless a range tombstone hides it. True once
/// the chain is complete.
fn take(chain: &mut Vec<Version>, found: Version, hidden: Revision) -> bool {
    if found.revision < hidden {
        return true;
    }
    let base = found.stored.is_base();
    chain.push(found);
    base
}

/// One source's position in a merged scan.
enum Cursor {
    Memtable {
        memtable: Arc<Memtable>,
        head: Option<(Vec<u8>, Vec<u8>)>,
    },
    Run {
        run: Arc<Run>,
        block: usize,
        entry: usize,
        head: Option<(Vec<u8>, Vec<u8>)>,
    },
    /// A whole run read once in order, as a compaction reads its inputs.
    Sequential {
        scan: Sequential,
        location: String,
        block: Option<Block>,
        entry: usize,
    },
}

impl Cursor {
    fn head(&self) -> Option<&(Vec<u8>, Vec<u8>)> {
        match self {
            Cursor::Memtable { head, .. } | Cursor::Run { head, .. } => head.as_ref(),
            Cursor::Sequential { block, entry, .. } => block.as_ref()?.entries.get(*entry),
        }
    }

    fn location(&self) -> String {
        match self {
            Cursor::Memtable { .. } => MEMTABLE.to_owned(),
            Cursor::Run { run, .. } => run.file.location.clone(),
            Cursor::Sequential { location, .. } => location.clone(),
        }
    }

    async fn advance(&mut self, end: Option<&Vec<u8>>) -> Result<(), Error> {
        match self {
            Cursor::Memtable { memtable, head } => {
                let from = head.take().map(|(stored, _)| stored);
                *head = match &from {
                    Some(stored) => memtable.next(Bound::Excluded(stored), end),
                    None => None,
                };
            }
            Cursor::Run { run, block, entry, head } => {
                *entry += 1;
                *head = step_run(run, block, entry, end).await?;
            }
            Cursor::Sequential { scan, block, entry, .. } => {
                *entry += 1;
                while block.as_ref().is_some_and(|current| *entry >= current.entries.len()) {
                    *block = scan.next().await?;
                    *entry = 0;
                }
            }
        }
        Ok(())
    }
}

async fn step_run(
    run: &Run,
    block: &mut usize,
    entry: &mut usize,
    end: Option<&Vec<u8>>,
) -> Result<Option<(Vec<u8>, Vec<u8>)>, Error> {
    while *block < run.count_blocks().await? {
        let decoded = run.read_block(*block).await?;
        if let Some(found) = decoded.entries.get(*entry) {
            if end.is_some_and(|end| found.0 >= *end) {
                return Ok(None);
            }
            return Ok(Some(found.clone()));
        }
        *block += 1;
        *entry = 0;
    }
    Ok(None)
}

/// Versions of a span from every source, in stored-key order.
pub(crate) struct Merged {
    cursors: Vec<Cursor>,
    start: Vec<u8>,
    end: Option<Vec<u8>>,
    at: Revision,
    started: bool,
}

impl Merged {
    pub(crate) fn new(view: &View, span: &Span, at: Revision) -> Merged {
        let (start, end) = span.to_stored();
        let mut cursors: Vec<Cursor> = view
            .memtables
            .iter()
            .map(|memtable| Cursor::Memtable { memtable: memtable.clone(), head: None })
            .collect();
        for run in &view.runs {
            if run.file.timestamps.0 <= at && run.file.keys.overlaps(span) {
                cursors.push(Cursor::Run { run: run.clone(), block: 0, entry: 0, head: None });
            }
        }
        Merged { cursors, start, end, at, started: false }
    }

    /// Every version of every key in `runs`, each read once in order.
    pub(crate) fn sequential(runs: &[Arc<Run>]) -> Merged {
        let cursors = runs
            .iter()
            .map(|run| Cursor::Sequential {
                scan: run.sequential(),
                location: run.file.location.clone(),
                block: None,
                entry: 0,
            })
            .collect();
        Merged { cursors, start: Vec::new(), end: None, at: Revision::MAX, started: false }
    }

    async fn start(&mut self) -> Result<(), Error> {
        for cursor in &mut self.cursors {
            match cursor {
                Cursor::Memtable { memtable, head } => {
                    *head = memtable.next(Bound::Included(&self.start), self.end.as_ref());
                }
                Cursor::Run { run, block, entry, head } => {
                    *block = run.find_block(&self.start).await?;
                    if *block < run.count_blocks().await? {
                        *entry = run.read_block(*block).await?.seek(&self.start);
                    }
                    *head = step_run(run, block, entry, self.end.as_ref()).await?;
                }
                Cursor::Sequential { scan, block, entry, .. } => {
                    *block = scan.next().await?;
                    while block.as_ref().is_some_and(|current| current.entries.is_empty()) {
                        *block = scan.next().await?;
                    }
                    *entry = 0;
                }
            }
        }
        self.started = true;
        Ok(())
    }

    /// The next stored version in key order, with where it came from.
    pub(crate) async fn next(&mut self) -> Result<Option<(Vec<u8>, Vec<u8>, String)>, Error> {
        if !self.started {
            self.start().await?;
        }
        let least = self
            .cursors
            .iter()
            .enumerate()
            .filter_map(|(index, cursor)| Some((index, cursor.head()?)))
            .min_by(|a, b| a.1.0.cmp(&b.1.0))
            .map(|(index, _)| index);
        let Some(index) = least else { return Ok(None) };
        let cursor = &mut self.cursors[index];
        let Some((stored, value)) = cursor.head().cloned() else { return Ok(None) };
        let location = cursor.location();
        cursor.advance(self.end.as_ref()).await?;
        Ok(Some((stored, value, location)))
    }

    /// The next user key with its versions at or below the read, newest first.
    pub(crate) async fn next_key(&mut self) -> Result<Option<(Vec<u8>, Vec<Version>)>, Error> {
        let mut prefix: Option<Vec<u8>> = None;
        let mut versions = Vec::new();
        loop {
            let pending = self.peek_prefix().await?;
            match (&prefix, pending) {
                (Some(current), Some(next)) if *current != next => break,
                (_, None) => break,
                _ => {}
            }
            let Some((stored, value, location)) = self.next().await? else { break };
            let found = decode_version(&location, &stored, &value)?;
            prefix.get_or_insert(
                key::decode(&stored).map_err(|r| Error::corrupt(&location, r))?.prefix.to_vec(),
            );
            if found.revision <= self.at {
                versions.push(found);
            }
        }
        let Some(prefix) = prefix else { return Ok(None) };
        let user_key = key::unescape(&prefix).map_err(|reason| Error::corrupt(MEMTABLE, reason))?;
        Ok(Some((user_key, versions)))
    }

    async fn peek_prefix(&mut self) -> Result<Option<Vec<u8>>, Error> {
        if !self.started {
            self.start().await?;
        }
        let least = self.cursors.iter().filter_map(Cursor::head).map(|(stored, _)| stored).min();
        let Some(stored) = least else { return Ok(None) };
        let prefix = key::decode(stored).map_err(|reason| Error::corrupt(MEMTABLE, reason))?.prefix;
        Ok(Some(prefix.to_vec()))
    }
}

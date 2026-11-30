//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Reading one sorted-run file. Opening it fetches its range tombstones,
//! filter and block index, and a read fetches the data blocks it needs.

use std::collections::VecDeque;
use std::sync::Arc;

use fastbloom::BloomFilter;
use object_store::path::Path;
use object_store::{ObjectStore, ObjectStoreExt};
use sha2::{Digest, Sha256};

use crate::Revision;
use crate::block::{Block, unseal};
use crate::cache::BlockCache;
use crate::codec::Reader;
use crate::error::{Corruption, Error};
use crate::fragments::Fragments;
use crate::key;
use crate::manifest::FileRef;
use crate::writer::{FOOTER, FORMAT, IndexEntry, MAGIC, Parts, filter_hash};

/// Bytes one sequential read fetches at once, which a compaction uses.
const SCAN_CHUNK: u64 = 8 * 1024 * 1024;

#[derive(Debug)]
pub(crate) struct Run {
    /// Unique among the runs this engine opened, the cache key's first half.
    pub(crate) id: u64,
    pub(crate) file: FileRef,
    path: Path,
    store: Arc<dyn ObjectStore>,
    cache: Arc<BlockCache>,
    index: Vec<IndexEntry>,
    filter: BloomFilter,
    pub(crate) fragments: Fragments,
}

impl Run {
    pub(crate) fn new(
        id: u64,
        file: FileRef,
        root: &Path,
        store: Arc<dyn ObjectStore>,
        cache: Arc<BlockCache>,
        parts: Parts,
    ) -> Run {
        let path = root.clone().join(file.location.as_str());
        let Parts { index, filter, fragments } = parts;
        Run { id, file, path, store, cache, index, filter, fragments }
    }

    pub(crate) async fn open(
        id: u64,
        file: FileRef,
        root: &Path,
        store: Arc<dyn ObjectStore>,
        cache: Arc<BlockCache>,
    ) -> Result<Run, Error> {
        let path = root.clone().join(file.location.as_str());
        let footer_at = file
            .bytes
            .checked_sub(FOOTER as u64)
            .ok_or_else(|| Error::corrupt(&path, Corruption::Truncated { what: "run footer" }))?;
        let footer = fetch(&*store, &path, footer_at..file.bytes).await?;
        let layout = Layout::decode(&footer).map_err(|reason| Error::corrupt(&path, reason))?;
        let meta = fetch(&*store, &path, layout.meta_offset..footer_at).await?;
        let parts = layout.parts(&meta).map_err(|reason| Error::corrupt(&path, reason))?;
        Ok(Run::new(id, file, root, store, cache, parts))
    }

    pub(crate) fn location(&self) -> &Path {
        &self.path
    }

    pub(crate) fn blocks(&self) -> usize {
        self.index.len()
    }

    /// False only when the file holds no version and no range tombstone of `user_key`.
    pub(crate) fn may_hold(&self, user_key: &[u8]) -> bool {
        self.file.keys.contains(user_key)
            && (self.filter.contains_hash(filter_hash(&key::prefix(user_key)))
                || self.fragments.find(user_key).is_some())
    }

    /// The first block that can hold `stored`.
    pub(crate) fn block_at(&self, stored: &[u8]) -> usize {
        self.index.partition_point(|entry| entry.last.as_slice() < stored)
    }

    pub(crate) async fn block(&self, index: usize) -> Result<Arc<Block>, Error> {
        let id = (self.id, u32::try_from(index).unwrap_or(u32::MAX));
        if let Some(block) = self.cache.get(id) {
            return Ok(block);
        }
        let entry = &self.index[index];
        let raw = fetch(&*self.store, &self.path, entry.offset..entry.offset + entry.len).await?;
        let block =
            Arc::new(Block::decode(&raw).map_err(|reason| Error::corrupt(&self.path, reason))?);
        self.cache.insert(id, block.clone());
        Ok(block)
    }

    /// The stored versions of `user_key` at or below `at`, newest first.
    pub(crate) async fn versions(
        &self,
        user_key: &[u8],
        at: Revision,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, Error> {
        let prefix = key::prefix(user_key);
        if !self.file.keys.contains(user_key) || !self.filter.contains_hash(filter_hash(&prefix)) {
            return Ok(Vec::new());
        }
        let seek = key::seek(user_key, at);
        let mut out = Vec::new();
        for index in self.block_at(&seek)..self.index.len() {
            let block = self.block(index).await?;
            let start = block.seek(&seek);
            let found =
                block.entries[start..].iter().take_while(|(stored, _)| stored.starts_with(&prefix));
            let before = out.len();
            out.extend(found.cloned());
            if start + (out.len() - before) < block.entries.len() {
                break;
            }
        }
        Ok(out)
    }

    /// Every block in order, read in large chunks past the cache.
    pub(crate) fn sequential(self: &Arc<Self>) -> Sequential {
        Sequential { run: self.clone(), next: 0, pending: VecDeque::new(), digest: Sha256::new() }
    }

    /// Consecutive blocks from `first` that fit one chunk, at least one.
    fn chunk(&self, first: usize) -> std::ops::Range<usize> {
        let start = self.index[first].offset;
        let mut end = first + 1;
        while end < self.index.len() {
            let entry = &self.index[end];
            if entry.offset + entry.len - start > SCAN_CHUNK {
                break;
            }
            end += 1;
        }
        first..end
    }
}

/// A sequential read of one run that checks the whole file against the
/// SHA-256 its manifest records once it reaches the end.
pub(crate) struct Sequential {
    run: Arc<Run>,
    next: usize,
    pending: VecDeque<Block>,
    digest: Sha256,
}

impl Sequential {
    pub(crate) async fn next(&mut self) -> Result<Option<Block>, Error> {
        if let Some(block) = self.pending.pop_front() {
            return Ok(Some(block));
        }
        let run = self.run.clone();
        if self.next == run.index.len() {
            self.verify().await?;
            return Ok(None);
        }
        let blocks = run.chunk(self.next);
        let start = run.index[blocks.start].offset;
        let last = &run.index[blocks.end - 1];
        let chunk = fetch(&*run.store, &run.path, start..last.offset + last.len).await?;
        self.digest.update(&chunk);
        for entry in &run.index[blocks.clone()] {
            let at = usize::try_from(entry.offset - start).unwrap_or(usize::MAX);
            let len = usize::try_from(entry.len).unwrap_or(usize::MAX);
            let raw = chunk.get(at..at.saturating_add(len)).ok_or_else(|| {
                Error::corrupt(&run.path, Corruption::Truncated { what: "data block" })
            })?;
            let block = Block::decode(raw).map_err(|reason| Error::corrupt(&run.path, reason))?;
            self.pending.push_back(block);
        }
        self.next = blocks.end;
        Ok(self.pending.pop_front())
    }

    async fn verify(&mut self) -> Result<(), Error> {
        let run = &self.run;
        let data_end = run.index.last().map_or(0, |entry| entry.offset + entry.len);
        self.digest.update(fetch(&*run.store, &run.path, data_end..run.file.bytes).await?);
        let digest = std::mem::take(&mut self.digest);
        if digest.finalize().as_slice() != run.file.sha256 {
            return Err(Error::corrupt(&run.path, Corruption::FileDigest));
        }
        Ok(())
    }
}

async fn fetch(
    store: &dyn ObjectStore,
    path: &Path,
    range: std::ops::Range<u64>,
) -> Result<Vec<u8>, Error> {
    let bytes = store.get_range(path, range).await.map_err(|error| Error::store(path, error))?;
    Ok(bytes.to_vec())
}

/// Where the footer says the metadata sections lie.
struct Layout {
    meta_offset: u64,
    lengths: [usize; 3],
    hashes: u32,
}

impl Layout {
    fn decode(footer: &[u8]) -> Result<Layout, Corruption> {
        let mut reader = Reader::new(unseal(footer)?);
        if reader.take(8, "run magic")? != MAGIC {
            return Err(Corruption::Format { what: "run magic", found: footer[0] });
        }
        let format = reader.take(4, "run format")?;
        if format != FORMAT.to_be_bytes() {
            return Err(Corruption::Format { what: "run", found: format[3] });
        }
        let meta_offset = reader.u64("metadata offset")?;
        let mut lengths = [0; 3];
        for len in &mut lengths {
            *len =
                usize::try_from(reader.u64("section length")?).map_err(|_| Corruption::Varint)?;
        }
        let mut hashes = [0; 4];
        hashes.copy_from_slice(reader.take(4, "filter hashes")?);
        Ok(Layout { meta_offset, lengths, hashes: u32::from_be_bytes(hashes) })
    }

    fn parts(&self, meta: &[u8]) -> Result<Parts, Corruption> {
        let mut reader = Reader::new(meta);
        let [tombstones, filter, index] = self.lengths;
        let fragments =
            Fragments::decode(&mut Reader::new(unseal(reader.take(tombstones, "tombstones")?)?))?;
        let words = unseal(reader.take(filter, "filter")?)?;
        let (words, rest) = words.as_chunks::<8>();
        let bits: Vec<u64> = words.iter().map(|word| u64::from_be_bytes(*word)).collect();
        if bits.is_empty() || !rest.is_empty() {
            return Err(Corruption::Truncated { what: "filter" });
        }
        let filter = BloomFilter::from_vec(bits).hashes(self.hashes);
        let mut index_reader = Reader::new(unseal(reader.take(index, "index")?)?);
        let count = index_reader.length()?;
        let mut entries = Vec::with_capacity(count.min(1 << 20));
        for _ in 0..count {
            let last = index_reader.bytes("index key")?.to_vec();
            entries.push(IndexEntry {
                last,
                offset: index_reader.varint()?,
                len: index_reader.varint()?,
            });
        }
        Ok(Parts { index: entries, filter, fragments })
    }
}

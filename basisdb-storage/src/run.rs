//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Reading one sorted-run file. A run opens with no I/O. Its first read
//! fetches its footer, range tombstones, filter and block index, and a read
//! fetches the data blocks it needs.

use std::collections::VecDeque;
use std::sync::Arc;

use object_store::path::Path;
use object_store::{ObjectStore, ObjectStoreExt};
use sha2::{Digest, Sha256};
use tokio::sync::OnceCell;

use crate::Revision;
use crate::block::{Block, unseal};
use crate::cache::BlockCache;
use crate::codec::Reader;
use crate::engine::join_path;
use crate::error::{Corruption, Error};
use crate::fragments::Fragments;
use crate::key;
use crate::manifest::FileRef;
use crate::writer::{FOOTER, IndexEntry, MAGIC, Parts, hash_prefix};

/// Bytes one sequential read fetches at once, which a compaction uses.
const SCAN_CHUNK: u64 = 1024 * 1024;

#[derive(Debug)]
pub(crate) struct Run {
    /// Unique among the runs this engine opened, the cache key's first half.
    pub(crate) id: u64,
    pub(crate) file: FileRef,
    path: Path,
    store: Arc<dyn ObjectStore>,
    cache: Arc<BlockCache>,
    parts: OnceCell<Parts>,
}

impl Run {
    /// A run whose metadata loads on first use.
    pub(crate) fn lazy(
        id: u64,
        file: FileRef,
        root: &Path,
        store: Arc<dyn ObjectStore>,
        cache: Arc<BlockCache>,
    ) -> Run {
        let path = join_path(root, &file.location);
        Run { id, file, path, store, cache, parts: OnceCell::new() }
    }

    /// A run whose metadata the writer already holds.
    pub(crate) fn loaded(
        id: u64,
        file: FileRef,
        root: &Path,
        store: Arc<dyn ObjectStore>,
        cache: Arc<BlockCache>,
        parts: Parts,
    ) -> Run {
        let path = join_path(root, &file.location);
        Run { id, file, path, store, cache, parts: OnceCell::new_with(Some(parts)) }
    }

    /// The run's footer, tombstones, filter and index, fetched once.
    pub(crate) async fn load(&self) -> Result<&Parts, Error> {
        self.parts.get_or_try_init(|| self.fetch_parts()).await
    }

    async fn fetch_parts(&self) -> Result<Parts, Error> {
        let path = &self.path;
        let footer_at =
            self.file.bytes.checked_sub(FOOTER as u64).ok_or_else(|| {
                Error::corrupt(path, Corruption::Truncated { what: "run footer" })
            })?;
        let footer = fetch(&*self.store, path, footer_at..self.file.bytes).await?;
        let layout = Layout::decode(&footer).map_err(|reason| Error::corrupt(path, reason))?;
        let meta = fetch(&*self.store, path, layout.meta_offset..footer_at).await?;
        layout.decode_parts(&meta).map_err(|reason| Error::corrupt(path, reason))
    }

    pub(crate) fn location(&self) -> &Path {
        &self.path
    }

    pub(crate) async fn fragments(&self) -> Result<&Fragments, Error> {
        Ok(&self.load().await?.fragments)
    }

    /// The newest range tombstone at or below `at` covering `user_key`, 0 for none.
    pub(crate) async fn cover(&self, user_key: &[u8], at: Revision) -> Result<Revision, Error> {
        if !self.file.keys.contains(user_key) || self.file.timestamps.0 > at {
            return Ok(0);
        }
        Ok(self.fragments().await?.cover(user_key, at))
    }

    /// False only when the file holds no version and no range tombstone of `user_key`.
    pub(crate) async fn may_hold(&self, user_key: &[u8]) -> Result<bool, Error> {
        if !self.file.keys.contains(user_key) {
            return Ok(false);
        }
        let parts = self.load().await?;
        Ok(parts.filter.contains_hash(hash_prefix(&key::escape(user_key)))
            || parts.fragments.find(user_key).is_some())
    }

    pub(crate) async fn count_blocks(&self) -> Result<usize, Error> {
        Ok(self.load().await?.index.len())
    }

    /// The first block that can hold `stored`.
    pub(crate) async fn find_block(&self, stored: &[u8]) -> Result<usize, Error> {
        let index = &self.load().await?.index;
        Ok(index.partition_point(|entry| entry.last.as_slice() < stored))
    }

    pub(crate) async fn read_block(&self, index: usize) -> Result<Arc<Block>, Error> {
        let id = (self.id, u32::try_from(index).unwrap_or(u32::MAX));
        if let Some(block) = self.cache.get(id) {
            return Ok(block);
        }
        let entry = &self.load().await?.index[index];
        let raw = fetch(&*self.store, &self.path, entry.offset..entry.offset + entry.len).await?;
        let block =
            Arc::new(Block::decode(&raw).map_err(|reason| Error::corrupt(&self.path, reason))?);
        self.cache.insert(id, block.clone());
        Ok(block)
    }

    /// The stored versions of `user_key` at or below `at`, newest first.
    pub(crate) async fn read_versions(
        &self,
        user_key: &[u8],
        at: Revision,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, Error> {
        if !self.file.keys.contains(user_key) {
            return Ok(Vec::new());
        }
        let prefix = key::escape(user_key);
        let parts = self.load().await?;
        if !parts.filter.contains_hash(hash_prefix(&prefix)) {
            return Ok(Vec::new());
        }
        let seek = key::seek(user_key, at);
        let mut out = Vec::new();
        for index in self.find_block(&seek).await?..parts.index.len() {
            let block = self.read_block(index).await?;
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
}

/// Consecutive blocks from `first` that fit one chunk, at least one.
fn plan_chunk(index: &[IndexEntry], first: usize) -> std::ops::Range<usize> {
    let start = index[first].offset;
    let mut end = first + 1;
    while end < index.len() {
        let entry = &index[end];
        if entry.offset + entry.len - start > SCAN_CHUNK {
            break;
        }
        end += 1;
    }
    first..end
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
        let index = &run.load().await?.index;
        if self.next == index.len() {
            self.verify(index).await?;
            return Ok(None);
        }
        let blocks = plan_chunk(index, self.next);
        let start = index[blocks.start].offset;
        let last = &index[blocks.end - 1];
        let chunk = fetch(&*run.store, &run.path, start..last.offset + last.len).await?;
        self.digest.update(&chunk);
        for entry in &index[blocks.clone()] {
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

    async fn verify(&mut self, index: &[IndexEntry]) -> Result<(), Error> {
        let run = &self.run;
        let data_end = index.last().map_or(0, |entry| entry.offset + entry.len);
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
            return Err(Corruption::Magic);
        }
        // Reserved zero bytes.
        reader.take(4, "reserved bytes")?;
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

    fn decode_parts(&self, meta: &[u8]) -> Result<Parts, Corruption> {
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
        let filter = fastbloom::BloomFilter::from_vec(bits).hashes(self.hashes);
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

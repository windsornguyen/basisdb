//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Writing one sorted-run file.
//!
//! ```text
//! data block 0 .. data block n-1
//! range-tombstone section
//! filter section
//! index section
//! footer
//! ```
//!
//! Every block and section ends with a CRC-32 of its bytes, and the footer
//! with a CRC-32 of the footer. The manifest records the SHA-256 of the
//! whole file. A file is uploaded whole and never written again.

use std::sync::Arc;

use fastbloom::BloomFilter;
use object_store::path::Path;
use object_store::{ObjectStore, ObjectStoreExt, WriteMultipart};
use sha2::{Digest, Sha256};

use crate::Revision;
use crate::block::{BlockBuilder, seal};
use crate::codec::{put_bytes, put_varint};
use crate::error::Error;
use crate::fragments::Fragments;
use crate::key;
use crate::manifest::FileRef;
use crate::span::Span;

pub(crate) const MAGIC: &[u8; 8] = b"BASISRUN";
/// magic, reserved, metadata offset, three section lengths, hash count, CRC.
pub(crate) const FOOTER: usize = 8 + 4 + 8 + 8 + 8 + 8 + 4 + 4;
/// About a 1% false-positive rate with seven hashes.
const FILTER_BITS_PER_KEY: u64 = 10;
pub(crate) const FILTER_HASHES: u32 = 7;
/// Uploads in flight per file.
const UPLOAD_CONCURRENCY: usize = 4;

/// Where one data block lies, and the greatest stored key it holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IndexEntry {
    pub(crate) last: Vec<u8>,
    pub(crate) offset: u64,
    pub(crate) len: u64,
}

/// The parts of a run a reader keeps in RAM.
#[derive(Debug)]
pub(crate) struct Parts {
    pub(crate) index: Vec<IndexEntry>,
    pub(crate) filter: BloomFilter,
    pub(crate) fragments: Fragments,
}

/// A stable hash of a user-key prefix, the filter's input.
pub(crate) fn hash_prefix(prefix: &[u8]) -> u64 {
    twox_hash::XxHash3_64::oneshot(prefix)
}

pub(crate) struct RunWriter {
    location: String,
    upload: WriteMultipart,
    digest: Sha256,
    offset: u64,
    block: BlockBuilder,
    block_bytes: usize,
    index: Vec<IndexEntry>,
    filter: BloomFilter,
    last_prefix: Vec<u8>,
    first_key: Option<Vec<u8>>,
    last_key: Vec<u8>,
    revisions: Option<(Revision, Revision)>,
    entries: u64,
}

impl RunWriter {
    pub(crate) async fn create(
        store: &Arc<dyn ObjectStore>,
        path: &Path,
        expected_keys: u64,
        block_bytes: usize,
    ) -> Result<RunWriter, Error> {
        let upload = store.put_multipart(path).await.map_err(|error| Error::store(path, error))?;
        let bits = usize::try_from(expected_keys.saturating_mul(FILTER_BITS_PER_KEY).max(64))
            .unwrap_or(usize::MAX);
        Ok(RunWriter {
            location: path.to_string(),
            upload: WriteMultipart::new(upload),
            digest: Sha256::new(),
            offset: 0,
            block: BlockBuilder::default(),
            block_bytes,
            index: Vec::new(),
            filter: BloomFilter::with_num_bits(bits).hashes(FILTER_HASHES),
            last_prefix: Vec::new(),
            first_key: None,
            last_key: Vec::new(),
            revisions: None,
            entries: 0,
        })
    }

    /// Add one version. Versions arrive in stored-key order.
    pub(crate) async fn add(&mut self, stored: &[u8], value: &[u8]) -> Result<(), Error> {
        let decoded =
            key::decode(stored).map_err(|reason| Error::corrupt(&self.location, reason))?;
        if decoded.prefix != self.last_prefix.as_slice() {
            self.filter.insert_hash(hash_prefix(decoded.prefix));
            self.last_prefix = decoded.prefix.to_vec();
            self.last_key = key::unescape(decoded.prefix)
                .map_err(|reason| Error::corrupt(&self.location, reason))?;
            self.first_key.get_or_insert_with(|| self.last_key.clone());
        }
        self.widen(decoded.revision);
        self.entries += 1;
        self.block.add(stored, value);
        if self.block.len() >= self.block_bytes {
            self.flush_block().await?;
        }
        Ok(())
    }

    fn widen(&mut self, revision: Revision) {
        let (low, high) = self.revisions.get_or_insert((revision, revision));
        *low = (*low).min(revision);
        *high = (*high).max(revision);
    }

    async fn flush_block(&mut self) -> Result<(), Error> {
        let last = self.block.last().to_vec();
        let bytes = self.block.finish();
        let len = bytes.len() as u64;
        self.index.push(IndexEntry { last, offset: self.offset, len });
        self.write(&bytes);
        self.upload
            .wait_for_capacity(UPLOAD_CONCURRENCY)
            .await
            .map_err(|error| Error::store(&self.location, error))
    }

    fn write(&mut self, bytes: &[u8]) {
        self.digest.update(bytes);
        self.upload.write(bytes);
        self.offset += bytes.len() as u64;
    }

    /// Seal the file with its range tombstones and upload it.
    pub(crate) async fn finish(
        mut self,
        fragments: Fragments,
        level: u8,
        log_span: (Revision, Revision),
        path: &str,
    ) -> Result<(FileRef, Parts), Error> {
        if !self.block.is_empty() {
            self.flush_block().await?;
        }
        fragments.list_revisions().for_each(|revision| self.widen(revision));
        let meta_offset = self.offset;
        let lengths = self.write_sections(&fragments);
        let mut footer = MAGIC.to_vec();
        // Reserved zero bytes.
        footer.extend_from_slice(&[0; 4]);
        footer.extend_from_slice(&meta_offset.to_be_bytes());
        for len in lengths {
            footer.extend_from_slice(&len.to_be_bytes());
        }
        footer.extend_from_slice(&FILTER_HASHES.to_be_bytes());
        seal(&mut footer, 0);
        self.write(&footer);
        let keys = self.measure_keys(&fragments);
        let timestamps = self.revisions.unwrap_or((0, 0));
        let (bytes, entries) = (self.offset, self.entries);
        let sha256: [u8; 32] = self.digest.finalize().into();
        self.upload.finish().await.map_err(|error| Error::store(&self.location, error))?;
        let file = FileRef {
            location: path.to_owned(),
            bytes,
            sha256,
            level,
            keys,
            timestamps,
            log_span,
            entries,
        };
        Ok((file, Parts { index: self.index, filter: self.filter, fragments }))
    }

    /// The tombstone, filter and index sections, returning their lengths.
    fn write_sections(&mut self, fragments: &Fragments) -> [u64; 3] {
        let mut tombstones = Vec::new();
        fragments.encode(&mut tombstones);
        seal(&mut tombstones, 0);
        let mut filter = Vec::new();
        self.filter
            .as_slice()
            .iter()
            .for_each(|word| filter.extend_from_slice(&word.to_be_bytes()));
        seal(&mut filter, 0);
        let mut index = Vec::new();
        put_varint(&mut index, self.index.len() as u64);
        for entry in &self.index {
            put_bytes(&mut index, &entry.last);
            put_varint(&mut index, entry.offset);
            put_varint(&mut index, entry.len);
        }
        seal(&mut index, 0);
        let lengths = [tombstones.len() as u64, filter.len() as u64, index.len() as u64];
        for section in [tombstones, filter, index] {
            self.write(&section);
        }
        lengths
    }

    fn measure_keys(&self, fragments: &Fragments) -> Span {
        let points = self
            .first_key
            .as_ref()
            .map(|first| Span { start: first.clone(), end: Span::point(&self.last_key).end });
        match (points, fragments.measure()) {
            (Some(points), Some(ranges)) => points.union(&ranges),
            (Some(span), None) | (None, Some(span)) => span,
            (None, None) => Span { start: Vec::new(), end: Some(Vec::new()) },
        }
    }
}

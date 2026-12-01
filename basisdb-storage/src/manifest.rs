//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The manifest: a replica's whole durable state (`spec/14-storage.md`, The
//! Manifest).
//!
//! Manifests are immutable objects at `manifests/<sequence>`. A commit
//! creates the next sequence with a create-if-absent write, which every
//! object store performs atomically, so a crash leaves the old manifest or
//! the new one, and a second writer of the same path loses with a fencing
//! error. The current manifest is the one with the greatest sequence, and a
//! commit deletes every older one.

use std::sync::Arc;

use futures_util::TryStreamExt;
use object_store::path::Path;
use object_store::{ObjectMeta, ObjectStore, ObjectStoreExt, PutMode, PutOptions, PutPayload};
use sha2::{Digest, Sha256};

use crate::Revision;
use crate::codec::{Reader, put_bytes, put_varint};
use crate::engine::delete;
use crate::error::{Corruption, Error};
use crate::span::Span;

const DIRECTORY: &str = "manifests";
/// Sequences print at a fixed width, so names list in sequence order.
const WIDTH: usize = 20;
const DIGEST: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    /// One more than the manifest it replaced.
    pub sequence: u64,
    /// Every version at or below it is in the files, and none above it.
    pub applied: Revision,
    /// Reads below it are refused. It never exceeds `applied`.
    pub watermark: Revision,
    /// Sorted runs, newest first. Their revision spans are disjoint and
    /// descend in this order.
    pub runs: Vec<FileRef>,
    /// The caller's state at `applied`, committed atomically with the runs.
    pub checkpoint: Arc<[u8]>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRef {
    /// The path under the replica's root.
    pub location: String,
    pub bytes: u64,
    pub sha256: [u8; 32],
    pub level: u8,
    /// Every key the file holds a version or range tombstone of.
    pub keys: Span,
    /// The least and greatest revision of any version or range tombstone.
    pub timestamps: (Revision, Revision),
    /// The applied positions `(first, last]` the file materializes.
    pub log_span: (Revision, Revision),
    /// Stored versions the file holds.
    pub entries: u64,
}

impl Manifest {
    pub fn empty() -> Manifest {
        Manifest {
            sequence: 0,
            applied: 0,
            watermark: 0,
            runs: Vec::new(),
            checkpoint: Arc::default(),
        }
    }

    /// The digest of the body, then the body with a reserved zero byte.
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut body = vec![0];
        for number in [self.sequence, self.applied, self.watermark, self.runs.len() as u64] {
            put_varint(&mut body, number);
        }
        self.runs.iter().for_each(|file| file.encode(&mut body));
        put_bytes(&mut body, &self.checkpoint);
        let mut out = Sha256::digest(&body).to_vec();
        out.extend_from_slice(&body);
        out
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Manifest, Corruption> {
        if bytes.len() < DIGEST {
            return Err(Corruption::Truncated { what: "manifest digest" });
        }
        let (digest, body) = bytes.split_at(DIGEST);
        if Sha256::digest(body).as_slice() != digest {
            return Err(Corruption::FileDigest);
        }
        let mut reader = Reader::new(body);
        if let found @ 1..=u8::MAX = reader.byte("reserved byte")? {
            return Err(Corruption::Tag { what: "manifest", found });
        }
        let (sequence, applied, watermark) = (reader.varint()?, reader.varint()?, reader.varint()?);
        let count = reader.length()?;
        let runs = (0..count).map(|_| FileRef::decode(&mut reader)).collect::<Result<_, _>>()?;
        let checkpoint = Arc::from(reader.bytes("manifest checkpoint")?);
        if !reader.is_empty() {
            return Err(Corruption::ManifestTrailingBytes);
        }
        Ok(Manifest { sequence, applied, watermark, runs, checkpoint })
    }
}

impl FileRef {
    fn encode(&self, out: &mut Vec<u8>) {
        put_bytes(out, self.location.as_bytes());
        put_varint(out, self.bytes);
        out.extend_from_slice(&self.sha256);
        out.push(self.level);
        put_bytes(out, &self.keys.start);
        match &self.keys.end {
            Some(end) => {
                out.push(1);
                put_bytes(out, end);
            }
            None => out.push(0),
        }
        let (low, high) = self.timestamps;
        let (first, last) = self.log_span;
        for number in [low, high, first, last, self.entries] {
            put_varint(out, number);
        }
    }

    fn decode(reader: &mut Reader<'_>) -> Result<FileRef, Corruption> {
        let location = String::from_utf8(reader.bytes("file location")?.to_vec())
            .map_err(|_| Corruption::Utf8)?;
        let bytes = reader.varint()?;
        let mut sha256 = [0; 32];
        sha256.copy_from_slice(reader.take(32, "file digest")?);
        let level = reader.byte("file level")?;
        let start = reader.bytes("key span start")?.to_vec();
        let end = match reader.byte("key span end flag")? {
            0 => None,
            1 => Some(reader.bytes("key span end")?.to_vec()),
            other => return Err(Corruption::Tag { what: "key span end", found: other }),
        };
        let timestamps = (reader.varint()?, reader.varint()?);
        let log_span = (reader.varint()?, reader.varint()?);
        let entries = reader.varint()?;
        let keys = Span { start, end };
        Ok(FileRef { location, bytes, sha256, level, keys, timestamps, log_span, entries })
    }
}

fn locate(root: &Path, sequence: u64) -> Path {
    root.clone().join(DIRECTORY).join(format!("{sequence:0WIDTH$}"))
}

/// Every manifest object under `root`, with its sequence.
async fn list(store: &dyn ObjectStore, root: &Path) -> Result<Vec<(u64, ObjectMeta)>, Error> {
    let prefix = root.clone().join(DIRECTORY);
    let listed: Vec<ObjectMeta> = store
        .list(Some(&prefix))
        .try_collect()
        .await
        .map_err(|error| Error::store(&prefix, error))?;
    Ok(listed
        .into_iter()
        .filter_map(|meta| Some((meta.location.filename()?.parse::<u64>().ok()?, meta)))
        .collect())
}

/// The current manifest under `root`, or an empty one when none exists.
pub(crate) async fn load(store: &dyn ObjectStore, root: &Path) -> Result<Manifest, Error> {
    let newest = list(store, root).await?.into_iter().max_by_key(|(sequence, _)| *sequence);
    let Some((sequence, meta)) = newest else { return Ok(Manifest::empty()) };
    let got =
        store.get(&meta.location).await.map_err(|error| Error::store(&meta.location, error))?;
    let bytes = got.bytes().await.map_err(|error| Error::store(&meta.location, error))?;
    let manifest =
        Manifest::decode(&bytes).map_err(|reason| Error::corrupt(&meta.location, reason))?;
    if manifest.sequence != sequence {
        let name = meta.location.to_string();
        let reason = Corruption::ManifestName { name, found: manifest.sequence };
        return Err(Error::corrupt(&meta.location, reason));
    }
    Ok(manifest)
}

/// Make `next` current. It must carry the sequence after the current one.
pub(crate) async fn commit(
    store: &dyn ObjectStore,
    root: &Path,
    next: &Manifest,
) -> Result<(), Error> {
    let path = locate(root, next.sequence);
    let options = PutOptions { mode: PutMode::Create, ..PutOptions::default() };
    match store.put_opts(&path, PutPayload::from(next.encode()), options).await {
        Ok(_) => {}
        Err(object_store::Error::AlreadyExists { .. }) => {
            return Err(Error::Fenced { sequence: next.sequence });
        }
        Err(error) => return Err(Error::store(&path, error)),
    }
    Ok(())
}

pub(crate) async fn prune(store: &dyn ObjectStore, root: &Path, current: u64) -> Result<(), Error> {
    for (sequence, meta) in list(store, root).await? {
        if sequence < current {
            delete(store, &meta.location).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use sha2::{Digest, Sha256};

    use super::{Corruption, DIGEST, Manifest};

    #[test]
    fn reject_reserved_tag_and_trailing_bytes_with_valid_digest() {
        let mut tagged = Manifest::empty().encode();
        let mut trailing = tagged.clone();
        tagged[DIGEST] = 1;
        trailing.push(0);
        for (mut invalid, reason) in [
            (tagged, Corruption::Tag { what: "manifest", found: 1 }),
            (trailing, Corruption::ManifestTrailingBytes),
        ] {
            let (digest, body) = invalid.split_at_mut(DIGEST);
            digest.copy_from_slice(&Sha256::digest(body));
            assert_eq!(Manifest::decode(&invalid), Err(reason));
        }
    }
}

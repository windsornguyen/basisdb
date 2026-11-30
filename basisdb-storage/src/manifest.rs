//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The manifest: a replica's whole durable state (`spec/14-storage.md`, The
//! Manifest).
//!
//! Manifests are immutable objects at `manifests/<sequence>`. A swap creates
//! the next sequence with a create-if-absent write, which is atomic in every
//! object store, so a crash leaves the old manifest or the new one, and a
//! second writer of the same path loses with a fencing error. The current
//! manifest is the one with the greatest sequence.

use futures_util::TryStreamExt;
use object_store::path::Path;
use object_store::{ObjectStore, ObjectStoreExt, PutMode, PutOptions, PutPayload};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::Revision;
use crate::error::{Corruption, Error};
use crate::span::Span;

const FORMAT: u32 = 1;
const DIRECTORY: &str = "manifests";
/// Sequences print at a fixed width, so names list in sequence order.
const WIDTH: usize = 20;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub format: u32,
    /// One more than the manifest it replaced.
    pub sequence: u64,
    /// Every version at or below it is in the files, and none above it.
    pub applied: Revision,
    /// Reads below it are refused. It never exceeds `applied`.
    pub watermark: Revision,
    /// Sorted runs, newest first. Their revision spans are disjoint and
    /// descend in this order.
    pub runs: Vec<FileRef>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
        Manifest { format: FORMAT, sequence: 0, applied: 0, watermark: 0, runs: Vec::new() }
    }
}

fn location(root: &Path, sequence: u64) -> Path {
    root.clone().join(DIRECTORY).join(format!("{sequence:0WIDTH$}"))
}

fn encode(manifest: &Manifest) -> Vec<u8> {
    // Serializing a struct of integers, strings and byte vectors cannot fail.
    let body = serde_json::to_vec(manifest).unwrap_or_default();
    let mut out = Sha256::digest(&body).to_vec();
    out.extend_from_slice(&body);
    out
}

fn decode(bytes: &[u8]) -> Result<Manifest, Corruption> {
    if bytes.len() < 32 {
        return Err(Corruption::Truncated { what: "manifest digest" });
    }
    let (digest, body) = bytes.split_at(32);
    if Sha256::digest(body).as_slice() != digest {
        return Err(Corruption::FileDigest);
    }
    serde_json::from_slice(body).map_err(|error| Corruption::Manifest(error.to_string()))
}

/// The current manifest under `root`, or an empty one when none exists.
pub(crate) async fn load(store: &dyn ObjectStore, root: &Path) -> Result<Manifest, Error> {
    let prefix = root.clone().join(DIRECTORY);
    let listed: Vec<_> = store
        .list(Some(&prefix))
        .try_collect()
        .await
        .map_err(|error| Error::store(&prefix, error))?;
    let newest = listed
        .iter()
        .filter_map(|meta| Some((meta.location.filename()?.parse::<u64>().ok()?, meta)))
        .max_by_key(|(sequence, _)| *sequence);
    let Some((sequence, meta)) = newest else { return Ok(Manifest::empty()) };
    let got =
        store.get(&meta.location).await.map_err(|error| Error::store(&meta.location, error))?;
    let bytes = got.bytes().await.map_err(|error| Error::store(&meta.location, error))?;
    let manifest = decode(&bytes).map_err(|reason| Error::corrupt(&meta.location, reason))?;
    if manifest.sequence != sequence {
        let reason =
            Corruption::ManifestName { name: meta.location.to_string(), found: manifest.sequence };
        return Err(Error::corrupt(&meta.location, reason));
    }
    Ok(manifest)
}

/// Make `next` current. It must carry the sequence after the current one.
pub(crate) async fn swap(
    store: &dyn ObjectStore,
    root: &Path,
    next: &Manifest,
) -> Result<(), Error> {
    let path = location(root, next.sequence);
    let options = PutOptions { mode: PutMode::Create, ..PutOptions::default() };
    match store.put_opts(&path, PutPayload::from(encode(next)), options).await {
        Ok(_) => {}
        Err(object_store::Error::AlreadyExists { .. }) => {
            return Err(Error::Fenced { sequence: next.sequence });
        }
        Err(error) => return Err(Error::store(&path, error)),
    }
    if let Some(previous) = next.sequence.checked_sub(1).filter(|sequence| *sequence > 0) {
        let old = location(root, previous);
        match store.delete(&old).await {
            Ok(()) | Err(object_store::Error::NotFound { .. }) => {}
            Err(error) => return Err(Error::store(&old, error)),
        }
    }
    Ok(())
}

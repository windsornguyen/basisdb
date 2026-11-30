//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! State-machine snapshot file.
//!
//! `snapshot/current` holds, in postcard, the length of the Raft position the
//! state covers as four little-endian bytes, that position, the store's
//! watermark and version, the `KvState` without its store, and then every
//! store version a read at or above the watermark can see, each behind a 1
//! byte, ending in a 0 byte. Equal histories give equal bytes. A write lands
//! under a temporary name and is renamed into place, so `current` is always a
//! complete snapshot. A snapshot received from the leader lands in `incoming`
//! in the same format.

use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use basisdb_mvcc::{Exported, SharedPin, Store, Version, VersionError};
use dedalus_raft::SnapshotMeta;
use fs_err::{self as fs, File};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::command::KvState;
use crate::store::sync_dir;

const CURRENT_FILE: &str = "current";
const TEMP_FILE: &str = "current.tmp";
const INCOMING_FILE: &str = "incoming";
const VERSION_TAG: u8 = 1;
const END_TAG: u8 = 0;
const META_LEN_BYTES: usize = 4;

#[derive(Debug, Error)]
pub(crate) enum SnapshotError {
    #[error("snapshot file I/O failed")]
    Io(#[from] io::Error),
    #[error("failed to encode the snapshot")]
    Encode(#[source] postcard::Error),
    #[error("snapshot {path} could not be decoded")]
    Decode {
        path: PathBuf,
        #[source]
        source: postcard::Error,
    },
    #[error("snapshot {path} ends before its last store version")]
    Truncated { path: PathBuf },
    #[error(transparent)]
    Import(#[from] basisdb_mvcc::ImportError),
    #[error("the store cannot pin its watermark for a snapshot")]
    Pin(#[from] VersionError),
}

/// What precedes the state: the store's floor and the version it is exported through.
#[derive(Serialize, Deserialize)]
struct StoreHead {
    watermark: Version,
    applied: Version,
}

/// Write this image to the temporary file and sync it, for `place` to rename into place
/// (§5.1.3: write a temporary file, flush it, then rename it, so no server loads a partial
/// snapshot). Only the image writer writes the temporary file.
pub(crate) fn write_temp(dir: &Path, image: &Image) -> Result<PathBuf, SnapshotError> {
    let dir = create_dir(dir)?;
    let temp = dir.join(TEMP_FILE);
    let mut writer = BufWriter::new(File::create(&temp)?);
    let meta = postcard::to_stdvec(&image.meta).map_err(SnapshotError::Encode)?;
    let meta_len =
        u32::try_from(meta.len()).map_err(|_| io::Error::other("snapshot meta over 4 GiB"))?;
    writer.write_all(&meta_len.to_le_bytes())?;
    writer.write_all(&meta)?;
    let head = StoreHead { watermark: image.pin.version(), applied: image.through };
    // Encoding into a buffer, not the writer, because writing a value to an
    // io::Write flushes it, a syscall for every version.
    let mut encoded = postcard::to_stdvec(&head).map_err(SnapshotError::Encode)?;
    encoded = postcard::to_extend(&image.state, encoded).map_err(SnapshotError::Encode)?;
    writer.write_all(&encoded)?;
    for version in image.pin.export(image.through) {
        encoded.clear();
        encoded.push(VERSION_TAG);
        encoded = postcard::to_extend(&version, encoded).map_err(SnapshotError::Encode)?;
        writer.write_all(&encoded)?;
    }
    writer.write_all(&[END_TAG])?;
    let file = writer.into_inner().map_err(io::IntoInnerError::into_error)?;
    file.sync_all()?;
    Ok(temp)
}

/// Make a synced snapshot file `dir/current`. The caller syncs `dir` to make it durable.
pub(crate) fn place(dir: &Path, file: &Path) -> Result<(), SnapshotError> {
    Ok(fs::rename(file, dir.join(CURRENT_FILE))?)
}

/// The state as one applied entry left it, which the snapshot writer
/// serializes while later entries apply.
pub(crate) struct Image {
    pub(crate) meta: SnapshotMeta,
    state: KvState,
    /// Holds the store's history at the watermark until the image is written.
    pin: SharedPin,
    through: Version,
}

impl Image {
    pub(crate) fn new(meta: SnapshotMeta, state: &KvState) -> Result<Self, VersionError> {
        let pin = state.store.pin_shared(state.store.watermark())?;
        Ok(Self { meta, state: state.clone(), pin, through: state.store.applied() })
    }
}

/// Create the snapshot directory, durably, and return its absolute path.
pub(crate) fn create_dir(dir: &Path) -> Result<PathBuf, SnapshotError> {
    let dir = std::path::absolute(dir)?;
    fs::create_dir_all(&dir)?;
    // The new directory entry must survive a crash as well as the file in it.
    if let Some(parent) = dir.parent() {
        sync_dir(parent)?;
    }
    Ok(dir)
}

pub(crate) fn current_path(dir: &Path) -> PathBuf {
    dir.join(CURRENT_FILE)
}

/// The file one receive streams into. Each receive has its own, so concurrent receives never
/// share a file, and dropping the handle deletes what a cancelled or refused receive left.
pub(crate) struct Incoming(PathBuf);

impl Incoming {
    pub(crate) fn new(dir: &Path, rx: u64) -> Self {
        Self(dir.join(format!("{INCOMING_FILE}-{rx}")))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Incoming {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_file(&self.0)
            && error.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(%error, "removing a received snapshot file");
        }
    }
}

/// Delete what receives a crash interrupted. Boot runs this before any receive starts.
pub(crate) fn remove_incoming(dir: &Path) -> Result<(), SnapshotError> {
    if !fs::exists(dir)? {
        return Ok(());
    }
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let stale = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with(INCOMING_FILE));
        if stale {
            fs::remove_file(&path)?;
        }
    }
    Ok(())
}

/// Read `dir/current`, or `None` if no snapshot was ever written.
pub(crate) fn read(dir: &Path) -> Result<Option<(SnapshotMeta, KvState)>, SnapshotError> {
    let path = current_path(dir);
    if !fs::exists(&path)? {
        return Ok(None);
    }
    read_file(&path).map(Some)
}

pub(crate) fn read_file(path: &Path) -> Result<(SnapshotMeta, KvState), SnapshotError> {
    let bytes = fs::read(path)?;
    let decode = |source| SnapshotError::Decode { path: path.to_path_buf(), source };
    let (meta, rest) = split_meta(&bytes, path)?;
    let meta = postcard::from_bytes(meta).map_err(decode)?;
    let (head, rest) = postcard::take_from_bytes::<StoreHead>(rest).map_err(decode)?;
    let (mut state, mut rest) = postcard::take_from_bytes::<KvState>(rest).map_err(decode)?;
    let mut versions = Vec::new();
    loop {
        match rest.split_first() {
            Some((&END_TAG, _)) => break,
            Some((&VERSION_TAG, tail)) => {
                let (version, tail) =
                    postcard::take_from_bytes::<Exported>(tail).map_err(decode)?;
                versions.push(version);
                rest = tail;
            }
            _ => return Err(SnapshotError::Truncated { path: path.to_path_buf() }),
        }
    }
    state.store = Arc::new(Store::import(head.watermark, head.applied, versions)?);
    Ok((meta, state))
}

/// Read only what a snapshot covers, leaving its state undecoded.
pub(crate) fn read_meta(path: &Path) -> Result<SnapshotMeta, SnapshotError> {
    let mut file = File::open(path)?;
    let mut len = [0; META_LEN_BYTES];
    file.read_exact(&mut len)?;
    let mut meta = vec![0; u32::from_le_bytes(len) as usize];
    file.read_exact(&mut meta)?;
    postcard::from_bytes(&meta)
        .map_err(|source| SnapshotError::Decode { path: path.to_path_buf(), source })
}

fn split_meta<'a>(bytes: &'a [u8], path: &Path) -> Result<(&'a [u8], &'a [u8]), SnapshotError> {
    let truncated = || SnapshotError::Truncated { path: path.to_path_buf() };
    let (len, rest) = bytes.split_first_chunk::<META_LEN_BYTES>().ok_or_else(truncated)?;
    let len = u32::from_le_bytes(*len) as usize;
    if rest.len() < len {
        return Err(truncated());
    }
    Ok(rest.split_at(len))
}

//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! State-machine snapshot file.
//!
//! `snapshot/current` holds one JSON line with the Raft position the state
//! covers, then the JSON `KvState`. A write lands under a temporary name and
//! is renamed into place, so `current` is always a complete snapshot. A
//! snapshot received from the leader lands in `incoming` in the same format.

use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};

use basisdb_raft::SnapshotMeta;
use fs_err::{self as fs, File};
use serde::{Deserialize, Deserializer, Serializer};
use thiserror::Error;

use crate::command::{KvName, KvRecord, KvState};
use crate::store::sync_dir;

const CURRENT_FILE: &str = "current";
const TEMP_FILE: &str = "current.tmp";
const INCOMING_FILE: &str = "incoming";

#[derive(Debug, Error)]
pub(crate) enum SnapshotError {
    #[error("snapshot file I/O failed")]
    Io(#[from] io::Error),
    #[error("failed to encode the snapshot")]
    Encode(#[source] serde_json::Error),
    #[error("snapshot {path} could not be decoded")]
    Decode {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("snapshot {path} has no header line")]
    MissingMeta { path: PathBuf },
}

/// Durably replace `dir/current` with this snapshot (§5.1.3: write a temporary
/// file, flush it, then rename it, so no server loads a partial snapshot).
pub(crate) fn write(dir: &Path, meta: &SnapshotMeta, state: &KvState) -> Result<(), SnapshotError> {
    let dir = create_dir(dir)?;
    let temp = dir.join(TEMP_FILE);
    let mut writer = BufWriter::new(File::create(&temp)?);
    serde_json::to_writer(&mut writer, meta).map_err(SnapshotError::Encode)?;
    writer.write_all(b"\n")?;
    serde_json::to_writer(&mut writer, state).map_err(SnapshotError::Encode)?;
    let file = writer.into_inner().map_err(io::IntoInnerError::into_error)?;
    file.sync_all()?;
    fs::rename(&temp, dir.join(CURRENT_FILE))?;
    sync_dir(&dir)?;
    Ok(())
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

pub(crate) fn incoming_path(dir: &Path) -> PathBuf {
    dir.join(INCOMING_FILE)
}

/// Read `dir/current`, or `None` if no snapshot was ever written.
pub(crate) fn read(dir: &Path) -> Result<Option<(SnapshotMeta, KvState)>, SnapshotError> {
    let path = current_path(dir);
    if !fs::exists(&path)? {
        return Ok(None);
    }
    read_file(&path).map(Some)
}

/// Make a received snapshot `dir/current`, durably.
pub(crate) fn install_incoming(dir: &Path) -> Result<(), SnapshotError> {
    fs::rename(incoming_path(dir), current_path(dir))?;
    sync_dir(dir)?;
    Ok(())
}

/// Delete a received snapshot Raft did not install.
pub(crate) fn remove_incoming(dir: &Path) -> Result<(), SnapshotError> {
    fs::remove_file(incoming_path(dir))?;
    Ok(())
}

pub(crate) fn read_file(path: &Path) -> Result<(SnapshotMeta, KvState), SnapshotError> {
    let mut reader = BufReader::new(File::open(path)?);
    let meta = read_header(&mut reader, path)?;
    let state = serde_json::from_reader(reader).map_err(decode_error(path))?;
    Ok((meta, state))
}

/// Read only what a snapshot covers, leaving its state undecoded.
pub(crate) fn read_meta(path: &Path) -> Result<SnapshotMeta, SnapshotError> {
    read_header(&mut BufReader::new(File::open(path)?), path)
}

fn read_header(reader: &mut BufReader<File>, path: &Path) -> Result<SnapshotMeta, SnapshotError> {
    let mut line = Vec::new();
    reader.read_until(b'\n', &mut line)?;
    if line.pop() != Some(b'\n') {
        return Err(SnapshotError::MissingMeta { path: path.to_path_buf() });
    }
    serde_json::from_slice(&line).map_err(decode_error(path))
}

/// JSON map keys must be strings, so `KvState::entries` travels as a list of pairs.
pub(crate) mod entries {
    use super::{BTreeMap, Deserialize, Deserializer, KvName, KvRecord, Serializer};

    pub(crate) fn serialize<S: Serializer>(
        entries: &BTreeMap<KvName, KvRecord>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(entries)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<BTreeMap<KvName, KvRecord>, D::Error> {
        let pairs = Vec::<(KvName, KvRecord)>::deserialize(deserializer)?;
        Ok(pairs.into_iter().collect())
    }
}

fn decode_error(path: &Path) -> impl FnOnce(serde_json::Error) -> SnapshotError + '_ {
    move |source| SnapshotError::Decode { path: path.to_path_buf(), source }
}

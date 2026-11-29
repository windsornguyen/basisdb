//! State-machine snapshot file.
//!
//! `snapshot/current` holds one JSON line with the Raft position the state
//! covers, then the JSON `KvState`. A write lands under a temporary name and
//! is renamed into place, so `current` is always a complete snapshot.

#![expect(dead_code, reason = "no runtime path takes or installs a snapshot yet")]

use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};

use basisdb_raft::{Configuration, LogIndex, Term};
use fs_err::{self as fs, File};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;

use crate::command::{KvName, KvRecord, KvState};
use crate::store::sync_dir;

const CURRENT_FILE: &str = "current";
const TEMP_FILE: &str = "current.tmp";

/// The Raft position a snapshot covers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SnapshotHeader {
    pub(crate) index: LogIndex,
    pub(crate) term: Term,
    pub(crate) configuration: Configuration,
}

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

/// Durably replace `dir/current` with this snapshot.
pub(crate) fn write(
    dir: &Path,
    header: &SnapshotHeader,
    state: &KvState,
) -> Result<(), SnapshotError> {
    let dir = std::path::absolute(dir)?;
    fs::create_dir_all(&dir)?;
    // The new directory entry must survive a crash as well as the file in it.
    if let Some(parent) = dir.parent() {
        sync_dir(parent)?;
    }
    let temp = dir.join(TEMP_FILE);
    let mut writer = BufWriter::new(File::create(&temp)?);
    serde_json::to_writer(&mut writer, header).map_err(SnapshotError::Encode)?;
    writer.write_all(b"\n")?;
    serde_json::to_writer(&mut writer, state).map_err(SnapshotError::Encode)?;
    let file = writer.into_inner().map_err(io::IntoInnerError::into_error)?;
    file.sync_all()?;
    fs::rename(&temp, dir.join(CURRENT_FILE))?;
    sync_dir(&dir)?;
    Ok(())
}

/// Read `dir/current`, or `None` if no snapshot was ever written.
pub(crate) fn read(dir: &Path) -> Result<Option<(SnapshotHeader, KvState)>, SnapshotError> {
    let path = dir.join(CURRENT_FILE);
    if !fs::exists(&path)? {
        return Ok(None);
    }
    let mut reader = BufReader::new(File::open(&path)?);
    let mut line = Vec::new();
    reader.read_until(b'\n', &mut line)?;
    if line.pop() != Some(b'\n') {
        return Err(SnapshotError::MissingMeta { path });
    }
    let header = serde_json::from_slice(&line).map_err(decode_error(&path))?;
    let state = serde_json::from_reader(reader).map_err(decode_error(&path))?;
    Ok(Some((header, state)))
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

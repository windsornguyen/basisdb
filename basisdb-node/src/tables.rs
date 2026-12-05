//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Tables of schemaless JSON documents.
//!
//! `KvState` holds every line ingested into a table, so tables snapshot,
//! transfer and restore with the rest of the state machine. Segments are a
//! per-node projection of those lines: each run of `SEAL_ROWS` rows seals into
//! one segment file under `tables/<name>/`, at the same row boundaries on
//! every replica. A scan reads the sealed segments plus one built from the
//! unsealed tail, sealing any full run first.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};

use basisdb_columnar::segment::{InvalidLines, Segment, ShredError};
use basisdb_columnar::store::{self, SegmentEntry, StoreError};
use basisdb_sql::serve::{Catalog, CatalogError};
use connectrpc::{ConnectError, ErrorCode};
use dedalus_raft::LogIndex;
use serde::{Deserialize, Serialize, Serializer};
use sha2::{Digest, Sha256};
use tokio::sync::RwLock;

use crate::command::{KvApplyResult, KvState};
use crate::runtime::lock_std;
use crate::service::KvApi;
use crate::session::{MutationRequest, MutationResult};
use crate::v1::validate_mutation_request;

/// Rows per sealed segment.
pub(crate) const SEAL_ROWS: usize = 65_536;
const MAX_TABLE_NAME_BYTES: usize = 63;

#[derive(Debug, thiserror::Error)]
pub(crate) enum TableError {
    #[error("Table {0} does not exist.")]
    Unknown(String),
    #[error(
        "Table {table} has {applied} applied rows, fewer than the {cached} its segment cache holds."
    )]
    CacheAhead { table: String, cached: usize, applied: usize },
    #[error("Segment {file} of table {table} holds {rows} rows, not {SEAL_ROWS}.")]
    PartialSegment { table: String, file: String, rows: usize },
    #[error("Reading or writing the segments of table {table}.")]
    Store {
        table: String,
        #[source]
        source: StoreError,
    },
    #[error(transparent)]
    Shred(#[from] ShredError),
    #[error("The segment builder stopped before it finished: {0}")]
    Join(#[from] tokio::task::JoinError),
}

impl From<TableError> for ConnectError {
    fn from(error: TableError) -> Self {
        match error {
            TableError::Unknown(_) => Self::not_found(error.to_string()),
            TableError::CacheAhead { .. } => Self::unavailable(error.to_string()),
            _ => Self::internal(error.to_string()),
        }
    }
}

/// Checks that `name` matches `^[a-z][a-z0-9_]{0,62}$`, so it is safe as a
/// directory name and needs no quoting in SQL.
pub(crate) fn validate_table_name(name: &str) -> Result<(), ConnectError> {
    let mut bytes = name.bytes();
    let first_ok = bytes.next().is_some_and(|b| b.is_ascii_lowercase());
    let rest_ok = bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    if first_ok && rest_ok && name.len() <= MAX_TABLE_NAME_BYTES {
        return Ok(());
    }
    Err(ConnectError::invalid_argument(format!(
        "Table name {name:?} must match ^[a-z][a-z0-9_]{{0,62}}$."
    )))
}

/// Every line ingested into each table, in log order, and their total bytes.
/// Decoding recounts the bytes from the lines, so a snapshot holds only the lines.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(from = "BTreeMap<String, Vec<String>>")]
pub(crate) struct Tables {
    lines: BTreeMap<String, Vec<String>>,
    bytes: u64,
}

impl From<BTreeMap<String, Vec<String>>> for Tables {
    fn from(lines: BTreeMap<String, Vec<String>>) -> Self {
        let bytes = lines.values().flatten().map(|line| line.len() as u64).sum();
        Self { lines, bytes }
    }
}

impl Serialize for Tables {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.lines.serialize(serializer)
    }
}

impl Tables {
    pub(crate) fn get(&self, table: &str) -> Option<&[String]> {
        self.lines.get(table).map(Vec::as_slice)
    }

    pub(crate) fn names(&self) -> impl Iterator<Item = &String> {
        self.lines.keys()
    }

    /// The bytes of every line, which the store limit counts.
    pub(crate) fn bytes(&self) -> u64 {
        self.bytes
    }

    fn append(&mut self, table: String, lines: Vec<String>) {
        self.bytes += lines.iter().map(|line| line.len() as u64).sum::<u64>();
        self.lines.entry(table).or_default().extend(lines);
    }
}

impl KvState {
    /// Append `lines` to `table`, once for each sequence of the session (§6.3).
    pub(crate) fn apply_ingest(
        &mut self,
        index: LogIndex,
        client_id: u64,
        sequence: u64,
        table: String,
        lines: Vec<String>,
    ) -> Result<KvApplyResult, ConnectError> {
        validate_mutation_request(client_id, sequence)?;
        // The session keeps a digest of the lines, not a second copy of them.
        let request =
            MutationRequest::Ingest { table: table.clone(), lines_sha256: lines_sha256(&lines) };
        match self.cached(client_id, sequence, &request)? {
            Some(MutationResult::Ingest { index, rows }) => {
                return Ok(KvApplyResult::Ingest { index, rows });
            }
            Some(_) => return Err(ConnectError::internal("session result mismatch")),
            None => {}
        }
        let rows = lines.len();
        self.tables.append(table, lines);
        self.record_result(client_id, sequence, request, MutationResult::Ingest { index, rows })?;
        Ok(KvApplyResult::Ingest { index, rows })
    }
}

/// A line holds no newline, so ending each with one keeps line boundaries in the digest.
fn lines_sha256(lines: &[String]) -> [u8; 32] {
    let mut digest = Sha256::new();
    for line in lines {
        digest.update(line);
        digest.update(b"\n");
    }
    digest.finalize().into()
}

/// A table's sealed segments, loaded from disk on its first scan.
type Sealed = Arc<StdMutex<Option<Vec<Segment>>>>;

/// The sealed segments of every table this node has scanned.
pub(crate) struct SegmentCache {
    dir: PathBuf,
    tables: StdMutex<HashMap<String, Sealed>>,
}

impl SegmentCache {
    pub(crate) fn new(dir: PathBuf) -> Self {
        Self { dir, tables: StdMutex::new(HashMap::new()) }
    }

    /// Every applied row of `table`, as segments. One blocking thread extends the table's
    /// segments and persists them under its lock, so a cancelled query never leaves half a catalog.
    pub(crate) async fn scan(
        &self,
        table: &str,
        state: &Arc<RwLock<KvState>>,
    ) -> Result<Vec<Segment>, TableError> {
        let sealed = lock_std(&self.tables).entry(table.to_owned()).or_default().clone();
        let (dir, table, state) = (self.dir.join(table), table.to_owned(), state.clone());
        tokio::task::spawn_blocking(move || extend(&dir, &table, &state, &sealed)).await?
    }
}

fn extend(
    dir: &Path,
    table: &str,
    state: &RwLock<KvState>,
    sealed: &StdMutex<Option<Vec<Segment>>>,
) -> Result<Vec<Segment>, TableError> {
    let mut slot = lock_std(sealed);
    let sealed = match &mut *slot {
        Some(sealed) => sealed,
        None => slot.insert(load(dir, table)?),
    };
    loop {
        let start = sealed.len() * SEAL_ROWS;
        let lines = rows_from(state, table, start)?;
        let full = lines.len() == SEAL_ROWS;
        let segment = Segment::build(&lines, start + 1, InvalidLines::Reject)?.segment;
        if !full {
            return Ok(sealed.iter().cloned().chain([segment]).collect());
        }
        persist(dir, table, sealed.len(), &segment)?;
        sealed.push(segment);
    }
}

impl Catalog for KvApi {
    async fn tables(&self) -> Result<BTreeSet<String>, CatalogError> {
        let range = self.table_range();
        range.runtime.read_index().await.map_err(|error| match error.code {
            ErrorCode::Internal => CatalogError::Internal(error.to_string()),
            _ => CatalogError::Unavailable(error.to_string()),
        })?;
        Ok(range.state.read().await.tables.names().cloned().collect())
    }

    async fn scan(&self, table: &str) -> Result<Vec<Segment>, CatalogError> {
        let range = self.table_range();
        range.tables.scan(table, &range.state).await.map_err(|error| match error {
            TableError::CacheAhead { .. } => CatalogError::Unavailable(error.to_string()),
            _ => CatalogError::Internal(error.to_string()),
        })
    }
}

/// Up to `SEAL_ROWS` lines of `table` from row `start`, copied so the state
/// lock is not held while they shred.
fn rows_from(
    state: &RwLock<KvState>,
    table: &str,
    start: usize,
) -> Result<Vec<String>, TableError> {
    let state = state.blocking_read();
    let lines = state.tables.get(table).ok_or_else(|| TableError::Unknown(table.to_owned()))?;
    let end = lines.len().min(start + SEAL_ROWS);
    let rows = lines.get(start..end).ok_or_else(|| TableError::CacheAhead {
        table: table.to_owned(),
        cached: start,
        applied: lines.len(),
    })?;
    Ok(rows.to_vec())
}

fn segment_file(index: usize) -> String {
    format!("segment-{index:06}.arrow")
}

/// The sealed segments in `dir`, or none if the cache was never written.
fn load(dir: &Path, table: &str) -> Result<Vec<Segment>, TableError> {
    let store_error = |source| TableError::Store { table: table.to_owned(), source };
    let catalog = match store::read_catalog(dir) {
        Ok(catalog) => catalog,
        Err(StoreError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Vec::new());
        }
        Err(error) => return Err(store_error(error)),
    };
    catalog
        .segments
        .iter()
        .map(|entry| {
            if entry.rows != SEAL_ROWS {
                return Err(TableError::PartialSegment {
                    table: table.to_owned(),
                    file: entry.file.clone(),
                    rows: entry.rows,
                });
            }
            store::read_segment(&dir.join(&entry.file), None).map_err(store_error)
        })
        .collect()
}

/// Writes sealed segment `index`, then a catalog that lists it.
fn persist(dir: &Path, table: &str, index: usize, segment: &Segment) -> Result<(), TableError> {
    let store_error = |source| TableError::Store { table: table.to_owned(), source };
    fs_err::create_dir_all(dir).map_err(|error| store_error(error.into()))?;
    store::write_segment(segment, &dir.join(segment_file(index))).map_err(store_error)?;
    let catalog = store::Catalog {
        segments: (0..=index)
            .map(|index| SegmentEntry { file: segment_file(index), rows: SEAL_ROWS })
            .collect(),
        skipped_lines: 0,
    };
    store::write_catalog(dir, &catalog).map_err(store_error)
}

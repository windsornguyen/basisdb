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

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::path::{Path, PathBuf};

use basisdb_columnar::segment::{InvalidLines, Segment, ShredError};
use basisdb_columnar::store::{self, SegmentEntry, StoreError};
use basisdb_sql::serve::{Catalog, CatalogError};
use connectrpc::{ConnectError, ErrorCode};
use dedalus_raft::LogIndex;
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, RwLock};

use crate::command::{KvApplyResult, KvState};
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
        self.tables.entry(table).or_default().extend(lines);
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

/// The sealed segments of every table this node has scanned.
pub(crate) struct SegmentCache {
    dir: PathBuf,
    sealed: Mutex<HashMap<String, Vec<Segment>>>,
}

impl SegmentCache {
    pub(crate) fn new(dir: PathBuf) -> Self {
        Self { dir, sealed: Mutex::new(HashMap::new()) }
    }

    /// Every applied row of `table`, as segments.
    pub(crate) async fn scan(
        &self,
        table: &str,
        state: &RwLock<KvState>,
    ) -> Result<Vec<Segment>, TableError> {
        let dir = self.dir.join(table);
        let mut cache = self.sealed.lock().await;
        let sealed = match cache.entry(table.to_owned()) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let (dir, name) = (dir.clone(), table.to_owned());
                entry.insert(tokio::task::spawn_blocking(move || load(&dir, &name)).await??)
            }
        };
        loop {
            let start = sealed.len() * SEAL_ROWS;
            let lines = rows_from(state, table, start).await?;
            let full = lines.len() == SEAL_ROWS;
            let segment = build(lines, start).await?;
            if !full {
                return Ok(sealed.iter().cloned().chain([segment]).collect());
            }
            let (dir, name, index, copy) =
                (dir.clone(), table.to_owned(), sealed.len(), segment.clone());
            tokio::task::spawn_blocking(move || persist(&dir, &name, index, &copy)).await??;
            sealed.push(segment);
        }
    }
}

impl Catalog for KvApi {
    async fn tables(&self) -> Result<BTreeSet<String>, CatalogError> {
        let range = self.table_range();
        range.runtime.read_index().await.map_err(|error| match error.code {
            ErrorCode::Internal => CatalogError::Internal(error.to_string()),
            _ => CatalogError::Unavailable(error.to_string()),
        })?;
        Ok(range.state.read().await.tables.keys().cloned().collect())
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
async fn rows_from(
    state: &RwLock<KvState>,
    table: &str,
    start: usize,
) -> Result<Vec<String>, TableError> {
    let state = state.read().await;
    let lines = state.tables.get(table).ok_or_else(|| TableError::Unknown(table.to_owned()))?;
    let end = lines.len().min(start + SEAL_ROWS);
    let rows = lines.get(start..end).ok_or_else(|| TableError::CacheAhead {
        table: table.to_owned(),
        cached: start,
        applied: lines.len(),
    })?;
    Ok(rows.to_vec())
}

async fn build(lines: Vec<String>, start: usize) -> Result<Segment, TableError> {
    let built = tokio::task::spawn_blocking(move || {
        Segment::build(&lines, start + 1, InvalidLines::Reject)
    })
    .await??;
    Ok(built.segment)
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

//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Segment files and the catalog that lists them.
//!
//! A segment is `segment-NNNNNN.bdb`, holding encoded integer buffers and zstd IPC
//! batches of `BATCH_ROWS` rows that share the segment's dictionaries.
//! `catalog.json` lists the segments and their row counts.

use basisdb_crypto::{ClusterKey, Reader, Writer};
use std::collections::BTreeSet;
use std::io::{BufReader, Read, Write};
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use arrow_array::RecordBatch;
use arrow_schema::ArrowError;
use arrow_select::concat::concat_batches;
use flate2::read::MultiGzDecoder;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::ipc::BatchReader;
use crate::plan::Path;
use crate::segment::{
    Column, InvalidLines, SEGMENT_ROWS, ScalarType, Segment, ShredError, parse_column_name,
};

const CATALOG: &str = "catalog.json";

/// Rows per record batch of a segment file: a query decodes the batches in
/// parallel, so each is one morsel.
pub const BATCH_ROWS: usize = crate::exec::MORSEL_ROWS;

/// The segments of one table.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Catalog {
    pub segments: Vec<SegmentEntry>,
    /// Input lines left out because they were not JSON objects.
    pub skipped_lines: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SegmentEntry {
    pub file: String,
    pub rows: usize,
}

/// What a load wrote.
#[derive(Debug)]
pub struct LoadReport {
    pub rows: usize,
    pub skipped_lines: usize,
    pub segments: usize,
    /// Distinct `(path, type)` columns across all segments.
    pub columns: usize,
    /// Segment and catalog bytes on disk.
    pub bytes: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Arrow(#[from] ArrowError),
    #[error(transparent)]
    Catalog(#[from] serde_json::Error),
    #[error("Reading {input}.")]
    Shred {
        input: PathBuf,
        #[source]
        source: ShredError,
    },
    #[error("{file} has a column named {name:?}, which is not a path and a type.")]
    ColumnName { file: PathBuf, name: String },
    #[error("{file} is not a readable columnar segment: {reason}.")]
    Ipc { file: PathBuf, reason: String },
    #[error("{file} holds no record batch, and a segment file holds at least one.")]
    NoBatches { file: PathBuf },
}

/// Writes one segment file and returns its size in bytes.
pub fn write_segment(segment: &Segment, file: &FsPath) -> Result<u64, StoreError> {
    write_segment_with_key(segment, file, None)
}

/// Write a segment with a configured cluster key.
pub fn write_segment_with_key(
    segment: &Segment,
    file: &FsPath,
    key: Option<&ClusterKey>,
) -> Result<u64, StoreError> {
    crate::ipc::write_segment(segment, file, key)
}

/// Reads one segment file whole. With `paths`, reads only the columns at
/// those paths, of every type, and leaves the other columns' bytes unread.
pub fn read_segment(file: &FsPath, paths: Option<&[Path]>) -> Result<Segment, StoreError> {
    read_segment_with_key(file, paths, None)
}

/// Read selected columns using the configured cluster key.
pub fn read_segment_with_key(
    file: &FsPath,
    paths: Option<&[Path]>,
    key: Option<&ClusterKey>,
) -> Result<Segment, StoreError> {
    let file = SegmentFile::open_encrypted(file, paths, key)?;
    let batches: Vec<RecordBatch> = (0..file.reader.batches())
        .map(|index| file.reader.read(index))
        .collect::<Result<_, _>>()?;
    let batch = match batches.as_slice() {
        [batch] => batch.clone(),
        _ => concat_batches(&batches[0].schema(), &batches)?,
    };
    Ok(file.segment(&batch))
}

/// One segment file's projected columns, read a record batch at a time.
pub(crate) struct SegmentFile {
    reader: BatchReader,
    /// Each projected column's path and type, in batch column order.
    keys: Vec<(Path, ScalarType)>,
}

impl SegmentFile {
    pub(crate) fn open(file: &FsPath, paths: Option<&[Path]>) -> Result<Self, StoreError> {
        Self::open_encrypted(file, paths, None)
    }

    pub(crate) fn open_encrypted(
        file: &FsPath,
        paths: Option<&[Path]>,
        key: Option<&ClusterKey>,
    ) -> Result<Self, StoreError> {
        let mut keys = Vec::new();
        let mut bad_name = None;
        let reader = BatchReader::open_encrypted(
            file,
            |field| {
                let Some((path, ty)) = parse_column_name(field.name()) else {
                    bad_name.get_or_insert_with(|| field.name().clone());
                    return false;
                };
                let wanted = paths.is_none_or(|paths| paths.contains(&path));
                if wanted {
                    keys.push((path, ty));
                }
                wanted
            },
            key,
        )?;
        if let Some(name) = bad_name {
            return Err(StoreError::ColumnName { file: file.to_owned(), name });
        }
        Ok(Self { reader, keys })
    }

    pub(crate) fn batches(&self) -> usize {
        self.reader.batches()
    }

    /// Reads and decodes batch `index` as a segment.
    pub(crate) fn read(&self, index: usize) -> Result<Segment, StoreError> {
        Ok(self.segment(&self.reader.read(index)?))
    }

    fn segment(&self, batch: &RecordBatch) -> Segment {
        let columns = self
            .keys
            .iter()
            .zip(batch.columns())
            .map(|((path, ty), array)| Column {
                path: path.clone(),
                ty: *ty,
                array: Arc::clone(array),
            })
            .collect();
        Segment::from_columns(batch.num_rows(), columns)
    }
}

/// The segment files of the table in `dir`, in table order.
pub(crate) fn segment_files(dir: &FsPath) -> Result<Vec<PathBuf>, StoreError> {
    Ok(read_catalog(dir)?.segments.iter().map(|entry| dir.join(&entry.file)).collect())
}

pub fn read_catalog(dir: &FsPath) -> Result<Catalog, StoreError> {
    read_catalog_with_key(dir, None)
}

/// Read a catalog through the same encryption boundary as its segments.
pub fn read_catalog_with_key(
    dir: &FsPath,
    key: Option<&ClusterKey>,
) -> Result<Catalog, StoreError> {
    let mut bytes = Vec::new();
    Reader::open(&dir.join(CATALOG), key)?.read_to_end(&mut bytes)?;
    Ok(serde_json::from_slice(&bytes)?)
}

/// Replaces the catalog in `dir`. It lands under a temporary name first, so a
/// crash leaves the old catalog or the new one, never part of either.
pub fn write_catalog(dir: &FsPath, catalog: &Catalog) -> Result<(), StoreError> {
    write_catalog_with_key(dir, catalog, None)
}

/// Encrypt a temporary catalog before publishing it by rename.
pub fn write_catalog_with_key(
    dir: &FsPath,
    catalog: &Catalog,
    key: Option<&ClusterKey>,
) -> Result<(), StoreError> {
    let temp = dir.join(format!("{CATALOG}.tmp"));
    let mut writer = Writer::create(&temp, key)?;
    writer.write_all(&serde_json::to_vec_pretty(catalog)?)?;
    writer.finish()?.sync_all()?;
    fs_err::rename(&temp, dir.join(CATALOG))?;
    Ok(())
}

/// Reads every segment of the table in `dir` in parallel, as one segment
/// per record batch.
pub fn read_table(dir: &FsPath, paths: Option<&[Path]>) -> Result<Vec<Segment>, StoreError> {
    scan_table(dir, paths, Ok::<_, StoreError>)
}

/// Passes every record batch of the table in `dir`, as a segment, to
/// `visit` on rayon, and returns what `visit` returns in table order. A
/// batch is decoded on the thread that visits it, and freed when `visit`
/// returns unless `visit` keeps it, so decoded columns are visited while
/// they are in cache and reuse that thread's memory.
pub fn scan_table<T: Send, E: From<StoreError> + Send>(
    dir: &FsPath,
    paths: Option<&[Path]>,
    visit: impl Fn(Segment) -> Result<T, E> + Sync,
) -> Result<Vec<T>, E> {
    let files: Vec<SegmentFile> = read_catalog(dir)?
        .segments
        .par_iter()
        .map(|entry| SegmentFile::open(&dir.join(&entry.file), paths))
        .collect::<Result<_, _>>()?;
    let batches: Vec<(&SegmentFile, usize)> =
        files.iter().flat_map(|file| (0..file.batches()).map(move |index| (file, index))).collect();
    batches.into_par_iter().map(|(file, index)| visit(file.read(index)?)).collect()
}

/// Loads gzipped NDJSON files into a new table in `dir`. Files load in
/// parallel, and each file becomes segments of at most `SEGMENT_ROWS` lines.
pub fn load(
    dir: &FsPath,
    inputs: &[PathBuf],
    invalid: InvalidLines,
) -> Result<LoadReport, StoreError> {
    fs_err::create_dir_all(dir)?;
    let next = AtomicUsize::new(0);
    let loaded: Vec<Vec<Loaded>> = inputs
        .par_iter()
        .map(|input| load_file(dir, input, invalid, &next))
        .collect::<Result<_, _>>()?;
    let mut loaded: Vec<Loaded> = loaded.into_iter().flatten().collect();
    loaded.sort_by(|a, b| a.entry.file.cmp(&b.entry.file));
    let columns: BTreeSet<&String> = loaded.iter().flat_map(|loaded| &loaded.columns).collect();
    let report = LoadReport {
        rows: loaded.iter().map(|loaded| loaded.entry.rows).sum(),
        skipped_lines: loaded.iter().map(|loaded| loaded.skipped).sum(),
        segments: loaded.len(),
        columns: columns.len(),
        bytes: 0,
    };
    let catalog = Catalog {
        segments: loaded.iter().map(|loaded| loaded.entry.clone()).collect(),
        skipped_lines: report.skipped_lines,
    };
    write_catalog(dir, &catalog)?;
    let bytes = loaded.iter().map(|loaded| loaded.bytes).sum::<u64>()
        + fs_err::metadata(dir.join(CATALOG))?.len();
    Ok(LoadReport { bytes, ..report })
}

struct Loaded {
    entry: SegmentEntry,
    skipped: usize,
    bytes: u64,
    columns: Vec<String>,
}

fn load_file(
    dir: &FsPath,
    input: &FsPath,
    invalid: InvalidLines,
    next: &AtomicUsize,
) -> Result<Vec<Loaded>, StoreError> {
    let mut text = Vec::new();
    MultiGzDecoder::new(BufReader::new(fs_err::File::open(input)?)).read_to_end(&mut text)?;
    let lines = split_lines(&text);
    let mut loaded = Vec::new();
    for (index, chunk) in lines.chunks(SEGMENT_ROWS).enumerate() {
        let built = Segment::build(chunk, index * SEGMENT_ROWS + 1, invalid)
            .map_err(|source| StoreError::Shred { input: input.to_owned(), source })?;
        let file = format!("segment-{:06}.bdb", next.fetch_add(1, Ordering::Relaxed));
        let bytes = write_segment(&built.segment, &dir.join(&file))?;
        loaded.push(Loaded {
            entry: SegmentEntry { file, rows: built.segment.rows() },
            skipped: built.skipped,
            bytes,
            columns: built.segment.columns().iter().map(Column::name).collect(),
        });
    }
    Ok(loaded)
}

/// The lines of `text`, borrowed. A final newline ends the last line rather
/// than starting an empty one, and a `\r` before a newline stays, as JSON
/// whitespace.
fn split_lines(text: &[u8]) -> Vec<&[u8]> {
    let mut lines = Vec::new();
    let mut start = 0;
    for end in memchr::memchr_iter(b'\n', text) {
        lines.push(&text[start..end]);
        start = end + 1;
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod encryption_tests {
    use super::*;

    #[test]
    fn encrypted_segments_and_catalogs_preserve_projection() {
        let dir = tempfile::tempdir().unwrap();
        let key = ClusterKey::from_bytes(&[7; 32]).unwrap();
        let lines = vec![r#"{"n":42,"secret":"columnar-confidential-value"}"#.to_owned(); 200];
        let segment = Segment::build(&lines, 1, InvalidLines::Reject).unwrap().segment;
        let path = dir.path().join("segment.bdb");
        write_segment_with_key(&segment, &path, Some(&key)).unwrap();
        let read = read_segment_with_key(&path, None, Some(&key)).unwrap();
        assert_eq!(read.rows(), 200);
        for (actual, expected) in read.columns().iter().zip(segment.columns()) {
            assert_eq!(actual.array.to_data(), expected.array.to_data());
        }
        let projected =
            read_segment_with_key(&path, Some(&[vec!["n".into()]]), Some(&key)).unwrap();
        assert_eq!(projected.columns().len(), 1);
        assert!(read_segment(&path, None).is_err());
        let catalog = Catalog {
            segments: vec![SegmentEntry { file: "segment.bdb".into(), rows: 200 }],
            skipped_lines: 0,
        };
        write_catalog_with_key(dir.path(), &catalog, Some(&key)).unwrap();
        assert_eq!(read_catalog_with_key(dir.path(), Some(&key)).unwrap().segments[0].rows, 200);
        assert!(read_catalog(dir.path()).is_err());
        for path in [path, dir.path().join(CATALOG)] {
            let mut raw = fs_err::read(&path).unwrap();
            assert!(!raw.windows(27).any(|bytes| bytes == b"columnar-confidential-value"));
            raw[basisdb_crypto::HEADER_LEN + 5] ^= 1;
            fs_err::write(&path, raw).unwrap();
        }
        assert!(read_segment_with_key(&dir.path().join("segment.bdb"), None, Some(&key)).is_err());
        assert!(read_catalog_with_key(dir.path(), Some(&key)).is_err());
    }
}

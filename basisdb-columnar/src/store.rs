//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Segment files and the catalog that lists them.
//!
//! A segment is one Arrow IPC file with zstd, `segment-NNNNNN.arrow`, holding
//! record batches of `BATCH_ROWS` rows that share the segment's dictionaries.
//! `catalog.json` lists the segments and their row counts.

use std::collections::BTreeSet;
use std::io::{BufReader, BufWriter, Read};
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use arrow_array::{RecordBatch, RecordBatchOptions};
use arrow_ipc::CompressionType;
use arrow_ipc::writer::{FileWriter, IpcWriteOptions};
use arrow_schema::{ArrowError, Field, Schema};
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
    #[error("{file} is not a readable Arrow IPC file: {reason}.")]
    Ipc { file: PathBuf, reason: String },
    #[error("{file} holds no record batch, and a segment file holds at least one.")]
    NoBatches { file: PathBuf },
}

/// Writes one segment file and returns its size in bytes.
pub fn write_segment(segment: &Segment, file: &FsPath) -> Result<u64, StoreError> {
    let fields: Vec<Field> = segment
        .columns()
        .iter()
        .map(|column| Field::new(column.name(), column.array.data_type().clone(), true))
        .collect();
    let schema = Arc::new(Schema::new(fields));
    let arrays = segment.columns().iter().map(|column| Arc::clone(&column.array)).collect();
    let options = RecordBatchOptions::new().with_row_count(Some(segment.rows()));
    let batch = RecordBatch::try_new_with_options(Arc::clone(&schema), arrays, &options)?;
    let options = IpcWriteOptions::default().try_with_compression(Some(CompressionType::ZSTD))?;
    let out = BufWriter::new(fs_err::File::create(file)?);
    let mut writer = FileWriter::try_new_with_options(out, &schema, options)?;
    // Slices share their dictionaries' values, so each is written once.
    for start in (0..segment.rows().max(1)).step_by(BATCH_ROWS) {
        writer.write(&batch.slice(start, BATCH_ROWS.min(segment.rows() - start)))?;
    }
    writer.finish()?;
    Ok(fs_err::metadata(file)?.len())
}

/// Reads one segment file whole. With `paths`, reads only the columns at
/// those paths, of every type, and leaves the other columns' bytes unread.
pub fn read_segment(file: &FsPath, paths: Option<&[Path]>) -> Result<Segment, StoreError> {
    let file = SegmentFile::open(file, paths)?;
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
        let mut keys = Vec::new();
        let mut bad_name = None;
        let reader = BatchReader::open(file, |field| {
            let Some((path, ty)) = parse_column_name(field.name()) else {
                bad_name.get_or_insert_with(|| field.name().clone());
                return false;
            };
            let wanted = paths.is_none_or(|paths| paths.contains(&path));
            if wanted {
                keys.push((path, ty));
            }
            wanted
        })?;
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
    Ok(serde_json::from_slice(&fs_err::read(dir.join(CATALOG))?)?)
}

/// Replaces the catalog in `dir`. It lands under a temporary name first, so a
/// crash leaves the old catalog or the new one, never part of either.
pub fn write_catalog(dir: &FsPath, catalog: &Catalog) -> Result<(), StoreError> {
    let temp = dir.join(format!("{CATALOG}.tmp"));
    fs_err::write(&temp, serde_json::to_vec_pretty(catalog)?)?;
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
        let file = format!("segment-{:06}.arrow", next.fetch_add(1, Ordering::Relaxed));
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

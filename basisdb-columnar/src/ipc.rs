//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Reading only some columns of an Arrow IPC file.
//!
//! Arrow's `FileReader` reads a record batch's whole body, every column,
//! before it decodes the projected ones. This reader reads the footer, the
//! dictionaries the projected columns use and the byte ranges of their
//! buffers, then hands Arrow's `FileDecoder` a body in which only those
//! ranges are filled. The decoder skips every other buffer, and the rest of
//! the body stays zero pages the process never touches.

use std::collections::HashSet;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arrow_array::RecordBatch;
use arrow_buffer::Buffer;
use arrow_ipc::convert::try_fb_to_schema;
use arrow_ipc::reader::{FileDecoder, read_footer_length};
use arrow_ipc::{Block, Footer, Message, root_as_footer, root_as_message};
use arrow_schema::{ArrowError, DataType, Field, Schema};

use crate::store::StoreError;

/// The footer length and the `ARROW1` magic end every IPC file.
const FOOTER_TAIL: usize = 10;

/// Marks an encapsulated message whose length follows in the next 4 bytes.
const CONTINUATION_MARKER: [u8; 4] = [0xff; 4];

/// The projected columns of one IPC file's record batches, each decoded on
/// demand.
pub(crate) struct BatchReader {
    path: PathBuf,
    file: fs_err::File,
    schema: Arc<Schema>,
    projection: Vec<usize>,
    decoder: FileDecoder,
    blocks: Vec<Block>,
}

impl BatchReader {
    /// Reads the footer of `path` and the dictionaries of the columns
    /// `choose` accepts. The file holds at least one record batch.
    pub(crate) fn open(
        path: &Path,
        mut choose: impl FnMut(&Field) -> bool,
    ) -> Result<Self, StoreError> {
        let corrupt = |reason: String| StoreError::Ipc { file: path.to_owned(), reason };
        let file = fs_err::File::open(path)?;
        let footer_bytes = read_footer(&file).map_err(|error| error.into_store(path))?;
        let footer = root_as_footer(&footer_bytes).map_err(|error| corrupt(error.to_string()))?;
        let fb_schema =
            footer.schema().ok_or_else(|| corrupt("its footer has no schema".into()))?;
        let schema = Arc::new(try_fb_to_schema(fb_schema)?);
        let projection: Vec<usize> =
            (0..schema.fields().len()).filter(|&index| choose(&schema.fields()[index])).collect();
        let decoder =
            decoder(&file, &footer, &schema, &projection).map_err(|error| match error {
                Decode::Read(error) => error.into_store(path),
                Decode::Arrow(error) => StoreError::Arrow(error),
            })?;
        let blocks: Vec<Block> = footer.recordBatches().into_iter().flatten().copied().collect();
        if blocks.is_empty() {
            return Err(StoreError::NoBatches { file: path.to_owned() });
        }
        Ok(Self { path: path.to_owned(), file, schema, projection, decoder, blocks })
    }

    pub(crate) fn batches(&self) -> usize {
        self.blocks.len()
    }

    /// Reads and decodes batch `index`, with only the projected columns.
    pub(crate) fn read(&self, index: usize) -> Result<RecordBatch, StoreError> {
        let block = &self.blocks[index];
        let body = read_columns(&self.file, block, &self.schema, &self.projection)
            .map_err(|error| error.into_store(&self.path))?;
        self.decoder
            .read_record_batch(block, &body)?
            .ok_or(StoreError::NoBatches { file: self.path.clone() })
    }
}

/// The footer's bytes.
fn read_footer(file: &fs_err::File) -> Result<Vec<u8>, Read> {
    let length = file.metadata()?.len();
    let tail_at = length
        .checked_sub(FOOTER_TAIL as u64)
        .ok_or(Read::Corrupt("it is shorter than an IPC footer".into()))?;
    let mut tail = [0; FOOTER_TAIL];
    file.file().read_exact_at(&mut tail, tail_at)?;
    let footer_length =
        read_footer_length(tail).map_err(|error| Read::Corrupt(error.to_string()))?;
    let footer_at = tail_at
        .checked_sub(footer_length as u64)
        .ok_or(Read::Corrupt("its footer is longer than the file".into()))?;
    Ok(read(file, footer_at, footer_length)?)
}

enum Decode {
    Read(Read),
    Arrow(ArrowError),
}

impl From<Read> for Decode {
    fn from(error: Read) -> Self {
        Self::Read(error)
    }
}

impl From<ArrowError> for Decode {
    fn from(error: ArrowError) -> Self {
        Self::Arrow(error)
    }
}

/// A decoder of the projected columns, holding the dictionaries they use,
/// which every batch of the file shares.
fn decoder(
    file: &fs_err::File,
    footer: &Footer<'_>,
    schema: &Arc<Schema>,
    projection: &[usize],
) -> Result<FileDecoder, Decode> {
    let fb_fields = footer
        .schema()
        .and_then(|schema| schema.fields())
        .ok_or(Read::Corrupt("its schema has no fields".into()))?;
    let dictionaries: HashSet<i64> = projection
        .iter()
        .filter_map(|&index| fb_fields.get(index).dictionary())
        .map(|encoding| encoding.id())
        .collect();
    let mut decoder =
        FileDecoder::new(Arc::clone(schema), footer.version()).with_projection(projection.to_vec());
    for block in footer.dictionaries().into_iter().flatten() {
        let (offset, metadata, body) =
            extent(block).ok_or(Read::Corrupt("a block is negative".into()))?;
        let id = message(&read(file, offset, metadata).map_err(Read::Io)?)
            .map_err(Read::Corrupt)?
            .header_as_dictionary_batch()
            .ok_or(Read::Corrupt("a dictionary block holds no dictionary".into()))?
            .id();
        if dictionaries.contains(&id) {
            let bytes = read(file, offset, metadata + body).map_err(Read::Io)?;
            decoder.read_dictionary(block, &Buffer::from_vec(bytes))?;
        }
    }
    Ok(decoder)
}

enum Read {
    Io(std::io::Error),
    Corrupt(String),
}

impl Read {
    fn into_store(self, file: &Path) -> StoreError {
        match self {
            Self::Io(error) => StoreError::Io(error),
            Self::Corrupt(reason) => StoreError::Ipc { file: file.to_owned(), reason },
        }
    }
}

impl From<std::io::Error> for Read {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

/// A block's file offset, metadata length and body length.
fn extent(block: &Block) -> Option<(u64, usize, usize)> {
    Some((
        u64::try_from(block.offset()).ok()?,
        usize::try_from(block.metaDataLength()).ok()?,
        usize::try_from(block.bodyLength()).ok()?,
    ))
}

fn read(file: &fs_err::File, offset: u64, length: usize) -> std::io::Result<Vec<u8>> {
    let mut bytes = vec![0; length];
    file.file().read_exact_at(&mut bytes, offset)?;
    Ok(bytes)
}

fn message(metadata: &[u8]) -> Result<Message<'_>, String> {
    let flatbuffer = match metadata.get(..CONTINUATION_MARKER.len()) {
        Some(marker) if marker == CONTINUATION_MARKER => metadata.get(8..),
        _ => metadata.get(4..),
    };
    root_as_message(flatbuffer.ok_or("a message is truncated")?).map_err(|error| error.to_string())
}

/// The buffers each column type has in an IPC record batch, per the Arrow
/// columnar format: validity and values, plus offsets for strings. A
/// dictionary column's batch holds its validity and keys.
fn buffer_count(data_type: &DataType) -> Option<usize> {
    match data_type {
        DataType::Boolean | DataType::Int64 | DataType::Float64 | DataType::Dictionary(..) => {
            Some(2)
        }
        DataType::Utf8 => Some(3),
        _ => None,
    }
}

/// The batch's metadata and the projected columns' buffers, at their places
/// in an otherwise unread block.
fn read_columns(
    file: &fs_err::File,
    block: &Block,
    schema: &Schema,
    projection: &[usize],
) -> Result<Buffer, Read> {
    let (offset, metadata, body) =
        extent(block).ok_or(Read::Corrupt("a block is negative".into()))?;
    // vec! of zeros allocates with calloc, whose fresh pages are zero
    // without being touched, so unread columns cost no memory traffic.
    let mut bytes = vec![0; metadata + body];
    file.file().read_exact_at(&mut bytes[..metadata], offset)?;
    let ranges = buffer_ranges(&bytes[..metadata], schema, projection)?;
    for (start, length) in ranges {
        let range = bytes
            .get_mut(metadata + start..metadata + start + length)
            .ok_or(Read::Corrupt("a buffer lies outside its block".into()))?;
        file.file().read_exact_at(range, offset + (metadata + start) as u64)?;
    }
    Ok(Buffer::from_vec(bytes))
}

/// The body ranges of the projected columns' buffers.
fn buffer_ranges(
    metadata: &[u8],
    schema: &Schema,
    projection: &[usize],
) -> Result<Vec<(usize, usize)>, Read> {
    let batch = message(metadata)
        .map_err(Read::Corrupt)?
        .header_as_record_batch()
        .ok_or(Read::Corrupt("the record batch block holds no record batch".into()))?;
    let buffers = batch.buffers().ok_or(Read::Corrupt("the record batch has no buffers".into()))?;
    let mut first = Vec::with_capacity(schema.fields().len());
    let mut next = 0;
    for field in schema.fields() {
        let count = buffer_count(field.data_type()).ok_or_else(|| {
            Read::Corrupt(format!("column {:?} has type {}", field.name(), field.data_type()))
        })?;
        first.push((next, count));
        next += count;
    }
    let mut ranges = Vec::new();
    for &column in projection {
        let (start, count) = first[column];
        for index in start..start + count {
            if index >= buffers.len() {
                return Err(Read::Corrupt("the batch has fewer buffers than its schema".into()));
            }
            let buffer = buffers.get(index);
            let range =
                usize::try_from(buffer.offset()).ok().zip(usize::try_from(buffer.length()).ok());
            ranges.push(range.ok_or(Read::Corrupt("a buffer is negative".into()))?);
        }
    }
    Ok(ranges)
}

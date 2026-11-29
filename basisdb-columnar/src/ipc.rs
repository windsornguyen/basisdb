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
use std::path::Path;
use std::sync::Arc;

use arrow_array::RecordBatch;
use arrow_buffer::Buffer;
use arrow_ipc::convert::try_fb_to_schema;
use arrow_ipc::reader::{FileDecoder, read_footer_length};
use arrow_ipc::{Block, Message, root_as_footer, root_as_message};
use arrow_schema::{DataType, Field, Schema};

use crate::store::StoreError;

/// The footer length and the `ARROW1` magic end every IPC file.
const FOOTER_TAIL: usize = 10;

/// Marks an encapsulated message whose length follows in the next 4 bytes.
const CONTINUATION_MARKER: [u8; 4] = [0xff; 4];

/// Reads the single record batch of `path`, with only the columns `choose`
/// accepts, in file order.
pub(crate) fn read_projected(
    path: &Path,
    mut choose: impl FnMut(&Field) -> bool,
) -> Result<RecordBatch, StoreError> {
    let corrupt = |reason: String| StoreError::Ipc { file: path.to_owned(), reason };
    let file = fs_err::File::open(path)?;
    let length = file.metadata()?.len();
    let tail_at = length
        .checked_sub(FOOTER_TAIL as u64)
        .ok_or_else(|| corrupt("it is shorter than an IPC footer".into()))?;
    let mut tail = [0; FOOTER_TAIL];
    file.file().read_exact_at(&mut tail, tail_at)?;
    let footer_length = read_footer_length(tail)?;
    let footer_at = tail_at
        .checked_sub(footer_length as u64)
        .ok_or_else(|| corrupt("its footer is longer than the file".into()))?;
    let footer_bytes = read(&file, footer_at, footer_length)?;
    let footer = root_as_footer(&footer_bytes).map_err(|error| corrupt(error.to_string()))?;
    let fb_schema = footer.schema().ok_or_else(|| corrupt("its footer has no schema".into()))?;
    let fb_fields = fb_schema.fields().ok_or_else(|| corrupt("its schema has no fields".into()))?;
    let schema = Arc::new(try_fb_to_schema(fb_schema)?);
    let projection: Vec<usize> =
        (0..schema.fields().len()).filter(|&index| choose(&schema.fields()[index])).collect();
    let dictionaries: HashSet<i64> = projection
        .iter()
        .filter_map(|&index| fb_fields.get(index).dictionary())
        .map(|encoding| encoding.id())
        .collect();
    let mut decoder =
        FileDecoder::new(Arc::clone(&schema), footer.version()).with_projection(projection.clone());
    for block in footer.dictionaries().into_iter().flatten() {
        let (offset, metadata, body) =
            extent(block).ok_or_else(|| corrupt("a block is negative".into()))?;
        let id = message(&read(&file, offset, metadata)?)
            .map_err(&corrupt)?
            .header_as_dictionary_batch()
            .ok_or_else(|| corrupt("a dictionary block holds no dictionary".into()))?
            .id();
        if dictionaries.contains(&id) {
            decoder
                .read_dictionary(block, &Buffer::from_vec(read(&file, offset, metadata + body)?))?;
        }
    }
    let batches = footer.recordBatches().map_or(0, |blocks| blocks.len());
    let block = match footer.recordBatches() {
        Some(blocks) if batches == 1 => blocks.get(0),
        _ => return Err(StoreError::Batches { file: path.to_owned(), batches }),
    };
    let body = read_columns(&file, block, &schema, &projection).map_err(|error| match error {
        Read::Io(error) => StoreError::Io(error),
        Read::Corrupt(reason) => corrupt(reason),
    })?;
    decoder
        .read_record_batch(block, &body)?
        .ok_or(StoreError::Batches { file: path.to_owned(), batches: 0 })
}

enum Read {
    Io(std::io::Error),
    Corrupt(String),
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

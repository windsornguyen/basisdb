//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Projected segment reads with independent integer and zstd IPC buffers.

use basisdb_crypto::{ClusterKey, Reader, Writer};
use std::io::{BufWriter, Cursor, Write};
#[cfg(test)]
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arrow_array::cast::AsArray;
use arrow_array::types::{Int32Type, Int64Type};
use arrow_array::{
    Array, ArrayRef, DictionaryArray, Int32Array, Int64Array, RecordBatch, RecordBatchOptions,
};
use arrow_buffer::{BooleanBuffer, NullBuffer};
use arrow_ipc::CompressionType;
use arrow_ipc::reader::FileReader;
use arrow_ipc::writer::{FileWriter, IpcWriteOptions};
use arrow_schema::{DataType, Field, Schema};
use serde::{Deserialize, Serialize};

use crate::packing::{self, Encoding};
use crate::segment::{SEGMENT_ROWS, Segment};
use crate::store::{BATCH_ROWS, StoreError};

const MAGIC: &[u8; 8] = b"BDBCOL\0\0";

#[derive(Clone, Copy, Serialize, Deserialize)]
struct Extent {
    offset: u64,
    length: usize,
}

#[derive(Serialize, Deserialize)]
enum Kind {
    Int(Encoding),
    Dictionary(Encoding, Extent),
    Ipc(DataType),
}

#[derive(Serialize, Deserialize)]
struct Column {
    name: String,
    kind: Kind,
    batches: Vec<Extent>,
}

impl Column {
    fn field(&self) -> Field {
        let ty = match &self.kind {
            Kind::Int(_) => DataType::Int64,
            Kind::Dictionary(..) => {
                DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8))
            }
            Kind::Ipc(ty) => ty.clone(),
        };
        Field::new(&self.name, ty, true)
    }
}

#[derive(Serialize, Deserialize)]
struct Footer {
    rows: usize,
    columns: Vec<Column>,
}

struct Output {
    writer: BufWriter<Writer>,
    offset: u64,
}

impl Output {
    fn append(&mut self, bytes: &[u8]) -> Result<Extent, StoreError> {
        let extent = Extent { offset: self.offset, length: bytes.len() };
        self.writer.write_all(bytes)?;
        self.offset += bytes.len() as u64;
        Ok(extent)
    }
}

pub(crate) fn write_segment(
    segment: &Segment,
    path: &Path,
    key: Option<&ClusterKey>,
) -> Result<u64, StoreError> {
    let mut out = Output { writer: BufWriter::new(Writer::create(path, key)?), offset: 0 };
    out.append(MAGIC)?;
    let mut columns = Vec::new();
    for column in segment.columns() {
        let array = &column.array;
        let (kind, values, width) = match array.data_type() {
            DataType::Int64 => {
                let values: Vec<_> = array
                    .as_primitive::<Int64Type>()
                    .values()
                    .iter()
                    .map(|&value| u64::from_ne_bytes(value.to_ne_bytes()))
                    .collect();
                (Kind::Int(choose(&values, array, 8)), values, 8)
            }
            DataType::Dictionary(..) => {
                let dictionary = array.as_dictionary::<Int32Type>();
                let values: Vec<_> = dictionary
                    .keys()
                    .values()
                    .iter()
                    .map(|&value| u64::from(u32::from_ne_bytes(value.to_ne_bytes())))
                    .collect();
                let extent = out.append(&encode_ipc(dictionary.values())?)?;
                (Kind::Dictionary(choose(&values, array, 4), extent), values, 4)
            }
            ty => (Kind::Ipc(ty.clone()), Vec::new(), 0),
        };
        let mut batches = Vec::new();
        for start in (0..segment.rows().max(1)).step_by(BATCH_ROWS) {
            let rows = BATCH_ROWS.min(segment.rows() - start);
            let slice = array.slice(start, rows);
            let bytes = match kind {
                Kind::Int(encoding) | Kind::Dictionary(encoding, _) => {
                    let mut bytes = Vec::new();
                    bytes.push(u8::from(slice.null_count() > 0));
                    if slice.null_count() > 0 {
                        let mut bitmap = vec![0; rows.div_ceil(8)];
                        for row in 0..rows {
                            bitmap[row / 8] |= u8::from(slice.is_valid(row)) << (row % 8);
                        }
                        bytes.extend(bitmap);
                    }
                    let values = &values[start..start + rows];
                    let compact;
                    let values = if slice.null_count() > 0 {
                        compact = values
                            .iter()
                            .enumerate()
                            .filter_map(|(row, &value)| slice.is_valid(row).then_some(value))
                            .collect::<Vec<_>>();
                        &compact
                    } else {
                        values
                    };
                    bytes.extend(packing::encode(values, width, encoding));
                    bytes
                }
                Kind::Ipc(_) => encode_ipc(&slice)?,
            };
            batches.push(out.append(&bytes)?);
        }
        columns.push(Column { name: column.name(), kind, batches });
    }
    let footer = postcard::to_stdvec(&Footer { rows: segment.rows(), columns })
        .map_err(|error| corrupt(path, error.to_string()))?;
    out.append(&footer)?;
    out.append(&(footer.len() as u64).to_le_bytes())?;
    out.append(MAGIC)?;
    let file = out.writer.into_inner().map_err(std::io::IntoInnerError::into_error)?.finish()?;
    file.sync_all()?;
    Ok(file.metadata()?.len())
}

fn choose(values: &[u64], array: &ArrayRef, width: usize) -> Encoding {
    if array.null_count() == 0 {
        packing::choose(&values.chunks(BATCH_ROWS), width)
    } else {
        let batches: Vec<Vec<_>> = values
            .chunks(BATCH_ROWS)
            .enumerate()
            .map(|(batch, values)| {
                values
                    .iter()
                    .enumerate()
                    .filter_map(|(row, &value)| {
                        array.is_valid(batch * BATCH_ROWS + row).then_some(value)
                    })
                    .collect()
            })
            .collect();
        packing::choose(&batches.iter().map(Vec::as_slice), width)
    }
}

fn encode_ipc(array: &ArrayRef) -> Result<Vec<u8>, StoreError> {
    let schema = Arc::new(Schema::new(vec![Field::new("values", array.data_type().clone(), true)]));
    let batch = RecordBatch::try_new(Arc::clone(&schema), vec![Arc::clone(array)])?;
    let options = IpcWriteOptions::default().try_with_compression(Some(CompressionType::ZSTD))?;
    let mut bytes = Vec::new();
    let mut writer = FileWriter::try_new_with_options(&mut bytes, &schema, options)?;
    writer.write(&batch)?;
    writer.finish()?;
    drop(writer);
    Ok(bytes)
}

fn decode_ipc(bytes: Vec<u8>, path: &Path) -> Result<ArrayRef, StoreError> {
    let mut reader = FileReader::try_new(Cursor::new(bytes), None)?;
    let batch =
        reader.next().transpose()?.ok_or_else(|| corrupt(path, "an IPC buffer has no batch"))?;
    if batch.num_columns() != 1 || reader.next().is_some() {
        return Err(corrupt(path, "an IPC buffer must hold one column and batch"));
    }
    Ok(Arc::clone(batch.column(0)))
}

struct Projected {
    column: usize,
    dictionary: Option<ArrayRef>,
}

pub(crate) struct BatchReader {
    path: PathBuf,
    file: Reader,
    footer: Footer,
    end: u64,
    projection: Vec<Projected>,
    schema: Arc<Schema>,
}

impl BatchReader {
    #[cfg(test)]
    pub(crate) fn open(
        path: &Path,
        choose: impl FnMut(&Field) -> bool,
    ) -> Result<Self, StoreError> {
        Self::open_encrypted(path, choose, None)
    }

    pub(crate) fn open_encrypted(
        path: &Path,
        mut choose: impl FnMut(&Field) -> bool,
        key: Option<&ClusterKey>,
    ) -> Result<Self, StoreError> {
        let file = Reader::open(path, key)?;
        let length = file.len();
        let tail_at =
            length.checked_sub(16).ok_or_else(|| corrupt(path, "a segment is truncated"))?;
        let tail = read(&file, Extent { offset: tail_at, length: 16 }, length, path)?;
        if &tail[8..] != MAGIC
            || read(&file, Extent { offset: 0, length: 8 }, length, path)? != MAGIC
        {
            return Err(corrupt(path, "a segment has invalid magic"));
        }
        let mut size = [0; 8];
        size.copy_from_slice(&tail[..8]);
        let size = u64::from_le_bytes(size);
        let end = tail_at
            .checked_sub(size)
            .filter(|&end| end >= 8)
            .ok_or_else(|| corrupt(path, "a footer lies outside its segment"))?;
        let footer_bytes = read(
            &file,
            Extent {
                offset: end,
                length: usize::try_from(size).map_err(|error| corrupt(path, error.to_string()))?,
            },
            tail_at,
            path,
        )?;
        let footer: Footer = postcard::from_bytes(&footer_bytes)
            .map_err(|error| corrupt(path, error.to_string()))?;
        if footer.rows > SEGMENT_ROWS {
            return Err(corrupt(path, "a segment exceeds its row limit"));
        }
        let batches = footer.rows.div_ceil(BATCH_ROWS).max(1);
        let mut projection = Vec::new();
        let mut fields = Vec::new();
        for (index, column) in footer.columns.iter().enumerate() {
            if column.batches.len() != batches {
                return Err(corrupt(path, "a column has the wrong batch count"));
            }
            let field = column.field();
            if choose(&field) {
                let dictionary = match column.kind {
                    Kind::Dictionary(_, extent) => {
                        let array = decode_ipc(read(&file, extent, end, path)?, path)?;
                        if array.data_type() != &DataType::Utf8 {
                            return Err(corrupt(path, "a dictionary does not hold strings"));
                        }
                        Some(array)
                    }
                    _ => None,
                };
                fields.push(field);
                projection.push(Projected { column: index, dictionary });
            }
        }
        Ok(Self {
            path: path.to_owned(),
            file,
            footer,
            end,
            projection,
            schema: Arc::new(Schema::new(fields)),
        })
    }

    pub(crate) fn batches(&self) -> usize {
        self.footer.rows.div_ceil(BATCH_ROWS).max(1)
    }

    pub(crate) fn read(&self, index: usize) -> Result<RecordBatch, StoreError> {
        if index >= self.batches() {
            return Err(corrupt(&self.path, "a batch index is out of range"));
        }
        let rows = BATCH_ROWS.min(self.footer.rows - index * BATCH_ROWS);
        let mut arrays: Vec<ArrayRef> = Vec::new();
        for projected in &self.projection {
            let column = &self.footer.columns[projected.column];
            let bytes = read(&self.file, column.batches[index], self.end, &self.path)?;
            let array: ArrayRef = match column.kind {
                Kind::Ipc(_) => decode_ipc(bytes, &self.path)?,
                Kind::Int(encoding) | Kind::Dictionary(encoding, _) => {
                    let (values, nulls) = decode_integers(
                        &bytes,
                        rows,
                        if projected.dictionary.is_some() { 4 } else { 8 },
                        encoding,
                    )
                    .map_err(|reason| corrupt(&self.path, reason))?;
                    if let Some(dictionary) = &projected.dictionary {
                        let keys = values
                            .into_iter()
                            .map(i32::try_from)
                            .collect::<Result<Vec<_>, _>>()
                            .map_err(|error| corrupt(&self.path, error.to_string()))?;
                        Arc::new(DictionaryArray::<Int32Type>::try_new(
                            Int32Array::new(keys.into(), nulls),
                            Arc::clone(dictionary),
                        )?)
                    } else {
                        let values: Vec<_> = values
                            .into_iter()
                            .map(|value| i64::from_ne_bytes(value.to_ne_bytes()))
                            .collect();
                        Arc::new(Int64Array::new(values.into(), nulls))
                    }
                }
            };
            if array.len() != rows || array.data_type() != column.field().data_type() {
                return Err(corrupt(&self.path, "a decoded column has the wrong length or type"));
            }
            arrays.push(array);
        }
        Ok(RecordBatch::try_new_with_options(
            Arc::clone(&self.schema),
            arrays,
            &RecordBatchOptions::new().with_row_count(Some(rows)),
        )?)
    }
}

fn decode_integers(
    bytes: &[u8],
    rows: usize,
    width: usize,
    encoding: Encoding,
) -> Result<(Vec<u64>, Option<NullBuffer>), String> {
    let (&tag, mut bytes) = bytes.split_first().ok_or("an integer buffer has no validity tag")?;
    let nulls = match tag {
        0 => None,
        1 => {
            let (bitmap, rest) =
                bytes.split_at_checked(rows.div_ceil(8)).ok_or("a validity bitmap is truncated")?;
            bytes = rest;
            Some(NullBuffer::new(BooleanBuffer::new(bitmap.to_vec().into(), 0, rows)))
        }
        _ => return Err("an integer buffer has an invalid validity tag".into()),
    };
    let count = nulls.as_ref().map_or(rows, |nulls| rows - nulls.null_count());
    let values = packing::decode(bytes, count, width, encoding)?;
    let values = if let Some(nulls) = &nulls {
        let mut compact = values.into_iter();
        (0..rows)
            .map(|row| if nulls.is_valid(row) { compact.next().unwrap_or(0) } else { 0 })
            .collect()
    } else {
        values
    };
    Ok((values, nulls))
}

fn read(file: &Reader, extent: Extent, end: u64, path: &Path) -> Result<Vec<u8>, StoreError> {
    if extent.offset.checked_add(extent.length as u64).is_none_or(|last| last > end) {
        return Err(corrupt(path, "a buffer lies outside its segment"));
    }
    let mut bytes = vec![0; extent.length];
    file.read_exact_at(&mut bytes, extent.offset)?;
    Ok(bytes)
}

fn corrupt(path: &Path, reason: impl Into<String>) -> StoreError {
    StoreError::Ipc { file: path.to_owned(), reason: reason.into() }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "a failed operation fails the test")]
    use super::*;
    use crate::segment::{Column as SegmentColumn, ScalarType};
    use crate::store::read_segment;

    #[test]
    fn round_trips_empty_null_constant_and_extreme_columns() {
        for values in [
            vec![],
            vec![None; 129],
            vec![Some(i64::MIN); 129],
            vec![Some(i64::MIN), None, Some(i64::MAX), Some(-1), Some(0)],
        ] {
            let array: ArrayRef = Arc::new(Int64Array::from(values));
            let segment = Segment::from_columns(
                array.len(),
                vec![SegmentColumn {
                    path: vec!["n".into()],
                    ty: ScalarType::Int,
                    array: Arc::clone(&array),
                }],
            );
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("segment.bdb");
            write_segment(&segment, &path, None).unwrap();
            let read = read_segment(&path, None).unwrap();
            assert_eq!(read.columns()[0].array.to_data(), array.to_data());
        }
        for rows in [0, 13, BATCH_ROWS + 1] {
            let segment = Segment::from_columns(rows, vec![]);
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("segment.bdb");
            write_segment(&segment, &path, None).unwrap();
            assert_eq!(read_segment(&path, None).unwrap().rows(), rows);
        }
    }

    #[test]
    fn projection_does_not_decode_unselected_buffers() {
        let lines = [r#"{"a":1,"b":2}"#, r#"{"a":3,"b":4}"#];
        let segment =
            Segment::build(&lines, 1, crate::segment::InvalidLines::Reject).unwrap().segment;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("segment.bdb");
        write_segment(&segment, &path, None).unwrap();
        let reader = BatchReader::open(&path, |_| true).unwrap();
        let extent = reader.footer.columns[1].batches[0];
        let file = fs_err::OpenOptions::new().write(true).open(&path).unwrap();
        file.file().write_all_at(&[255], extent.offset).unwrap();
        let projected = read_segment(&path, Some(&[vec!["a".into()]])).unwrap();
        assert_eq!(projected.columns().len(), 1);
        assert!(read_segment(&path, None).is_err());
    }

    #[test]
    fn rejects_truncated_footer_and_invalid_integer_width() {
        assert!(packing::decode(&[0; 9], 128, 8, Encoding::Packed).is_err());
        let mut bad = vec![0; 10];
        bad[8] = 33;
        assert!(packing::decode(&bad, 128, 8, Encoding::Packed).is_err());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("segment.bdb");
        for bytes in [vec![], MAGIC.to_vec(), vec![0; 20]] {
            fs_err::write(&path, bytes).unwrap();
            assert!(BatchReader::open(&path, |_| true).is_err());
        }
    }
}

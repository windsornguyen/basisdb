//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Shredding JSON documents into typed columns, one segment at a time.
//!
//! Every scalar leaf becomes a column keyed by its path and its type, so one
//! path with values of several types has several columns, like `ClickHouse`'s
//! `Variant`. An array is not shredded: it is kept as JSON text in a column of
//! type `Json` at the array's path.

use std::sync::Arc;

use arrow_array::builder::{BooleanBuilder, Float64Builder, Int64Builder, StringBuilder};
use arrow_array::{Array, ArrayRef, DictionaryArray, Int32Array, StringArray};
use hashbrown::HashMap;
use rayon::prelude::*;
use sonic_rs::{JsonContainerTrait, JsonType, JsonValueTrait, Value};

use crate::plan::Path;

/// The most rows one segment holds.
pub const SEGMENT_ROWS: usize = 1 << 20;

/// Lines are parsed in parallel this many at a time, which bounds the parsed
/// documents held in memory.
const PARSE_BATCH: usize = 1 << 16;

/// Joins path components in column names. JSON keys rarely contain it, and a
/// key that does is rejected rather than renamed.
pub const PATH_SEPARATOR: char = '\u{1f}';

/// The type of one column's values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ScalarType {
    Bool,
    Int,
    Float,
    Str,
    /// The JSON text of an array.
    Json,
}

impl ScalarType {
    const ALL: [Self; 5] = [Self::Bool, Self::Int, Self::Float, Self::Str, Self::Json];

    pub fn suffix(self) -> &'static str {
        match self {
            Self::Bool => "bool",
            Self::Int => "int",
            Self::Float => "float",
            Self::Str => "str",
            Self::Json => "json",
        }
    }

    pub fn from_suffix(suffix: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|ty| ty.suffix() == suffix)
    }
}

/// One shredded column: every row of the segment, `Null` where the document
/// has no value of this type at this path.
#[derive(Debug, Clone)]
pub struct Column {
    pub path: Path,
    pub ty: ScalarType,
    pub array: ArrayRef,
}

impl Column {
    /// The column's name in a segment file: each path component followed by
    /// the separator, then the type suffix.
    pub fn name(&self) -> String {
        column_name(&self.path, self.ty)
    }
}

pub(crate) fn column_name(path: &[String], ty: ScalarType) -> String {
    let mut name = String::new();
    for key in path {
        name.push_str(key);
        name.push(PATH_SEPARATOR);
    }
    name.push_str(ty.suffix());
    name
}

/// Splits a column name back into its path and type.
pub(crate) fn parse_column_name(name: &str) -> Option<(Path, ScalarType)> {
    let (path, suffix) = name.rsplit_once(PATH_SEPARATOR)?;
    let ty = ScalarType::from_suffix(suffix)?;
    Some((path.split(PATH_SEPARATOR).map(str::to_owned).collect(), ty))
}

/// A failure to shred one line.
#[derive(Debug, thiserror::Error)]
pub enum ShredError {
    #[error("Line {line} is not a JSON document.")]
    Parse {
        line: usize,
        #[source]
        source: sonic_rs::Error,
    },
    #[error("Line {line} is a JSON value but not an object.")]
    NotAnObject { line: usize },
    #[error("Line {line} has a key containing U+001F, which separates path components.")]
    SeparatorInKey { line: usize },
    #[error("Line {line} has an object that names the same key twice.")]
    DuplicateKey { line: usize },
    #[error("A segment holds at most {SEGMENT_ROWS} rows, and {rows} were given.")]
    TooManyRows { rows: usize },
}

/// What to do with a line that is not a JSON object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvalidLines {
    Reject,
    /// Leave the line out and count it, as `ClickHouse` does with
    /// `input_format_allow_errors_ratio`.
    Skip,
}

/// A built segment and the number of lines it left out.
#[derive(Debug)]
pub struct Built {
    pub segment: Segment,
    pub skipped: usize,
}

/// A set of documents stored as columns, all of the same length.
#[derive(Debug, Clone)]
pub struct Segment {
    pub(crate) rows: usize,
    /// Sorted by path, then type.
    pub(crate) columns: Vec<Column>,
}

impl Segment {
    /// Parses one JSON object per line and shreds the documents into columns.
    /// `first_line` numbers the lines in errors.
    pub fn build<S: AsRef<[u8]> + Sync>(
        lines: &[S],
        first_line: usize,
        invalid: InvalidLines,
    ) -> Result<Built, ShredError> {
        if lines.len() > SEGMENT_ROWS {
            return Err(ShredError::TooManyRows { rows: lines.len() });
        }
        let mut shredder = Shredder::default();
        let mut rows = 0;
        let mut skipped = 0;
        for (batch, chunk) in lines.chunks(PARSE_BATCH).enumerate() {
            let documents: Vec<Result<Value, sonic_rs::Error>> =
                chunk.par_iter().map(|line| sonic_rs::from_slice(line.as_ref())).collect();
            for (index, document) in documents.into_iter().enumerate() {
                let line = first_line + batch * PARSE_BATCH + index;
                let object = match (document, invalid) {
                    (Ok(object), _) if object.is_object() => object,
                    (Ok(_) | Err(_), InvalidLines::Skip) => {
                        skipped += 1;
                        continue;
                    }
                    (Ok(_), InvalidLines::Reject) => return Err(ShredError::NotAnObject { line }),
                    (Err(source), InvalidLines::Reject) => {
                        return Err(ShredError::Parse { line, source });
                    }
                };
                shredder.object(&object, rows).map_err(|fault| match fault {
                    Fault::SeparatorInKey => ShredError::SeparatorInKey { line },
                    Fault::DuplicateKey => ShredError::DuplicateKey { line },
                })?;
                rows += 1;
            }
        }
        Ok(Built { segment: shredder.seal(rows), skipped })
    }

    pub(crate) fn from_columns(rows: usize, mut columns: Vec<Column>) -> Self {
        columns.sort_by(|a, b| (&a.path, a.ty).cmp(&(&b.path, b.ty)));
        Self { rows, columns }
    }

    pub fn rows(&self) -> usize {
        self.rows
    }

    pub fn columns(&self) -> &[Column] {
        &self.columns
    }

    /// The column for `path` holding values of type `ty`, if any row has one.
    pub fn column(&self, path: &[String], ty: ScalarType) -> Option<&ArrayRef> {
        self.columns
            .binary_search_by(|column| (column.path.as_slice(), column.ty).cmp(&(path, ty)))
            .ok()
            .map(|index| &self.columns[index].array)
    }
}

/// Why a document cannot be shredded.
enum Fault {
    SeparatorInKey,
    /// An object names one key twice. The reference interpreter keeps the
    /// last value, and a column holds one value per row, so the document is
    /// rejected rather than shredded to either.
    DuplicateKey,
}

/// The Arrow builders the shredder fills, one per scalar type.
trait LeafBuilder: Default {
    fn append_nulls(&mut self, count: usize);
    fn finish_array(&mut self) -> ArrayRef;
}

macro_rules! leaf_builder {
    ($($builder:ty),*) => {$(
        impl LeafBuilder for $builder {
            fn append_nulls(&mut self, count: usize) {
                <$builder>::append_nulls(self, count);
            }
            fn finish_array(&mut self) -> ArrayRef {
                Arc::new(self.finish())
            }
        }
    )*};
}

leaf_builder!(BooleanBuilder, Int64Builder, Float64Builder, StringBuilder);

/// A column under construction. `rows` counts the rows it covers, so a value
/// for a later row first pads the rows between with nulls.
struct Slot<B> {
    builder: B,
    rows: usize,
}

/// The columns of one type, keyed by the path prefix so a lookup allocates
/// nothing.
struct Columns<B> {
    slots: HashMap<String, Slot<B>>,
}

impl<B> Default for Columns<B> {
    fn default() -> Self {
        Self { slots: HashMap::new() }
    }
}

impl<B: LeafBuilder> Columns<B> {
    /// The builder for `prefix`, padded so its next value lands on `row`.
    fn at(&mut self, prefix: &str, row: usize) -> &mut B {
        let slot =
            self.slots.entry_ref(prefix).or_insert_with(|| Slot { builder: B::default(), rows: 0 });
        slot.builder.append_nulls(row - slot.rows);
        slot.rows = row + 1;
        &mut slot.builder
    }

    /// Pads every column to `rows` and finishes it. A prefix is the path's
    /// keys, each followed by the separator, so the path is its pieces.
    fn finish(self, ty: ScalarType, rows: usize, columns: &mut Vec<Column>) {
        for (prefix, mut slot) in self.slots {
            slot.builder.append_nulls(rows - slot.rows);
            let keys = prefix.strip_suffix(PATH_SEPARATOR).unwrap_or(&prefix);
            let path = keys.split(PATH_SEPARATOR).map(str::to_owned).collect();
            columns.push(Column { path, ty, array: slot.builder.finish_array() });
        }
    }
}

#[derive(Default)]
struct Shredder {
    bools: Columns<BooleanBuilder>,
    ints: Columns<Int64Builder>,
    floats: Columns<Float64Builder>,
    strs: Columns<StringBuilder>,
    jsons: Columns<StringBuilder>,
    /// The current path's components, each followed by the separator.
    prefix: String,
}

impl Shredder {
    fn object(&mut self, object: &Value, row: usize) -> Result<(), Fault> {
        let Some(object) = object.as_object() else { return Ok(()) };
        for (index, (key, value)) in object.iter().enumerate() {
            if key.contains(PATH_SEPARATOR) {
                return Err(Fault::SeparatorInKey);
            }
            // Objects are small, so a scan of the keys before this one is
            // cheaper than a set.
            if object.iter().take(index).any(|(earlier, _)| earlier == key) {
                return Err(Fault::DuplicateKey);
            }
            let length = self.prefix.len();
            self.prefix.push_str(key);
            self.prefix.push(PATH_SEPARATOR);
            self.value(value, row)?;
            self.prefix.truncate(length);
        }
        Ok(())
    }

    fn value(&mut self, value: &Value, row: usize) -> Result<(), Fault> {
        let prefix = self.prefix.as_str();
        match value.get_type() {
            JsonType::Null => {}
            JsonType::Object => return self.object(value, row),
            JsonType::Boolean => self.bools.at(prefix, row).append_value(value.is_true()),
            JsonType::Number => match (value.as_i64(), value.as_f64()) {
                (Some(value), _) => self.ints.at(prefix, row).append_value(value),
                (None, Some(value)) => self.floats.at(prefix, row).append_value(value),
                (None, None) => {}
            },
            JsonType::String => {
                self.strs.at(prefix, row).append_value(value.as_str().unwrap_or_default());
            }
            JsonType::Array => self.jsons.at(prefix, row).append_value(value.to_string()),
        }
        Ok(())
    }

    fn seal(self, rows: usize) -> Segment {
        let mut columns = Vec::new();
        self.bools.finish(ScalarType::Bool, rows, &mut columns);
        self.ints.finish(ScalarType::Int, rows, &mut columns);
        self.floats.finish(ScalarType::Float, rows, &mut columns);
        self.strs.finish(ScalarType::Str, rows, &mut columns);
        self.jsons.finish(ScalarType::Json, rows, &mut columns);
        let columns = columns
            .into_par_iter()
            .map(|column| match column.ty {
                ScalarType::Str => Column { array: dictionary_encode(column.array), ..column },
                _ => column,
            })
            .collect();
        Segment::from_columns(rows, columns)
    }
}

/// Dictionary-encodes a string column whose distinct values and their
/// offsets take fewer bytes than its values, so the keys cost no more than
/// the offsets they replace, and returns any other column unchanged.
fn dictionary_encode(array: ArrayRef) -> ArrayRef {
    let Some(strings) = array.as_any().downcast_ref::<StringArray>() else {
        return array;
    };
    let Some((keys, values)) = dictionary_keys(strings) else {
        return array;
    };
    let keys = Int32Array::new(keys.into(), strings.nulls().cloned());
    let values: ArrayRef = Arc::new(StringArray::from_iter_values(values));
    Arc::new(DictionaryArray::new(keys, values))
}

/// Each row's key and the distinct values in key order, or `None` once the
/// distinct values cost the column's value bytes. A null row's key is 0.
fn dictionary_keys(strings: &StringArray) -> Option<(Vec<i32>, Vec<&str>)> {
    let budget = strings.value_data().len();
    let mut ids: HashMap<&str, i32> = HashMap::new();
    let mut values: Vec<&str> = Vec::new();
    let mut cost = 0;
    let mut keys = Vec::with_capacity(strings.len());
    for value in strings {
        let Some(value) = value else {
            keys.push(0);
            continue;
        };
        if let Some(&id) = ids.get(value) {
            keys.push(id);
            continue;
        }
        cost += value.len() + size_of::<i32>();
        if cost >= budget {
            return None;
        }
        let id = i32::try_from(values.len()).ok()?;
        ids.insert(value, id);
        values.push(value);
        keys.push(id);
    }
    Some((keys, values))
}

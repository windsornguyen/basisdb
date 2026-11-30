//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Stored values (`spec/14-storage.md`, Values) and the integers inside them.

use basisdb_mvcc::{Mutation, Value};

use crate::Revision;
use crate::document;
use crate::error::Corruption;
use crate::key::Kind;

const FORMAT: u8 = 0x01;
const RELATIVE: u8 = 0x00;
const EXACT: u8 = 0x01;
const INLINE: u8 = 0x00;
const DOCUMENT: u8 = 0x01;

/// One version's content. A value's metadata is exact, its create revision
/// and version count, or relative: one more write onto whatever it folds onto.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Stored {
    Value { exact: Option<(Revision, u64)>, value: Value },
    Tombstone,
    Delta { mutation: Mutation, operand: Vec<u8>, folds: u64 },
}

impl Stored {
    pub(crate) fn kind(&self) -> Kind {
        match self {
            Stored::Value { .. } => Kind::Value,
            Stored::Tombstone => Kind::Tombstone,
            Stored::Delta { .. } => Kind::Delta,
        }
    }

    /// A version a fold stops at: it fixes the value and metadata below it.
    pub(crate) fn is_base(&self) -> bool {
        matches!(self, Stored::Tombstone | Stored::Value { exact: Some(_), .. })
    }

    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut out = vec![FORMAT];
        match self {
            Stored::Value { exact, value } => {
                match exact {
                    Some((create, count)) => {
                        out.push(EXACT);
                        out.extend_from_slice(&create.to_be_bytes());
                        put_varint(&mut out, *count);
                    }
                    None => out.push(RELATIVE),
                }
                match value {
                    Value::Bytes(bytes) => {
                        out.push(INLINE);
                        out.extend_from_slice(bytes);
                    }
                    document => {
                        out.push(DOCUMENT);
                        document::encode(&mut out, document);
                    }
                }
            }
            Stored::Tombstone => {}
            Stored::Delta { mutation, operand, folds } => {
                out.push(mutation_code(*mutation));
                put_varint(&mut out, operand.len() as u64);
                out.extend_from_slice(operand);
                put_varint(&mut out, *folds);
            }
        }
        out
    }

    pub(crate) fn decode(kind: Kind, bytes: &[u8]) -> Result<Stored, Corruption> {
        let mut reader = Reader::new(bytes);
        let format = reader.byte("value format")?;
        if format != FORMAT {
            return Err(Corruption::Format { what: "stored value", found: format });
        }
        match kind {
            Kind::Value => decode_value(&mut reader),
            Kind::Tombstone => Ok(Stored::Tombstone),
            Kind::Delta => {
                let mutation = decode_mutation(reader.byte("delta mutation")?)?;
                let width = reader.length()?;
                let operand = reader.take(width, "delta operand")?.to_vec();
                Ok(Stored::Delta { mutation, operand, folds: reader.varint()? })
            }
            Kind::Intent => Err(Corruption::Kind(Kind::Intent as u8)),
        }
    }
}

fn decode_value(reader: &mut Reader<'_>) -> Result<Stored, Corruption> {
    let exact = match reader.byte("metadata flag")? {
        RELATIVE => None,
        EXACT => Some((reader.u64("create revision")?, reader.varint()?)),
        other => return Err(Corruption::Tag { what: "metadata", found: other }),
    };
    let value = match reader.byte("payload tag")? {
        INLINE => Value::Bytes(reader.rest().to_vec()),
        DOCUMENT => document::decode(reader)?,
        other => return Err(Corruption::Tag { what: "payload", found: other }),
    };
    Ok(Stored::Value { exact, value })
}

fn mutation_code(mutation: Mutation) -> u8 {
    match mutation {
        Mutation::Add => 0,
        Mutation::Max => 1,
        Mutation::Min => 2,
        Mutation::AppendIfFits => 3,
    }
}

fn decode_mutation(code: u8) -> Result<Mutation, Corruption> {
    match code {
        0 => Ok(Mutation::Add),
        1 => Ok(Mutation::Max),
        2 => Ok(Mutation::Min),
        other => Err(Corruption::Tag { what: "delta mutation", found: other }),
    }
}

/// Unsigned LEB128.
#[allow(clippy::cast_possible_truncation)] // Each byte written is masked to 7 bits.
pub(crate) fn put_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value & 0x7F) as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

pub(crate) fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    put_varint(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

/// A cursor over encoded bytes whose every read fails as corruption.
pub(crate) struct Reader<'a> {
    bytes: &'a [u8],
}

impl<'a> Reader<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        Reader { bytes }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    pub(crate) fn rest(&mut self) -> &'a [u8] {
        std::mem::take(&mut self.bytes)
    }

    pub(crate) fn take(&mut self, len: usize, what: &'static str) -> Result<&'a [u8], Corruption> {
        if self.bytes.len() < len {
            return Err(Corruption::Truncated { what });
        }
        let (head, tail) = self.bytes.split_at(len);
        self.bytes = tail;
        Ok(head)
    }

    pub(crate) fn byte(&mut self, what: &'static str) -> Result<u8, Corruption> {
        Ok(self.take(1, what)?[0])
    }

    pub(crate) fn u64(&mut self, what: &'static str) -> Result<u64, Corruption> {
        let mut raw = [0; 8];
        raw.copy_from_slice(self.take(8, what)?);
        Ok(u64::from_be_bytes(raw))
    }

    pub(crate) fn varint(&mut self) -> Result<u64, Corruption> {
        let mut value = 0_u64;
        for shift in (0..70).step_by(7) {
            let byte = self.byte("varint")?;
            value |= u64::from(byte & 0x7F).checked_shl(shift).ok_or(Corruption::Varint)?;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err(Corruption::Varint)
    }

    pub(crate) fn length(&mut self) -> Result<usize, Corruption> {
        usize::try_from(self.varint()?).map_err(|_| Corruption::Varint)
    }

    pub(crate) fn bytes(&mut self, what: &'static str) -> Result<&'a [u8], Corruption> {
        let len = self.length()?;
        self.take(len, what)
    }
}

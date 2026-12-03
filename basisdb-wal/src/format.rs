//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

use std::io::{ErrorKind, Read};
use std::path::Path;

use crc32fast::Hasher;

use crate::error::{Corruption, Result, WalError};
use crate::record::{Lsn, Record, RecordKind};

/// Marks the start of a record, whatever the crate is named.
pub(crate) const MAGIC: u32 = 0x4339_574c;
pub(crate) const HEADER_LEN: usize = 32;
pub(crate) const HEADER_LEN_U64: u64 = 32;
const HEADER_CRC_END: usize = 28;

pub(crate) enum ReadOne {
    Record {
        record: Record,
        next_offset: u64,
    },
    Eof,
    /// An all-zero header: the preallocated space past the last record.
    Zero,
    Incomplete,
}

/// `synced` is how far into its segment the last completed sync reached when this record was
/// written, so recovery can tell damage to synced bytes from a write a crash cut short.
pub(crate) fn encode_record(
    file: &basisdb_crypto::LogFile,
    lsn: Lsn,
    kind: RecordKind,
    payload: &[u8],
    synced: u64,
) -> Result<Vec<u8>> {
    let encoded_len = encoded_len(payload.len(), file.tag_len())?;
    let payload_len = u32::try_from(payload.len())
        .map_err(|_| WalError::PayloadTooLarge { len: payload.len() })?;
    let mut header = [0_u8; HEADER_LEN];
    header[0..4].copy_from_slice(&MAGIC.to_le_bytes());
    // Bytes 4 and 5 stay zero, room for a format version if one is ever needed.
    header[6..8].copy_from_slice(&kind.get().to_le_bytes());
    header[8..12].copy_from_slice(&payload_len.to_le_bytes());
    if file.tag_len() == 0 {
        header[12..16].copy_from_slice(&crc32(payload).to_le_bytes());
    }
    header[16..24].copy_from_slice(&synced.to_le_bytes());
    let header_crc = crc32(&header[..HEADER_CRC_END]);
    header[28..32].copy_from_slice(&header_crc.to_le_bytes());

    let mut encoded = Vec::with_capacity(encoded_len);
    encoded.extend_from_slice(&header);
    let mut body = payload.to_vec();
    file.seal_record(lsn.offset, &context(lsn, &header), &mut body)
        .map_err(|_| WalError::CorruptRecord { lsn, reason: Corruption::Authentication })?;
    encoded.extend_from_slice(&body);
    Ok(encoded)
}

pub(crate) fn read_one(
    path: &Path,
    reader: &mut basisdb_crypto::LogFile,
    lsn: Lsn,
    segment_size: u64,
    physical_len: u64,
) -> Result<ReadOne> {
    let mut header = [0_u8; HEADER_LEN];
    if let Some(end) = read_header(path, reader, &mut header)? {
        return Ok(end);
    }
    let kind = decode_header(&header, lsn)?;
    let payload_len = u64::from(read_u32(&header, 8));
    let record_len = (HEADER_LEN_U64 + reader.tag_len() as u64).checked_add(payload_len).ok_or(
        WalError::CorruptRecord {
            lsn,
            reason: Corruption::RecordTooLarge { len: u64::MAX, segment_size },
        },
    )?;
    if record_len > segment_size {
        return Err(WalError::CorruptRecord {
            lsn,
            reason: Corruption::RecordTooLarge { len: record_len, segment_size },
        });
    }
    let next_offset = lsn.offset.checked_add(record_len).ok_or(WalError::CorruptRecord {
        lsn,
        reason: Corruption::SegmentTooLarge { len: u64::MAX, segment_size },
    })?;
    if next_offset > segment_size {
        return Err(WalError::CorruptRecord {
            lsn,
            reason: Corruption::SegmentTooLarge { len: next_offset, segment_size },
        });
    }
    if next_offset > physical_len {
        return Ok(ReadOne::Incomplete);
    }
    let payload_len = usize::try_from(payload_len).map_err(|_| WalError::CorruptRecord {
        lsn,
        reason: Corruption::RecordTooLarge { len: record_len, segment_size },
    })?;

    let mut payload = vec![0; payload_len + reader.tag_len()];
    if matches!(fill(path, reader, &mut payload)?, ReadExact::Incomplete | ReadExact::Eof) {
        return Ok(ReadOne::Incomplete);
    }
    reader
        .unseal_record(lsn.offset, &context(lsn, &header), &mut payload)
        .map_err(|_| WalError::CorruptRecord { lsn, reason: Corruption::Authentication })?;
    if reader.tag_len() == 0 && crc32(&payload) != read_u32(&header, 12) {
        return Err(WalError::CorruptRecord { lsn, reason: Corruption::PayloadChecksum });
    }
    Ok(ReadOne::Record { record: Record { kind, payload }, next_offset })
}

/// Fill `header`, or say how the records end before one: at the file's end, in zeros, or cut short.
fn read_header(
    path: &Path,
    reader: &mut basisdb_crypto::LogFile,
    header: &mut [u8; HEADER_LEN],
) -> Result<Option<ReadOne>> {
    let read =
        reader.read_header(header).map_err(|source| WalError::io(path.to_path_buf(), source))?;
    Ok(if read == 0 {
        Some(ReadOne::Eof)
    } else if is_zero(&header[..read]) {
        Some(ReadOne::Zero)
    } else if read < HEADER_LEN {
        Some(ReadOne::Incomplete)
    } else {
        None
    })
}

/// The bytes a record starting with `header` spans: its declared length once the header checks out.
pub(crate) fn record_extent(header: &[u8; HEADER_LEN], tag_len: usize) -> u64 {
    if crc32(&header[..HEADER_CRC_END]) == read_u32(header, 28) {
        HEADER_LEN_U64 + u64::from(read_u32(header, 8)) + tag_len as u64
    } else {
        HEADER_LEN_U64
    }
}

/// The synced offset a well-formed header at `bytes[..HEADER_LEN]` carries, or `None` when the
/// bytes are not one.
pub(crate) fn header_synced(bytes: &[u8]) -> Option<u64> {
    let header: &[u8; HEADER_LEN] = bytes.get(..HEADER_LEN)?.try_into().ok()?;
    let checked =
        read_u32(header, 0) == MAGIC && crc32(&header[..HEADER_CRC_END]) == read_u32(header, 28);
    checked.then(|| u64::from_le_bytes(header[16..24].try_into().unwrap_or_default()))
}

pub(crate) fn encoded_len(payload_len: usize, tag_len: usize) -> Result<usize> {
    u32::try_from(payload_len).map_err(|_| WalError::PayloadTooLarge { len: payload_len })?;
    HEADER_LEN
        .checked_add(tag_len)
        .and_then(|len| len.checked_add(payload_len))
        .ok_or(WalError::PayloadTooLarge { len: payload_len })
}

enum ReadExact {
    Complete,
    Eof,
    /// The reader ended before filling the requested bytes.
    Incomplete,
}

pub(crate) fn is_zero(bytes: &[u8]) -> bool {
    bytes.iter().all(|byte| *byte == 0)
}

fn fill(path: &Path, reader: &mut impl Read, buf: &mut [u8]) -> Result<ReadExact> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) if filled == 0 => return Ok(ReadExact::Eof),
            Ok(0) => return Ok(ReadExact::Incomplete),
            Ok(n) => filled += n,
            Err(source) if source.kind() == ErrorKind::Interrupted => {}
            Err(source) => return Err(WalError::io(path.to_path_buf(), source)),
        }
    }
    Ok(ReadExact::Complete)
}

fn decode_header(header: &[u8; HEADER_LEN], lsn: Lsn) -> Result<RecordKind> {
    let magic = read_u32(header, 0);
    if magic != MAGIC {
        return Err(WalError::CorruptRecord { lsn, reason: Corruption::BadMagic { found: magic } });
    }
    if crc32(&header[..HEADER_CRC_END]) != read_u32(header, 28) {
        return Err(WalError::CorruptRecord { lsn, reason: Corruption::HeaderChecksum });
    }
    RecordKind::new(read_u16(header, 6))
        .map_err(|_| WalError::CorruptRecord { lsn, reason: Corruption::ReservedRecordKind })
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut hasher = Hasher::new();
    hasher.update(bytes);
    hasher.finalize()
}

fn read_u16(bytes: &[u8], start: usize) -> u16 {
    let mut out = [0; 2];
    out.copy_from_slice(&bytes[start..start + 2]);
    u16::from_le_bytes(out)
}

fn read_u32(bytes: &[u8], start: usize) -> u32 {
    let mut out = [0; 4];
    out.copy_from_slice(&bytes[start..start + 4]);
    u32::from_le_bytes(out)
}

fn context(lsn: Lsn, header: &[u8; HEADER_LEN]) -> Vec<u8> {
    let mut aad = lsn.segment_id.to_le_bytes().to_vec();
    aad.extend_from_slice(header);
    aad
}

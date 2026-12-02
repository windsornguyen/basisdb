//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

use std::ops::Range;

use crate::{Error, FileCipher, HEADER_LEN};

/// Plaintext bytes protected by each independent corruption checksum.
pub const FRAME: u64 = 4096;
/// Encrypted logical length, magic, and checksum at the end of an immutable file.
pub const TRAILER: u64 = 16;
const STRIDE: u64 = FRAME + 4;

/// Logical layout of an immutable encrypted file.
#[derive(Debug, Clone, Copy)]
pub struct Layout {
    /// Length before framing and encryption.
    pub len: u64,
}

impl Layout {
    /// Validate the encrypted trailer against the physical file length.
    pub fn open(cipher: &FileCipher, physical: u64, trailer: &[u8]) -> Result<Self, Error> {
        let offset = physical.checked_sub(HEADER_LEN as u64 + TRAILER).ok_or(Error::Corruption)?;
        let mut bytes: [u8; 16] = trailer.try_into().map_err(|_| Error::Corruption)?;
        cipher.apply(offset, &mut bytes)?;
        if &bytes[8..12] != b"END\0" || bytes[12..] != crc32fast::hash(&bytes[..12]).to_le_bytes() {
            return Err(Error::Corruption);
        }
        let len = u64::from_le_bytes(bytes[..8].try_into().map_err(|_| Error::Corruption)?);
        let layout = Self { len };
        if layout.physical_len()? != physical {
            return Err(Error::Corruption);
        }
        Ok(layout)
    }

    /// Length including the file header, checksums, and trailer.
    pub fn physical_len(self) -> Result<u64, Error> {
        self.len
            .checked_add(self.len.div_ceil(FRAME).checked_mul(4).ok_or(Error::Offset)?)
            .and_then(|n| n.checked_add(HEADER_LEN as u64 + TRAILER))
            .ok_or(Error::Offset)
    }

    /// Physical frames required to serve a logical range.
    pub fn range(self, range: &Range<u64>) -> Result<Range<u64>, Error> {
        self.physical_len()?;
        if range.start > range.end || range.end > self.len {
            return Err(Error::Offset);
        }
        let start = HEADER_LEN as u64 + range.start / FRAME * STRIDE;
        if range.is_empty() {
            return Ok(start..start);
        }
        let end = (range.end.div_ceil(FRAME) * FRAME).min(self.len);
        let end = end + end.div_ceil(FRAME) * 4 + HEADER_LEN as u64;
        Ok(start..end)
    }

    /// Decrypt complete frames and return only the requested plaintext bytes.
    pub fn decode(
        self,
        cipher: &FileCipher,
        range: Range<u64>,
        raw: &[u8],
    ) -> Result<Vec<u8>, Error> {
        let physical = self.range(&range)?;
        if raw.len() as u64 != physical.end - physical.start {
            return Err(Error::Corruption);
        }
        if range.is_empty() {
            return Ok(Vec::new());
        }
        let mut decoded = Vec::with_capacity(raw.len());
        let mut offset = physical.start - HEADER_LEN as u64;
        for chunk in raw.chunks(4100) {
            let mut bytes = chunk.to_vec();
            cipher.apply(offset, &mut bytes)?;
            let at = bytes.len().checked_sub(4).ok_or(Error::Corruption)?;
            if bytes[at..] != crc32fast::hash(&bytes[..at]).to_le_bytes() {
                return Err(Error::Corruption);
            }
            decoded.extend_from_slice(&bytes[..at]);
            offset += bytes.len() as u64;
        }
        let start = (range.start % FRAME) as usize;
        let len = usize::try_from(range.end - range.start).map_err(|_| Error::Offset)?;
        decoded.get(start..start + len).map(<[u8]>::to_vec).ok_or(Error::Corruption)
    }
}

/// Streaming immutable-file encoder, retaining at most one incomplete frame.
#[derive(Debug)]
pub struct Encoder {
    cipher: FileCipher,
    pending: Vec<u8>,
    len: u64,
    offset: u64,
}

impl Encoder {
    /// Start encoding after the caller has written the cipher's file header.
    pub fn new(cipher: FileCipher) -> Self {
        Self { cipher, pending: Vec::new(), len: 0, offset: 0 }
    }

    /// Consume plaintext, returning every complete encrypted frame.
    pub fn push(&mut self, mut bytes: &[u8]) -> Result<Vec<u8>, Error> {
        self.len = self.len.checked_add(bytes.len() as u64).ok_or(Error::Offset)?;
        let mut out = Vec::new();
        while !bytes.is_empty() {
            let n = bytes.len().min(4096 - self.pending.len());
            self.pending.extend_from_slice(&bytes[..n]);
            bytes = &bytes[n..];
            if self.pending.len() == 4096 {
                self.flush(&mut out)?;
            }
        }
        Ok(out)
    }

    /// Seal the last frame and append the encrypted length trailer.
    pub fn finish(mut self) -> Result<Vec<u8>, Error> {
        let mut out = Vec::new();
        if !self.pending.is_empty() {
            self.flush(&mut out)?;
        }
        let mut trailer = Vec::from(self.len.to_le_bytes());
        trailer.extend_from_slice(b"END\0");
        trailer.extend_from_slice(&crc32fast::hash(&trailer).to_le_bytes());
        self.cipher.apply(self.offset, &mut trailer)?;
        out.extend(trailer);
        Ok(out)
    }

    fn flush(&mut self, out: &mut Vec<u8>) -> Result<(), Error> {
        let crc = crc32fast::hash(&self.pending);
        self.pending.extend_from_slice(&crc.to_le_bytes());
        self.cipher.apply(self.offset, &mut self.pending)?;
        self.offset += self.pending.len() as u64;
        out.append(&mut self.pending);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ClusterKey;

    #[test]
    fn framed_streams_round_trip_at_boundaries() {
        let cluster = ClusterKey::from_bytes(&[9; 32]).unwrap();
        for len in [0, 1, 4095, 4096, 4097, 8192, 12345] {
            let plain = (0..len).map(|n| u8::try_from(n % 251).unwrap()).collect::<Vec<_>>();
            let (cipher, header) = FileCipher::create(&cluster).unwrap();
            let mut encoder = Encoder::new(cipher.clone());
            let mut file = header.to_vec();
            for chunk in plain.chunks(17) {
                file.extend(encoder.push(chunk).unwrap());
            }
            file.extend(encoder.finish().unwrap());
            let layout =
                Layout::open(&cipher, file.len() as u64, &file[file.len() - 16..]).unwrap();
            assert_eq!(layout.len, len as u64);
            for start in [0, len / 2, len] {
                for end in [start, len] {
                    let logical = start as u64..end as u64;
                    let physical = layout.range(&logical).unwrap();
                    let raw = &file[usize::try_from(physical.start).unwrap()
                        ..usize::try_from(physical.end).unwrap()];
                    assert_eq!(layout.decode(&cipher, logical, raw).unwrap(), plain[start..end]);
                }
            }
        }
    }

    #[test]
    fn damage_and_truncation_are_corruption() {
        let cluster = ClusterKey::from_bytes(&[9; 32]).unwrap();
        let (cipher, header) = FileCipher::create(&cluster).unwrap();
        let mut encoder = Encoder::new(cipher.clone());
        let mut file = header.to_vec();
        file.extend(encoder.push(&[17; 5000]).unwrap());
        file.extend(encoder.finish().unwrap());
        let layout = Layout::open(&cipher, file.len() as u64, &file[file.len() - 16..]).unwrap();
        let range = layout.range(&(0..5000)).unwrap();
        for at in HEADER_LEN..file.len() {
            let mut damaged = file.clone();
            damaged[at] ^= 1;
            if at < file.len() - 16 {
                assert!(matches!(
                    layout.decode(
                        &cipher,
                        0..5000,
                        &damaged[usize::try_from(range.start).unwrap()
                            ..usize::try_from(range.end).unwrap()]
                    ),
                    Err(Error::Corruption)
                ));
            } else {
                assert!(matches!(
                    Layout::open(&cipher, damaged.len() as u64, &damaged[damaged.len() - 16..]),
                    Err(Error::Corruption)
                ));
            }
        }
        for len in HEADER_LEN + 16..file.len() {
            assert!(Layout::open(&cipher, len as u64, &file[len - 16..len]).is_err());
        }
        assert!(layout.range(&(5001..5001)).is_err());
        assert!(Layout { len: u64::MAX }.physical_len().is_err());
    }
}

//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Integer blocks with a frame of reference or wrapping, zigzag deltas.

use bitpacking::{BitPacker, BitPacker4x};
use serde::{Deserialize, Serialize};

const BLOCK: usize = BitPacker4x::BLOCK_LEN;

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub(crate) enum Encoding {
    Raw,
    Packed,
    Delta,
}

/// Chooses once per segment, including block headers and padded tails.
pub(crate) fn choose<'a>(
    batches: &(impl Iterator<Item = &'a [u64]> + Clone),
    width: usize,
) -> Encoding {
    [Encoding::Raw, Encoding::Packed, Encoding::Delta]
        .into_iter()
        .min_by_key(|&encoding| {
            batches.clone().map(|values| encode(values, width, encoding).len()).sum::<usize>()
        })
        .unwrap_or(Encoding::Raw)
}

pub(crate) fn encode(values: &[u64], width: usize, encoding: Encoding) -> Vec<u8> {
    if matches!(encoding, Encoding::Raw) {
        return values
            .iter()
            .flat_map(|value| value.to_le_bytes().into_iter().take(width))
            .collect();
    }
    let packer = BitPacker4x::new();
    let mut out = Vec::new();
    for chunk in values.chunks(BLOCK) {
        let base = match encoding {
            Encoding::Delta => chunk[0],
            _ => chunk.iter().copied().min().unwrap_or(0),
        };
        let mut previous = base;
        let mut low = [0; BLOCK];
        let mut high = [0; BLOCK];
        for (index, &value) in chunk.iter().enumerate() {
            let value = match encoding {
                Encoding::Delta => {
                    let delta = value.wrapping_sub(previous);
                    previous = value;
                    (delta << 1) ^ 0_u64.wrapping_sub(delta >> 63)
                }
                _ => value - base,
            };
            let bytes = value.to_le_bytes();
            low[index] = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            high[index] = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        }
        out.extend_from_slice(&base.to_le_bytes());
        for lane in [&low, &high] {
            let bits = packer.num_bits(lane);
            out.push(bits);
            let start = out.len();
            out.resize(start + BitPacker4x::compressed_block_size(bits), 0);
            packer.compress(lane, &mut out[start..], bits);
        }
    }
    out
}

pub(crate) fn decode(
    mut bytes: &[u8],
    rows: usize,
    width: usize,
    encoding: Encoding,
) -> Result<Vec<u64>, String> {
    if matches!(encoding, Encoding::Raw) {
        if bytes.len() != rows * width {
            return Err("an integer buffer has the wrong length".into());
        }
        return match width {
            4 => Ok(bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|&value| u64::from(u32::from_le_bytes(value)))
                .collect()),
            8 => Ok(bytes.as_chunks::<8>().0.iter().copied().map(u64::from_le_bytes).collect()),
            _ => Err("an integer buffer has an unsupported width".into()),
        };
    }
    let packer = BitPacker4x::new();
    let mut out = Vec::with_capacity(rows);
    while out.len() < rows {
        let mut base = [0; 8];
        base.copy_from_slice(take(&mut bytes, 8)?);
        let base = u64::from_le_bytes(base);
        let mut low = [0; BLOCK];
        let mut high = [0; BLOCK];
        for lane in [&mut low, &mut high] {
            let bits = take(&mut bytes, 1)?[0];
            if bits > 32 {
                return Err("an integer block has more than 32 bits per lane".into());
            }
            let packed = take(&mut bytes, BitPacker4x::compressed_block_size(bits))?;
            packer.decompress(packed, lane, bits);
        }
        let mut previous = base;
        for index in 0..BLOCK.min(rows - out.len()) {
            let value = u64::from(low[index]) | (u64::from(high[index]) << 32);
            let value = match encoding {
                Encoding::Delta => {
                    let delta = (value >> 1) ^ 0_u64.wrapping_sub(value & 1);
                    previous = previous.wrapping_add(delta);
                    previous
                }
                _ => base.checked_add(value).ok_or("an integer block overflows")?,
            };
            if width == 4 && value > u64::from(u32::MAX) {
                return Err("a dictionary key exceeds 32 bits".into());
            }
            out.push(value);
        }
    }
    if !bytes.is_empty() {
        return Err("an integer buffer has trailing bytes".into());
    }
    Ok(out)
}

fn take<'a>(bytes: &mut &'a [u8], length: usize) -> Result<&'a [u8], String> {
    let (head, tail) = bytes.split_at_checked(length).ok_or("an integer buffer is truncated")?;
    *bytes = tail;
    Ok(head)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "a failed decode fails the test")]
    use super::*;

    #[test]
    fn round_trips_all_widths_tails_and_encodings() {
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        for bits in 0..=64 {
            let mask = u64::MAX.checked_shr(64 - bits).unwrap_or(0);
            for rows in [0, 1, 127, 128, 129, 511] {
                let values: Vec<_> = (0..rows)
                    .map(|_| {
                        seed ^= seed << 13;
                        seed ^= seed >> 7;
                        seed ^= seed << 17;
                        seed & mask
                    })
                    .collect();
                for encoding in [Encoding::Raw, Encoding::Packed, Encoding::Delta] {
                    let bytes = encode(&values, 8, encoding);
                    assert_eq!(decode(&bytes, rows, 8, encoding).unwrap(), values);
                    if !bytes.is_empty() {
                        assert!(decode(&bytes[..bytes.len() - 1], rows, 8, encoding).is_err());
                    }
                }
            }
        }
    }

    #[test]
    fn chooses_using_every_batch_tail() {
        let values = [7_u64; 128];
        let batches = values.chunks(1);
        let selected = choose(&batches, 4);
        assert!(matches!(selected, Encoding::Raw));
        for bits in 0..=32 {
            let mask = u32::MAX.checked_shr(32 - bits).unwrap_or(0);
            let values: Vec<_> =
                (0..257_u32).map(|row| u64::from(row.wrapping_mul(0x9e37_79b9) & mask)).collect();
            for encoding in [Encoding::Raw, Encoding::Packed, Encoding::Delta] {
                assert_eq!(
                    decode(&encode(&values, 4, encoding), values.len(), 4, encoding).unwrap(),
                    values
                );
            }
        }
    }

    #[test]
    fn round_trips_constant_and_wrapping_values() {
        for values in [vec![u64::MAX; 257], vec![0; 257], vec![0, u64::MAX, 1, 1 << 63, 0]] {
            for encoding in [Encoding::Raw, Encoding::Packed, Encoding::Delta] {
                assert_eq!(
                    decode(&encode(&values, 8, encoding), values.len(), 8, encoding).unwrap(),
                    values
                );
            }
        }
    }
}

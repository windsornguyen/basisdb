//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! A dictionary-key column bit-packed in 128-value BitPacker4x blocks, each at
//! its minimal width, with optional per-block min/max and histograms, plus the
//! operations on it.

use crate::swar::{self, Kernel, Width, BLOCK, PAD_WORDS};
use bitpacking::{BitPacker, BitPacker4x};
use std::arch::x86_64::*;
use std::hint::black_box;

pub struct Packed {
    pub widths: Vec<u8>,
    /// Blocks back to back, `4 * width` u32 each, then PAD_WORDS of zeros.
    pub data: Vec<u32>,
    pub min: Vec<u32>,
    pub max: Vec<u32>,
    /// `card` u8 counts per block when `card > 0`.
    pub hist: Vec<u8>,
    pub card: usize,
}

impl Packed {
    pub fn encode(v: &[u32], card: usize) -> Packed {
        assert_eq!(v.len() % BLOCK, 0);
        let bp = BitPacker4x::new();
        let mut p = Packed { widths: vec![], data: vec![], min: vec![], max: vec![], hist: vec![], card };
        let mut bytes = [0u8; 4 * BLOCK];
        for c in v.chunks_exact(BLOCK) {
            let b = bp.num_bits(c);
            let len = bp.compress(c, &mut bytes, b);
            p.widths.push(b);
            p.data.extend_from_slice(bytemuck::cast_slice(&bytes[..len]));
            p.min.push(*c.iter().min().unwrap());
            p.max.push(*c.iter().max().unwrap());
            if card > 0 {
                let mut h = vec![0u8; card];
                for &x in c {
                    h[x as usize] += 1;
                }
                p.hist.extend_from_slice(&h);
            }
        }
        p.data.resize(p.data.len() + PAD_WORDS, 0);
        p
    }

    pub fn packed_bytes(&self) -> usize {
        self.widths.len() + 4 * (self.data.len() - PAD_WORDS)
    }

    fn bytes(&self) -> &[u8] {
        bytemuck::cast_slice(&self.data)
    }
}

/// Unpack only, no operator: the floor under every decode-then-operate method.
pub fn decode_only(c: &Packed) -> u64 {
    let bp = BitPacker4x::new();
    let mut buf = [0u32; BLOCK];
    let (mut pos, mut sink) = (0, 0u64);
    for &b in &c.widths {
        pos += bp.decompress(&c.bytes()[pos..], &mut buf, b);
        black_box(&mut buf);
        sink += buf[0] as u64;
    }
    sink
}

pub fn count_unpack(c: &Packed, k: u32) -> u64 {
    let bp = BitPacker4x::new();
    let mut buf = [0u32; BLOCK];
    let (mut pos, mut n) = (0, 0u64);
    for &b in &c.widths {
        pos += bp.decompress(&c.bytes()[pos..], &mut buf, b);
        n += buf.iter().map(|&v| (v == k) as u32).sum::<u32>() as u64;
    }
    n
}

/// Rows a decode-then-operate engine materializes before running the operator.
const BATCH: usize = 1024;

/// Unpacks a 1024-row batch, then compares it, so the compare's wide loads do
/// not wait on the 128-bit stores of the block just unpacked.
pub fn count_unpack_batch(c: &Packed, k: u32) -> u64 {
    let bp = BitPacker4x::new();
    let mut buf = [0u32; BATCH];
    let (mut pos, mut n) = (0, 0u64);
    for ws in c.widths.chunks(BATCH / BLOCK) {
        for (&b, out) in ws.iter().zip(buf.chunks_exact_mut(BLOCK)) {
            pos += bp.decompress(&c.bytes()[pos..], out, b);
        }
        let rows = ws.len() * BLOCK;
        n += buf[..rows].iter().map(|&v| (v == k) as u32).sum::<u32>() as u64;
    }
    n
}

/// Blocks of width 0 hold only zeros; blocks too narrow for `k` cannot hold it.
fn trivial(b: u32, k: u32) -> Option<u64> {
    match b {
        0 => Some(if k == 0 { BLOCK as u64 } else { 0 }),
        _ if (k as u64) >> b != 0 => Some(0),
        _ => None,
    }
}

pub fn count_swar_scalar(c: &Packed, t: &[Width], k: u32) -> u64 {
    let (mut pos, mut n) = (0, 0u64);
    for &b in &c.widths {
        let b = b as u32;
        match trivial(b, k) {
            Some(m) => n += m,
            None => n += swar::matches_scalar(&c.data[pos..], &t[b as usize], k as u64) as u64,
        }
        pos += 4 * b as usize;
    }
    n
}

pub fn count_swar_avx512(c: &Packed, t: &[Width], k: u32, kernel: Kernel) -> u64 {
    // SAFETY: main checks AVX-512 support; data carries PAD_WORDS of padding.
    unsafe { scan_avx512(c, t, k, false, kernel) }
}

pub fn count_minmax_avx512(c: &Packed, t: &[Width], k: u32, kernel: Kernel) -> u64 {
    // SAFETY: as count_swar_avx512.
    unsafe { scan_avx512(c, t, k, true, kernel) }
}

#[target_feature(enable = "avx512f,avx512vpopcntdq")]
unsafe fn scan_avx512(c: &Packed, t: &[Width], k: u32, minmax: bool, kernel: Kernel) -> u64 {
    let mut acc = _mm512_setzero_si512();
    let (mut pos, mut n) = (0, 0u64);
    for (i, &b) in c.widths.iter().enumerate() {
        let b = b as u32;
        let skip = minmax && (k < c.min[i] || k > c.max[i]);
        if !skip {
            match trivial(b, k) {
                Some(m) => n += m,
                None => {
                    let w = &t[b as usize];
                    let p = _mm512_set1_epi64(((k as u64).wrapping_mul(w.rep)) as i64);
                    acc = swar::matches_avx512(c.data.as_ptr().add(pos), w, p, acc, kernel);
                }
            }
        }
        pos += 4 * b as usize;
    }
    n + _mm512_reduce_add_epi64(acc) as u64
}

/// Blocks a min/max check would let through for key `k`.
pub fn minmax_survivors(c: &Packed, k: u32) -> usize {
    (0..c.widths.len()).filter(|&i| c.min[i] <= k && k <= c.max[i]).count()
}

pub fn count_hist(c: &Packed, k: u32) -> u64 {
    c.hist.iter().skip(k as usize).step_by(c.card).map(|&x| x as u64).sum()
}

pub fn group_unpack(c: &Packed) -> Vec<u64> {
    group_unpack_rows(c, 1)
}

pub fn group_unpack_batch(c: &Packed) -> Vec<u64> {
    group_unpack_rows(c, BATCH / BLOCK)
}

/// Unpacks `blocks` blocks at a time, then counts them into four interleaved
/// arrays so consecutive increments of one value do not serialize.
fn group_unpack_rows(c: &Packed, blocks: usize) -> Vec<u64> {
    let bp = BitPacker4x::new();
    let mut buf = [0u32; BATCH];
    let mut h = [[0u32; 64]; 4];
    let mut pos = 0;
    for ws in c.widths.chunks(blocks) {
        for (&b, out) in ws.iter().zip(buf.chunks_exact_mut(BLOCK)) {
            pos += bp.decompress(&c.bytes()[pos..], out, b);
        }
        for q in buf[..ws.len() * BLOCK].chunks_exact(4) {
            h[0][q[0] as usize] += 1;
            h[1][q[1] as usize] += 1;
            h[2][q[2] as usize] += 1;
            h[3][q[3] as usize] += 1;
        }
    }
    (0..c.card).map(|v| h.iter().map(|r| r[v] as u64).sum()).collect()
}

pub fn group_swar_avx512(c: &Packed, t: &[Width]) -> Vec<u64> {
    // SAFETY: as count_swar_avx512.
    unsafe { group_avx512(c, t) }
}

#[target_feature(enable = "avx512f,avx512vpopcntdq")]
unsafe fn group_avx512(c: &Packed, t: &[Width]) -> Vec<u64> {
    let mut acc = vec![_mm512_setzero_si512(); c.card];
    let mut zeros = 0u64;
    let mut pos = 0;
    for &b in &c.widths {
        let b = b as u32;
        if b == 0 {
            zeros += BLOCK as u64;
            continue;
        }
        let nv = c.card.min(1 << b.min(31));
        swar::histogram_avx512(c.data.as_ptr().add(pos), &t[b as usize], &mut acc[..nv]);
        pos += 4 * b as usize;
    }
    let mut out: Vec<u64> = acc.iter().map(|&a| _mm512_reduce_add_epi64(a) as u64).collect();
    out[0] += zeros;
    out
}

pub fn group_hist(c: &Packed) -> Vec<u64> {
    let mut acc = vec![0u32; c.card];
    for h in c.hist.chunks_exact(c.card) {
        for (a, &x) in acc.iter_mut().zip(h) {
            *a += x as u32;
        }
    }
    acc.into_iter().map(u64::from).collect()
}

/// Average distinct values per block, from the stored histograms.
pub fn distinct_per_block(c: &Packed) -> f64 {
    let nz = c.hist.iter().filter(|&&x| x > 0).count();
    nz as f64 / c.widths.len() as f64
}

/// Self-sorted column stored as (value, length) runs.
pub struct Runs(pub Vec<(u32, u32)>);

impl Runs {
    pub fn from_values(v: &[u32], card: usize) -> Runs {
        let mut n = vec![0u32; card];
        for &x in v {
            n[x as usize] += 1;
        }
        Runs((0..card as u32).zip(n).filter(|&(_, l)| l > 0).collect())
    }

    pub fn count(&self, k: u32) -> u64 {
        self.0.iter().filter(|r| r.0 == k).map(|r| r.1 as u64).sum()
    }

    pub fn group(&self, card: usize) -> Vec<u64> {
        let mut out = vec![0u64; card];
        for &(v, l) in &self.0 {
            out[v as usize] += l as u64;
        }
        out
    }
}

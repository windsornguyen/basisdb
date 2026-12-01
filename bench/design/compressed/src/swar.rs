//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Equality counting on BitPacker4x blocks without unpacking.
//!
//! BitPacker4x stores a 128-value block as `b` 128-bit words. Lane `l` (0..4)
//! of word `j` is u32 word `j` of a little-endian bitstream holding values
//! `l, l + 4, l + 8, ...` at `b` bits each. Every lane has the same field
//! layout, so one set of masks serves all four lanes.
//!
//! The field starting in lane word `j` always ends before bit 64 of the window
//! `word[j] | word[j + 1] << 32` (start < 32, width <= 32). Each window, shifted
//! right to its first field start, is XORed with the key broadcast at width `b`;
//! a field matches when it is all zero, counted with the carry-free test
//! `!(((y & M) + M) | y) & H`, where H holds each field's top bit and M its
//! low bits. M never reaches across a field, so no carry crosses fields.

use std::arch::x86_64::*;

pub const BLOCK: usize = 128;
pub const LANES: usize = 4;
pub const MAX_WIDTH: u32 = 32;
/// Reads past a block reach at most four 128-bit words (16 u32) beyond its end.
pub const PAD_WORDS: usize = 16;

#[derive(Clone, Copy, Default)]
pub struct Window {
    pub shift: u32,
    pub m: u64,
    pub h: u64,
}

/// Per-u64-element window masks for one AVX-512 step.
#[derive(Clone, Copy)]
pub struct Masks {
    pub shift: __m512i,
    pub m: __m512i,
    pub h: __m512i,
}

pub struct Width {
    /// `k * rep` broadcasts key `k` into every field of a 64-bit window.
    pub rep: u64,
    pub windows: Vec<Window>,
    /// Pair kernel: element `half * 4 + lane` is the window of word `2q + half`.
    pub pairs: Vec<Masks>,
    /// Quad kernel: after the 32-bit unpack, element `e` is a window of word
    /// `4g + e / 2` (lanes 0, 1 from unpacklo, 2, 3 from unpackhi).
    pub quads: Vec<Masks>,
}

/// How AVX-512 builds 64-bit windows: `Pair` zero-extends two words per step
/// (cross-lane), `Quad` interleaves four words per step (in-lane unpack).
#[derive(Clone, Copy, PartialEq)]
pub enum Kernel {
    Pair,
    Quad,
}

fn window(b: u32, j: u32) -> Window {
    let first = (32 * j).div_ceil(b);
    let end = (32 * (j + 1)).div_ceil(b).min(32);
    let low = (1u64 << (b - 1)) - 1;
    let mut w = Window { shift: first * b - 32 * j, m: 0, h: 0 };
    for t in 0..end - first {
        w.h |= 1 << (t * b + b - 1);
        w.m |= low << (t * b);
    }
    w
}

fn rep(b: u32) -> u64 {
    (0..64).step_by(b as usize).fold(0, |r, s| r | 1 << s)
}

fn masks(windows: &[Window], word_of: impl Fn(usize) -> usize) -> Masks {
    let (mut s, mut m, mut h) = ([0u64; 8], [0u64; 8], [0u64; 8]);
    for e in 0..8 {
        let w = windows.get(word_of(e)).copied().unwrap_or_default();
        s[e] = w.shift as u64;
        m[e] = w.m;
        h[e] = w.h;
    }
    // SAFETY: [u64; 8] and __m512i have the same size and no invalid bit patterns.
    unsafe {
        Masks {
            shift: std::mem::transmute::<[u64; 8], __m512i>(s),
            m: std::mem::transmute::<[u64; 8], __m512i>(m),
            h: std::mem::transmute::<[u64; 8], __m512i>(h),
        }
    }
}

/// Index `b` holds the tables for width `b`; index 0 is unused (all-zero blocks).
pub fn tables() -> Vec<Width> {
    (0..=MAX_WIDTH)
        .map(|b| {
            if b == 0 {
                return Width { rep: 0, windows: vec![], pairs: vec![], quads: vec![] };
            }
            let windows: Vec<Window> = (0..b).map(|j| window(b, j)).collect();
            let pairs = (0..(b as usize).div_ceil(2)).map(|q| masks(&windows, |e| 2 * q + e / 4)).collect();
            let quads = (0..(b as usize).div_ceil(4)).map(|g| masks(&windows, |e| 4 * g + e / 2)).collect();
            Width { rep: rep(b), windows, pairs, quads }
        })
        .collect()
}

pub fn require_avx512() {
    assert!(
        is_x86_feature_detected!("avx512f") && is_x86_feature_detected!("avx512vpopcntdq"),
        "this CPU lacks avx512f or avx512vpopcntdq"
    );
}

/// Matches of `key` in one block, portable u64 SWAR. `words` starts at the block
/// and extends at least 8 u32 past it.
#[inline]
pub fn matches_scalar(words: &[u32], w: &Width, key: u64) -> u32 {
    let p = key.wrapping_mul(w.rep);
    let mut n = 0;
    for (j, win) in w.windows.iter().enumerate() {
        for l in 0..LANES {
            let x = words[4 * j + l] as u64 | (words[4 * j + 4 + l] as u64) << 32;
            let y = (x >> win.shift) ^ p;
            n += (!(((y & win.m) + win.m) | y) & win.h).count_ones();
        }
    }
    n
}

#[inline]
#[target_feature(enable = "avx512f,avx512vpopcntdq")]
unsafe fn window_pair(words: *const u32, q: usize, c: &Masks) -> __m512i {
    let base = words.add(8 * q);
    let lo = _mm512_cvtepu32_epi64(_mm256_loadu_si256(base as *const __m256i));
    let hi = _mm512_cvtepu32_epi64(_mm256_loadu_si256(base.add(4) as *const __m256i));
    _mm512_srlv_epi64(_mm512_or_si512(lo, _mm512_slli_epi64::<32>(hi)), c.shift)
}

#[inline]
#[target_feature(enable = "avx512f,avx512vpopcntdq")]
unsafe fn window_quad(words: *const u32, g: usize, c: &Masks) -> (__m512i, __m512i) {
    let base = words.add(16 * g);
    let a = _mm512_loadu_si512(base as *const _);
    let b = _mm512_loadu_si512(base.add(4) as *const _);
    (
        _mm512_srlv_epi64(_mm512_unpacklo_epi32(a, b), c.shift),
        _mm512_srlv_epi64(_mm512_unpackhi_epi32(a, b), c.shift),
    )
}

#[inline]
#[target_feature(enable = "avx512f,avx512vpopcntdq")]
unsafe fn zero_fields(x: __m512i, p: __m512i, c: &Masks) -> __m512i {
    let y = _mm512_xor_si512(x, p);
    let t = _mm512_add_epi64(_mm512_and_si512(y, c.m), c.m);
    _mm512_popcnt_epi64(_mm512_andnot_si512(_mm512_or_si512(t, y), c.h))
}

/// Adds per-element match counts of one block to `acc`.
#[inline]
#[target_feature(enable = "avx512f,avx512vpopcntdq")]
pub unsafe fn matches_avx512(words: *const u32, w: &Width, p: __m512i, acc: __m512i, k: Kernel) -> __m512i {
    let mut acc = acc;
    match k {
        Kernel::Pair => {
            for (q, c) in w.pairs.iter().enumerate() {
                acc = _mm512_add_epi64(acc, zero_fields(window_pair(words, q, c), p, c));
            }
        }
        Kernel::Quad => {
            for (g, c) in w.quads.iter().enumerate() {
                let (lo, hi) = window_quad(words, g, c);
                acc = _mm512_add_epi64(acc, zero_fields(lo, p, c));
                acc = _mm512_add_epi64(acc, zero_fields(hi, p, c));
            }
        }
    }
    acc
}

/// Adds the count of every value `0..acc.len()` in one block to `acc[v]`.
#[inline]
#[target_feature(enable = "avx512f,avx512vpopcntdq")]
pub unsafe fn histogram_avx512(words: *const u32, w: &Width, acc: &mut [__m512i]) {
    let step = _mm512_set1_epi64(w.rep as i64);
    for (q, c) in w.pairs.iter().enumerate() {
        let x = window_pair(words, q, c);
        let mut p = _mm512_setzero_si512();
        for a in acc.iter_mut() {
            *a = _mm512_add_epi64(*a, zero_fields(x, p, c));
            p = _mm512_add_epi64(p, step);
        }
    }
}

/// Value `i` of a block read straight from the layout model above.
fn extract(words: &[u32], b: u32, i: usize) -> u32 {
    let (lane, t) = (i % LANES, (i / LANES) as u32);
    let bit = t * b;
    let j = (bit / 32) as usize;
    let x = words[4 * j + lane] as u64 | (words[4 * j + 4 + lane] as u64) << 32;
    ((x >> (bit % 32)) & ((1u64 << b) - 1)) as u32
}

/// Checks the layout model and both kernels against BitPacker4x for every
/// width 1..=32 on random blocks. Returns the number of (block, key) checks.
pub fn self_test(t: &[Width]) -> usize {
    use bitpacking::{BitPacker, BitPacker4x};
    use rand::{rngs::StdRng, Rng, SeedableRng};
    let bp = BitPacker4x::new();
    let mut rng = StdRng::seed_from_u64(7);
    let mut checks = 0;
    for b in 1..=MAX_WIDTH {
        let top = if b == 32 { u32::MAX } else { (1 << b) - 1 };
        for _ in 0..200 {
            let key = match rng.gen_range(0..4) {
                0 => 0,
                1 => top,
                _ => rng.gen::<u32>() & top,
            };
            let mut vals: Vec<u32> = (0..BLOCK)
                .map(|_| if rng.gen_bool(0.3) { key } else { rng.gen::<u32>() & top })
                .collect();
            vals[rng.gen_range(0..BLOCK)] = top;
            assert_eq!(bp.num_bits(&vals), b as u8);
            let mut bytes = vec![0u8; 4 * BLOCK];
            let len = bp.compress(&vals, &mut bytes, b as u8);
            assert_eq!(len, 16 * b as usize);
            let mut words: Vec<u32> = bytemuck::cast_slice(&bytes[..len]).to_vec();
            words.resize(words.len() + PAD_WORDS, 0);
            for (i, &v) in vals.iter().enumerate() {
                assert_eq!(extract(&words, b, i), v, "layout b={b} i={i}");
            }
            let want = vals.iter().filter(|&&v| v == key).count() as u32;
            let w = &t[b as usize];
            assert_eq!(matches_scalar(&words, w, key as u64), want, "scalar b={b}");
            // SAFETY: require_avx512 ran in main; words carries PAD_WORDS of padding.
            for k in [Kernel::Pair, Kernel::Quad] {
                let got = unsafe {
                    let p = _mm512_set1_epi64(((key as u64).wrapping_mul(w.rep)) as i64);
                    _mm512_reduce_add_epi64(matches_avx512(words.as_ptr(), w, p, _mm512_setzero_si512(), k))
                };
                assert_eq!(got as u32, want, "avx512 b={b}");
            }
            if b <= 6 {
                let mut acc = vec![unsafe { _mm512_setzero_si512() }; 1 << b];
                unsafe { histogram_avx512(words.as_ptr(), w, &mut acc) };
                for (v, a) in acc.iter().enumerate() {
                    let n = vals.iter().filter(|&&x| x == v as u32).count() as i64;
                    assert_eq!(unsafe { _mm512_reduce_add_epi64(*a) }, n, "hist b={b} v={v}");
                }
            }
            checks += 1;
        }
    }
    checks
}

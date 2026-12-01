//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

use bitpacking::{BitPacker, BitPacker4x, BitPacker8x};
use rand::{rngs::StdRng, Rng, SeedableRng};
use std::hint::black_box;
use std::time::Instant;

const N: usize = 1 << 20;
const RUNS: usize = 7;
const MIN_RUN_SECS: f64 = 0.05;
const SEED: u64 = 42;
const MAX_BLOCK: usize = 256;

#[derive(Clone, PartialEq)]
enum Values {
    U32(Vec<u32>),
    I64(Vec<i64>),
    U64(Vec<u64>),
}

impl Values {
    fn bytes(&self) -> &[u8] {
        match self {
            Values::U32(v) => bytemuck::cast_slice(v),
            Values::I64(v) => bytemuck::cast_slice(v),
            Values::U64(v) => bytemuck::cast_slice(v),
        }
    }
    fn bytes_mut(&mut self) -> &mut [u8] {
        match self {
            Values::U32(v) => bytemuck::cast_slice_mut(v),
            Values::I64(v) => bytemuck::cast_slice_mut(v),
            Values::U64(v) => bytemuck::cast_slice_mut(v),
        }
    }
    fn zeroed_like(&self) -> Values {
        match self {
            Values::U32(v) => Values::U32(vec![0; v.len()]),
            Values::I64(v) => Values::I64(vec![0; v.len()]),
            Values::U64(v) => Values::U64(vec![0; v.len()]),
        }
    }
}

trait Codec {
    fn name(&self) -> String;
    fn encode(&mut self, v: &Values, out: &mut [u8]) -> usize;
    fn decode(&mut self, enc: &[u8], out: &mut Values);
}

struct Zstd {
    level: i32,
    c: zstd::bulk::Compressor<'static>,
    d: zstd::bulk::Decompressor<'static>,
}

impl Zstd {
    fn new(level: i32) -> Self {
        Zstd {
            level,
            c: zstd::bulk::Compressor::new(level).unwrap(),
            d: zstd::bulk::Decompressor::new().unwrap(),
        }
    }
}

impl Codec for Zstd {
    fn name(&self) -> String {
        format!("zstd-{}", self.level)
    }
    fn encode(&mut self, v: &Values, out: &mut [u8]) -> usize {
        self.c.compress_to_buffer(v.bytes(), out).unwrap()
    }
    fn decode(&mut self, enc: &[u8], out: &mut Values) {
        let dst = out.bytes_mut();
        let n = self.d.decompress_to_buffer(enc, dst).unwrap();
        assert_eq!(n, dst.len());
    }
}

struct Lz4;

impl Codec for Lz4 {
    fn name(&self) -> String {
        "lz4_flex".into()
    }
    fn encode(&mut self, v: &Values, out: &mut [u8]) -> usize {
        lz4_flex::block::compress_into(v.bytes(), out).unwrap()
    }
    fn decode(&mut self, enc: &[u8], out: &mut Values) {
        let dst = out.bytes_mut();
        let n = lz4_flex::block::decompress_into(enc, dst).unwrap();
        assert_eq!(n, dst.len());
    }
}

/// Block layout: one width byte, then the block packed at that width.
/// time_us: 8-byte first value, then blocks of u32 deltas (first delta 0).
/// did_like: each block is the low-32 block followed by the high-32 block.
struct Pack<B: BitPacker> {
    label: &'static str,
    p: B,
}

impl<B: BitPacker> Pack<B> {
    fn new(label: &'static str) -> Self {
        Pack { label, p: B::new() }
    }
    fn put(&self, block: &[u32], out: &mut [u8], pos: usize) -> usize {
        let nb = self.p.num_bits(block);
        out[pos] = nb;
        pos + 1 + self.p.compress(block, &mut out[pos + 1..], nb)
    }
    fn get(&self, enc: &[u8], pos: usize, block: &mut [u32]) -> usize {
        let nb = enc[pos];
        pos + 1 + self.p.decompress(&enc[pos + 1..], block, nb)
    }
}

impl<B: BitPacker> Codec for Pack<B> {
    fn name(&self) -> String {
        self.label.into()
    }
    fn encode(&mut self, v: &Values, out: &mut [u8]) -> usize {
        let bl = B::BLOCK_LEN;
        let mut pos = 0;
        let mut lo = [0u32; MAX_BLOCK];
        let mut hi = [0u32; MAX_BLOCK];
        match v {
            Values::U32(x) => {
                for c in x.chunks_exact(bl) {
                    pos = self.put(c, out, pos);
                }
            }
            Values::I64(x) => {
                out[..8].copy_from_slice(&x[0].to_le_bytes());
                pos = 8;
                let mut prev = x[0];
                for c in x.chunks_exact(bl) {
                    for (d, &t) in lo[..bl].iter_mut().zip(c) {
                        *d = u32::try_from(t - prev).expect("delta fits u32");
                        prev = t;
                    }
                    pos = self.put(&lo[..bl], out, pos);
                }
            }
            Values::U64(x) => {
                for c in x.chunks_exact(bl) {
                    for (j, &w) in c.iter().enumerate() {
                        lo[j] = w as u32;
                        hi[j] = (w >> 32) as u32;
                    }
                    pos = self.put(&lo[..bl], out, pos);
                    pos = self.put(&hi[..bl], out, pos);
                }
            }
        }
        pos
    }
    fn decode(&mut self, enc: &[u8], out: &mut Values) {
        let bl = B::BLOCK_LEN;
        let mut pos = 0;
        let mut lo = [0u32; MAX_BLOCK];
        let mut hi = [0u32; MAX_BLOCK];
        match out {
            Values::U32(x) => {
                for c in x.chunks_exact_mut(bl) {
                    pos = self.get(enc, pos, c);
                }
            }
            Values::I64(x) => {
                let mut acc = i64::from_le_bytes(enc[..8].try_into().unwrap());
                pos = 8;
                for c in x.chunks_exact_mut(bl) {
                    pos = self.get(enc, pos, &mut lo[..bl]);
                    for (t, &d) in c.iter_mut().zip(&lo[..bl]) {
                        acc += d as i64;
                        *t = acc;
                    }
                }
            }
            Values::U64(x) => {
                for c in x.chunks_exact_mut(bl) {
                    pos = self.get(enc, pos, &mut lo[..bl]);
                    pos = self.get(enc, pos, &mut hi[..bl]);
                    for (j, w) in c.iter_mut().enumerate() {
                        *w = lo[j] as u64 | (hi[j] as u64) << 32;
                    }
                }
            }
        }
        assert_eq!(pos, enc.len());
    }
}

fn zipf_keys(rng: &mut StdRng, n_values: usize, s: f64) -> Vec<u32> {
    let mut cdf: Vec<f64> = (1..=n_values).map(|k| (k as f64).powf(-s)).collect();
    let mut acc = 0.0;
    for c in cdf.iter_mut() {
        acc += *c;
        *c = acc;
    }
    let total = acc;
    (0..N)
        .map(|_| {
            let u = rng.gen::<f64>() * total;
            cdf.partition_point(|&c| c < u).min(n_values - 1) as u32
        })
        .collect()
}

fn timestamps(rng: &mut StdRng) -> Vec<i64> {
    let mut t: i64 = 1_700_000_000_000_000;
    (0..N)
        .map(|_| {
            let d: i64 = if rng.gen_bool(0.999) {
                rng.gen_range(50..=500)
            } else {
                rng.gen_range(501..=100_000)
            };
            t += d;
            t
        })
        .collect()
}

fn secs_per_op(reps: usize, f: &mut dyn FnMut()) -> f64 {
    let t = Instant::now();
    for _ in 0..reps {
        f();
    }
    t.elapsed().as_secs_f64() / reps as f64
}

fn reps_for(f: &mut dyn FnMut()) -> usize {
    f();
    let one = secs_per_op(1, f);
    ((MIN_RUN_SECS / one).ceil() as usize).max(1)
}

fn median(mut s: Vec<f64>) -> f64 {
    s.sort_by(|a, b| a.partial_cmp(b).unwrap());
    s[s.len() / 2]
}

struct Row {
    bytes: usize,
    enc_mbs: f64,
    dec_mbs: f64,
    checks: usize,
}

fn measure(codec: &mut dyn Codec, v: &Values) -> Row {
    let raw = v.bytes().len();
    let mut enc = vec![0u8; raw * 2 + 4096];
    let mut dec = v.zeroed_like();
    let mut check = v.zeroed_like();
    let len = codec.encode(v, &mut enc);
    let mut checks = 0;

    let enc_reps = reps_for(&mut || {
        black_box(codec.encode(black_box(v), &mut enc));
    });
    let mut enc_s = Vec::new();
    for _ in 0..RUNS {
        enc_s.push(secs_per_op(enc_reps, &mut || {
            black_box(codec.encode(black_box(v), &mut enc));
        }));
        assert_eq!(codec.encode(v, &mut enc), len);
        check.bytes_mut().fill(0);
        codec.decode(&enc[..len], &mut check);
        assert!(check == *v, "{} encode round trip", codec.name());
        checks += 1;
    }

    let encoded = enc[..len].to_vec();
    let dec_reps = reps_for(&mut || {
        codec.decode(black_box(&encoded), &mut dec);
        black_box(&mut dec);
    });
    let mut dec_s = Vec::new();
    for _ in 0..RUNS {
        dec.bytes_mut().fill(0);
        dec_s.push(secs_per_op(dec_reps, &mut || {
            codec.decode(black_box(&encoded), &mut dec);
            black_box(&mut dec);
        }));
        assert!(dec == *v, "{} decode round trip", codec.name());
        checks += 1;
    }

    Row {
        bytes: len,
        enc_mbs: raw as f64 / 1e6 / median(enc_s),
        dec_mbs: raw as f64 / 1e6 / median(dec_s),
        checks,
    }
}

fn main() {
    let mut rng = StdRng::seed_from_u64(SEED);
    let columns: Vec<(&str, Values)> = vec![
        ("dict_lowcard", Values::U32(zipf_keys(&mut rng, 40, 1.1))),
        ("dict_highcard", Values::U32(zipf_keys(&mut rng, 300_000, 1.0))),
        ("time_us", Values::I64(timestamps(&mut rng))),
        ("did_like", Values::U64((0..N).map(|_| rng.gen()).collect())),
    ];
    let mut codecs: Vec<Box<dyn Codec>> = vec![
        Box::new(Zstd::new(1)),
        Box::new(Zstd::new(3)),
        Box::new(Lz4),
        Box::new(Pack::<BitPacker4x>::new("bitpack4x")),
        Box::new(Pack::<BitPacker8x>::new("bitpack8x")),
    ];

    println!("libzstd {}", zstd::zstd_safe::version_string());
    #[cfg(target_arch = "x86_64")]
    println!("avx2 {}", is_x86_feature_detected!("avx2"));
    if let Values::U32(v) = &columns[1].1 {
        let distinct = v.iter().collect::<std::collections::HashSet<_>>().len();
        println!("dict_highcard distinct keys {distinct}, max {}", v.iter().max().unwrap());
    }
    println!();
    println!("| column | codec | bytes | bits/value | ratio | encode MB/s | decode MB/s | round trips verified |");
    println!("|---|---|---:|---:|---:|---:|---:|---:|");
    for (name, v) in &columns {
        let raw = v.bytes().len();
        for c in codecs.iter_mut() {
            let r = measure(c.as_mut(), v);
            println!(
                "| {name} | {} | {} | {:.2} | {:.2} | {:.0} | {:.0} | {} |",
                c.name(),
                r.bytes,
                r.bytes as f64 * 8.0 / N as f64,
                raw as f64 / r.bytes as f64,
                r.enc_mbs,
                r.dec_mbs,
                r.checks
            );
        }
    }
}

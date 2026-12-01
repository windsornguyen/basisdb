//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Hardware floors for the design experiments. `floors st` runs the
//! single-thread measurements and belongs under `taskset -c <one core>`;
//! `floors mt` runs the all-thread ones under `taskset -c <all cores>`.
//! Every figure is the median of SAMPLES timed samples after one warmup.

use rayon::prelude::*;
use std::collections::HashMap;
use std::hint::black_box;
use std::time::Instant;

const SAMPLES: usize = 7;
const MIB: usize = 1 << 20;
const GIB: usize = 1 << 30;
const N: usize = 1 << 20;
const SORT_RADIX: u16 = 492;

struct XorShift(u64);

impl XorShift {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

/// Median seconds of one call of `f`, which runs `reps` inner repetitions.
fn time(reps: usize, mut f: impl FnMut()) -> f64 {
    f();
    let mut s: Vec<f64> = (0..SAMPLES)
        .map(|_| {
            let t = Instant::now();
            f();
            t.elapsed().as_secs_f64() / reps as f64
        })
        .collect();
    s.sort_by(|a, b| a.partial_cmp(b).unwrap());
    s[SAMPLES / 2]
}

fn sum(v: &[u32]) -> u32 {
    v.iter().fold(0u32, |a, &x| a.wrapping_add(x))
}

fn words(bytes: usize) -> Vec<u32> {
    (0..bytes / 4).map(|i| i as u32).collect()
}

fn bandwidth(label: &str, bytes: usize, reps: usize, par: bool) {
    let v = words(bytes);
    let s = time(reps, || {
        for _ in 0..reps {
            let r = if par {
                v.par_chunks(64 * 1024).map(sum).reduce(|| 0, u32::wrapping_add)
            } else {
                sum(black_box(&v))
            };
            black_box(r);
        }
    });
    println!("{label}: {:.1} GB/s", bytes as f64 / s / 1e9);
}

fn copy() {
    let src = words(GIB);
    let mut dst = vec![1u32; GIB / 4];
    let s = time(1, || dst.copy_from_slice(black_box(&src)));
    black_box(&dst);
    println!("copy_from_slice 1 GiB, 1 thread: {:.1} GB/s (bytes copied / time)", GIB as f64 / s / 1e9);
}

fn count_eq() {
    let mut r = XorShift(7);
    let v: Vec<u32> = (0..N).map(|_| (r.next() % 64) as u32).collect();
    let reps = 200;
    let s = time(reps, || {
        for _ in 0..reps {
            let key = black_box(5u32);
            black_box(black_box(&v).iter().filter(|&&x| x == key).count());
        }
    });
    println!("count u32 == key, 1,048,576 values: {:.4} ns/value ({:.1} µs)", s * 1e9 / N as f64, s * 1e6);
}

fn sort() {
    let mut r = XorShift(11);
    let input: Vec<u64> = (0..N).map(|_| r.next()).collect();
    let mut buf = input.clone();
    let mut samples: Vec<f64> = (0..=SAMPLES)
        .map(|_| {
            buf.copy_from_slice(&input);
            let t = Instant::now();
            buf.sort_unstable();
            t.elapsed().as_secs_f64()
        })
        .skip(1)
        .collect();
    black_box(&buf);
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
    println!("sort_unstable 1,048,576 random u64: {:.3} ms", samples[SAMPLES / 2] * 1e3);
}

/// Counting sort: histogram, exclusive prefix sum, scatter of row ids. The
/// scatter alone, from precomputed offsets, is the single pass it cannot beat.
fn counting_sort() {
    let mut r = XorShift(13);
    let keys: Vec<u16> = (0..N).map(|_| (r.next() % SORT_RADIX as u64) as u16).collect();
    let mut out = vec![0u32; N];
    let mut offsets = vec![0u32; SORT_RADIX as usize];
    let full = time(1, || {
        let mut counts = [0u32; SORT_RADIX as usize];
        for &k in black_box(&keys) {
            counts[k as usize] += 1;
        }
        let mut acc = 0;
        for (o, c) in offsets.iter_mut().zip(counts) {
            *o = acc;
            acc += c;
        }
        for (row, &k) in keys.iter().enumerate() {
            let o = &mut offsets[k as usize];
            out[*o as usize] = row as u32;
            *o += 1;
        }
        black_box(&out);
    });
    let mut start = vec![0u32; SORT_RADIX as usize];
    let mut acc = 0;
    let mut counts = [0u32; SORT_RADIX as usize];
    keys.iter().for_each(|&k| counts[k as usize] += 1);
    for (o, c) in start.iter_mut().zip(counts) {
        *o = acc;
        acc += c;
    }
    let scatter = time(1, || {
        offsets.copy_from_slice(&start);
        for (row, &k) in black_box(&keys).iter().enumerate() {
            let o = &mut offsets[k as usize];
            out[*o as usize] = row as u32;
            *o += 1;
        }
        black_box(&out);
    });
    println!("counting sort 1,048,576 keys in 0..492, scatter row ids: {:.3} ms", full * 1e3);
    println!("  scatter pass alone: {:.3} ms", scatter * 1e3);
}

fn lookups<S: std::hash::BuildHasher + Default>(label: &str, size: usize) {
    let mut r = XorShift(17);
    let keys: Vec<u64> = (0..size).map(|_| r.next()).collect();
    let map: HashMap<u64, u64, S> = keys.iter().map(|&k| (k, k)).collect();
    let probes: Vec<u64> = (0..N).map(|_| keys[(r.next() % size as u64) as usize]).collect();
    let s = time(probes.len(), || {
        let mut acc = 0u64;
        for p in black_box(&probes) {
            acc = acc.wrapping_add(map[p]);
        }
        black_box(acc);
    });
    println!("HashMap<u64,u64> hit, {label}, {size} entries: {:.2} ns", s * 1e9);
}

fn rayon_dispatch() {
    let reps = 100_000;
    let par = time(reps, || {
        for _ in 0..reps {
            (0..8u32).into_par_iter().for_each(|i| {
                black_box(i);
            });
        }
    });
    let join = time(reps, || {
        for _ in 0..reps {
            rayon::join(|| black_box(()), || black_box(()));
        }
    });
    let join_in = rayon::scope(|_| {
        time(reps, || {
            for _ in 0..reps {
                rayon::join(|| black_box(()), || black_box(()));
            }
        })
    });
    println!("rayon threads: {}", rayon::current_num_threads());
    println!("empty par_iter over 8 items, from main thread: {:.3} µs", par * 1e6);
    println!("rayon::join of two empty closures, from main thread: {:.3} µs", join * 1e6);
    println!("rayon::join of two empty closures, inside a pool thread: {:.3} µs", join_in * 1e6);
}

fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("st") => {
            bandwidth("read u32 sum 4 MiB, 1 thread", 4 * MIB, 200, false);
            bandwidth("read u32 sum 1 GiB, 1 thread", GIB, 1, false);
            copy();
            count_eq();
            sort();
            counting_sort();
            lookups::<std::hash::RandomState>("std SipHash", 1024);
            lookups::<std::hash::RandomState>("std SipHash", N);
            lookups::<foldhash::fast::RandomState>("foldhash", 1024);
            lookups::<foldhash::fast::RandomState>("foldhash", N);
        }
        Some("mt") => {
            println!("rayon threads: {}", rayon::current_num_threads());
            bandwidth("read u32 sum 4 MiB, all threads", 4 * MIB, 200, true);
            bandwidth("read u32 sum 1 GiB, all threads", GIB, 1, true);
            rayon_dispatch();
        }
        _ => panic!("usage: floors st|mt"),
    }
}

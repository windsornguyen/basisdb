//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

#[cfg(not(target_arch = "x86_64"))]
compile_error!("design-compressed measures AVX-512 kernels and builds only for x86-64.");

mod column;
mod swar;

use column::*;
use swar::Kernel;
use rand::{rngs::StdRng, Rng, SeedableRng};
use std::fmt::Debug;
use std::hint::black_box;
use std::time::Instant;

const N: usize = 1 << 20;
const RUNS: usize = 7;
const MIN_RUN_SECS: f64 = 0.05;
const SEED: u64 = 42;
const COLLECTIONS: usize = 40;
const DIDS: usize = 300_000;

/// Same generator and seed as exp-codecs, so both columns match its data.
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

fn median(mut s: Vec<f64>) -> f64 {
    s.sort_by(|a, b| a.partial_cmp(b).unwrap());
    s[s.len() / 2]
}

/// Median of 7 runs of seconds per operation; every run's result must equal `want`.
fn bench<T: PartialEq + Debug>(want: &T, mut f: impl FnMut() -> T) -> f64 {
    assert_eq!(&f(), want);
    let t = Instant::now();
    assert_eq!(&black_box(f()), want);
    let reps = ((MIN_RUN_SECS / t.elapsed().as_secs_f64()).ceil() as usize).max(1);
    let mut s = Vec::new();
    for _ in 0..RUNS {
        let t = Instant::now();
        let mut last = None;
        for _ in 0..reps {
            last = Some(black_box(f()));
        }
        s.push(t.elapsed().as_secs_f64() / reps as f64);
        assert_eq!(last.as_ref(), Some(want));
    }
    median(s)
}

fn row(label: &str, secs: f64, base: f64, extra: &str) {
    println!(
        "| {label} | {:.3} | {:.1} | {:.2}x | {extra} |",
        secs * 1e6,
        N as f64 / (secs * 1e9),
        base / secs
    );
}

fn width_histogram(c: &Packed) -> String {
    let mut n = [0usize; 33];
    for &b in &c.widths {
        n[b as usize] += 1;
    }
    (0..33).filter(|&b| n[b] > 0).map(|b| format!("{b}:{}", n[b])).collect::<Vec<_>>().join(" ")
}

fn filters(name: &str, raw: &[u32], c: &Packed, t: &[swar::Width], keys: &[u32], runs: Option<&Runs>) {
    for &k in keys {
        let want = raw.iter().filter(|&&v| v == k).count() as u64;
        println!("\n`{name}` k={k}: {want} matching rows, {} of {} blocks pass min/max\n", minmax_survivors(c, k), c.widths.len());
        println!("| method | µs/op | rows/ns | vs (a) | notes |");
        println!("|---|---:|---:|---:|---|");
        let per_block = bench(&want, || count_unpack(c, black_box(k)));
        let batch = bench(&want, || count_unpack_batch(c, black_box(k)));
        let base = per_block.min(batch);
        row("(a) unpack 128-row block + compare", per_block, base, "");
        row("(a) unpack 1024-row batch + compare", batch, base, "");
        let s = bench(&want, || count_swar_scalar(c, t, black_box(k)));
        row("(b) SWAR on packed, u64 scalar", s, base, "");
        let pair = bench(&want, || count_swar_avx512(c, t, black_box(k), Kernel::Pair));
        row("(b) SWAR on packed, AVX-512 pair kernel", pair, base, "");
        let quad = bench(&want, || count_swar_avx512(c, t, black_box(k), Kernel::Quad));
        row("(b) SWAR on packed, AVX-512 quad kernel", quad, base, "");
        let (kernel, name) = if pair <= quad { (Kernel::Pair, "pair") } else { (Kernel::Quad, "quad") };
        let s = bench(&want, || count_minmax_avx512(c, t, black_box(k), kernel));
        row("(c) min/max skip + AVX-512 SWAR", s, base, &format!("{name} kernel (faster in (b))"));
        if c.card > 0 {
            let s = bench(&want, || count_hist(c, black_box(k)));
            row("(d) per-block histogram lookup", s, base, "");
        }
        if let Some(r) = runs {
            let s = bench(&want, || r.count(black_box(k)));
            row("self-sorted RLE", s, base, &format!("{} runs", r.0.len()));
        }
    }
}

fn main() {
    swar::require_avx512();
    let t = swar::tables();
    let checks = swar::self_test(&t);
    println!("self-test: widths 1..=32, {checks} random blocks, layout + scalar + AVX-512 counts match BitPacker4x; histogram kernel checked for widths 1..=6");

    let mut rng = StdRng::seed_from_u64(SEED);
    let coll_raw = zipf_keys(&mut rng, COLLECTIONS, 1.1);
    let did_raw = zipf_keys(&mut rng, DIDS, 1.0);
    let coll = Packed::encode(&coll_raw, COLLECTIONS);
    let did = Packed::encode(&did_raw, 0);
    let runs = Runs::from_values(&coll_raw, COLLECTIONS);
    let blocks = coll.widths.len();

    println!("\n## Storage\n");
    println!("| column | structure | bytes | bits/row |");
    println!("|---|---|---:|---:|");
    let st = |c: &str, s: &str, b: usize| println!("| {c} | {s} | {b} | {:.3} |", b as f64 * 8.0 / N as f64);
    st("collection", "bit-packed (width byte + BitPacker4x blocks)", coll.packed_bytes());
    st("collection", "min/max as 2 x u8 per block", 2 * blocks);
    st("collection", "histogram, 40 x u8 per block (dense)", coll.hist.len());
    let distinct = distinct_per_block(&coll);
    st("collection", &format!("histogram, sparse (u8 value, u8 count), {distinct:.2} distinct per block"), (2.0 * distinct * blocks as f64).round() as usize);
    st("collection", "self-sorted RLE, (u32, u32) per run", 8 * runs.0.len());
    st("did", "bit-packed (width byte + BitPacker4x blocks)", did.packed_bytes());
    st("did", "min/max as 2 x u32 per block", 8 * did.widths.len());
    println!("\nblock widths (width:blocks): collection {}; did {}", width_histogram(&coll), width_histogram(&did));

    println!("\n## Unpack only (no operator)\n");
    println!("| column | µs/op | rows/ns |");
    println!("|---|---:|---:|");
    for (name, c) in [("collection", &coll), ("did", &did)] {
        let want = decode_only(c);
        let s = bench(&want, || decode_only(black_box(c)));
        println!("| {name} | {:.2} | {:.1} |", s * 1e6, N as f64 / (s * 1e9));
    }

    println!("\n## count(*) WHERE key = k");
    filters("collection", &coll_raw, &coll, &t, &[0, 10, 39], Some(&runs));
    filters("did", &did_raw, &did, &t, &[0, 1000, 100_000], None);

    println!("\n## count(*) GROUP BY collection\n");
    let mut want = vec![0u64; COLLECTIONS];
    for &v in &coll_raw {
        want[v as usize] += 1;
    }
    println!("| method | µs/op | rows/ns | vs (a) | notes |");
    println!("|---|---:|---:|---:|---|");
    let per_block = bench(&want, || group_unpack(black_box(&coll)));
    let batch = bench(&want, || group_unpack_batch(black_box(&coll)));
    let base = per_block.min(batch);
    row("(a) unpack 128-row block + 4 x 40-slot arrays", per_block, base, "");
    row("(a) unpack 1024-row batch + 4 x 40-slot arrays", batch, base, "");
    let s = bench(&want, || group_swar_avx512(black_box(&coll), &t));
    row("(b) AVX-512 SWAR equality popcount per value", s, base, "pair kernel, no extra storage");
    let s = bench(&want, || group_hist(black_box(&coll)));
    row("(b) sum of per-block histograms", s, base, "40 B/block");
    let s = bench(&want, || black_box(&runs).group(COLLECTIONS));
    row("self-sorted RLE", s, base, &format!("{} runs", runs.0.len()));
}

//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

use std::collections::HashSet;

/// A hash set with ahash, whose methods are inherent so trait calls cannot recurse.
type AHashSet<T> = HashSet<T, ahash::RandomState>;
use rand::{rngs::StdRng, Rng, SeedableRng};
use rayon::prelude::*;
use roaring::RoaringBitmap;
use std::hint::black_box;
use std::time::Instant;

const SEG: usize = 1 << 16;
const WORDS: usize = SEG / 64;
/// Segments per column, `ROARING_SEGMENTS` to shrink a smoke run.
fn segments() -> usize {
    std::env::var("ROARING_SEGMENTS").ok().and_then(|v| v.parse().ok()).unwrap_or(160)
}
fn rows() -> usize {
    SEG * segments()
}
const IDS: usize = 1 << 20;
const RUNS: usize = 7;
const MIN_RUN_SECS: f64 = 0.05;

fn secs(reps: usize, f: &mut dyn FnMut()) -> f64 {
    let t = Instant::now();
    for _ in 0..reps {
        f();
    }
    t.elapsed().as_secs_f64() / reps as f64
}

/// Median seconds per call over RUNS timed batches, each long enough to swamp timer noise.
fn time(mut f: impl FnMut()) -> f64 {
    f();
    let reps = ((MIN_RUN_SECS / secs(1, &mut f)).ceil() as usize).max(1);
    let mut s: Vec<f64> = (0..RUNS).map(|_| secs(reps, &mut f)).collect();
    s.sort_by(f64::total_cmp);
    s[RUNS / 2]
}

fn ns_per_row(t: f64, rows: usize) -> String {
    format!("{:.3}", t * 1e9 / rows as f64)
}

fn zipf(rng: &mut StdRng, n: usize, values: usize, s: f64) -> Vec<u32> {
    let mut cdf: Vec<f64> = (1..=values).map(|k| (k as f64).powf(-s)).collect();
    let mut acc = 0.0;
    for c in cdf.iter_mut() {
        acc += *c;
        *c = acc;
    }
    (0..n)
        .map(|_| {
            let u = rng.gen::<f64>() * acc;
            cdf.partition_point(|&c| c < u).min(values - 1) as u32
        })
        .collect()
}

/// Each row is in the set with probability p, as one dense bitmap per segment.
fn random_mask(rng: &mut StdRng, p: f64) -> Vec<[u64; WORDS]> {
    (0..segments())
        .map(|_| {
            let mut m = [0u64; WORDS];
            for i in 0..SEG {
                if rng.gen_bool(p) {
                    m[i / 64] |= 1 << (i % 64);
                }
            }
            m
        })
        .collect()
}

fn to_roaring(m: &[u64; WORDS]) -> RoaringBitmap {
    RoaringBitmap::from_sorted_iter(positions(m)).unwrap()
}

fn positions(m: &[u64; WORDS]) -> impl Iterator<Item = u32> + '_ {
    m.iter().enumerate().flat_map(|(w, &word)| {
        let mut x = word;
        std::iter::from_fn(move || {
            if x == 0 {
                return None;
            }
            let b = x.trailing_zeros();
            x &= x - 1;
            Some(w as u32 * 64 + b)
        })
    })
}

// ---------------------------------------------------------------------------
// 1. Exact COUNT(DISTINCT id) GROUP BY g

trait DistinctSet: Send {
    fn new() -> Self;
    fn insert(&mut self, id: u32);
    fn merge(&mut self, other: Self);
    fn len(&self) -> u64;
    fn bytes(&self) -> usize;
}

impl DistinctSet for AHashSet<u32> {
    fn new() -> Self {
        HashSet::with_hasher(ahash::RandomState::new())
    }
    fn insert(&mut self, id: u32) {
        HashSet::insert(self, id);
    }
    fn merge(&mut self, other: Self) {
        self.extend(other);
    }
    fn len(&self) -> u64 {
        HashSet::len(self) as u64
    }
    fn bytes(&self) -> usize {
        self.capacity() * 5
    }
}

impl DistinctSet for RoaringBitmap {
    fn new() -> Self {
        RoaringBitmap::new()
    }
    fn insert(&mut self, id: u32) {
        RoaringBitmap::insert(self, id);
    }
    fn merge(&mut self, other: Self) {
        *self |= other;
    }
    fn len(&self) -> u64 {
        RoaringBitmap::len(self)
    }
    fn bytes(&self) -> usize {
        self.serialized_size()
    }
}

/// One bit per possible id: the floor when ids are dense and groups are few.
struct Bitset(Vec<u64>);

impl DistinctSet for Bitset {
    fn new() -> Self {
        Bitset(vec![0; IDS / 64])
    }
    fn insert(&mut self, id: u32) {
        self.0[id as usize / 64] |= 1 << (id % 64);
    }
    fn merge(&mut self, other: Self) {
        for (a, b) in self.0.iter_mut().zip(other.0) {
            *a |= b;
        }
    }
    fn len(&self) -> u64 {
        self.0.iter().map(|w| w.count_ones() as u64).sum()
    }
    fn bytes(&self) -> usize {
        self.0.len() * 8
    }
}

/// Groups are created on first sight, so sparse group keys cost nothing until used.
fn distinct_serial<S: DistinctSet>(g: &[u32], id: &[u32], groups: usize) -> Vec<Option<S>> {
    let mut sets: Vec<Option<S>> = (0..groups).map(|_| None).collect();
    for (&g, &id) in g.iter().zip(id) {
        sets[g as usize].get_or_insert_with(S::new).insert(id);
    }
    sets
}

fn distinct_parallel<S: DistinctSet>(g: &[u32], id: &[u32], groups: usize) -> Vec<Option<S>> {
    g.par_chunks(SEG)
        .zip(id.par_chunks(SEG))
        .fold(
            || (0..groups).map(|_| None).collect::<Vec<Option<S>>>(),
            |mut sets, (g, id)| {
                for (&g, &id) in g.iter().zip(id) {
                    sets[g as usize].get_or_insert_with(S::new).insert(id);
                }
                sets
            },
        )
        .reduce(
            || (0..groups).map(|_| None).collect(),
            |mut a, b| {
                for (x, y) in a.iter_mut().zip(b) {
                    match (x.as_mut(), y) {
                        (Some(x), Some(y)) => x.merge(y),
                        (None, y) => *x = y,
                        (_, None) => {}
                    }
                }
                a
            },
        )
}

fn counts<S: DistinctSet>(sets: &[Option<S>]) -> Vec<u64> {
    sets.iter().map(|s| s.as_ref().map_or(0, S::len)).collect()
}

fn bytes<S: DistinctSet>(sets: &[Option<S>]) -> usize {
    sets.iter().flatten().map(S::bytes).sum()
}

fn distinct_row<S: DistinctSet>(name: &str, label: &str, g: &[u32], id: &[u32], groups: usize, want: &[u64]) {
    let serial = distinct_serial::<S>(g, id, groups);
    assert_eq!(counts(&serial), want, "{name} serial counts");
    assert_eq!(counts(&distinct_parallel::<S>(g, id, groups)), want, "{name} parallel counts");
    let t1 = time(|| {
        black_box(distinct_serial::<S>(black_box(g), id, groups));
    });
    let tn = time(|| {
        black_box(distinct_parallel::<S>(black_box(g), id, groups));
    });
    println!(
        "| {label} | {name} | {} | {} | {:.1} |",
        ns_per_row(t1, g.len()),
        ns_per_row(tn, g.len()),
        bytes(&serial) as f64 / 1e6
    );
}

fn count_distinct(rng: &mut StdRng) {
    println!("\n## 1. Exact COUNT(DISTINCT id) GROUP BY g, {} rows, ids Zipf(1.0) over {IDS}\n", rows());
    println!("| groups | set | ns/row, 1 thread | ns/row, all threads | final MB |");
    println!("|---|---|---:|---:|---:|");
    let id = zipf(rng, rows(), IDS, 1.0);
    for (label, groups, g) in [
        ("40, Zipf(1.1)", 40, zipf(rng, rows(), 40, 1.1)),
        ("100,000 uniform", 100_000, (0..rows()).map(|_| rng.gen_range(0..100_000)).collect()),
    ] {
        let want: Vec<u64> = {
            let mut pairs: Vec<u64> = g.iter().zip(&id).map(|(&g, &i)| (g as u64) << 32 | i as u64).collect();
            pairs.sort_unstable();
            pairs.dedup();
            let mut c = vec![0u64; groups];
            for p in pairs {
                c[(p >> 32) as usize] += 1;
            }
            c
        };
        distinct_row::<AHashSet<u32>>("hash set", label, &g, &id, groups, &want);
        distinct_row::<RoaringBitmap>("roaring", label, &g, &id, groups, &want);
        if groups <= 1000 {
            distinct_row::<Bitset>("bitset", label, &g, &id, groups, &want);
        }
    }
}

// ---------------------------------------------------------------------------
// 2. Deletion vector during a scan: sum of live rows

fn sum_all(v: &[i64]) -> i64 {
    v.iter().sum()
}

fn sum_dense(v: &[i64], dead: &[[u64; WORDS]]) -> i64 {
    let mut s = 0i64;
    for (seg, m) in v.chunks_exact(SEG).zip(dead) {
        for (vals, &w) in seg.chunks_exact(64).zip(m.iter()) {
            for (j, &x) in vals.iter().enumerate() {
                s += x & (((w >> j) & 1) as i64 - 1);
            }
        }
    }
    s
}

/// Invertible aggregates only: sum everything, then subtract the dead rows.
fn sum_minus_dead(v: &[i64], dead: &[RoaringBitmap]) -> i64 {
    let mut s = 0i64;
    for (seg, d) in v.chunks_exact(SEG).zip(dead) {
        s += sum_all(seg);
        for i in d {
            s -= seg[i as usize];
        }
    }
    s
}

/// Any aggregate: run the kernel on each live gap between dead rows.
fn sum_gaps(v: &[i64], dead: &[RoaringBitmap]) -> i64 {
    let mut s = 0i64;
    for (seg, d) in v.chunks_exact(SEG).zip(dead) {
        let mut start = 0usize;
        for i in d {
            s += sum_all(&seg[start..i as usize]);
            start = i as usize + 1;
        }
        s += sum_all(&seg[start..]);
    }
    s
}

fn deletion_vectors(rng: &mut StdRng) {
    println!("\n## 2. Sum of live rows under a deletion vector, {} rows in {} segments\n", rows(), segments());
    println!("| deleted | no deletes | dense mask | roaring, sum minus dead | roaring, gaps | dense KiB/segment | roaring KiB/segment |");
    println!("|---:|---:|---:|---:|---:|---:|---:|");
    let v: Vec<i64> = (0..rows()).map(|_| rng.gen_range(-1_000_000..1_000_000)).collect();
    for p in [0.0001, 0.01, 0.1, 0.5] {
        let dense = random_mask(rng, p);
        let roar: Vec<RoaringBitmap> = dense.iter().map(to_roaring).collect();
        let want = sum_dense(&v, &dense);
        assert_eq!(sum_minus_dead(&v, &roar), want);
        assert_eq!(sum_gaps(&v, &roar), want);
        let kib = roar.iter().map(|r| r.serialized_size()).sum::<usize>() as f64 / segments() as f64 / 1024.0;
        println!(
            "| {}% | {} | {} | {} | {} | 8.0 | {:.2} |",
            p * 100.0,
            ns_per_row(time(|| {
                black_box(sum_all(black_box(&v)));
            }), rows()),
            ns_per_row(time(|| {
                black_box(sum_dense(black_box(&v), &dense));
            }), rows()),
            ns_per_row(time(|| {
                black_box(sum_minus_dead(black_box(&v), &roar));
            }), rows()),
            ns_per_row(time(|| {
                black_box(sum_gaps(black_box(&v), &roar));
            }), rows()),
            kib
        );
    }
}

// ---------------------------------------------------------------------------
// 3. AND of two filter selections

fn and_dense(a: &[[u64; WORDS]], b: &[[u64; WORDS]]) -> u64 {
    a.iter()
        .zip(b)
        .map(|(x, y)| x.iter().zip(y).map(|(p, q)| (p & q).count_ones() as u64).sum::<u64>())
        .sum()
}

fn and_roaring(a: &[RoaringBitmap], b: &[RoaringBitmap]) -> u64 {
    a.iter().zip(b).map(|(x, y)| x.intersection_len(y)).sum()
}

fn and_lists(a: &[Vec<u16>], b: &[Vec<u16>]) -> u64 {
    let mut n = 0u64;
    for (x, y) in a.iter().zip(b) {
        let (mut i, mut j) = (0, 0);
        while i < x.len() && j < y.len() {
            let (p, q) = (x[i], y[j]);
            n += (p == q) as u64;
            i += (p <= q) as usize;
            j += (q <= p) as usize;
        }
    }
    n
}

fn selections(rng: &mut StdRng) {
    println!("\n## 3. AND of two independent selections, {} rows in {} segments\n", rows(), segments());
    println!("| selectivity of each | dense bitmap | roaring | sorted row lists |");
    println!("|---:|---:|---:|---:|");
    for p in [0.0001, 0.01, 0.1, 0.5] {
        let (da, db) = (random_mask(rng, p), random_mask(rng, p));
        let ra: Vec<RoaringBitmap> = da.iter().map(to_roaring).collect();
        let rb: Vec<RoaringBitmap> = db.iter().map(to_roaring).collect();
        let la: Vec<Vec<u16>> = da.iter().map(|m| positions(m).map(|x| x as u16).collect()).collect();
        let lb: Vec<Vec<u16>> = db.iter().map(|m| positions(m).map(|x| x as u16).collect()).collect();
        let want = and_dense(&da, &db);
        assert_eq!(and_roaring(&ra, &rb), want);
        assert_eq!(and_lists(&la, &lb), want);
        println!(
            "| {}% | {} | {} | {} |",
            p * 100.0,
            ns_per_row(time(|| {
                black_box(and_dense(black_box(&da), &db));
            }), rows()),
            ns_per_row(time(|| {
                black_box(and_roaring(black_box(&ra), &rb));
            }), rows()),
            ns_per_row(time(|| {
                black_box(and_lists(black_box(&la), &lb));
            }), rows()),
        );
    }
}

// ---------------------------------------------------------------------------
// 4. Equality filter: scan the codes, or read a posting list

const TARGET: u8 = 7;

fn filter_scan(codes: &[u8], v: &[i64]) -> (u64, i64) {
    let (mut n, mut s) = (0u64, 0i64);
    for (&c, &x) in codes.iter().zip(v) {
        let hit = (c == TARGET) as i64;
        n += hit as u64;
        s += x & -hit;
    }
    (n, s)
}

fn filter_postings(postings: &RoaringBitmap, v: &[i64]) -> (u64, i64) {
    let mut s = 0i64;
    for i in postings {
        s += v[i as usize];
    }
    (postings.len(), s)
}

fn posting_lists(rng: &mut StdRng) {
    println!("\n## 4. count and sum WHERE code = v over {} rows of one-byte codes\n", rows());
    println!("| selectivity | scan | roaring posting list | posting list KiB |");
    println!("|---:|---:|---:|---:|");
    let v: Vec<i64> = (0..rows()).map(|_| rng.gen_range(-1_000_000..1_000_000)).collect();
    for p in [0.00001, 0.001, 0.01, 0.1] {
        let codes: Vec<u8> = (0..rows())
            .map(|_| if rng.gen_bool(p) { TARGET } else { rng.gen_range(8..=255) })
            .collect();
        let postings = RoaringBitmap::from_sorted_iter(
            codes.iter().enumerate().filter(|(_, &c)| c == TARGET).map(|(i, _)| i as u32),
        )
        .unwrap();
        let want = filter_scan(&codes, &v);
        assert_eq!(filter_postings(&postings, &v), want);
        println!(
            "| {}% | {} | {} | {:.1} |",
            p * 100.0,
            ns_per_row(time(|| {
                black_box(filter_scan(black_box(&codes), &v));
            }), rows()),
            ns_per_row(time(|| {
                black_box(filter_postings(black_box(&postings), &v));
            }), rows()),
            postings.serialized_size() as f64 / 1024.0
        );
    }
}

fn main() {
    let mut rng = StdRng::seed_from_u64(42);
    println!("threads {}", rayon::current_num_threads());
    count_distinct(&mut rng);
    deletion_vectors(&mut rng);
    selections(&mut rng);
    posting_lists(&mut rng);
}

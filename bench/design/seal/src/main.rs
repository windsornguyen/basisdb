//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

use rayon::prelude::*;
use std::ops::Range;
use std::time::Instant;

const ROWS: usize = 10_000_000;
const SEG_ROWS: usize = 1 << 20;
const ROW_BITS: u32 = 20;
const USERS: usize = 1_000_000;
const NCOLL: usize = 40;
const NULL: u8 = u8::MAX;
const SEED: u64 = 0xB5C0_FFEE_1520_2612;
const REPS: usize = 5;
const SORT_KEY_DISTINCT_DIVISOR: usize = 1024;
const RADIX_DIGIT_BITS: u32 = 8;
const EVICT_BYTES: usize = 128 << 20;
const CACHE_LINE: usize = 64;

const K_COMMIT: u8 = 0;
const OP_CREATE: u8 = 0;

type Groups = [u64; 64];

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
}

struct Zipf {
    cdf: Vec<f64>,
}

impl Zipf {
    fn new(n: usize, s: f64) -> Self {
        let mut acc = 0.0;
        let mut cdf = Vec::with_capacity(n);
        for i in 1..=n {
            acc += 1.0 / (i as f64).powf(s);
            cdf.push(acc);
        }
        for c in &mut cdf {
            *c /= acc;
        }
        Zipf { cdf }
    }

    fn sample(&self, r: &mut Rng) -> usize {
        let u = r.unit();
        self.cdf.partition_point(|&c| c < u).min(self.cdf.len() - 1)
    }
}

/// The ingest buffer: global value ids per row, NULL where the JSON path is absent.
struct Raw {
    kind: Vec<u8>,
    op: Vec<u8>,
    coll: Vec<u8>,
    did: Vec<u32>,
    time: Vec<u64>,
}

fn generate() -> Raw {
    let mut r = Rng(SEED);
    let colls = Zipf::new(NCOLL, 1.1);
    let users = Zipf::new(USERS, 1.1);
    let mut raw = Raw {
        kind: Vec::with_capacity(ROWS),
        op: Vec::with_capacity(ROWS),
        coll: Vec::with_capacity(ROWS),
        did: Vec::with_capacity(ROWS),
        time: Vec::with_capacity(ROWS),
    };
    let mut t: u64 = 1_700_000_000_000_000;
    for _ in 0..ROWS {
        let k = r.unit();
        let kind = if k < 0.95 { 0 } else if k < 0.98 { 1 } else { 2 };
        let (op, coll) = if kind == K_COMMIT {
            let o = r.unit();
            let op = if o < 0.90 { 0 } else if o < 0.98 { 1 } else { 2 };
            (op, colls.sample(&mut r) as u8)
        } else {
            (NULL, NULL)
        };
        t += 1 + r.next() % 20;
        raw.kind.push(kind);
        raw.op.push(op);
        raw.coll.push(coll);
        raw.did.push(users.sample(&mut r) as u32);
        raw.time.push(t);
    }
    raw
}

/// Local key -> global id, per segment, in first-appearance order.
struct Dicts {
    kind: Vec<u8>,
    op: Vec<u8>,
    coll: Vec<u8>,
    did: Vec<u32>,
}

/// An arrival-order sealed segment: dictionary keys, one byte per row.
struct ArrivalSeg {
    dicts: Dicts,
    kind: Vec<u8>,
    op: Vec<u8>,
    coll: Vec<u8>,
    did: Vec<u32>,
    time: Vec<u64>,
}

#[derive(Clone, Copy)]
struct Run {
    value: u8,
    len: u32,
}

struct SortedSeg {
    dicts: Dicts,
    kind: Vec<Run>,
    op: Vec<Run>,
    coll: Vec<Run>,
    did: Vec<u32>,
    time: Vec<u64>,
}

#[derive(Default, Clone, Copy)]
struct Phases {
    encode: f64,
    sort: f64,
    reorder: f64,
    rle: f64,
}

fn encode_small(src: &[u8], dict: &mut Vec<u8>) -> Vec<u8> {
    let mut map = [NULL; 256];
    let out = src
        .iter()
        .map(|&g| {
            if g == NULL {
                return NULL;
            }
            if map[g as usize] == NULL {
                map[g as usize] = dict.len() as u8;
                dict.push(g);
            }
            map[g as usize]
        })
        .collect();
    assert!(dict.len() < NULL as usize);
    out
}

fn encode_did(src: &[u32], dict: &mut Vec<u32>, map: &mut [u32]) -> Vec<u32> {
    let out = src
        .iter()
        .map(|&g| {
            if map[g as usize] == u32::MAX {
                map[g as usize] = dict.len() as u32;
                dict.push(g);
            }
            map[g as usize]
        })
        .collect();
    for &g in dict.iter() {
        map[g as usize] = u32::MAX;
    }
    out
}

fn seal_arrival(raw: &Raw, rows: Range<usize>, did_map: &mut [u32]) -> ArrivalSeg {
    let mut dicts = Dicts { kind: vec![], op: vec![], coll: vec![], did: vec![] };
    let kind = encode_small(&raw.kind[rows.clone()], &mut dicts.kind);
    let op = encode_small(&raw.op[rows.clone()], &mut dicts.op);
    let coll = encode_small(&raw.coll[rows.clone()], &mut dicts.coll);
    let did = encode_did(&raw.did[rows.clone()], &mut dicts.did, did_map);
    let time = raw.time[rows].to_vec();
    ArrivalSeg { dicts, kind, op, coll, did, time }
}

/// One sort-key column. `id` maps a local key to its digit: NULL takes the
/// reserved id `dict_len`, which keeps it last, as in the comparison sort.
struct KeyCol<'a> {
    name: &'static str,
    col: &'a [u8],
    dict_len: usize,
    radix: u32,
}

impl KeyCol<'_> {
    fn id(&self, v: u8) -> u32 {
        if v == NULL { self.dict_len as u32 } else { v as u32 }
    }
}

/// Every column whose distinct count is at most rows / SORT_KEY_DISTINCT_DIVISOR,
/// lowest distinct count first. did and time_us never qualify at this mix, so
/// only the one-byte columns are candidates.
fn key_columns(e: &ArrivalSeg) -> Vec<KeyCol<'_>> {
    let threshold = e.kind.len() / SORT_KEY_DISTINCT_DIVISOR;
    assert!(e.dicts.did.len() > threshold);
    let mut cols: Vec<KeyCol> = [("kind", &e.kind, &e.dicts.kind), ("operation", &e.op, &e.dicts.op), ("collection", &e.coll, &e.dicts.coll)]
        .into_iter()
        .map(|(name, col, dict)| {
            let radix = (dict.len() + col.contains(&NULL) as usize) as u32;
            KeyCol { name, col, dict_len: dict.len(), radix }
        })
        .filter(|c| c.radix as usize <= threshold)
        .collect();
    cols.sort_by_key(|c| c.radix);
    assert_eq!(cols.len(), 3, "the fused seal derives all three run columns from the key counts");
    cols
}

fn rle(perm: &[u32], col: &[u8]) -> Vec<Run> {
    let mut runs: Vec<Run> = Vec::new();
    for &i in perm {
        push_run(&mut runs, col[i as usize], 1);
    }
    runs
}

fn push_run(runs: &mut Vec<Run>, value: u8, len: u32) {
    match runs.last_mut() {
        Some(r) if r.value == value => r.len += len,
        _ => runs.push(Run { value, len }),
    }
}

fn gather<T: Copy>(perm: &[u32], col: &[T]) -> Vec<T> {
    perm.iter().map(|&i| col[i as usize]).collect()
}

fn ms(a: Instant, b: Instant) -> f64 {
    (b - a).as_secs_f64() * 1e3
}

/// The previous experiment's seal: packed u64 (key << 20 | row) and sort_unstable.
fn seal_comparison(raw: &Raw, rows: Range<usize>, did_map: &mut [u32]) -> (SortedSeg, Phases) {
    let t0 = Instant::now();
    let e = seal_arrival(raw, rows, did_map);
    let t1 = Instant::now();
    let cols = key_columns(&e);
    let mut keys = vec![0u64; e.kind.len()];
    for c in &cols {
        for (k, &v) in keys.iter_mut().zip(c.col) {
            *k = (*k << 8) | v as u64;
        }
    }
    for (i, k) in keys.iter_mut().enumerate() {
        *k = (*k << ROW_BITS) | i as u64;
    }
    keys.sort_unstable();
    let mask = (1u64 << ROW_BITS) - 1;
    let perm: Vec<u32> = keys.iter().map(|&k| (k & mask) as u32).collect();
    let t2 = Instant::now();
    finish_from_perm(e, &perm, t0, t1, t2)
}

fn finish_from_perm(e: ArrivalSeg, perm: &[u32], t0: Instant, t1: Instant, t2: Instant) -> (SortedSeg, Phases) {
    let did = gather(perm, &e.did);
    let time = gather(perm, &e.time);
    let t3 = Instant::now();
    let (kind, op, coll) = (rle(perm, &e.kind), rle(perm, &e.op), rle(perm, &e.coll));
    let t4 = Instant::now();
    let seg = SortedSeg { dicts: e.dicts, kind, op, coll, did, time };
    (seg, Phases { encode: ms(t0, t1), sort: ms(t1, t2), reorder: ms(t2, t3), rle: ms(t3, t4) })
}

/// Mixed-radix packed key per row, most significant column first, plus the
/// per-key row counts. Returns (keys, counts); counts.len() is the key range.
fn pack_and_count(cols: &[KeyCol]) -> (Vec<u32>, Vec<u32>) {
    let range: u32 = cols.iter().map(|c| c.radix).product();
    let mut luts = vec![[0u32; 256]; cols.len()];
    let mut stride = 1u32;
    for (lut, c) in luts.iter_mut().zip(cols).rev() {
        for v in 0..=255u8 {
            lut[v as usize] = c.id(v) * stride;
        }
        stride *= c.radix;
    }
    let (l0, l1, l2) = (&luts[0], &luts[1], &luts[2]);
    let mut counts = vec![0u32; range as usize];
    let keys: Vec<u32> = cols[0]
        .col
        .iter()
        .zip(cols[1].col)
        .zip(cols[2].col)
        .map(|((&a, &b), &c)| {
            let k = l0[a as usize] + l1[b as usize] + l2[c as usize];
            counts[k as usize] += 1;
            k
        })
        .collect();
    (keys, counts)
}

fn exclusive_prefix(counts: &[u32]) -> Vec<u32> {
    let mut acc = 0;
    counts
        .iter()
        .map(|&c| {
            let o = acc;
            acc += c;
            o
        })
        .collect()
}

fn scatter_rows(keys: &[u32], mut offs: Vec<u32>) -> Vec<u32> {
    let mut perm = vec![0u32; keys.len()];
    for (i, &k) in keys.iter().enumerate() {
        let p = &mut offs[k as usize];
        perm[*p as usize] = i as u32;
        *p += 1;
    }
    perm
}

/// Counting sort to a permutation, then the same gather and run-length passes
/// as the comparison seal.
fn seal_counting(raw: &Raw, rows: Range<usize>, did_map: &mut [u32]) -> (SortedSeg, Phases) {
    let t0 = Instant::now();
    let e = seal_arrival(raw, rows, did_map);
    let t1 = Instant::now();
    let (keys, counts) = pack_and_count(&key_columns(&e));
    let perm = scatter_rows(&keys, exclusive_prefix(&counts));
    let t2 = Instant::now();
    finish_from_perm(e, &perm, t0, t1, t2)
}

/// Each nonzero count bucket is one row group of the sorted order, so the key
/// columns' runs come from decoding the bucket index, without touching rows.
fn runs_from_counts(cols: &[KeyCol], counts: &[u32]) -> Vec<Vec<Run>> {
    let mut runs = vec![Vec::new(); cols.len()];
    for (b, &n) in counts.iter().enumerate() {
        if n == 0 {
            continue;
        }
        let mut rem = b as u32;
        for (c, r) in cols.iter().zip(runs.iter_mut()).rev() {
            let id = rem % c.radix;
            rem /= c.radix;
            let v = if id == c.dict_len as u32 { NULL } else { id as u8 };
            push_run(r, v, n);
        }
    }
    runs
}

/// Counting sort fused with the reorder: runs straight from the counts, and
/// did and time_us scattered to their sorted positions in one pass.
fn seal_fused(raw: &Raw, rows: Range<usize>, did_map: &mut [u32]) -> (SortedSeg, Phases) {
    let t0 = Instant::now();
    let e = seal_arrival(raw, rows, did_map);
    let t1 = Instant::now();
    let cols = key_columns(&e);
    let (keys, counts) = pack_and_count(&cols);
    let mut offs = exclusive_prefix(&counts);
    let t2 = Instant::now();
    let n = keys.len();
    let (mut did, mut time) = (vec![0u32; n], vec![0u64; n]);
    for ((&k, &d), &t) in keys.iter().zip(&e.did).zip(&e.time) {
        let p = &mut offs[k as usize];
        did[*p as usize] = d;
        time[*p as usize] = t;
        *p += 1;
    }
    let t3 = Instant::now();
    let mut runs = runs_from_counts(&cols, &counts);
    let mut take = |name: &str| std::mem::take(&mut runs[cols.iter().position(|c| c.name == name).unwrap()]);
    let (kind, op, coll) = (take("kind"), take("operation"), take("collection"));
    let t4 = Instant::now();
    let seg = SortedSeg { dicts: e.dicts, kind, op, coll, did, time };
    (seg, Phases { encode: ms(t0, t1), sort: ms(t1, t2), reorder: ms(t2, t3), rle: ms(t3, t4) })
}

/// LSD radix sort of (key << 32 | row) on the u32 packed key, 8-bit digits,
/// as many passes as the key range needs.
fn radix_perm(keys: &[u32], range: u32) -> Vec<u32> {
    let bits = 32 - (range - 1).leading_zeros();
    let passes = bits.div_ceil(RADIX_DIGIT_BITS);
    let mut a: Vec<u64> = keys.iter().enumerate().map(|(i, &k)| (k as u64) << 32 | i as u64).collect();
    let mut b = vec![0u64; a.len()];
    for pass in 0..passes {
        let shift = 32 + pass * RADIX_DIGIT_BITS;
        let digit = |x: u64| ((x >> shift) & 0xFF) as usize;
        let mut hist = [0u32; 256];
        for &x in &a {
            hist[digit(x)] += 1;
        }
        let mut offs = exclusive_prefix(&hist);
        for &x in &a {
            let p = &mut offs[digit(x)];
            b[*p as usize] = x;
            *p += 1;
        }
        std::mem::swap(&mut a, &mut b);
    }
    a.iter().map(|&x| x as u32).collect()
}

fn seal_radix(raw: &Raw, rows: Range<usize>, did_map: &mut [u32]) -> (SortedSeg, Phases) {
    let t0 = Instant::now();
    let e = seal_arrival(raw, rows, did_map);
    let t1 = Instant::now();
    let (keys, counts) = pack_and_count(&key_columns(&e));
    let perm = radix_perm(&keys, counts.len() as u32);
    let t2 = Instant::now();
    finish_from_perm(e, &perm, t0, t1, t2)
}

type SealFn = fn(&Raw, Range<usize>, &mut [u32]) -> (SortedSeg, Phases);

const SORTED_SEALS: [(&str, SealFn); 4] =
    [("comparison", seal_comparison), ("counting", seal_counting), ("fused", seal_fused), ("radix", seal_radix)];

fn segment_ranges(rows: usize) -> Vec<Range<usize>> {
    (0..rows).step_by(SEG_ROWS).map(|s| s..(s + SEG_ROWS).min(rows)).collect()
}

fn local_key(dict: &[u8], global: u8) -> Option<u8> {
    dict.iter().position(|&g| g == global).map(|p| p as u8)
}

fn add(mut a: Groups, b: Groups) -> Groups {
    for (x, y) in a.iter_mut().zip(b) {
        *x += y;
    }
    a
}

fn q1_sorted(segs: &[SortedSeg]) -> Groups {
    segs.par_iter()
        .map(|seg| {
            let mut out = [0u64; 64];
            for r in &seg.coll {
                if r.value != NULL {
                    out[seg.dicts.coll[r.value as usize] as usize] += r.len as u64;
                }
            }
            out
        })
        .reduce(|| [0; 64], add)
}

fn matching_ranges(runs: &[Run], value: u8) -> Vec<(u32, u32)> {
    let mut out = vec![];
    let mut pos = 0u32;
    for r in runs {
        if r.value == value {
            out.push((pos, pos + r.len));
        }
        pos += r.len;
    }
    out
}

fn intersect(a: &[(u32, u32)], b: &[(u32, u32)]) -> Vec<(u32, u32)> {
    let (mut i, mut j, mut out) = (0, 0, vec![]);
    while i < a.len() && j < b.len() {
        let lo = a[i].0.max(b[j].0);
        let hi = a[i].1.min(b[j].1);
        if lo < hi {
            out.push((lo, hi));
        }
        if a[i].1 < b[j].1 {
            i += 1;
        } else {
            j += 1;
        }
    }
    out
}

fn q2_sorted(segs: &[SortedSeg]) -> Groups {
    segs.par_iter()
        .map(|seg| {
            let mut out = [0u64; 64];
            let (Some(ck), Some(ok)) =
                (local_key(&seg.dicts.kind, K_COMMIT), local_key(&seg.dicts.op, OP_CREATE))
            else {
                return out;
            };
            let ranges = intersect(&matching_ranges(&seg.kind, ck), &matching_ranges(&seg.op, ok));
            let mut pos = 0u32;
            let mut j = 0;
            for r in &seg.coll {
                let (s, e) = (pos, pos + r.len);
                pos = e;
                while j < ranges.len() && ranges[j].1 <= s {
                    j += 1;
                }
                if r.value == NULL {
                    continue;
                }
                let g = seg.dicts.coll[r.value as usize] as usize;
                let mut k = j;
                while k < ranges.len() && ranges[k].0 < e {
                    out[g] += (ranges[k].1.min(e) - ranges[k].0.max(s)) as u64;
                    k += 1;
                }
            }
            out
        })
        .reduce(|| [0; 64], add)
}

fn truth(raw: &Raw) -> (Groups, Groups) {
    let (mut q1, mut q2) = ([0u64; 64], [0u64; 64]);
    for i in 0..raw.kind.len() {
        if raw.coll[i] != NULL {
            q1[raw.coll[i] as usize] += 1;
            if raw.kind[i] == K_COMMIT && raw.op[i] == OP_CREATE {
                q2[raw.coll[i] as usize] += 1;
            }
        }
    }
    (q1, q2)
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

/// The stored bytes of a run column: value byte then little-endian length.
fn run_bytes(runs: &[Run]) -> Vec<u8> {
    runs.iter().flat_map(|r| std::iter::once(r.value).chain(r.len.to_le_bytes())).collect()
}

fn seg_bytes(s: &SortedSeg) -> [Vec<u8>; 3] {
    [run_bytes(&s.kind), run_bytes(&s.op), run_bytes(&s.coll)]
}

fn seal_all(raw: &Raw, f: SealFn) -> Vec<SortedSeg> {
    let mut map = vec![u32::MAX; USERS];
    segment_ranges(raw.kind.len()).into_iter().map(|r| f(raw, r, &mut map).0).collect()
}

/// Every counting variant must store exactly what the comparison seal stores,
/// and Q1 and Q2 over it must equal the ground truth from the raw rows.
fn verify(raw: &Raw) {
    let (want_q1, want_q2) = truth(raw);
    let pool = rayon::ThreadPoolBuilder::new().num_threads(1).build().unwrap();
    let reference = seal_all(raw, seal_comparison);
    for (name, f) in SORTED_SEALS {
        let segs = seal_all(raw, f);
        for (s, (a, b)) in segs.iter().zip(&reference).enumerate() {
            assert!(seg_bytes(a) == seg_bytes(b), "{name} segment {s}: run columns differ");
            assert!(a.did == b.did && a.time == b.time, "{name} segment {s}: did or time differs");
        }
        let (q1, q2) = pool.install(|| (q1_sorted(&segs), q2_sorted(&segs)));
        assert_eq!(q1, want_q1, "{name} Q1");
        assert_eq!(q2, want_q2, "{name} Q2");
        let bytes: usize = segs.iter().map(|s| seg_bytes(s).iter().map(Vec::len).sum::<usize>()).sum();
        let runs: Vec<usize> = [0, 1, 2].iter().map(|&c| segs.iter().map(|s| seg_bytes(s)[c].len() / 5).sum()).collect();
        println!(
            "VERIFY {name}: run columns byte-identical to comparison ({bytes} bytes, runs kind={} op={} coll={}), did/time identical, Q1 total {} Q2 total {} match truth",
            runs[0],
            runs[1],
            runs[2],
            q1.iter().sum::<u64>(),
            q2.iter().sum::<u64>()
        );
    }
}

fn report_key_range(raw: &Raw) {
    let mut map = vec![u32::MAX; USERS];
    for (s, r) in segment_ranges(raw.kind.len()).into_iter().enumerate() {
        let e = seal_arrival(raw, r, &mut map);
        let cols = key_columns(&e);
        let (_, counts) = pack_and_count(&cols);
        let radices: Vec<String> = cols.iter().map(|c| format!("{}={}", c.name, c.radix)).collect();
        let nonzero = counts.iter().filter(|&&c| c > 0).count();
        println!("KEY seg {s} rows={} radices [{}] range={} nonzero buckets={}", e.kind.len(), radices.join(" "), counts.len(), nonzero);
    }
}

struct Samples {
    total: Vec<f64>,
    phases: Vec<Phases>,
}

fn phase_median(p: &[Phases], f: fn(&Phases) -> f64) -> f64 {
    median(p.iter().map(f).collect())
}

/// Writes one byte per cache line of a buffer larger than L3, so every timed
/// seal starts with its input rows out of cache instead of inheriting them
/// from whichever variant ran just before it.
fn evict(buf: &mut [u8]) {
    for b in buf.iter_mut().step_by(CACHE_LINE) {
        *b = b.wrapping_add(1);
    }
    std::hint::black_box(buf);
}

/// Per segment: one warmup of every variant, then REPS rounds that run every
/// variant once each, so drift on the shared host hits all variants alike.
fn report_seal_cost(raw: &Raw) {
    let mut map = vec![u32::MAX; USERS];
    let mut cold = vec![0u8; EVICT_BYTES];
    let names: Vec<&str> = std::iter::once("arrival").chain(SORTED_SEALS.iter().map(|s| s.0)).collect();
    let mut full: Vec<Vec<(f64, Phases)>> = vec![vec![]; names.len()];
    for r in segment_ranges(raw.kind.len()) {
        let mut samples: Vec<Samples> = names.iter().map(|_| Samples { total: vec![], phases: vec![] }).collect();
        for rep in 0..=REPS {
            evict(&mut cold);
            let t = Instant::now();
            drop(seal_arrival(raw, r.clone(), &mut map));
            let ta = t.elapsed().as_secs_f64() * 1e3;
            let mut round = vec![(ta, Phases::default())];
            for (_, f) in SORTED_SEALS {
                evict(&mut cold);
                let t = Instant::now();
                let (seg, p) = f(raw, r.clone(), &mut map);
                let el = t.elapsed().as_secs_f64() * 1e3;
                drop(seg);
                round.push((el, p));
            }
            if rep == 0 {
                continue;
            }
            for (s, (el, p)) in samples.iter_mut().zip(round) {
                s.total.push(el);
                s.phases.push(p);
            }
        }
        let mut line = format!("seal seg rows={}", r.len());
        for (i, (name, s)) in names.iter().zip(&samples).enumerate() {
            let tot = median(s.total.clone());
            let p = Phases {
                encode: phase_median(&s.phases, |p| p.encode),
                sort: phase_median(&s.phases, |p| p.sort),
                reorder: phase_median(&s.phases, |p| p.reorder),
                rle: phase_median(&s.phases, |p| p.rle),
            };
            line += &format!(
                " | {name} {tot:.3} (enc {:.3} sort {:.3} reorder {:.3} rle {:.3})",
                p.encode, p.sort, p.reorder, p.rle
            );
            if r.len() == SEG_ROWS {
                full[i].push((tot, p));
            }
        }
        println!("{line}");
    }
    for (name, v) in names.iter().zip(&full) {
        let m = |f: fn(&(f64, Phases)) -> f64| median(v.iter().map(f).collect());
        println!(
            "SEAL full-segment median of {} segments: {name} total {:.3} ms (encode {:.3}, sort {:.3}, reorder {:.3}, rle {:.3})",
            v.len(),
            m(|x| x.0),
            m(|x| x.1.encode),
            m(|x| x.1.sort),
            m(|x| x.1.reorder),
            m(|x| x.1.rle)
        );
    }
}

fn main() {
    let t = Instant::now();
    let raw = generate();
    println!("generated {} rows in {:.1}s", raw.kind.len(), t.elapsed().as_secs_f64());
    report_key_range(&raw);
    verify(&raw);
    report_seal_cost(&raw);
}

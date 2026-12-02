//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

use rayon::prelude::*;
use std::collections::HashMap;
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
const MORSEL: usize = 1 << 16;
const SORT_KEY_DISTINCT_DIVISOR: usize = 1024;
const THREADS: [usize; 3] = [1, 8, 32];

const K_COMMIT: u8 = 0;
const OP_CREATE: u8 = 0;
const OP_UPDATE: u8 = 2;

const P_KIND: u8 = 1;
const P_OP: u8 = 2;
const P_COLL: u8 = 4;
const P_DID: u8 = 8;
const P_TIME: u8 = 16;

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

fn gather(raw: &Raw, perm: &[u32]) -> Raw {
    Raw {
        kind: perm.iter().map(|&i| raw.kind[i as usize]).collect(),
        op: perm.iter().map(|&i| raw.op[i as usize]).collect(),
        coll: perm.iter().map(|&i| raw.coll[i as usize]).collect(),
        did: perm.iter().map(|&i| raw.did[i as usize]).collect(),
        time: perm.iter().map(|&i| raw.time[i as usize]).collect(),
    }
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
    paths: u8,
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
    paths: u8,
    sort_key: Vec<&'static str>,
    kind: Vec<Run>,
    op: Vec<Run>,
    coll: Vec<Run>,
    did: Vec<u32>,
    time: Vec<u64>,
}

#[derive(Default, Clone, Copy)]
struct SealPhases {
    encode: f64,
    sort: f64,
    permute_rle: f64,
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
    let mut paths = P_DID | P_TIME;
    for (bit, d) in [(P_KIND, dicts.kind.len()), (P_OP, dicts.op.len()), (P_COLL, dicts.coll.len())] {
        if d > 0 {
            paths |= bit;
        }
    }
    ArrivalSeg { dicts, paths, kind, op, coll, did, time }
}

fn distinct_small(col: &[u8], dict_len: usize) -> usize {
    dict_len + col.contains(&NULL) as usize
}

fn rle(perm: &[u32], col: &[u8]) -> Vec<Run> {
    let mut runs: Vec<Run> = Vec::new();
    for &i in perm {
        let v = col[i as usize];
        match runs.last_mut() {
            Some(r) if r.value == v => r.len += 1,
            _ => runs.push(Run { value: v, len: 1 }),
        }
    }
    runs
}

/// Seal, then sort the segment by every column whose distinct count is at most
/// rows / SORT_KEY_DISTINCT_DIVISOR, lowest distinct count first.
fn seal_sorted(raw: &Raw, rows: Range<usize>, did_map: &mut [u32]) -> (SortedSeg, SealPhases) {
    let t0 = Instant::now();
    let e = seal_arrival(raw, rows, did_map);
    let t1 = Instant::now();
    let n = e.kind.len();
    let threshold = n / SORT_KEY_DISTINCT_DIVISOR;
    let mut candidates: Vec<(usize, &'static str, Option<&[u8]>)> = vec![
        (distinct_small(&e.kind, e.dicts.kind.len()), "kind", Some(&e.kind)),
        (distinct_small(&e.op, e.dicts.op.len()), "operation", Some(&e.op)),
        (distinct_small(&e.coll, e.dicts.coll.len()), "collection", Some(&e.coll)),
        (e.dicts.did.len(), "did", None),
        (n, "time_us", None),
    ];
    candidates.retain(|c| c.0 <= threshold);
    candidates.sort_by_key(|c| c.0);
    assert!(candidates.len() * 8 + ROW_BITS as usize <= 64);
    let mut keys = vec![0u64; n];
    for c in &candidates {
        let col = c.2.expect("sort key columns are one-byte dictionary keys");
        for (k, &v) in keys.iter_mut().zip(col) {
            *k = (*k << 8) | v as u64;
        }
    }
    for (i, k) in keys.iter_mut().enumerate() {
        *k = (*k << ROW_BITS) | i as u64;
    }
    keys.sort_unstable();
    let t2 = Instant::now();
    let mask = (1u64 << ROW_BITS) - 1;
    let perm: Vec<u32> = keys.iter().map(|&k| (k & mask) as u32).collect();
    let seg = SortedSeg {
        sort_key: candidates.iter().map(|c| c.1).collect(),
        kind: rle(&perm, &e.kind),
        op: rle(&perm, &e.op),
        coll: rle(&perm, &e.coll),
        did: perm.iter().map(|&i| e.did[i as usize]).collect(),
        time: perm.iter().map(|&i| e.time[i as usize]).collect(),
        dicts: e.dicts,
        paths: e.paths,
    };
    let t3 = Instant::now();
    let ms = |a: Instant, b: Instant| (b - a).as_secs_f64() * 1e3;
    (seg, SealPhases { encode: ms(t0, t1), sort: ms(t1, t2), permute_rle: ms(t2, t3) })
}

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

fn fold_local(local: &[u64; 256], dict: &[u8]) -> Groups {
    let mut out = [0u64; 64];
    for (l, &g) in dict.iter().enumerate() {
        out[g as usize] += local[l];
    }
    out
}

fn morsels(segs: &[ArrivalSeg]) -> Vec<(usize, Range<usize>)> {
    let mut out = vec![];
    for (s, seg) in segs.iter().enumerate() {
        for start in (0..seg.kind.len()).step_by(MORSEL) {
            out.push((s, start..(start + MORSEL).min(seg.kind.len())));
        }
    }
    out
}

fn q1_arrival_dense(segs: &[ArrivalSeg], ms: &[(usize, Range<usize>)]) -> Groups {
    ms.par_iter()
        .map(|(s, r)| {
            let seg = &segs[*s];
            let mut c = [0u64; 256];
            for &k in &seg.coll[r.clone()] {
                c[k as usize] += 1;
            }
            fold_local(&c, &seg.dicts.coll)
        })
        .reduce(|| [0; 64], add)
}

fn q1_arrival_hash(segs: &[ArrivalSeg], ms: &[(usize, Range<usize>)]) -> Groups {
    ms.par_iter()
        .map(|(s, r)| {
            let seg = &segs[*s];
            let mut m: HashMap<u8, u64> = HashMap::new();
            for &k in &seg.coll[r.clone()] {
                if k != NULL {
                    *m.entry(k).or_insert(0) += 1;
                }
            }
            let mut out = [0u64; 64];
            for (k, v) in m {
                out[seg.dicts.coll[k as usize] as usize] += v;
            }
            out
        })
        .reduce(|| [0; 64], add)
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

fn q2_arrival(segs: &[ArrivalSeg], ms: &[(usize, Range<usize>)]) -> Groups {
    ms.par_iter()
        .map(|(s, r)| {
            let seg = &segs[*s];
            let (Some(ck), Some(ok)) =
                (local_key(&seg.dicts.kind, K_COMMIT), local_key(&seg.dicts.op, OP_CREATE))
            else {
                return [0; 64];
            };
            let mut c = [0u64; 256];
            for i in r.clone() {
                let hit = (seg.kind[i] == ck) & (seg.op[i] == ok);
                c[seg.coll[i] as usize] += hit as u64;
            }
            fold_local(&c, &seg.dicts.coll)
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

fn q4_arrival(segs: &[ArrivalSeg], ms: &[(usize, Range<usize>)]) -> u64 {
    ms.par_iter()
        .map(|(s, r)| {
            let seg = &segs[*s];
            if seg.paths & P_OP == 0 {
                return 0;
            }
            let Some(uk) = local_key(&seg.dicts.op, OP_UPDATE) else { return 0 };
            seg.op[r.clone()].iter().filter(|&&k| k == uk).count() as u64
        })
        .sum()
}

fn q4_sorted(segs: &[SortedSeg]) -> u64 {
    segs.par_iter()
        .map(|seg| {
            if seg.paths & P_OP == 0 {
                return 0;
            }
            let Some(uk) = local_key(&seg.dicts.op, OP_UPDATE) else { return 0 };
            seg.op.iter().filter(|r| r.value == uk).map(|r| r.len as u64).sum()
        })
        .sum()
}

fn truth(raw: &Raw) -> (Groups, Groups, u64) {
    let (mut q1, mut q2, mut q4) = ([0u64; 64], [0u64; 64], 0u64);
    for i in 0..raw.kind.len() {
        if raw.coll[i] != NULL {
            q1[raw.coll[i] as usize] += 1;
            if raw.kind[i] == K_COMMIT && raw.op[i] == OP_CREATE {
                q2[raw.coll[i] as usize] += 1;
            }
        }
        q4 += (raw.op[i] == OP_UPDATE) as u64;
    }
    (q1, q2, q4)
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

fn bench<T: PartialEq + std::fmt::Debug>(want: &T, mut f: impl FnMut() -> T) -> f64 {
    assert_eq!(&f(), want);
    let mut times = vec![];
    for _ in 0..REPS {
        let t = Instant::now();
        let got = f();
        times.push(t.elapsed().as_secs_f64() * 1e3);
        assert_eq!(&got, want);
    }
    median(times)
}

fn natural_runs(col: &[u8]) -> usize {
    1 + col.windows(2).filter(|w| w[0] != w[1]).count()
}

fn seal_all_arrival(raw: &Raw) -> Vec<ArrivalSeg> {
    let mut map = vec![u32::MAX; USERS];
    segment_ranges(raw.kind.len()).into_iter().map(|r| seal_arrival(raw, r, &mut map)).collect()
}

fn seal_all_sorted(raw: &Raw) -> Vec<SortedSeg> {
    let mut map = vec![u32::MAX; USERS];
    segment_ranges(raw.kind.len()).into_iter().map(|r| seal_sorted(raw, r, &mut map).0).collect()
}

fn report_seal_cost(raw: &Raw) {
    let mut map = vec![u32::MAX; USERS];
    let ranges = segment_ranges(raw.kind.len());
    let (mut arrival, mut sorted, mut enc, mut sort, mut perm) = (vec![], vec![], vec![], vec![], vec![]);
    let (mut total_a, mut total_s) = (0.0, 0.0);
    for r in &ranges {
        let mut ta = vec![];
        let mut ts = vec![];
        let mut phases = vec![];
        for _ in 0..REPS {
            let t = Instant::now();
            let seg = seal_arrival(raw, r.clone(), &mut map);
            ta.push(t.elapsed().as_secs_f64() * 1e3);
            drop(seg);
            let t = Instant::now();
            let (seg, p) = seal_sorted(raw, r.clone(), &mut map);
            ts.push(t.elapsed().as_secs_f64() * 1e3);
            drop(seg);
            phases.push(p);
        }
        let (ma, msort) = (median(ta), median(ts));
        total_a += ma;
        total_s += msort;
        println!(
            "seal seg rows={} arrival_ms={:.2} sorted_ms={:.2} (encode {:.2} sort {:.2} permute+rle {:.2})",
            r.len(),
            ma,
            msort,
            median(phases.iter().map(|p| p.encode).collect()),
            median(phases.iter().map(|p| p.sort).collect()),
            median(phases.iter().map(|p| p.permute_rle).collect()),
        );
        if r.len() == SEG_ROWS {
            arrival.push(ma);
            sorted.push(msort);
            enc.push(median(phases.iter().map(|p| p.encode).collect()));
            sort.push(median(phases.iter().map(|p| p.sort).collect()));
            perm.push(median(phases.iter().map(|p| p.permute_rle).collect()));
        }
    }
    println!(
        "SEAL full-segment median: arrival {:.2} ms, sorted {:.2} ms (encode {:.2}, sort {:.2}, permute+rle {:.2}); all {} segments: arrival {:.1} ms, sorted {:.1} ms",
        median(arrival),
        median(sorted),
        median(enc),
        median(sort),
        median(perm),
        ranges.len(),
        total_a,
        total_s
    );
}

fn main() {
    let t = Instant::now();
    let raw = generate();
    println!("generated {} rows in {:.1}s", raw.kind.len(), t.elapsed().as_secs_f64());
    let (want_q1, want_q2, want_q4) = truth(&raw);
    println!("truth: q1 total {} q2 total {} q4 {}", want_q1.iter().sum::<u64>(), want_q2.iter().sum::<u64>(), want_q4);

    let arrival = seal_all_arrival(&raw);
    let sorted = seal_all_sorted(&raw);
    let ms = morsels(&arrival);
    println!("segments {} morsels {}", arrival.len(), ms.len());
    println!("sort key (segment 0): {:?}", sorted[0].sort_key);
    for (s, seg) in sorted.iter().enumerate() {
        if seg.sort_key != sorted[0].sort_key {
            println!("segment {s} chose a different sort key: {:?}", seg.sort_key);
        }
    }

    let rows: usize = arrival.iter().map(|s| s.kind.len()).sum();
    let nat = |f: fn(&ArrivalSeg) -> &Vec<u8>| arrival.iter().map(|s| natural_runs(f(s))).sum::<usize>();
    let runs = |f: fn(&SortedSeg) -> &Vec<Run>| sorted.iter().map(|s| f(s).len()).sum::<usize>();
    println!(
        "RUNS rows={} arrival-natural kind={} op={} coll={} | sorted-rle kind={} op={} coll={}",
        rows,
        nat(|s| &s.kind),
        nat(|s| &s.op),
        nat(|s| &s.coll),
        runs(|s| &s.kind),
        runs(|s| &s.op),
        runs(|s| &s.coll)
    );
    let did_t: usize = sorted.iter().map(|s| s.did.len() + s.time.len()).sum();
    let did_a: usize = arrival.iter().map(|s| s.did.len() + s.time.len()).sum();
    assert_eq!(did_t, did_a);

    // Layout C: the whole ingest stream stably sorted by kind before segments are cut.
    let mut perm: Vec<u32> = (0..raw.kind.len() as u32).collect();
    perm.sort_by_key(|&i| raw.kind[i as usize]);
    let raw_c = gather(&raw, &perm);
    let sorted_c = seal_all_sorted(&raw_c);
    let skip = |p: &mut dyn Iterator<Item = u8>| p.filter(|x| x & P_OP == 0).count();
    println!(
        "SKIP operation-path absent: A arrival {}/{}, B self-sorted {}/{}, C globally-kind-sorted {}/{}",
        skip(&mut arrival.iter().map(|s| s.paths)),
        arrival.len(),
        skip(&mut sorted.iter().map(|s| s.paths)),
        sorted.len(),
        skip(&mut sorted_c.iter().map(|s| s.paths)),
        sorted_c.len()
    );
    for (s, seg) in sorted_c.iter().enumerate() {
        let kinds: Vec<(u8, u32)> = seg.kind.iter().map(|r| (seg.dicts.kind[r.value as usize], r.len)).collect();
        println!("C seg {s} kinds(global id, rows) {:?} paths {:#07b}", kinds, seg.paths);
    }

    for &threads in &THREADS {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build().unwrap();
        pool.install(|| {
            let q1h = bench(&want_q1, || q1_arrival_hash(&arrival, &ms));
            let q1a = bench(&want_q1, || q1_arrival_dense(&arrival, &ms));
            let q1s = bench(&want_q1, || q1_sorted(&sorted));
            let q2a = bench(&want_q2, || q2_arrival(&arrival, &ms));
            let q2s = bench(&want_q2, || q2_sorted(&sorted));
            let q4a = bench(&want_q4, || q4_arrival(&arrival, &ms));
            let q4s = bench(&want_q4, || q4_sorted(&sorted));
            let q4c = bench(&want_q4, || q4_sorted(&sorted_c));
            println!(
                "QUERY threads={threads} q1_arrival_hash={q1h:.4} q1_arrival_dense={q1a:.4} q1_sorted_rle={q1s:.4} q2_arrival={q2a:.4} q2_sorted_rle={q2s:.4} q4_arrival={q4a:.4} q4_selfsorted_rle={q4s:.4} q4_globalkind_rle={q4c:.4} (ms)"
            );
        });
    }
    println!("CORRECT all layouts and thread counts match ground truth for Q1, Q2, Q4");

    report_seal_cost(&raw);
}

//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use std::collections::BTreeMap;

const BATCH_MAX_BYTES: u64 = 64 * 1024;
const RECORD_MAX_BYTES: f64 = 16384.0;
const MEDIAN_BYTES: f64 = 200.0;
const SIGMA: f64 = 1.0;
const TILE_SIZES: [u64; 3] = [1024, 4096, 16384];
const TAILS: [u64; 6] = [1_000, 10_000, 100_000, 1_000_000, 10_000_000, 100_000_000];
const SEEKS: usize = 10_000;
const LAN_MS: f64 = 0.25;
const HOST_MS: f64 = 0.05;

type Store = BTreeMap<Vec<u8>, Vec<u8>>;

fn batch_key(last: u64) -> Vec<u8> {
    let mut k = vec![b'b'];
    k.extend_from_slice(&last.to_be_bytes());
    k
}

fn tile_key(tile: u64) -> Vec<u8> {
    let mut k = vec![b't'];
    k.extend_from_slice(&tile.to_be_bytes());
    k
}

fn key_seq(key: &[u8]) -> u64 {
    u64::from_be_bytes(key[1..9].try_into().unwrap())
}

fn encode_bounds(bounds: &[u64]) -> Vec<u8> {
    bounds.iter().flat_map(|b| b.to_be_bytes()).collect()
}

fn decode_bounds(v: &[u8]) -> Vec<u64> {
    v.chunks(8).map(|c| u64::from_be_bytes(c.try_into().unwrap())).collect()
}

fn record_size(rng: &mut StdRng) -> u64 {
    // Box-Muller standard normal, then log-normal with the given median.
    let u1: f64 = 1.0 - rng.gen::<f64>();
    let u2: f64 = rng.gen::<f64>();
    let z = (-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos();
    let x = (MEDIAN_BYTES.ln() + SIGMA * z).exp();
    x.clamp(1.0, RECORD_MAX_BYTES).round() as u64
}

struct Stream {
    batches: Vec<(u64, u64)>,
    data_bytes: u64,
}

fn generate(n: u64, rng: &mut StdRng) -> Stream {
    let mut batches = Vec::new();
    let mut data_bytes = 0;
    let mut first = 1;
    let mut cur = 0;
    for seq in 1..=n {
        let size = record_size(rng);
        data_bytes += size;
        if cur > 0 && cur + size > BATCH_MAX_BYTES {
            batches.push((first, seq - 1));
            first = seq;
            cur = 0;
        }
        cur += size;
    }
    batches.push((first, n));
    Stream { batches, data_bytes }
}

fn batch_store(s: &Stream) -> Store {
    s.batches
        .iter()
        .map(|&(f, l)| (batch_key(l), f.to_be_bytes().to_vec()))
        .collect()
}

struct TileWrite {
    store: Store,
    extra_bytes: u64,
    puts: u64,
}

// Writer: each batch rewrites, in the same transaction, the full tile-index
// value of every tile the batch overlaps.
fn write_tiles(s: &Stream, t: u64) -> TileWrite {
    let mut store = Store::new();
    let mut bounds: BTreeMap<u64, Vec<u64>> = BTreeMap::new();
    let mut extra_bytes = 0;
    let mut puts = 0;
    for &(f, l) in &s.batches {
        for tile in f / t..=l / t {
            let b = bounds.entry(tile).or_default();
            b.push(l);
            let key = tile_key(tile);
            let val = encode_bounds(b);
            extra_bytes += (key.len() + val.len()) as u64;
            puts += 1;
            store.insert(key, val);
        }
    }
    TileWrite { store, extra_bytes, puts }
}

struct Seek {
    key: Vec<u8>,
    reads: u32,
}

// Lower-bound binary search over the sorted batch keys; each probe is one
// read. The target batch costs one more read unless it was the final hit.
fn seek_binary(store: &Store, keys: &[Vec<u8>], s: u64) -> Seek {
    let (mut lo, mut hi) = (0usize, keys.len());
    let mut reads = 0;
    let mut last_hit = None;
    while lo < hi {
        let mid = (lo + hi) / 2;
        reads += 1;
        store.get(&keys[mid]).expect("probe key present");
        if key_seq(&keys[mid]) >= s {
            hi = mid;
            last_hit = Some(mid);
        } else {
            lo = mid + 1;
        }
    }
    if last_hit != Some(lo) {
        reads += 1;
        store.get(&keys[lo]).expect("target batch present");
    }
    Seek { key: keys[lo].clone(), reads }
}

fn seek_tile(batches: &Store, tiles: &Store, t: u64, s: u64) -> Seek {
    let bounds = decode_bounds(tiles.get(&tile_key(s / t)).expect("tile index present"));
    let i = bounds.partition_point(|&b| b < s);
    let key = batch_key(bounds[i]);
    batches.get(&key).expect("batch present");
    Seek { key, reads: 2 }
}

fn seek_ordered(batches: &Store, s: u64) -> Seek {
    let (k, _) = batches.range(batch_key(s)..).next().expect("batch at or after s");
    Seek { key: k.clone(), reads: 1 }
}

fn check(batches: &Store, s: u64, got: &Seek, want: &Seek, what: &str) {
    assert_eq!(got.key, want.key, "{what}: seek {s} disagrees");
    let first = u64::from_be_bytes(batches[&got.key][..].try_into().unwrap());
    let last = key_seq(&got.key);
    assert!(first <= s && s <= last, "{what}: seek {s} landed in [{first},{last}]");
}

fn median_max(mut v: Vec<u32>) -> (u32, u32) {
    v.sort_unstable();
    (v[v.len() / 2], *v.last().unwrap())
}

fn edge_cases(s: &Stream, batches: &Store, keys: &[Vec<u8>], tw: &TileWrite, t: u64, n: u64) -> (u64, u64) {
    let mut seqs = vec![1, n];
    let mut k = 1;
    while k * t <= n && k <= 50 {
        for d in [-1i64, 0, 1] {
            let x = (k * t) as i64 + d;
            if x >= 1 && x as u64 <= n {
                seqs.push(x as u64);
            }
        }
        k += 1;
    }
    let spanning: Vec<_> = s.batches.iter().filter(|(f, l)| f / t != l / t).collect();
    for &&(f, l) in spanning.iter().take(50) {
        let b = l / t * t;
        seqs.extend([f, b - 1, b, l]);
    }
    for &x in &seqs {
        let want = seek_ordered(batches, x);
        check(batches, x, &seek_binary(batches, keys, x), &want, "binary");
        check(batches, x, &seek_tile(batches, &tw.store, t, x), &want, "tile");
    }
    (seqs.len() as u64, spanning.len() as u64)
}

fn main() {
    let mut rng = StdRng::seed_from_u64(0x5EEC);
    println!("# raw\n");
    println!("| tail | batches | records/batch mean | data B/record | strategy | median reads | max reads | median ms @0.25 | max ms @0.25 | median ms @0.05 | max ms @0.05 |");
    println!("|---|---|---|---|---|---|---|---|---|---|---|");
    let mut write_rows = Vec::new();
    let mut edge_rows = Vec::new();
    for &n in &TAILS {
        let s = generate(n, &mut rng);
        let batches = batch_store(&s);
        let keys: Vec<Vec<u8>> = batches.keys().cloned().collect();
        let writes: Vec<TileWrite> = TILE_SIZES.iter().map(|&t| write_tiles(&s, t)).collect();
        let seeks: Vec<u64> = (0..SEEKS).map(|_| rng.gen_range(1..=n)).collect();
        let mut bin = Vec::new();
        let mut ord = Vec::new();
        let mut tile: Vec<Vec<u32>> = vec![Vec::new(); TILE_SIZES.len()];
        for &x in &seeks {
            let want = seek_ordered(&batches, x);
            let b = seek_binary(&batches, &keys, x);
            check(&batches, x, &b, &want, "binary");
            bin.push(b.reads);
            ord.push(want.reads);
            for (i, &t) in TILE_SIZES.iter().enumerate() {
                let r = seek_tile(&batches, &writes[i].store, t, x);
                check(&batches, x, &r, &want, "tile");
                tile[i].push(r.reads);
            }
        }
        let nb = s.batches.len();
        let mut rows: Vec<(String, Vec<u32>)> = vec![("binary".into(), bin)];
        for (i, &t) in TILE_SIZES.iter().enumerate() {
            rows.push((format!("tile T={t}"), tile[i].clone()));
        }
        rows.push(("ordered seek (1 range read)".into(), ord));
        for (name, v) in rows {
            let (med, max) = median_max(v);
            println!(
                "| {n} | {nb} | {:.1} | {:.1} | {name} | {med} | {max} | {:.2} | {:.2} | {:.2} | {:.2} |",
                n as f64 / nb as f64,
                s.data_bytes as f64 / n as f64,
                med as f64 * LAN_MS, max as f64 * LAN_MS, med as f64 * HOST_MS, max as f64 * HOST_MS
            );
        }
        for (i, &t) in TILE_SIZES.iter().enumerate() {
            let w = &writes[i];
            let tiles_n = w.store.len();
            let mut full: Vec<usize> = w.store.iter().take(tiles_n.saturating_sub(1)).map(|(_, v)| v.len()).collect();
            if full.is_empty() {
                full.push(w.store.values().next().unwrap().len());
            }
            full.sort_unstable();
            write_rows.push(format!(
                "| {n} | {t} | {tiles_n} | {:.3} | {:.3} | {:.3} | {:.3}% | {} | {} |",
                w.puts as f64 / nb as f64,
                w.extra_bytes as f64 / nb as f64,
                w.extra_bytes as f64 / n as f64,
                100.0 * w.extra_bytes as f64 / s.data_bytes as f64,
                full[full.len() / 2],
                full.last().unwrap()
            ));
            let (cases, spanning) = edge_cases(&s, &batches, &keys, w, t, n);
            edge_rows.push(format!("| {n} | {t} | {cases} | {spanning} | pass |"));
        }
        eprintln!("done n={n}");
    }
    println!("\n| tail | T | tiles | tile puts/batch | extra B/batch | extra B/record | extra / data bytes | tile value B (median, full tiles) | tile value B (max) |");
    println!("|---|---|---|---|---|---|---|---|---|");
    for r in write_rows { println!("{r}"); }
    println!("\n| tail | T | edge seeks checked | batches spanning two tiles | result |");
    println!("|---|---|---|---|---|");
    for r in edge_rows { println!("{r}"); }
}

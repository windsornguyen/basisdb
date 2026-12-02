//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};
use sha2::{Digest, Sha256};
use std::hint::black_box;
use std::time::Instant;
use uuid::{ContextV7, Timestamp, Uuid};

const BUCKETS: usize = 16;
const BASE_SECS: u64 = 1_796_083_200; // 2026-12-01T00:00:00Z
const STEADY_IDS: u64 = 1_000_000;
const STEADY_NANOS: u64 = 600 * 1_000_000_000;
const BURST_IDS: u64 = 100_000;
const BURST_START_SECS: u64 = BASE_SECS + 601;
const BENCH_KEYS: usize = 10_000_000;
const BENCH_RUNS: usize = 5;
const HEX: &[u8; 16] = b"0123456789abcdef";

/// One stream id plus the simulated wall-clock second it was created in.
struct Created {
    id: Uuid,
    second: u64,
}

#[derive(Clone, Copy)]
enum Encoding {
    Raw,
    Hash,
    Swizzle,
    /// Swizzle drawing from byte 6's low nibble, which uuid's ContextV7 fills with counter bits.
    SwizzleCounterBits,
}

const ENCODINGS: [(Encoding, &str); 4] = [
    (Encoding::Raw, "raw"),
    (Encoding::Hash, "hash"),
    (Encoding::Swizzle, "swizzle (byte15 low nibble)"),
    (Encoding::SwizzleCounterBits, "swizzle (byte6 low nibble, counter)"),
];

fn encode(enc: Encoding, id: &Uuid) -> Vec<u8> {
    let b = id.as_bytes();
    match enc {
        Encoding::Raw => b.to_vec(),
        Encoding::Hash => {
            let h = Sha256::digest(b)[0];
            let mut k = Vec::with_capacity(18);
            k.push(HEX[(h >> 4) as usize]);
            k.push(HEX[(h & 15) as usize]);
            k.extend_from_slice(b);
            k
        }
        Encoding::Swizzle => swizzle(b).to_vec(),
        Encoding::SwizzleCounterBits => {
            let mut k = *b;
            k[0] ^= (b[6] & 0x0F) << 4;
            k.to_vec()
        }
    }
}

/// XOR the low nibble of byte 15 (rand_b tail, random in every ContextV7 mode) into
/// the top nibble of byte 0. Byte 15 is untouched, so applying it twice is the identity.
fn swizzle(b: &[u8; 16]) -> [u8; 16] {
    let mut k = *b;
    k[0] ^= (b[15] & 0x0F) << 4;
    k
}

fn unswizzle(k: &[u8; 16]) -> [u8; 16] {
    swizzle(k)
}

fn bucket(enc: Encoding, key: &[u8]) -> usize {
    match enc {
        Encoding::Hash => (key[0] as char).to_digit(16).unwrap() as usize,
        _ => (key[0] >> 4) as usize,
    }
}

fn generate() -> (Vec<Created>, Vec<Created>) {
    let ctx = ContextV7::new();
    let at = |secs: u64, nanos: u64| {
        let t = secs * 1_000_000_000 + nanos;
        let id = Uuid::new_v7(Timestamp::from_unix(&ctx, t / 1_000_000_000, (t % 1_000_000_000) as u32));
        Created { id, second: t / 1_000_000_000 }
    };
    let steady = (0..STEADY_IDS).map(|i| at(BASE_SECS, i * STEADY_NANOS / STEADY_IDS)).collect();
    let burst = (0..BURST_IDS).map(|i| at(BURST_START_SECS, i * 1_000_000_000 / BURST_IDS)).collect();
    (steady, burst)
}

/// max/mean of per-bucket counts for each window; returns (mean over windows, max over windows, windows).
fn skew(buckets: &[(u64, usize)]) -> (f64, f64, usize) {
    let mut windows: std::collections::BTreeMap<u64, [u64; BUCKETS]> = Default::default();
    for &(w, b) in buckets {
        windows.entry(w).or_insert([0; BUCKETS])[b] += 1;
    }
    let ratios: Vec<f64> = windows
        .values()
        .map(|c| {
            let total: u64 = c.iter().sum();
            *c.iter().max().unwrap() as f64 * BUCKETS as f64 / total as f64
        })
        .collect();
    let mean = ratios.iter().sum::<f64>() / ratios.len() as f64;
    let max = ratios.iter().cloned().fold(0.0, f64::max);
    (mean, max, ratios.len())
}

fn skew_report(name: &str, ids: &[Created], window_ms: u64) {
    println!("\n### skew {name}, {window_ms} ms windows: encoding | mean(max/mean) | worst(max/mean) | windows | whole-set max/mean");
    let window = |c: &Created| {
        let (secs, nanos) = c.id.get_timestamp().unwrap().to_unix();
        (secs * 1000 + nanos as u64 / 1_000_000) / window_ms
    };
    for (enc, label) in ENCODINGS {
        let pairs: Vec<(u64, usize)> = ids.iter().map(|c| (window(c), bucket(enc, &encode(enc, &c.id)))).collect();
        let (mean, max, n) = skew(&pairs);
        let whole: Vec<(u64, usize)> = pairs.iter().map(|&(_, b)| (0, b)).collect();
        println!("| {label} | {mean:.3} | {max:.3} | {n} | {:.3} |", skew(&whole).0);
    }
    let mut rng = StdRng::seed_from_u64(7);
    let pairs: Vec<(u64, usize)> = ids.iter().map(|c| (window(c), (rng.random::<u8>() & 15) as usize)).collect();
    let (mean, max, n) = skew(&pairs);
    let whole: Vec<(u64, usize)> = pairs.iter().map(|&(_, b)| (0, b)).collect();
    println!("| uniform random bucket (noise floor) | {mean:.3} | {max:.3} | {n} | {:.3} |", skew(&whole).0);
}

fn median_ns(mut f: impl FnMut() -> u64) -> f64 {
    let mut samples: Vec<f64> = (0..BENCH_RUNS)
        .map(|_| {
            let t = Instant::now();
            black_box(f());
            t.elapsed().as_nanos() as f64 / BENCH_KEYS as f64
        })
        .collect();
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
    samples[BENCH_RUNS / 2]
}

fn bench(ids: &[[u8; 16]]) {
    let n = ids.len();
    let hashed: Vec<[u8; 18]> = ids
        .iter()
        .map(|b| encode(Encoding::Hash, &Uuid::from_bytes(*b)).try_into().unwrap())
        .collect();
    let swizzled: Vec<[u8; 16]> = ids.iter().map(swizzle).collect();

    let raw_enc = median_ns(|| {
        let mut acc = 0u64;
        for i in 0..BENCH_KEYS {
            let k: [u8; 16] = *black_box(&ids[i % n]);
            acc = acc.wrapping_add(black_box(k)[0] as u64);
        }
        acc
    });
    let hash_enc = median_ns(|| {
        let mut acc = 0u64;
        for i in 0..BENCH_KEYS {
            let b = black_box(&ids[i % n]);
            let h = Sha256::digest(b)[0];
            let mut k = [0u8; 18];
            k[0] = HEX[(h >> 4) as usize];
            k[1] = HEX[(h & 15) as usize];
            k[2..].copy_from_slice(b);
            acc = acc.wrapping_add(black_box(k)[0] as u64);
        }
        acc
    });
    let swz_enc = median_ns(|| {
        let mut acc = 0u64;
        for i in 0..BENCH_KEYS {
            let k = swizzle(black_box(&ids[i % n]));
            acc = acc.wrapping_add(black_box(k)[0] as u64);
        }
        acc
    });
    let raw_dec = median_ns(|| {
        let mut acc = 0u64;
        for i in 0..BENCH_KEYS {
            let id = Uuid::from_bytes(*black_box(&ids[i % n]));
            acc = acc.wrapping_add(black_box(id).as_bytes()[0] as u64);
        }
        acc
    });
    let hash_dec = median_ns(|| {
        let mut acc = 0u64;
        for i in 0..BENCH_KEYS {
            let k = black_box(&hashed[i % n]);
            let id = Uuid::from_slice(&k[2..]).unwrap();
            acc = acc.wrapping_add(black_box(id).as_bytes()[0] as u64);
        }
        acc
    });
    let swz_dec = median_ns(|| {
        let mut acc = 0u64;
        for i in 0..BENCH_KEYS {
            let id = Uuid::from_bytes(unswizzle(black_box(&swizzled[i % n])));
            acc = acc.wrapping_add(black_box(id).as_bytes()[0] as u64);
        }
        acc
    });
    println!("\n### cost ns/key (median of {BENCH_RUNS} runs x {BENCH_KEYS} keys): encoding | encode | decode | key bytes");
    println!("| raw | {raw_enc:.2} | {raw_dec:.2} | 16 |");
    println!("| hash | {hash_enc:.2} | {hash_dec:.2} | 18 |");
    println!("| swizzle | {swz_enc:.2} | {swz_dec:.2} | 16 |");
}

/// Sort every key, then count the contiguous runs each group occupies in key order.
fn runs_per_group(keyed: &mut [(Vec<u8>, u64)]) -> Vec<usize> {
    keyed.sort();
    let mut runs: std::collections::BTreeMap<u64, usize> = Default::default();
    let mut prev: Option<u64> = None;
    for (_, g) in keyed.iter() {
        if prev != Some(*g) {
            *runs.entry(*g).or_insert(0) += 1;
        }
        prev = Some(*g);
    }
    runs.into_values().collect()
}

fn locality(steady: &[Created], burst: &[Created]) {
    const STREAMS: usize = 10_000;
    const EVENTS: u32 = 8;
    println!("\n### locality: encoding | streams contiguous ({STREAMS} burst streams x {EVENTS} events) | mean runs per 1-s creation window | max runs | windows");
    for (enc, label) in ENCODINGS {
        let mut events: Vec<(Vec<u8>, u64)> = burst[..STREAMS]
            .iter()
            .enumerate()
            .flat_map(|(s, c)| {
                let prefix = encode(enc, &c.id);
                (0..EVENTS).map(move |e| {
                    let mut k = prefix.clone();
                    k.extend_from_slice(&e.to_be_bytes());
                    (k, s as u64)
                })
            })
            .collect();
        let stream_runs = runs_per_group(&mut events);
        let contiguous = stream_runs.iter().filter(|&&r| r == 1).count();

        let mut by_second: Vec<(Vec<u8>, u64)> = steady.iter().map(|c| (encode(enc, &c.id), c.second)).collect();
        let second_runs = runs_per_group(&mut by_second);
        let mean = second_runs.iter().sum::<usize>() as f64 / second_runs.len() as f64;
        println!(
            "| {label} | {contiguous}/{STREAMS} | {mean:.2} | {} | {} |",
            second_runs.iter().max().unwrap(),
            second_runs.len()
        );
    }
}

fn roundtrip(all: &[&Created]) {
    let ok = all.iter().filter(|c| unswizzle(&swizzle(c.id.as_bytes())) == *c.id.as_bytes()).count();
    let changed = all.iter().filter(|c| swizzle(c.id.as_bytes()) != *c.id.as_bytes()).count();
    let hash_ok = all
        .iter()
        .filter(|c| Uuid::from_slice(&encode(Encoding::Hash, &c.id)[2..]).unwrap() == c.id)
        .count();
    println!("\n### roundtrip: swizzle decode ok {ok}/{} (key differs from raw for {changed}); hash id-from-key ok {hash_ok}/{}", all.len(), all.len());
}

fn main() {
    let (steady, burst) = generate();
    let all: Vec<&Created> = steady.iter().chain(burst.iter()).collect();
    let distinct: std::collections::HashSet<Uuid> = all.iter().map(|c| c.id).collect();
    println!("generated {} steady + {} burst ids, {} distinct", steady.len(), burst.len(), distinct.len());

    roundtrip(&all);
    skew_report("steady 10 min", &steady, 1000);
    skew_report("burst", &burst, 1000);
    skew_report("burst", &burst, 10);
    locality(&steady, &burst);
    let ids: Vec<[u8; 16]> = all.iter().map(|c| *c.id.as_bytes()).collect();
    bench(&ids);
}

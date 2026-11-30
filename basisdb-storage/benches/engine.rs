//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Apply throughput and point-read latency of the engine and the in-memory
//! store.
//!
//! ```text
//! cargo bench -p basisdb-storage --bench engine -- <store|engine> <keys> <cache bytes> <memtable bytes> <dir>
//! ```
//!
//! Each transaction puts one key of 16 bytes with a 100-byte value, in a
//! random order. The engine flushes when its memtable passes the given
//! size and runs the size-tiered policy after each flush, inside the timed
//! apply loop. Reads then fetch random existing keys at the last revision,
//! one at a time, after one untimed pass that warms the cache.

#![allow(clippy::print_stdout, clippy::expect_used, clippy::unwrap_used, clippy::panic)] // A benchmark reports on stdout and stops on any failure.

use std::sync::Arc;

use basisdb_mvcc::{Events, Op, Store, Txn, Value};
use basisdb_storage::{Engine, EngineOptions, Snapshots};
use object_store::local::LocalFileSystem;
use object_store::path::Path;
use tokio::time::Instant;

const VALUE_BYTES: usize = 100;
const READS: u64 = 200_000;

/// A bijection on u64, so distinct indexes give distinct keys in random order.
fn mix(mut x: u64) -> u64 {
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

fn key(index: u64) -> Vec<u8> {
    format!("{:016x}", mix(index)).into_bytes()
}

fn put(index: u64) -> Txn {
    let value = Value::Bytes(vec![u8::try_from(index % 251).unwrap(); VALUE_BYTES]);
    Txn { success: vec![Op::Put { key: key(index), value }], ..Txn::default() }
}

struct Args {
    target: String,
    keys: u64,
    cache_bytes: u64,
    memtable_bytes: u64,
    dir: String,
}

fn args() -> Args {
    let argv: Vec<String> = std::env::args().skip(1).filter(|arg| arg != "--bench").collect();
    let number = |index: usize| argv[index].parse::<u64>().expect("a number");
    Args {
        target: argv[0].clone(),
        keys: number(1),
        cache_bytes: number(2),
        memtable_bytes: number(3),
        dir: argv[4].clone(),
    }
}

async fn load_engine(args: &Args) -> Engine {
    let local = LocalFileSystem::new_with_prefix(&args.dir).expect("the directory exists");
    let options = EngineOptions { cache_bytes: args.cache_bytes, ..EngineOptions::default() };
    let mut engine = Engine::open(Arc::new(local), Path::from("bench"), options).await.unwrap();
    let started = Instant::now();
    for index in 0..args.keys {
        engine.apply(index + 1, put(index), Events::Skip).await.unwrap();
        if engine.memtable_bytes() > args.memtable_bytes {
            engine.flush(index + 1).await.unwrap();
            while engine.compact_tiered().await.unwrap() {}
        }
    }
    engine.flush(args.keys).await.unwrap();
    while engine.compact_tiered().await.unwrap() {}
    report_apply(args, started);
    let manifest = engine.manifest();
    let bytes: u64 = manifest.runs.iter().map(|run| run.bytes).sum();
    println!("runs {} file_bytes {bytes}", manifest.runs.len());
    engine
}

fn load_store(args: &Args) -> Store {
    let store = Store::new();
    let started = Instant::now();
    for index in 0..args.keys {
        store.apply(index + 1, put(index), Events::Skip).unwrap();
    }
    report_apply(args, started);
    println!("store_bytes {}", store.bytes());
    store
}

#[allow(clippy::cast_precision_loss)] // Rates and latencies print to three digits.
fn report_apply(args: &Args, started: Instant) {
    let seconds = started.elapsed().as_secs_f64();
    println!(
        "{} keys {} apply {:.0} txn/s ({seconds:.1} s)",
        args.target,
        args.keys,
        args.keys as f64 / seconds
    );
}

async fn read_latencies(target: &impl Snapshots, keys: u64) -> Vec<u64> {
    let at = target.applied();
    let mut latencies = Vec::with_capacity(usize::try_from(READS).unwrap());
    for pass in 0..2 {
        for read in 0..READS {
            let index = mix(read ^ 0x5bd1_e995) % keys;
            let started = Instant::now();
            let found = target.get(&key(index), at).await.unwrap();
            let elapsed = u64::try_from(started.elapsed().as_nanos()).unwrap();
            assert!(found.is_some(), "key {index} is missing");
            if pass == 1 {
                latencies.push(elapsed);
            }
        }
    }
    latencies.sort_unstable();
    latencies
}

fn report_reads(latencies: &[u64]) {
    let at = |quantile: f64| {
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss
        )]
        let index = ((latencies.len() - 1) as f64 * quantile) as usize;
        latencies[index]
    };
    let mean = latencies.iter().sum::<u64>() / latencies.len() as u64;
    println!(
        "get ns: mean {mean} p50 {} p90 {} p99 {} p999 {}",
        at(0.5),
        at(0.9),
        at(0.99),
        at(0.999)
    );
}

fn main() {
    let args = args();
    let runtime =
        tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build().unwrap();
    runtime.block_on(async {
        let latencies = match args.target.as_str() {
            "store" => read_latencies(&load_store(&args), args.keys).await,
            "engine" => read_latencies(&load_engine(&args).await, args.keys).await,
            other => panic!("unknown target {other}"),
        };
        report_reads(&latencies);
    });
}

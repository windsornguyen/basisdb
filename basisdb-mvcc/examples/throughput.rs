//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Single-threaded point operation throughput of `Store`.
//!
//! Applies one Put per version over a million keys with 100-byte string
//! values, then gets every key at the latest version, and prints operations
//! per second for each phase. Run it with `--release`.

#![expect(
    clippy::disallowed_types,
    clippy::print_stdout,
    clippy::cast_precision_loss,
    reason = "a benchmark times itself on the wall clock and prints the rates"
)]

use std::hint::black_box;
use std::time::Instant;

use basisdb_mvcc::{Events, Op, Store, Txn, Value, Version};

const KEYS: u64 = 1_000_000;
const VALUE_BYTES: usize = 100;

// Multiplying by an odd constant permutes u64, so keys arrive in scattered
// order rather than as appends to the end of the tree.
fn key(index: u64) -> [u8; 8] {
    index.wrapping_mul(0x9E37_79B9_7F4A_7C15).to_be_bytes()
}

fn report(phase: &str, operations: u64, start: Instant) {
    let seconds = start.elapsed().as_secs_f64();
    let rate = operations as f64 / seconds;
    println!("{phase}: {operations} operations in {seconds:.3} s, {rate:.0} operations per second");
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let value = Value::Str("v".repeat(VALUE_BYTES));
    let store = Store::new();

    let start = Instant::now();
    for index in 0..KEYS {
        let put = Op::Put { key: key(index).to_vec(), value: value.clone() };
        store.apply(index + 1, Txn { success: vec![put], ..Txn::default() }, Events::Skip)?;
    }
    report("apply", KEYS, start);

    let latest: Version = KEYS;
    let start = Instant::now();
    for index in 0..KEYS {
        black_box(store.get(&key(index), latest)?);
    }
    report("get", KEYS, start);
    Ok(())
}

//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Snapshot reads under one applier and many concurrent readers.
//!
//! The applier moves money between accounts with compare-guarded
//! transactions and compacts as it goes, so the sum over all accounts is the
//! same at every version. Readers scan every account at random versions while
//! it runs. A torn transaction, a version missed by compaction or a read
//! that saw part of a later one changes the sum, the account count, or the
//! second read of the same version. Half the readers pin their version and
//! must never be refused. The other half may be refused with `Compacted`
//! but must never return wrong data.
//!
//! `MVCC_TRANSFERS` sets the number of transfers, a million by default, which
//! takes well under a minute with `cargo test --release`.

#![allow(clippy::expect_used, clippy::panic)]
#![expect(
    clippy::disallowed_types,
    clippy::print_stdout,
    clippy::cast_precision_loss,
    reason = "the test times itself on the wall clock and prints the rates"
)]

use std::ops::{Bound, RangeFull};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use basisdb_mvcc::{
    Compare, CompareResult, Events, KeyRange, Op, Page, Store, Target, Txn, Value, Version,
    VersionError,
};

const ACCOUNTS: u64 = 10_000;
const OPENING_BALANCE: i64 = 1_000;
const TOTAL: i64 = OPENING_BALANCE * ACCOUNTS.cast_signed();
const MAX_AMOUNT: u64 = 100;
const READERS: usize = 16;
const COMPACT_EVERY: Version = 10_000;
/// Versions kept readable behind the last applied one at each compaction.
const RETAIN: Version = 10_000;
const DEFAULT_TRANSFERS: u64 = 1_000_000;

/// splitmix64: a seeded, reproducible stream with no dependency.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound
    }
}

fn account(index: u64) -> Vec<u8> {
    index.to_be_bytes().to_vec()
}

fn exactly(key: &[u8]) -> KeyRange {
    (Bound::Included(key.to_vec()), Bound::Included(key.to_vec()))
}

fn balance(value: &Value) -> i64 {
    match value {
        Value::Int(balance) => *balance,
        other => panic!("an account holds {other:?}, not a balance"),
    }
}

fn transfers() -> u64 {
    std::env::var("MVCC_TRANSFERS")
        .map_or(DEFAULT_TRANSFERS, |count| count.parse().expect("MVCC_TRANSFERS is a count"))
}

/// Every account must be present and the balances must sum to the total.
fn check_page(page: &Page, at: Version) {
    assert!(!page.more, "an unlimited scan at {at} reports more");
    assert_eq!(page.kvs.len() as u64, ACCOUNTS, "accounts at version {at}");
    let sum: i64 = page.kvs.iter().map(|kv| balance(&kv.record.value)).sum();
    assert_eq!(sum, TOTAL, "the balances at version {at} do not sum to the total");
}

/// The transfer moves `amount` if `from` holds that much. Its compares pin
/// both accounts' mod revisions, as a client reading then writing would.
fn transfer(store: &Store, version: Version, rng: &mut Rng) -> bool {
    let from = rng.below(ACCOUNTS);
    let to = (from + 1 + rng.below(ACCOUNTS - 1)) % ACCOUNTS;
    let amount = 1 + rng.below(MAX_AMOUNT).cast_signed();
    let read = |index| {
        store
            .get(&account(index), version - 1)
            .expect("the applier reads its last version")
            .expect("accounts exist")
    };
    let (source, target) = (read(from), read(to));
    let txn = Txn {
        compares: vec![
            Compare {
                keys: exactly(&source.key),
                target: Target::Mod(source.mod_revision),
                result: CompareResult::Equal,
            },
            Compare {
                keys: exactly(&target.key),
                target: Target::Mod(target.mod_revision),
                result: CompareResult::Equal,
            },
            Compare {
                keys: exactly(&source.key),
                target: Target::Value(Value::Int(amount - 1)),
                result: CompareResult::Greater,
            },
        ],
        success: vec![
            Op::Put { key: source.key, value: Value::Int(balance(&source.record.value) - amount) },
            Op::Put { key: target.key, value: Value::Int(balance(&target.record.value) + amount) },
        ],
        failure: Vec::new(),
    };
    let covered = balance(&source.record.value) >= amount;
    let outcome = store.apply(version, txn, Events::Skip).expect("versions increase");
    assert_eq!(outcome.succeeded, covered, "transfer at version {version}");
    outcome.succeeded
}

#[derive(Debug, Default, Clone, Copy)]
struct Counts {
    scans: u64,
    refused: u64,
    /// Pinned scans that finished after the watermark had passed the pin.
    outlived: u64,
}

impl Counts {
    fn add(mut self, other: Counts) -> Counts {
        self.scans += other.scans;
        self.refused += other.refused;
        self.outlived += other.outlived;
        self
    }
}

/// Scan every account twice at one version, through a pin when `pinned`.
fn read(store: &Store, pinned: bool, seed: u64, done: &AtomicBool) -> Counts {
    let mut rng = Rng(seed);
    let mut counts = Counts::default();
    while !done.load(Ordering::Acquire) {
        // Version 1 opens the accounts, so no read goes below it.
        let (oldest, applied) = (store.watermark().max(1), store.applied());
        // Unpinned readers also read at the watermark itself, where the next
        // compaction reclaims versions from under a scan in flight.
        let at = match rng.below(3) {
            0 => applied,
            1 if !pinned => oldest,
            _ => oldest + rng.below(applied - oldest + 1),
        };
        if pinned {
            let pin = match store.pin(at) {
                Ok(pin) => pin,
                Err(VersionError::Compacted { .. }) => {
                    counts.refused += 1;
                    continue;
                }
                Err(error) => panic!("pin {at}: {error}"),
            };
            let first = pin.scan(&RangeFull, usize::MAX);
            check_page(&first, at);
            assert_eq!(
                pin.scan(&RangeFull, usize::MAX),
                first,
                "a second pinned read of version {at}"
            );
            counts.scans += 2;
            counts.outlived += u64::from(store.watermark() > at);
            continue;
        }
        let first = match store.scan(&RangeFull, at, usize::MAX) {
            Ok(page) => page,
            Err(VersionError::Compacted { .. }) => {
                counts.refused += 1;
                continue;
            }
            Err(error) => panic!("scan at {at}: {error}"),
        };
        check_page(&first, at);
        counts.scans += 1;
        match store.scan(&RangeFull, at, usize::MAX) {
            Ok(second) => {
                assert_eq!(second, first, "a second read of version {at}");
                counts.scans += 1;
            }
            Err(VersionError::Compacted { .. }) => counts.refused += 1,
            Err(error) => panic!("scan at {at}: {error}"),
        }
    }
    counts
}

#[test]
fn bank_balances_sum_at_every_version() {
    let store = Store::new();
    let opening = (0..ACCOUNTS)
        .map(|index| Op::Put { key: account(index), value: Value::Int(OPENING_BALANCE) })
        .collect();
    store
        .apply(1, Txn { success: opening, ..Txn::default() }, Events::Skip)
        .expect("the first version applies");

    let transfers = transfers();
    let done = AtomicBool::new(false);
    let start = Instant::now();
    let (moved, writer_seconds, counts) = std::thread::scope(|scope| {
        let readers: Vec<_> = (0..READERS)
            .map(|reader| {
                let (store, done) = (&store, &done);
                scope.spawn(move || read(store, reader % 2 == 0, reader as u64 + 1, done))
            })
            .collect();
        let mut rng = Rng(0);
        let mut moved = 0_u64;
        for version in 2..=transfers + 1 {
            moved += u64::from(transfer(&store, version, &mut rng));
            if version % COMPACT_EVERY == 0 {
                store.compact(version - RETAIN).expect("the applier compacts behind itself");
            }
        }
        let writer_seconds = start.elapsed().as_secs_f64();
        done.store(true, Ordering::Release);
        let counts = readers
            .into_iter()
            .map(|reader| reader.join().expect("a reader panicked"))
            .fold(Counts::default(), Counts::add);
        (moved, writer_seconds, counts)
    });
    let seconds = start.elapsed().as_secs_f64();

    let last = store.scan(&RangeFull, store.applied(), usize::MAX).expect("the last version reads");
    check_page(&last, store.applied());
    assert!(moved > transfers / 2, "only {moved} of {transfers} transfers moved money");
    assert!(counts.scans > 0, "no reader finished a scan");
    println!(
        "writer: {transfers} transactions ({moved} moved money) in {writer_seconds:.2} s, {:.0} per second",
        transfers as f64 / writer_seconds
    );
    println!(
        "readers: {} scans of {ACCOUNTS} accounts in {seconds:.2} s, {:.0} per second; {} refused as compacted; {} pinned scans outlived the watermark",
        counts.scans,
        counts.scans as f64 / seconds,
        counts.refused,
        counts.outlived
    );
}

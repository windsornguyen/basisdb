//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Optimistic transactions: read, wait one commit window, then validate and
//! install atomically, the way a Txn's compares run at apply after its round.

use crate::store::{Cell, Locked, KEYS};
use crate::strategy::{pause, Outcome, Run, Shared, Strategy, Worker};
use crate::workload::Txn;
use crossbeam_utils::CachePadded;
use rand::Rng;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

const BACKOFF_BASE: Duration = Duration::from_micros(10);
const BACKOFF_CAP: Duration = Duration::from_millis(10);
const BACKOFF_DOUBLINGS: u32 = 16;

// Each first attempt earns a tenth of a retry, so retries stay under 10% of attempts.
const BUDGET_EARN: i64 = 100;
const BUDGET_RETRY: i64 = 1_000;
const BUDGET_CAP: i64 = 10_000;

const NO_WAITER: u64 = u64::MAX;

pub struct Budget {
    milli: i64,
}

impl Budget {
    pub fn new() -> Self {
        Self { milli: 0 }
    }

    pub fn earn(&mut self) {
        self.milli = (self.milli + BUDGET_EARN).min(BUDGET_CAP);
    }

    fn spend(&mut self) -> bool {
        if self.milli < BUDGET_RETRY {
            return false;
        }
        self.milli -= BUDGET_RETRY;
        true
    }
}

/// The first-attempt timestamp of the oldest transaction retrying on each key.
pub struct Waiters {
    oldest: Vec<CachePadded<AtomicU64>>,
}

impl Waiters {
    pub fn new() -> Self {
        Self { oldest: (0..KEYS).map(|_| CachePadded::new(AtomicU64::new(NO_WAITER))).collect() }
    }

    fn older_than(&self, key: usize, ts: u64) -> bool {
        self.oldest[key].load(Ordering::Acquire) < ts
    }

    fn register(&self, keys: &[usize], ts: u64) {
        for &key in keys {
            self.oldest[key].fetch_min(ts, Ordering::AcqRel);
        }
    }

    fn clear(&self, keys: &[usize], ts: u64) {
        for &key in keys {
            let _ = self.oldest[key].compare_exchange(
                ts,
                NO_WAITER,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
    }
}

pub fn execute(
    strategy: Strategy,
    shared: &Shared,
    worker: &mut Worker,
    txn: &Txn,
    run: &Run,
) -> Outcome {
    let mut retries = 0;
    loop {
        worker.stats.attempts += 1;
        let seen: Vec<Cell> = txn.reads.iter().map(|&key| shared.store.read(key)).collect();
        let guards: Vec<u64> =
            txn.writes.iter().map(|&key| shared.store.read(key).version).collect();
        let values = txn.compute(&seen);
        pause(run.window);

        let mut locked = shared.store.lock(&txn.keys);
        if validate(strategy, shared, worker.ts, txn, &seen, &guards, &mut locked) {
            locked.install(&txn.writes, &values);
            drop(locked);
            if strategy == Strategy::Aging {
                shared.waiters.clear(&txn.keys, worker.ts);
            }
            return Outcome::Committed;
        }
        drop(locked);

        if strategy == Strategy::Aging {
            shared.waiters.register(&txn.keys, worker.ts);
        }
        if run.stop.load(Ordering::Relaxed) {
            return Outcome::Stopped;
        }
        retries += 1;
        if strategy == Strategy::Backoff {
            pause(jitter(worker, retries));
        }
        if strategy == Strategy::Budget && !worker.budget.spend() {
            return Outcome::Failed;
        }
    }
}

/// Decides under the cell locks whether the values computed from `seen` may install.
fn validate(
    strategy: Strategy,
    shared: &Shared,
    ts: u64,
    txn: &Txn,
    seen: &[Cell],
    guards: &[u64],
    locked: &mut Locked,
) -> bool {
    if strategy == Strategy::Aging && txn.writes.iter().any(|&k| shared.waiters.older_than(k, ts))
    {
        return false;
    }
    let reads_hold = txn.reads.iter().zip(seen).all(|(&k, c)| locked.cell(k).version == c.version);
    let writes_hold = txn.writes.iter().zip(guards).all(|(&k, &v)| locked.cell(k).version == v);
    // A refresh rebases blind writes on the newer version, since only their timing moved.
    reads_hold && (writes_hold || strategy == Strategy::Refresh)
}

/// Full jitter: uniform below an exponentially growing ceiling.
fn jitter(worker: &mut Worker, retries: u32) -> Duration {
    let ceiling = BACKOFF_BASE.saturating_mul(1 << retries.min(BACKOFF_DOUBLINGS)).min(BACKOFF_CAP);
    Duration::from_nanos(worker.rng.gen_range(0..=ceiling.as_nanos() as u64))
}

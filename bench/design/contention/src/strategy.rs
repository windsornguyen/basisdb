//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

use crate::lock::LockTable;
use crate::occ::{Budget, Waiters};
use crate::order::Owners;
use crate::store::Store;
use crate::workload::{Txn, Workload};
use crate::{commute, lock, occ, order};
use hdrhistogram::Histogram;
use rand::rngs::SmallRng;
use rand::SeedableRng;
use std::sync::atomic::AtomicBool;
use std::thread;
use std::time::{Duration, Instant};

// Sleep overshoots short waits by tens of microseconds, so spin below this.
const SPIN_LIMIT: Duration = Duration::from_micros(200);

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Strategy {
    Retry,
    Backoff,
    Budget,
    Refresh,
    Aging,
    WoundWait,
    TimestampOrder,
    BlindDelta,
    Escrow,
}

impl Strategy {
    pub const ALL: [Strategy; 9] = [
        Strategy::Retry,
        Strategy::Backoff,
        Strategy::Budget,
        Strategy::Refresh,
        Strategy::Aging,
        Strategy::WoundWait,
        Strategy::TimestampOrder,
        Strategy::BlindDelta,
        Strategy::Escrow,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Strategy::Retry => "occ-retry",
            Strategy::Backoff => "occ-backoff",
            Strategy::Budget => "occ-budget",
            Strategy::Refresh => "occ-refresh",
            Strategy::Aging => "occ-aging",
            Strategy::WoundWait => "2pl-wound-wait",
            Strategy::TimestampOrder => "ts-order",
            Strategy::BlindDelta => "delta-blind",
            Strategy::Escrow => "escrow",
        }
    }

    /// Deltas and escrow describe a transfer and have no meaning for the read-mostly workload.
    pub fn runs(self, workload: Workload) -> bool {
        workload == Workload::Transfer || !matches!(self, Strategy::BlindDelta | Strategy::Escrow)
    }

    /// Drops the nonnegative balance check, so a balance may go below zero.
    pub fn drops_check(self) -> bool {
        self == Strategy::BlindDelta
    }

    pub fn execute(self, shared: &Shared, worker: &mut Worker, txn: &Txn, run: &Run) -> Outcome {
        match self {
            Strategy::Retry
            | Strategy::Backoff
            | Strategy::Budget
            | Strategy::Refresh
            | Strategy::Aging => occ::execute(self, shared, worker, txn, run),
            Strategy::WoundWait => lock::execute(shared, worker, txn, run),
            Strategy::TimestampOrder => order::execute(shared, worker, txn, run),
            Strategy::BlindDelta => commute::add(shared, worker, txn, run),
            Strategy::Escrow => commute::escrow(shared, worker, txn, run),
        }
    }
}

pub enum Outcome {
    Committed,
    Failed,
    Stopped,
}

pub struct Shared {
    pub store: Store,
    pub waiters: Waiters,
    pub locks: LockTable,
    pub owners: Owners,
}

impl Shared {
    pub fn new(threads: usize) -> Self {
        Self {
            store: Store::new(),
            waiters: Waiters::new(),
            locks: LockTable::new(threads),
            owners: Owners::new(),
        }
    }
}

/// What every transaction of one cell shares: its commit window and the stop signal.
pub struct Run<'a> {
    pub window: Duration,
    pub stop: &'a AtomicBool,
}

pub struct Stats {
    pub committed: u64,
    pub failed: u64,
    pub attempts: u64,
    pub latency: Histogram<u64>,
}

pub struct Worker {
    pub tid: usize,
    /// Timestamp of the current transaction's first attempt, unique across threads.
    pub ts: u64,
    pub rng: SmallRng,
    pub budget: Budget,
    pub stats: Stats,
}

impl Worker {
    pub fn new(tid: usize) -> Result<Self, hdrhistogram::CreationError> {
        Ok(Self {
            tid,
            ts: 0,
            rng: SmallRng::seed_from_u64(tid as u64 + 1),
            budget: Budget::new(),
            stats: Stats { committed: 0, failed: 0, attempts: 0, latency: Histogram::new(3)? },
        })
    }
}

/// Holds the thread for `span`, the way a consensus round holds a transaction.
pub fn pause(span: Duration) {
    if span >= SPIN_LIMIT {
        thread::sleep(span);
        return;
    }
    let end = Instant::now() + span;
    while Instant::now() < end {
        std::hint::spin_loop();
    }
}

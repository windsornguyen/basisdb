//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Strict two-phase locking with wound-wait: shared locks for reads, exclusive
//! locks for writes, taken in key order and held through the commit window.
//! An older transaction wounds a younger holder, which aborts unless it has
//! already entered its commit window, and restarts with its first timestamp.

use crate::store::{Cell, KEYS};
use crate::strategy::{pause, Outcome, Run, Shared, Worker};
use crate::workload::Txn;
use crossbeam_utils::CachePadded;
use parking_lot::{Condvar, Mutex, MutexGuard};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

const NOWHERE: usize = usize::MAX;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Holder {
    tid: usize,
    ts: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Shared,
    Exclusive,
}

#[derive(Default)]
struct Holders {
    writer: Option<Holder>,
    readers: Vec<Holder>,
    waiting: Vec<(Holder, Mode)>,
}

impl Holders {
    fn blockers(&self, me: Holder, mode: Mode) -> impl Iterator<Item = Holder> + '_ {
        let readers: &[Holder] = if mode == Mode::Exclusive { &self.readers } else { &[] };
        self.writer.iter().chain(readers).copied().filter(move |h| *h != me)
    }

    /// Older waiters go first, so a stream of younger arrivals cannot starve them.
    fn grantable(&self, me: Holder, mode: Mode) -> bool {
        self.blockers(me, mode).next().is_none() && self.waiting.iter().all(|(w, _)| w.ts >= me.ts)
    }

    fn grant(&mut self, me: Holder, mode: Mode) {
        self.waiting.retain(|(w, _)| *w != me);
        match mode {
            Mode::Exclusive => self.writer = Some(me),
            Mode::Shared => self.readers.push(me),
        }
    }

    fn enqueue(&mut self, me: Holder, mode: Mode) {
        if !self.waiting.iter().any(|(w, _)| *w == me) {
            self.waiting.push((me, mode));
        }
    }

    fn leave(&mut self, me: Holder) {
        if self.writer == Some(me) {
            self.writer = None;
        }
        self.readers.retain(|h| *h != me);
        self.waiting.retain(|(h, _)| *h != me);
    }
}

struct TxnState {
    ts: AtomicU64,
    wounded: AtomicBool,
    waiting_on: AtomicUsize,
    /// Wakes this transaction alone, so a release does not stampede every waiter.
    wake: Condvar,
}

pub struct LockTable {
    keys: Vec<CachePadded<Mutex<Holders>>>,
    txns: Vec<CachePadded<TxnState>>,
}

struct Wounded;

impl LockTable {
    pub fn new(threads: usize) -> Self {
        let txn = || TxnState {
            ts: AtomicU64::new(0),
            wounded: AtomicBool::new(false),
            waiting_on: AtomicUsize::new(NOWHERE),
            wake: Condvar::new(),
        };
        Self {
            keys: (0..KEYS).map(|_| CachePadded::new(Mutex::default())).collect(),
            txns: (0..threads).map(|_| CachePadded::new(txn())).collect(),
        }
    }

    fn acquire(&self, key: usize, mode: Mode, me: Holder) -> Result<(), Wounded> {
        let state = &self.txns[me.tid];
        let mut holders = self.keys[key].lock();
        loop {
            // Publish the wait before reading the flag, and a wounder does the reverse,
            // so one of the two always sees the other.
            state.waiting_on.store(key, Ordering::SeqCst);
            if state.wounded.load(Ordering::SeqCst) {
                holders.leave(me);
                state.waiting_on.store(NOWHERE, Ordering::SeqCst);
                self.wake_grantable(&holders);
                return Err(Wounded);
            }
            if holders.grantable(me, mode) {
                holders.grant(me, mode);
                state.waiting_on.store(NOWHERE, Ordering::SeqCst);
                self.wake_grantable(&holders);
                return Ok(());
            }
            holders.enqueue(me, mode);
            let victims: Vec<Holder> = holders
                .blockers(me, mode)
                .filter(|h| h.ts > me.ts && !self.is_wounded(*h))
                .collect();
            if victims.is_empty() {
                state.wake.wait(&mut holders);
            } else {
                MutexGuard::unlocked(&mut holders, || victims.into_iter().for_each(|v| self.wound(v)));
            }
        }
    }

    fn is_wounded(&self, holder: Holder) -> bool {
        self.txns[holder.tid].wounded.load(Ordering::SeqCst)
    }

    fn wound(&self, victim: Holder) {
        let state = &self.txns[victim.tid];
        if state.ts.load(Ordering::SeqCst) != victim.ts {
            return;
        }
        state.wounded.store(true, Ordering::SeqCst);
        let key = state.waiting_on.load(Ordering::SeqCst);
        if key != NOWHERE {
            let _holders = self.keys[key].lock();
            state.wake.notify_one();
        }
    }

    /// Called under the key's lock after its holders change, so no wake is lost.
    fn wake_grantable(&self, holders: &Holders) {
        for &(waiter, mode) in &holders.waiting {
            if holders.grantable(waiter, mode) {
                self.txns[waiter.tid].wake.notify_one();
            }
        }
    }

    fn release(&self, keys: &[usize], me: Holder) {
        for &key in keys {
            let mut holders = self.keys[key].lock();
            holders.leave(me);
            self.wake_grantable(&holders);
        }
    }
}

pub fn execute(shared: &Shared, worker: &mut Worker, txn: &Txn, run: &Run) -> Outcome {
    let locks = &shared.locks;
    let me = Holder { tid: worker.tid, ts: worker.ts };
    let state = &locks.txns[me.tid];
    state.ts.store(me.ts, Ordering::SeqCst);
    loop {
        if run.stop.load(Ordering::Relaxed) {
            return Outcome::Stopped;
        }
        worker.stats.attempts += 1;
        state.wounded.store(false, Ordering::SeqCst);
        let granted = txn
            .keys
            .iter()
            .take_while(|&&key| {
                let mode = if txn.writes_key(key) { Mode::Exclusive } else { Mode::Shared };
                locks.acquire(key, mode, me).is_ok()
            })
            .count();
        // Past this check the transaction is in its commit round and no longer yields.
        if granted == txn.keys.len() && !state.wounded.load(Ordering::SeqCst) {
            let seen: Vec<Cell> = txn.reads.iter().map(|&key| shared.store.read(key)).collect();
            let values = txn.compute(&seen);
            pause(run.window);
            shared.store.lock(&txn.keys).install(&txn.writes, &values);
            locks.release(&txn.keys, me);
            return Outcome::Committed;
        }
        locks.release(&txn.keys[..granted], me);
    }
}

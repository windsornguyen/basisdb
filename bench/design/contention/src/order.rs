//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Single-round timestamp commit for one-shot transactions. Each key's owner
//! admits the whole transaction at a timestamp, the admission takes one commit
//! window, and the owner then applies it in timestamp order. Reads see the
//! versions below the timestamp, so an entry waits only for lower writes. The
//! balance check is a compare evaluated at the owner, so a failed check takes
//! the failure branch, and no transaction ever retries.

use crate::store::{Cell, KEYS, OPENING_BALANCE};
use crate::strategy::{pause, Outcome, Run, Shared, Worker};
use crate::workload::Txn;
use crossbeam_utils::CachePadded;
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

const NONE: u64 = u64::MAX;
// An owner's apply loop runs the next entry at once, so waiters spin this long
// before parking, which keeps scheduler handoffs out of the measurement.
const SPIN_FOR: Duration = Duration::from_micros(200);

struct Entry {
    ts: u64,
    writes: bool,
    thread: Thread,
}

/// One key's admitted and not yet applied transactions, in timestamp order,
/// and the versions a pending reader may still need.
struct Queue {
    entries: VecDeque<Entry>,
    closed: u64,
    versions: VecDeque<(u64, i64)>,
}

impl Queue {
    fn new() -> Self {
        Self { entries: VecDeque::new(), closed: 0, versions: VecDeque::from([(0, OPENING_BALANCE)]) }
    }

    fn first_write(&self) -> u64 {
        self.entries.iter().find(|e| e.writes).map_or(NONE, |e| e.ts)
    }

    fn read_below(&self, ts: u64) -> i64 {
        self.versions.iter().rev().find(|(at, _)| *at < ts).map_or(OPENING_BALANCE, |&(_, b)| b)
    }

    /// Every pending entry is at or above the head, so it needs at most the newest version below it.
    fn prune(&mut self) {
        let head = self.entries.front().map_or(NONE, |e| e.ts);
        while self.versions.len() > 1 && self.versions[1].0 < head {
            self.versions.pop_front();
        }
    }
}

/// The lowest pending write on each key, which waiters read without taking its queue lock.
struct Owner {
    queue: CachePadded<Mutex<Queue>>,
    first_write: CachePadded<AtomicU64>,
}

pub struct Owners {
    keys: Vec<Owner>,
}

impl Owners {
    pub fn new() -> Self {
        let owner = || Owner {
            queue: CachePadded::new(Mutex::new(Queue::new())),
            first_write: CachePadded::new(AtomicU64::new(NONE)),
        };
        Self { keys: (0..KEYS).map(|_| owner()).collect() }
    }

    /// Admits at the caller's clock reading, raised above every touched key's closed
    /// timestamp, so each queue stays in timestamp order without a shared sequencer.
    fn admit(&self, txn: &Txn, clock: u64) -> u64 {
        let mut queues: Vec<_> = txn.keys.iter().map(|&key| self.keys[key].queue.lock()).collect();
        let ts = queues.iter().map(|q| q.closed + 1).fold(clock, u64::max);
        let thread = thread::current();
        for (queue, &key) in queues.iter_mut().zip(&txn.keys) {
            queue.closed = ts;
            queue.entries.push_back(Entry { ts, writes: txn.writes_key(key), thread: thread.clone() });
            self.keys[key].first_write.store(queue.first_write(), Ordering::Release);
        }
        ts
    }

    /// Waits until every lower write on `key` has applied, so every wait points to a lower timestamp.
    fn await_turn(&self, key: usize, ts: u64) {
        let first_write = &self.keys[key].first_write;
        let began = Instant::now();
        while first_write.load(Ordering::Acquire) < ts {
            if began.elapsed() < SPIN_FOR {
                std::hint::spin_loop();
            } else {
                thread::park();
            }
        }
    }

    fn read(&self, key: usize, ts: u64) -> Cell {
        Cell { version: 0, balance: self.keys[key].queue.lock().read_below(ts), held: 0 }
    }

    fn write(&self, key: usize, ts: u64, balance: i64) {
        self.keys[key].queue.lock().versions.push_back((ts, balance));
    }

    fn leave(&self, key: usize, ts: u64) {
        let owner = &self.keys[key];
        let mut queue = owner.queue.lock();
        queue.entries.retain(|e| e.ts != ts);
        queue.prune();
        owner.first_write.store(queue.first_write(), Ordering::Release);
        // Only entries up to the new lowest write can have become runnable.
        for entry in &queue.entries {
            entry.thread.unpark();
            if entry.writes {
                break;
            }
        }
    }
}

pub fn execute(shared: &Shared, worker: &mut Worker, txn: &Txn, run: &Run) -> Outcome {
    let owners = &shared.owners;
    worker.stats.attempts += 1;
    let ts = owners.admit(txn, worker.ts);
    pause(run.window);
    for &key in &txn.keys {
        owners.await_turn(key, ts);
    }
    let seen: Vec<Cell> = txn.reads.iter().map(|&key| owners.read(key, ts)).collect();
    let values = txn.compute(&seen);
    for (&key, &value) in txn.writes.iter().zip(&values) {
        owners.write(key, ts, value);
        let only = [key];
        shared.store.lock(&only).install(&only, &[value]);
    }
    for &key in &txn.keys {
        owners.leave(key, ts);
    }
    Outcome::Committed
}

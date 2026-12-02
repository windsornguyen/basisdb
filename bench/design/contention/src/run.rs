//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

use crate::store::{Audit, KEYS, OPENING_BALANCE};
use crate::strategy::{Outcome, Run, Shared, Stats, Strategy, Worker};
use crate::workload::{Picker, Skew, Workload};
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Barrier;
use std::thread;
use std::time::{Duration, Instant};

// Timestamps are nanoseconds shifted left by this many bits with the thread id below.
const TID_BITS: u32 = 8;

pub struct Case {
    pub strategy: Strategy,
    pub workload: Workload,
    pub skew: Skew,
    pub window: Duration,
    pub threads: usize,
    pub span: Duration,
}

impl fmt::Display for Case {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{},{},{},{},{}",
            self.strategy.label(),
            self.workload.label(),
            self.skew.label(),
            self.window.as_micros(),
            self.threads
        )
    }
}

pub struct Row {
    pub committed: u64,
    pub failed: u64,
    pub attempts: u64,
    pub elapsed: Duration,
    pub p50: Duration,
    pub p99: Duration,
    pub lowest: i64,
}

impl Row {
    pub const HEADER: &'static str = "strategy,workload,skew,window_us,threads,seconds,committed,\
        goodput,attempts_per_commit,failed,failed_fraction,p50_us,p99_us,lowest_balance";

    pub fn csv(&self, case: &Case) -> String {
        let seconds = self.elapsed.as_secs_f64();
        let committed = self.committed as f64;
        let finished = (self.committed + self.failed).max(1) as f64;
        format!(
            "{case},{seconds:.3},{},{:.0},{:.3},{},{:.4},{:.1},{:.1},{}",
            self.committed,
            committed / seconds,
            self.attempts as f64 / committed.max(1.0),
            self.failed,
            self.failed as f64 / finished,
            self.p50.as_secs_f64() * 1e6,
            self.p99.as_secs_f64() * 1e6,
            self.lowest,
        )
    }
}

#[derive(Debug)]
pub enum BenchError {
    Zipf(rand_distr::ZipfError),
    Histogram(hdrhistogram::CreationError),
    Merge(hdrhistogram::errors::AdditionError),
    WorkerPanicked { case: String },
    InvariantBroken { case: String, total: i64, lowest: i64, held: i64 },
}

impl fmt::Display for BenchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BenchError::Zipf(e) => write!(f, "Zipf distribution rejected: {e}"),
            BenchError::Histogram(e) => write!(f, "Latency histogram unavailable: {e}"),
            BenchError::Merge(e) => write!(f, "Latency histograms did not merge: {e}"),
            BenchError::WorkerPanicked { case } => write!(f, "A worker panicked in {case}."),
            BenchError::InvariantBroken { case, total, lowest, held } => write!(
                f,
                "Invariant broken in {case}: total {total}, lowest {lowest}, held {held}."
            ),
        }
    }
}

pub fn run(case: &Case) -> Result<Row, BenchError> {
    let picker = Picker::new(case.skew).map_err(BenchError::Zipf)?;
    let shared = Shared::new(case.threads);
    let stop = AtomicBool::new(false);
    let start = Barrier::new(case.threads + 1);
    let epoch = Instant::now();
    let workers: Vec<Worker> =
        (0..case.threads).map(Worker::new).collect::<Result<_, _>>().map_err(BenchError::Histogram)?;

    let (stats, elapsed) = thread::scope(|scope| {
        let handles: Vec<_> = workers
            .into_iter()
            .map(|worker| {
                let (picker, shared, stop, start) = (picker.clone(), &shared, &stop, &start);
                scope.spawn(move || work(case, worker, &picker, shared, stop, start, epoch))
            })
            .collect();
        start.wait();
        let began = Instant::now();
        thread::sleep(case.span);
        stop.store(true, Ordering::Relaxed);
        let elapsed = began.elapsed();
        let stats: Option<Vec<Stats>> = handles.into_iter().map(|h| h.join().ok()).collect();
        (stats, elapsed)
    });
    let stats = stats.ok_or_else(|| BenchError::WorkerPanicked { case: case.to_string() })?;

    let audit = shared.store.audit();
    check(case, &audit)?;
    summarize(stats, elapsed, audit.lowest)
}

/// A transfer moves balance and never creates it, and only the blind delta may overdraw.
fn check(case: &Case, audit: &Audit) -> Result<(), BenchError> {
    if case.workload != Workload::Transfer {
        return Ok(());
    }
    let conserved = audit.total == KEYS as i64 * OPENING_BALANCE && audit.held == 0;
    let covered = audit.lowest >= 0 || case.strategy.drops_check();
    if conserved && covered {
        return Ok(());
    }
    Err(BenchError::InvariantBroken {
        case: case.to_string(),
        total: audit.total,
        lowest: audit.lowest,
        held: audit.held,
    })
}

fn summarize(stats: Vec<Stats>, elapsed: Duration, lowest: i64) -> Result<Row, BenchError> {
    let mut row = Row {
        committed: 0,
        failed: 0,
        attempts: 0,
        elapsed,
        p50: Duration::ZERO,
        p99: Duration::ZERO,
        lowest,
    };
    let mut latency = hdrhistogram::Histogram::<u64>::new(3).map_err(BenchError::Histogram)?;
    for s in stats {
        row.committed += s.committed;
        row.failed += s.failed;
        row.attempts += s.attempts;
        latency.add(&s.latency).map_err(BenchError::Merge)?;
    }
    row.p50 = Duration::from_nanos(latency.value_at_quantile(0.50));
    row.p99 = Duration::from_nanos(latency.value_at_quantile(0.99));
    Ok(row)
}

fn work(
    case: &Case,
    mut worker: Worker,
    picker: &Picker,
    shared: &Shared,
    stop: &AtomicBool,
    start: &Barrier,
    epoch: Instant,
) -> Stats {
    let run = Run { window: case.window, stop };
    start.wait();
    while !stop.load(Ordering::Relaxed) {
        let txn = picker.txn(case.workload, &mut worker.rng);
        let began = Instant::now();
        worker.ts = ((began - epoch).as_nanos() as u64) << TID_BITS | worker.tid as u64;
        worker.budget.earn();
        let outcome = case.strategy.execute(shared, &mut worker, &txn, &run);
        // Work that finishes after the stop falls outside the measured span.
        if stop.load(Ordering::Relaxed) {
            break;
        }
        match outcome {
            Outcome::Committed => {
                worker.stats.committed += 1;
                let _ = worker.stats.latency.record(began.elapsed().as_nanos() as u64);
            }
            Outcome::Failed => worker.stats.failed += 1,
            Outcome::Stopped => break,
        }
    }
    worker.stats
}

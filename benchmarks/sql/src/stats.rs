//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The run clock, latency samples and the CSV rows every workload writes.
//! The Go load generator for BasisDB computes the same columns the same way.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// One logical operation, retries included.
#[derive(Clone, Copy)]
pub struct Sample {
    /// When it started, in milliseconds from the start of the run.
    pub at_ms: u32,
    /// From its start to its successful commit, through every retry.
    pub latency_us: u32,
    pub retries: u32,
}

impl Sample {
    pub fn new(clock: &Clock, started: Instant, retries: u32) -> Sample {
        Sample {
            at_ms: started.saturating_duration_since(clock.started_at()).as_millis() as u32,
            latency_us: started.elapsed().as_micros() as u32,
            retries,
        }
    }
}

/// The run's clock, shared by every connection. It starts when the first
/// connection asks for work, after all of them are open, so setup does not
/// count. Operations that start in the warmup are run but left out of the
/// summary.
pub struct Clock {
    start: OnceLock<Instant>,
    warmup: Duration,
    stop_at: Duration,
}

impl Clock {
    pub fn new(warmup: Duration, duration: Duration) -> Clock {
        Clock { start: OnceLock::new(), warmup, stop_at: warmup + duration }
    }

    pub fn started_at(&self) -> Instant {
        *self.start.get_or_init(Instant::now)
    }

    /// The start of the next operation, or None once the run is over.
    pub fn next(&self) -> Option<Instant> {
        let now = Instant::now();
        if now.saturating_duration_since(self.started_at()) >= self.stop_at {
            return None;
        }
        Some(now)
    }

    /// Whether an operation that starts at `at` falls inside the run.
    pub fn runs_at(&self, at: Instant) -> bool {
        at.saturating_duration_since(self.started_at()) < self.stop_at
    }

    pub fn measured(&self, sample: &Sample) -> bool {
        u128::from(sample.at_ms) >= self.warmup.as_millis()
    }
}

/// Paces one connection to its share of a fixed rate. Its k-th operation is
/// due at start + phase + k * period, and its latency runs from when it was
/// due, so an operation that starts late because the system fell behind is
/// charged for the wait instead of hiding it.
pub struct Schedule {
    due: Instant,
    period: Duration,
}

impl Schedule {
    pub fn new(start: Instant, connection: usize, connections: usize, rate: f64) -> Schedule {
        let period = Duration::from_secs_f64(connections as f64 / rate);
        Schedule { due: start + period.mul_f64(connection as f64 / connections as f64), period }
    }

    /// Waits until the next operation is due and returns when that was.
    pub fn wait(&mut self) -> Instant {
        let now = Instant::now();
        if self.due > now {
            std::thread::sleep(self.due - now);
        }
        let due = self.due;
        self.due += self.period;
        due
    }
}

/// What a set of samples boils down to.
pub struct Summary {
    pub ops: u64,
    pub ops_per_s: f64,
    pub retries: u64,
    pub retries_per_op: f64,
    pub p50_us: u32,
    pub p99_us: u32,
    pub p999_us: u32,
}

impl Summary {
    pub fn of(samples: &[Sample], window: Duration) -> Summary {
        let mut latencies: Vec<u32> = samples.iter().map(|s| s.latency_us).collect();
        latencies.sort_unstable();
        let ops = samples.len() as u64;
        let retries: u64 = samples.iter().map(|s| u64::from(s.retries)).sum();
        Summary {
            ops,
            ops_per_s: ops as f64 / window.as_secs_f64(),
            retries,
            retries_per_op: if ops == 0 { 0.0 } else { retries as f64 / ops as f64 },
            p50_us: percentile(&latencies, 0.50),
            p99_us: percentile(&latencies, 0.99),
            p999_us: percentile(&latencies, 0.999),
        }
    }

    pub const HEADER: &'static str = "ops,ops_per_s,retries,retries_per_op,p50_us,p99_us,p999_us";

    pub fn csv(&self) -> String {
        format!(
            "{},{:.1},{},{:.4},{},{},{}",
            self.ops, self.ops_per_s, self.retries, self.retries_per_op, self.p50_us, self.p99_us,
            self.p999_us
        )
    }
}

/// The nearest-rank percentile of sorted, or 0 for no samples.
fn percentile(sorted: &[u32], q: f64) -> u32 {
    if sorted.is_empty() {
        return 0;
    }
    let rank = (q * sorted.len() as f64).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

/// The host's 1, 5 and 15 minute load averages, as `a/b/c`. The host is
/// shared, so every row says how loaded it was.
pub fn loadavg() -> String {
    let text = fs::read_to_string("/proc/loadavg").expect("read /proc/loadavg");
    text.split_whitespace().take(3).collect::<Vec<_>>().join("/")
}

/// This process's resident set size in KiB.
pub fn rss_kib() -> u64 {
    let status = fs::read_to_string("/proc/self/status").expect("read /proc/self/status");
    status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|kib| kib.parse().ok())
        .expect("VmRSS in /proc/self/status")
}

/// Appends row to the CSV at path, writing header first when the file is new.
pub fn append_csv(path: &Path, header: &str, row: &str) {
    let new = !path.exists();
    let mut file =
        OpenOptions::new().create(true).append(true).open(path).expect("open the result CSV");
    if new {
        writeln!(file, "{header}").expect("write the CSV header");
    }
    writeln!(file, "{row}").expect("write the CSV row");
}

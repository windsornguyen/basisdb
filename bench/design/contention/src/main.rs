//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Measures committed transactions per second under key contention for each
//! concurrency control strategy, at one thread count per invocation.
//!
//! `design-contention --header` prints the CSV header.
//! `design-contention <threads> <milliseconds per cell> [strategy]` prints one row per cell.

mod commute;
mod lock;
mod occ;
mod order;
mod run;
mod store;
mod strategy;
mod workload;

use run::{BenchError, Case, Row};
use std::io::Write;
use std::process::ExitCode;
use std::time::Duration;
use strategy::Strategy;
use workload::{Skew, Workload};

const WORKLOADS: [Workload; 2] = [Workload::Transfer, Workload::ReadMostly];
const SKEWS: [Skew; 5] =
    [Skew::Zipf(0.0), Skew::Zipf(0.9), Skew::Zipf(0.99), Skew::Zipf(1.2), Skew::Hot];
// One replicated round: none, a fast local quorum, and a cross-zone quorum.
const WINDOWS: [Duration; 3] =
    [Duration::ZERO, Duration::from_micros(50), Duration::from_millis(1)];

enum MainError {
    Usage,
    Bench(BenchError),
    Output(std::io::Error),
}

fn main() -> ExitCode {
    match sweep() {
        Ok(()) => ExitCode::SUCCESS,
        Err(MainError::Usage) => {
            eprintln!("usage: design-contention --header | <threads> <milliseconds per cell> [strategy]");
            ExitCode::FAILURE
        }
        Err(MainError::Bench(e)) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
        Err(MainError::Output(e)) => {
            eprintln!("Writing results failed: {e}");
            ExitCode::FAILURE
        }
    }
}

fn sweep() -> Result<(), MainError> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut out = std::io::stdout().lock();
    if args.first().map(String::as_str) == Some("--header") {
        return writeln!(out, "{}", Row::HEADER).map_err(MainError::Output);
    }
    let (threads, millis, only) = match args.as_slice() {
        [threads, millis] => (threads, millis, None),
        [threads, millis, only] => (threads, millis, Some(only.as_str())),
        _ => return Err(MainError::Usage),
    };
    let threads: usize = threads.parse().map_err(|_| MainError::Usage)?;
    let span = Duration::from_millis(millis.parse().map_err(|_| MainError::Usage)?);

    for workload in WORKLOADS {
        for skew in SKEWS {
            for window in WINDOWS {
                let chosen = |s: &Strategy| s.runs(workload) && only.is_none_or(|o| o == s.label());
                for strategy in Strategy::ALL.into_iter().filter(chosen) {
                    let case = Case { strategy, workload, skew, window, threads, span };
                    let row = run::run(&case).map_err(MainError::Bench)?;
                    writeln!(out, "{}", row.csv(&case)).map_err(MainError::Output)?;
                    out.flush().map_err(MainError::Output)?;
                }
            }
        }
    }
    Ok(())
}

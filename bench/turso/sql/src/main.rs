//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The Turso and SQLite side of the BasisDB comparison in bench/turso. W3
//! runs Turso's own perf/throughput harness; this binary runs the other
//! workloads, in process, one OS thread per connection.

mod counter;
mod engine;
mod insert;
mod keys;
mod skew;
mod stats;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "sqlbench")]
struct Cli {
    #[command(subcommand)]
    workload: Workload,
}

#[derive(Subcommand)]
enum Workload {
    /// W1: hot-key read-modify-write counter.
    Counter(counter::Args),
    /// W2: write skew between two doctors on call.
    Skew(skew::Args),
    /// W3-style inserts, for the soak (W4) and the kill test (W5).
    Insert(insert::Args),
    /// Prints the SQLite version rusqlite bundles.
    Versions,
}

fn main() {
    match Cli::parse().workload {
        Workload::Counter(args) => counter::run(&args),
        Workload::Skew(args) => skew::run(&args),
        Workload::Insert(args) => insert::run(&args),
        Workload::Versions => println!("sqlite {}", rusqlite::version()),
    }
}

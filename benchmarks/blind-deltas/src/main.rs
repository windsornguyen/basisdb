//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Measures blind merge writes against read-modify-write on a disk-backed LSM
//! tree. See README.md for the question, the method and the results.

mod host;
mod run;
mod store;
mod summary;
mod workload;

use std::path::PathBuf;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};

use crate::workload::Dataset;

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Write a fully compacted database of base values. Prints one JSON line.
    Load {
        #[arg(long)]
        dir: PathBuf,
        #[arg(long, value_enum)]
        dataset: Dataset,
        #[arg(long)]
        key_count: u64,
        /// SST files to write. More files mean smaller ones.
        #[arg(long)]
        files: u64,
        #[arg(long, default_value_t = 8)]
        threads: u64,
    },
    /// Measure one run of one cell. Prints one JSON line, and fails after
    /// printing it when any checked key differs from the model.
    Run(run::RunArgs),
    /// Print the Markdown tables for a file of run JSON lines.
    Summarize { results: PathBuf },
}

#[allow(clippy::print_stdout)]
fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Load { dir, dataset, key_count, files, threads } => {
            println!("{}", store::load(&dir, dataset, key_count, files, threads)?);
        }
        Command::Run(args) => {
            let outcome = run::run(&args)?;
            println!("{}", serde_json::to_string(&outcome)?);
            if outcome.mismatches > 0 {
                bail!(
                    "{} of {} checked keys differ from the model",
                    outcome.mismatches,
                    outcome.checked_keys
                );
            }
        }
        Command::Summarize { results } => print!("{}", summary::summarize(&results)?),
    }
    Ok(())
}

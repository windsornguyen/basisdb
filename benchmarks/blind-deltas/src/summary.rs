//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Turns the runs' JSON lines into the README's Markdown tables: the median
//! of each cell's runs, with the lowest and highest beside it.

use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use anyhow::{Result, bail};

use crate::run::{Mode, Outcome};

/// A cell is every run with the same workload, size, durability and mode.
fn cell_name(outcome: &Outcome, mode: Mode) -> String {
    let cell = &outcome.cell;
    format!("{:?}-{:?} {} {:?} {mode:?}", cell.dataset, cell.keys, cell.size, cell.durability)
}

struct Cell<'a> {
    name: String,
    runs: Vec<&'a Outcome>,
}

impl Cell<'_> {
    /// The median, lowest and highest of one metric across the runs.
    fn spread(&self, metric: fn(&Outcome) -> f64) -> (f64, f64, f64) {
        let mut values: Vec<f64> = self.runs.iter().map(|run| metric(run)).collect();
        values.sort_by(f64::total_cmp);
        (values[values.len() / 2], values[0], values[values.len() - 1])
    }

    fn show(&self, metric: fn(&Outcome) -> f64) -> String {
        let (median, low, high) = self.spread(metric);
        format!("{} ({}-{})", number(median), number(low), number(high))
    }

    fn median_run(&self) -> &Outcome {
        let (median, _, _) = self.spread(|run| run.ops_per_second);
        self.runs
            .iter()
            .find(|run| run.ops_per_second.total_cmp(&median).is_eq())
            .copied()
            .unwrap_or(self.runs[0])
    }
}

fn number(value: f64) -> String {
    if value < 10.0 {
        return format!("{value:.1}");
    }
    #[allow(clippy::cast_possible_truncation)]
    let digits = (value.round() as i64).to_string();
    let mut out = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

pub fn summarize(path: &Path) -> Result<String> {
    let text = fs::read_to_string(path)?;
    let outcomes: Vec<Outcome> =
        text.lines().map(serde_json::from_str).collect::<Result<_, _>>()?;
    let failed: Vec<&Outcome> = outcomes.iter().filter(|outcome| outcome.mismatches > 0).collect();
    if !failed.is_empty() {
        let names: Vec<String> =
            failed.iter().map(|outcome| cell_name(outcome, outcome.cell.mode)).collect();
        bail!("{} runs failed the correctness check: {}", failed.len(), names.join(", "));
    }

    let mut cells: Vec<Cell> = Vec::new();
    for outcome in &outcomes {
        let name = cell_name(outcome, outcome.cell.mode);
        match cells.iter_mut().find(|cell| cell.name == name) {
            Some(cell) => cell.runs.push(outcome),
            None => cells.push(Cell { name, runs: vec![outcome] }),
        }
    }

    let mut out = String::new();
    writeln!(
        out,
        "| Cell | Runs | ops/s | p50 us | p99 us | read IOPS | read MB/s | write IOPS | write MB/s | CPU % | keys checked |"
    )?;
    writeln!(out, "|---|---|---|---|---|---|---|---|---|---|---|")?;
    for cell in &cells {
        writeln!(
            out,
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            cell.name,
            cell.runs.len(),
            cell.show(|run| run.ops_per_second),
            cell.show(|run| run.p50_us),
            cell.show(|run| run.p99_us),
            cell.show(|run| run.read_iops),
            cell.show(|run| run.read_mb_per_second),
            cell.show(|run| run.write_iops),
            cell.show(|run| run.write_mb_per_second),
            cell.show(|run| run.cpu_percent),
            cell.median_run().checked_keys,
        )?;
    }

    writeln!(
        out,
        "\n| Workload and durability | rmw ops/s | blind ops/s | blind / rmw | rmw read IOPS | blind read IOPS |"
    )?;
    writeln!(out, "|---|---|---|---|---|---|")?;
    for rmw in cells.iter().filter(|cell| cell.runs[0].cell.mode == Mode::Rmw) {
        let blind_name = cell_name(rmw.runs[0], Mode::Blind);
        let Some(blind) = cells.iter().find(|cell| cell.name == blind_name) else {
            continue;
        };
        let ops = |cell: &Cell| cell.spread(|run| run.ops_per_second).0;
        let reads = |cell: &Cell| cell.spread(|run| run.read_iops).0;
        writeln!(
            out,
            "| {} | {} | {} | {:.1}x | {} | {} |",
            rmw.name.trim_end_matches(" Rmw"),
            number(ops(rmw)),
            number(ops(blind)),
            ops(blind) / ops(rmw),
            number(reads(rmw)),
            number(reads(blind)),
        )?;
    }

    writeln!(out, "\nCompaction, from the median run of each cell:\n")?;
    for cell in &cells {
        writeln!(out, "- {}: {}", cell.name, cell.median_run().compaction)?;
    }
    Ok(out)
}

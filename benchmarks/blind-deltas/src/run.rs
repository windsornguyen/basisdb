//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! One measured run: copy the loaded database, drive the writers through a
//! warmup and a measured window, then check the sampled keys.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, ValueEnum};
use hdrhistogram::Histogram;
use rand::rngs::SmallRng;
use rand::{RngExt, SeedableRng};
use rocksdb::{DB, WriteBatch, WriteOptions};
use serde::{Deserialize, Serialize};

use crate::host::{Cpu, Disk};
use crate::store;
use crate::workload::{self, Dataset, KeyChoice, Keys};

/// The operations a group commit gathers before one synced write.
const GROUP_COMMIT: usize = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Read the value, compute the new one, write it back.
    Rmw,
    /// Write the argument as a merge operand without reading.
    Blind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Durability {
    /// Every operation is its own synced write.
    Sync,
    /// Every 100 operations share one synced write.
    Batch,
    /// No write-ahead log.
    NoWal,
}

impl Durability {
    fn batch_size(self) -> usize {
        match self {
            Self::Sync | Self::NoWal => 1,
            Self::Batch => GROUP_COMMIT,
        }
    }

    fn write_options(self) -> WriteOptions {
        let mut options = WriteOptions::default();
        options.set_sync(self != Self::NoWal);
        options.disable_wal(self == Self::NoWal);
        options
    }
}

#[derive(Args, Clone, Serialize, Deserialize)]
pub struct Cell {
    /// A label for the memory condition, such as fits or 10x.
    #[arg(long)]
    pub size: String,
    #[arg(long, value_enum)]
    pub dataset: Dataset,
    #[arg(long, value_enum)]
    pub keys: KeyChoice,
    /// The number of keys the load wrote.
    #[arg(long)]
    pub key_count: u64,
    #[arg(long, value_enum)]
    pub durability: Durability,
    #[arg(long, value_enum)]
    pub mode: Mode,
    /// The run's index, which also seeds its writers.
    #[arg(long)]
    pub run: u64,
}

#[derive(Args)]
pub struct RunArgs {
    #[command(flatten)]
    cell: Cell,
    /// The loaded database, left unchanged.
    #[arg(long)]
    pristine: PathBuf,
    /// Where the run's copy goes. It must not exist.
    #[arg(long)]
    dir: PathBuf,
    /// The block device under `dir`, as /proc/diskstats names it.
    #[arg(long)]
    device: String,
    /// Read the whole database into the page cache before the warmup.
    #[arg(long, action = clap::ArgAction::Set)]
    prewarm: bool,
    #[arg(long, default_value_t = 4)]
    writers: u64,
    #[arg(long, default_value_t = 30)]
    warmup_seconds: u64,
    #[arg(long, default_value_t = 120)]
    measure_seconds: u64,
}

#[derive(Serialize, Deserialize)]
pub struct Outcome {
    pub cell: Cell,
    pub ops: u64,
    pub seconds: f64,
    pub ops_per_second: f64,
    pub p50_us: f64,
    pub p99_us: f64,
    pub read_iops: f64,
    pub read_mb_per_second: f64,
    pub write_iops: f64,
    pub write_mb_per_second: f64,
    pub cpu_percent: f64,
    pub compaction: String,
    pub live_sst_bytes: Option<u64>,
    pub checked_keys: usize,
    pub mismatches: usize,
}

const WARMUP: u8 = 0;
const MEASURE: u8 = 1;
const STOP: u8 = 2;

/// What one writer hands back: its latencies and operation count inside the
/// measured window, and every argument it applied to a sampled key, in order.
struct Tally {
    latencies: Histogram<u64>,
    ops: u64,
    model: HashMap<u64, Vec<u64>>,
}

pub fn run(args: &RunArgs) -> Result<Outcome> {
    let cell = &args.cell;
    store::copy(&args.pristine, &args.dir, cell.dataset)?;
    if args.prewarm {
        store::prewarm(&args.dir)?;
    }
    let cache = store::cache();
    let mut options = store::options(cell.dataset, &cache);
    options.create_if_missing(false);
    let db = DB::open(&options, &args.dir)?;

    let phase = AtomicU8::new(WARMUP);
    let (tallies, window) = thread::scope(|scope| -> Result<_> {
        let writers: Vec<_> = (0..args.writers)
            .map(|shard| {
                let (db, phase) = (&db, &phase);
                scope.spawn(move || write(db, cell, shard, args.writers, phase))
            })
            .collect();
        thread::sleep(Duration::from_secs(args.warmup_seconds));
        let start = Snapshot::take(&args.device)?;
        phase.store(MEASURE, Ordering::Relaxed);
        thread::sleep(Duration::from_secs(args.measure_seconds));
        phase.store(STOP, Ordering::Relaxed);
        let end = Snapshot::take(&args.device)?;
        let tallies = writers
            .into_iter()
            .map(|writer| writer.join().map_err(|_| anyhow!("a writer panicked"))?)
            .collect::<Result<Vec<_>>>()?;
        Ok((tallies, (start, end)))
    })?;

    let mut latencies = Histogram::<u64>::new(3)?;
    let mut ops = 0;
    for tally in &tallies {
        latencies.add(&tally.latencies)?;
        ops += tally.ops;
    }
    let (checked_keys, mismatches) = check(&db, cell.dataset, &tallies)?;
    let (start, end) = window;
    let seconds = end.at.duration_since(start.at).as_secs_f64();
    let rate = |count: u64| count as f64 / seconds;
    let megabytes = |sectors: u64| rate(sectors * 512) / 1e6;
    #[allow(clippy::cast_precision_loss)]
    Ok(Outcome {
        cell: cell.clone(),
        ops,
        seconds,
        ops_per_second: rate(ops),
        p50_us: latencies.value_at_quantile(0.50) as f64 / 1e3,
        p99_us: latencies.value_at_quantile(0.99) as f64 / 1e3,
        read_iops: rate(end.disk.reads - start.disk.reads),
        read_mb_per_second: megabytes(end.disk.read_sectors - start.disk.read_sectors),
        write_iops: rate(end.disk.writes - start.disk.writes),
        write_mb_per_second: megabytes(end.disk.write_sectors - start.disk.write_sectors),
        cpu_percent: 100.0 * (end.cpu.busy - start.cpu.busy).as_secs_f64() / seconds,
        compaction: compaction_line(&db)?,
        live_sst_bytes: db.property_int_value("rocksdb.live-sst-files-size")?,
        checked_keys,
        mismatches,
    })
}

struct Snapshot {
    at: Instant,
    disk: Disk,
    cpu: Cpu,
}

impl Snapshot {
    fn take(device: &str) -> Result<Self> {
        Ok(Self { at: Instant::now(), disk: Disk::read(device)?, cpu: Cpu::read()? })
    }
}

/// The writes a writer has made but not yet committed. `values` holds each
/// pending read-modify-write result, so a second update to a key in the same
/// group reads the first instead of the stale committed value.
struct Pending {
    batch: WriteBatch,
    started: Vec<Instant>,
    values: HashMap<u64, Vec<u8>>,
}

fn write(db: &DB, cell: &Cell, shard: u64, shards: u64, phase: &AtomicU8) -> Result<Tally> {
    let keys = Keys::new(cell.keys, cell.key_count, shard, shards)?;
    let mut rng = SmallRng::seed_from_u64(cell.run << 32 | shard);
    let batch_size = cell.durability.batch_size();
    let write_options = cell.durability.write_options();
    let mut pending =
        Pending { batch: WriteBatch::default(), started: Vec::new(), values: HashMap::new() };
    let mut tally = Tally { latencies: Histogram::new(3)?, ops: 0, model: HashMap::new() };
    let mut next_document = workload::FIRST_NEW_DOCUMENT + shard;

    loop {
        let now = phase.load(Ordering::Relaxed);
        if now == STOP && pending.started.is_empty() {
            return Ok(tally);
        }
        if now != STOP {
            let id = keys.next(&mut rng);
            let arg = match cell.dataset {
                Dataset::Counters => rng.random(),
                Dataset::Postings => {
                    next_document += shards;
                    next_document
                }
            };
            pending.started.push(Instant::now());
            stage(db, cell, &mut pending, id, arg)?;
            if workload::is_sampled(id) {
                tally.model.entry(id).or_default().push(arg);
            }
        }
        if pending.started.len() == batch_size || now == STOP {
            db.write_opt(std::mem::take(&mut pending.batch), &write_options)?;
            let done = Instant::now();
            if now == MEASURE {
                for started in pending.started.drain(..) {
                    tally
                        .latencies
                        .record(u64::try_from(done.duration_since(started).as_nanos())?)?;
                    tally.ops += 1;
                }
            }
            pending.started.clear();
            pending.values.clear();
        }
    }
}

fn stage(db: &DB, cell: &Cell, pending: &mut Pending, id: u64, arg: u64) -> Result<()> {
    let key = workload::key_bytes(id);
    match cell.mode {
        Mode::Blind => pending.batch.merge(key, workload::operand(arg)),
        Mode::Rmw => {
            let next = match pending.values.get(&id) {
                Some(value) => workload::apply(cell.dataset, value, arg)?,
                None => {
                    let current = db.get_pinned(key)?.with_context(|| {
                        format!(
                            "key {id} is missing; the load wrote fewer than {} keys",
                            cell.key_count
                        )
                    })?;
                    workload::apply(cell.dataset, &current, arg)?
                }
            };
            pending.batch.put(key, &next);
            pending.values.insert(id, next);
        }
    }
    Ok(())
}

/// Reads every sampled key the run touched and compares it with the model.
/// Returns the number of keys checked and the number that differ.
fn check(db: &DB, dataset: Dataset, tallies: &[Tally]) -> Result<(usize, usize)> {
    let mut checked = 0;
    let mut mismatches = 0;
    for (id, args) in tallies.iter().flat_map(|tally| &tally.model) {
        let found = db.get_pinned(workload::key_bytes(*id))?;
        let expected = workload::expected(dataset, *id, args)?;
        if found.as_deref() != Some(expected.as_slice()) {
            mismatches += 1;
        }
        checked += 1;
    }
    if checked == 0 {
        bail!("the run touched no sampled key, so nothing was checked");
    }
    Ok((checked, mismatches))
}

/// The cumulative compaction line of the store's statistics dump, the total
/// bytes compactions read and wrote since the database opened.
fn compaction_line(db: &DB) -> Result<String> {
    let stats = db.property_value("rocksdb.stats")?.context("RocksDB returned no rocksdb.stats")?;
    stats
        .lines()
        .find(|line| line.starts_with("Cumulative compaction:"))
        .map(str::to_owned)
        .context("rocksdb.stats has no cumulative compaction line")
}

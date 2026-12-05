//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Turso's throughput workload, for the soak (W4) and the kill test (W5):
//! every transaction inserts a batch of rows with ids no other transaction
//! uses, into the table Turso's perf/throughput creates. It runs with each
//! engine's default checkpointing. A run can log every acknowledged batch,
//! and a resumed run reopens the database after a crash, commits one batch,
//! and then checks that every acknowledged row is there.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::engine::{Conn, Database, Engine, Failure, Param, Result};
use crate::stats::{self, Clock, Sample, Schedule, Summary};

#[derive(clap::Args)]
pub struct Args {
    #[arg(long, value_enum)]
    engine: Engine,
    #[arg(long, default_value_t = 64)]
    clients: usize,
    #[arg(long, default_value_t = 100)]
    batch: usize,
    #[arg(long, default_value_t = 30)]
    duration: u64,
    #[arg(long, default_value_t = 3)]
    warmup: u64,
    /// The database file for Turso and SQLite, a connection string for Postgres.
    #[arg(long)]
    db: String,
    /// The CSV this run appends its summary row to.
    #[arg(long)]
    out: PathBuf,
    /// Writes one row per second: commits, latency percentiles and RSS.
    #[arg(long)]
    timeline: Option<PathBuf>,
    /// Appends `first last` for every batch once its commit returns.
    #[arg(long)]
    ack_log: Option<PathBuf>,
    /// Transactions per second across every connection, paced; 0 runs each
    /// connection closed loop, as fast as commits return.
    #[arg(long, default_value_t = 0.0)]
    rate: f64,
    /// Reopen the database the ack log belongs to after a crash instead of
    /// running the workload.
    #[arg(long)]
    resume: bool,
}

/// Ids handed out across connections; a batch takes a contiguous block.
static NEXT_ID: AtomicU64 = AtomicU64::new(1);
static COMMITTED: AtomicU64 = AtomicU64::new(0);

pub fn run(args: &Args) {
    if args.resume {
        return resume(args);
    }
    let load_before = stats::loadavg();
    let db = Database::open(args.engine, &args.db);
    db.connect()
        .execute("CREATE TABLE test_table (id INTEGER PRIMARY KEY, data TEXT NOT NULL)", Vec::new())
        .expect("create test_table");
    let acks = args.ack_log.as_ref().map(|path| Arc::new(append(path)));

    let clock = Arc::new(Clock::new(Duration::from_secs(args.warmup), Duration::from_secs(args.duration)));
    let ready = Arc::new(Barrier::new(args.clients));
    let workers: Vec<_> = (0..args.clients)
        .map(|connection| {
            let (db, clock, ready, acks) = (db.clone(), clock.clone(), ready.clone(), acks.clone());
            let (engine, batch, rate, clients) = (args.engine, args.batch, args.rate, args.clients);
            thread::spawn(move || {
                let mut conn = db.connect();
                ready.wait();
                let schedule = (rate > 0.0).then(|| Schedule::new(clock.started_at(), connection, clients, rate));
                work(&mut conn, engine, batch, &clock, schedule, acks.as_deref())
            })
        })
        .collect();
    let stop = Arc::new(AtomicBool::new(false));
    let sampler = {
        let stop = stop.clone();
        thread::spawn(move || sample_rss(&stop))
    };
    let samples: Vec<Sample> = workers.into_iter().flat_map(|w| w.join().expect("worker")).collect();
    stop.store(true, Ordering::Relaxed);
    let rss = sampler.join().expect("sampler");

    let rows = db.connect().column("SELECT count(*) FROM test_table", Vec::new()).expect("count")[0];
    let check = if rows as u64 == samples.len() as u64 * args.batch as u64 { "ok" } else { "MISSING_ROWS" };
    if let Some(path) = &args.timeline {
        write_timeline(path, &samples, &rss);
    }
    let measured: Vec<Sample> = samples.iter().copied().filter(|s| clock.measured(s)).collect();
    let summary = Summary::of(&measured, Duration::from_secs(args.duration));
    let row = format!(
        "{},1,{},{},{},{},{},{},{rows},{check},{},{},{load_before},{}",
        args.engine.name(),
        args.clients,
        args.batch,
        args.rate,
        args.duration,
        summary.csv(),
        samples.len(),
        rss.iter().max().copied().unwrap_or_default(),
        samples.len() * std::mem::size_of::<Sample>() / 1024,
        stats::loadavg()
    );
    let header = format!(
        "system,nodes,clients,batch,rate,duration_s,{},committed_total,rows,check,max_rss_kib,sample_buffer_kib,load_before,load_after",
        Summary::HEADER
    );
    stats::append_csv(&args.out, &header, &row);
    eprintln!("{row}");
}

fn work(
    conn: &mut Conn,
    engine: Engine,
    batch: usize,
    clock: &Clock,
    mut schedule: Option<Schedule>,
    acks: Option<&File>,
) -> Vec<Sample> {
    let mut samples = Vec::new();
    loop {
        let started = schedule.as_mut().map_or_else(Instant::now, Schedule::wait);
        if !clock.runs_at(started) {
            return samples;
        }
        let first = NEXT_ID.fetch_add(batch as u64, Ordering::Relaxed) as i64;
        let retries = insert(conn, engine, first, batch).unwrap_or_else(|f| panic!("insert: {f}"));
        if let Some(mut acks) = acks {
            // One write per line on an O_APPEND file, so lines from
            // different connections never interleave, and the line is in the
            // kernel before the next transaction starts, so a SIGKILL keeps it.
            acks.write_all(format!("{first} {}\n", first + batch as i64 - 1).as_bytes())
                .expect("append to the ack log");
        }
        COMMITTED.fetch_add(1, Ordering::Relaxed);
        samples.push(Sample::new(clock, started, retries));
    }
}

/// Inserts rows first..first+batch in one transaction, starting over after
/// every conflict, and returns how many times it started over.
fn insert(conn: &mut Conn, engine: Engine, first: i64, batch: usize) -> Result<u32> {
    let mut retries = 0;
    loop {
        match attempt(conn, engine, first, batch) {
            Ok(()) => return Ok(retries),
            Err(Failure::Conflict) => {
                conn.rollback();
                retries += 1;
            }
            Err(fatal) => return Err(fatal),
        }
    }
}

fn attempt(conn: &mut Conn, engine: Engine, first: i64, batch: usize) -> Result<()> {
    conn.begin(engine)?;
    for id in first..first + batch as i64 {
        let data = format!("run1_{id}");
        conn.execute("INSERT INTO test_table (id, data) VALUES (?, ?)", vec![Param::Int(id), Param::Text(data)])?;
    }
    conn.commit()
}

/// The process's RSS once a second until stop.
fn sample_rss(stop: &AtomicBool) -> Vec<u64> {
    let mut rss = Vec::new();
    let began = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        let due = began + Duration::from_secs(rss.len() as u64 + 1);
        thread::sleep(due.saturating_duration_since(Instant::now()));
        rss.push(stats::rss_kib());
    }
    rss
}

/// One row per second of the run, warmup included: commits started in that
/// second, their latency percentiles, and the RSS sampled at its end.
fn write_timeline(path: &PathBuf, samples: &[Sample], rss: &[u64]) {
    let seconds = samples.iter().map(|s| s.at_ms / 1000).max().map_or(0, |s| s as usize + 1);
    let mut by_second: Vec<Vec<Sample>> = vec![Vec::new(); seconds];
    for sample in samples {
        by_second[(sample.at_ms / 1000) as usize].push(*sample);
    }
    let mut lines = vec![format!("second,{},rss_kib", Summary::HEADER)];
    for (second, bucket) in by_second.iter().enumerate() {
        let rss = rss.get(second).copied().unwrap_or_default();
        lines.push(format!("{second},{},{rss}", Summary::of(bucket, Duration::from_secs(1)).csv()));
    }
    fs::write(path, lines.join("\n") + "\n").expect("write the timeline");
}

fn append(path: &PathBuf) -> File {
    OpenOptions::new().create(true).append(true).open(path).expect("open the ack log")
}

/// Reopens the database after a crash, commits one batch above every id
/// the killed run could have used, and then reads back every acknowledged
/// batch. The row records when the first commit returned, in Unix
/// nanoseconds, so the caller can subtract the moment it killed the writer.
fn resume(args: &Args) {
    let began = Instant::now();
    let path = args.ack_log.as_ref().expect("--resume needs --ack-log");
    let acked: Vec<(i64, i64)> = fs::read_to_string(path)
        .expect("read the ack log")
        .lines()
        .map(|line| {
            let (first, last) = line.split_once(' ').expect("an ack line is `first last`");
            (first.parse().expect("first id"), last.parse().expect("last id"))
        })
        .collect();
    let db = Database::open(args.engine, &args.db);
    let opened_ms = began.elapsed().as_millis();
    let mut conn = db.connect();
    let above = acked.iter().map(|&(_, last)| last).max().unwrap_or(0) + 1_000_000_000;
    insert(&mut conn, args.engine, above, args.batch).unwrap_or_else(|f| panic!("first insert: {f}"));
    let first_commit_ns = SystemTime::now().duration_since(UNIX_EPOCH).expect("clock").as_nanos();
    let first_commit_ms = began.elapsed().as_millis();

    let mut lost = 0i64;
    for &(first, last) in &acked {
        let present = conn
            .column("SELECT count(*) FROM test_table WHERE id BETWEEN ? AND ?", vec![Param::Int(first), Param::Int(last)])
            .expect("count an acknowledged batch")[0];
        lost += last - first + 1 - present;
    }
    let rows: i64 = acked.iter().map(|&(first, last)| last - first + 1).sum();
    let row = format!(
        "{},1,{},{rows},{lost},{opened_ms},{first_commit_ms},{first_commit_ns}",
        args.engine.name(),
        acked.len()
    );
    let header = "system,nodes,acked_txns,acked_rows,lost_rows,reopen_ms,first_commit_ms,first_commit_unix_ns";
    stats::append_csv(&args.out, header, &row);
    eprintln!("{row}");
    if lost != 0 {
        std::process::exit(1);
    }
}

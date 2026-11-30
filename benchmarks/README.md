# BasisDB, Turso and SQLite under concurrent writes

This benchmark compares BasisDB with Turso's concurrent-writes engine (MVCC
with `BEGIN CONCURRENT`) and with SQLite on five workloads: a hot-key
read-modify-write counter, write skew, Turso's own throughput workload, a
ten-minute soak, and a SIGKILL of the writer. The results and their tables
are in [`results/summary.md`](results/summary.md); this file says how they
were produced and how to produce them again.

## Systems and versions

| System | Version | How it runs |
|---|---|---|
| BasisDB | `bdb 0.1.0-alpha.1`, built from the commit named in `results/host.txt` | A separate process per node, reached over loopback HTTP through the Go client in `go/` |
| Turso | commit `8cdb22087ac55d5c66d9e622d53f94f2344733e8` (release 0.8.0) | In process, `journal_mode = mvcc`, `BEGIN CONCURRENT`, io_uring, group commit on |
| SQLite | 3.50.2, bundled by rusqlite 0.37.0 | In process, `journal_mode = WAL`, `BEGIN IMMEDIATE`, 60 s busy timeout |

SQLite is the copy rusqlite bundles, the one Turso's `perf/throughput`
links, so W3's SQLite numbers come from the same library as Turso's
published ones. The host's system library is 3.46.1 and is not used.

Every binary is built in its release profile by `build.sh`: Turso's
harness and `sqlbench` with Turso's toolchain (1.88) and release profile
(thin LTO, 4 codegen units, `panic = "abort"`), and `bdb` with BasisDB's
(1.100). `sqlbench/Cargo.lock` started as Turso's lockfile, so both Turso
harnesses link the same dependency versions.

## Durability

All three systems acknowledge a commit only after it is on stable storage.

- Turso and SQLite run at `PRAGMA synchronous = FULL`, Turso's default.
  Turso's MVCC log uses group commit, its default.
- BasisDB runs with `[durability] disk = "stable"`, the setting `bdb init`
  writes: every node fsyncs its Raft log before it acknowledges an append,
  and the leader answers a client after a majority has done so.

The disk sets the floor for all three. fio measures 4 KiB writes that each
end in `fdatasync` at 2.3 ms mean and 1.35 ms minimum, about 430 per second
(`results/host.txt`); the same fio run 15 minutes earlier measured 4.5 ms
mean, so the shared disk's flush cost moves by 2x with other users' load.
A system that fsyncs once per commit, one commit at a time, cannot pass a
few hundred commits per second here; only batching several commits into
one fsync goes faster.

## Hardware and host

- CPU: AMD Ryzen Threadripper 9980X, 64 cores, 128 hardware threads, one
  socket. Cores n and n+64 are SMT siblings.
- Disk: Samsung SSD 9100 PRO 2TB (NVMe, consumer, no power-loss
  protection), ext4, holding the whole root filesystem.
- Kernel: Linux 7.0.0-43-generic. 246 GiB of memory.
- `results/host.txt` holds the full `lscpu`, `free`, `lsblk`, the versions
  and the fio run.

The host is shared. About 50 users were logged in, other processes used 7
to 8 hardware threads throughout, and other users' reads kept the shared
disk busy (iostat showed about 6,000 reads per second from other work
before the runs). `results/noise.log` records `uptime` before and after
every cell; the load averages sit in every CSV row too.

## Core pinning

Every system under test gets the same 16 physical cores, and nothing in
the benchmark runs on their SMT siblings.

| Role | Cores |
|---|---|
| Turso or SQLite, with all its connection threads | 32-47 |
| BasisDB node 1, the single node in 1-node runs | 32-47 |
| BasisDB node 2 | 16-31 |
| BasisDB node 3 | 0-15 |
| basisdb-load, BasisDB's load generator | 48-63 |

Turso and SQLite run in process, so their connection threads, the
application, share the engine's 16 cores. BasisDB's clients run on 16 cores
of their own, and every BasisDB operation crosses loopback HTTP: a
protobuf encode, an HTTP/1.1 request, and a decode on each side. That cost
is in every BasisDB latency and is not subtracted. The 3-node runs put all
three nodes on one host and one disk, on separate loopback addresses and
separate core sets, so they measure what replication costs, not how
BasisDB scales out: three nodes fsync to the same SSD.

## Workloads

Each workload runs each system the way that system documents for several
writers. Each cell measures 30 s after a 3 s warmup whose operations are
run but not counted, unless the workload says otherwise. Latency is per
logical operation from its first attempt to its acknowledged commit,
through every retry, as nearest-rank percentiles over the measured window.

**W1, hot-key counter.** A table or keyspace of 1,000 counters, each
starting at 0, chosen with a Zipfian draw at θ 0.6 and 0.99 (P(i) ∝
1/i^θ, by inverting the exact CDF), plus a single-key case; 1, 4, 16, 64
and 256 clients.

- Turso: `BEGIN CONCURRENT; SELECT v; UPDATE ... SET v = <read + 1>;
  COMMIT`, retrying from `BEGIN` on Busy, BusySnapshot or a write-write
  conflict.
- SQLite: the same statements under `BEGIN IMMEDIATE`, which takes the
  write lock first; the busy timeout queues the writers, so SQLite never
  retries.
- BasisDB: a linearizable `Range` of the key, then a `Txn` comparing its
  `mod_revision` and putting the value plus one. A lost compare is
  BasisDB's abort. The Txn's failure branch reads the key, as the append
  example in `docs/api.md` does, so a retry is one more Txn, not a Range
  and a Txn.

The client computes the new value from what it read, so a lost update
would leave the counters' sum below the number of acknowledged
increments. Every run checks that the sum equals them.

**W2, write skew.** Two rows, both on call. Each round resets both to 1,
then releases 2 (or 8) attempts at once through a barrier. Each attempt
reads both rows and, if both are on call, takes its own row off call.
Turso runs it under `BEGIN CONCURRENT`, SQLite under `BEGIN IMMEDIATE`, and
BasisDB as a Txn comparing both rows' mod revisions. A round that ends
with nobody on call is an anomaly. Rounds are capped at 10,000 (2
attempts) and 2,000 (8 attempts), and at 240 s; the counts per 10,000 and
per million are those counts scaled, not separate runs.

**W3, Turso's throughput workload.** Turso and SQLite run Turso's
`perf/throughput` harness with the arguments its `scripts/bench.sh` passes:

```console
txn-throughput --engine <sqlite|turso> --connections <N> --batch-size 100 \
  --checkpointer 1000 --duration 30 --warmup 3 --run <R> --db-dir <dir> --out-dir <dir>
```

at 1, 2, 4, 8, 16, 32 and 64 connections. Each transaction inserts 100 rows
with ids no other transaction uses; a separate connection checkpoints every
second. `bench.sh` also runs `sudo fstrim`, idles 30 s and drops the page
cache before each run. Those reach other users of a shared host, so
`run-throughput.sh` leaves them out for every system alike and idles 5 s.
BasisDB runs the same workload in `basisdb-load insert`: each transaction
is one Txn of 100 puts on keys `t/<id>` with values `run1_<id>`, the same
shape as Turso's rows, on 1 node and on 3. A Txn whose outcome comes back
unknown, as when the leader loses leadership mid-run, is resolved the way
W5 describes and counted in `failed_writes`; its latency runs until the
batch is confirmed. `sqlbench insert` also runs
Turso at 64 connections with its default checkpointing, to check that
sqlbench measures Turso as Turso's harness does.

**W4, soak.** Ten minutes of W3 at 64 connections: Turso through
`sqlbench insert` with its default checkpointing, BasisDB on 3 nodes.
Each second records commits, p50, p99 and p99.9, and RSS: Turso's
process, which also holds sqlbench's sample buffer (its size is in the
CSV), and every BasisDB node.

**W5, kill the writer.** W3 at 64 connections, SIGKILL 10 s in, three
times each.

- BasisDB, 3 nodes: `basisdb-load` asks `Status` which node leads, then
  SIGKILLs it. A write whose outcome is unknown is resolved by a
  linearizable read of its first key: present means committed, absent
  means it never will, since a new leader commits every entry it holds
  before it serves a read index, so the batch is written again. The read
  is also what moves the Go client to the new leader: the client moves
  reads off an unreachable node but returns `OutcomeUnknownError` for a
  write without moving. Clients pause 1 ms between such reads. After the
  run, every acknowledged and every resolved batch is read back key by
  key. Resume time is from the SIGKILL to the first acknowledgement of a
  Txn sent after it.
- Turso: each connection appends `first last` to an `O_APPEND` log only
  after its `COMMIT` returns. `kill-turso.sh` SIGKILLs the process, starts
  it again on the same file, commits one batch, and reads back every
  logged batch. Resume time is from the SIGKILL to that first commit, so it
  includes starting the process and reopening the database.

SIGKILL is a process crash, not a power cut: both systems had already
fsynced what they acknowledged, and neither test can show what a power cut
would lose.

## Reproduce

On a Linux host with Rust (rustup), Go 1.26, `protoc`, `fio`, `curl` and
`taskset`, from a checkout of this branch:

```console
bench/turso/build.sh ~/scratch/turso-bench ~/scratch/basisdb-bench
export BENCH_TURSO=~/scratch/turso-bench
export BENCH_BASISDB=~/scratch/basisdb-bench
export BENCH_BASISDB_COMMIT=$(git rev-parse HEAD)
bench/turso/run-all.sh bench/turso/results host w3 w1 w2 w5 w4
```

`build.sh` clones Turso at the pinned commit into the first directory and
deletes every build tree when it is done. `run-all.sh` runs the workloads
in the order given, writes CSVs into the results directory, deletes every
database and data directory after its cell, and refuses to start a cell
with less than 8 GiB free. The core sets are at the top of `run-all.sh`.
The whole run takes about 100 minutes.

One cell by hand, for example W1 on BasisDB with 64 clients on one hot key:

```console
export BENCH_NODE_CORES="32-47 16-31 0-15" BENCH_LOAD_CORES=48-63 BENCH_ENGINE_CORES=32-47
bench/turso/run-basisdb.sh 1 counter -keys 1 -clients 64 -out w1.csv
bench/turso/run-sql.sh turso counter --keys 1 --clients 64 --out w1.csv
```

## Files

| Path | What it is |
|---|---|
| `build.sh` | Builds every binary at its pinned version |
| `run-all.sh` | Runs the matrix and logs the host's load around every cell |
| `run-basisdb.sh` | Starts a fresh 1- or 3-node cluster, runs one `basisdb-load` workload, deletes the cluster |
| `run-sql.sh` | Runs one `sqlbench` workload on a fresh Turso or SQLite file |
| `run-throughput.sh` | Runs Turso's `perf/throughput` harness once |
| `kill-turso.sh` | W5 for Turso |
| `host.sh` | Records the host, the versions and the disk's fsync latency |
| `basisdb-load/` | The Go load generator for BasisDB |
| `sql/` | `sqlbench`, the Rust harness for Turso and SQLite |
| `results/` | Raw CSVs, `host.txt`, `noise.log` and `summary.md` |

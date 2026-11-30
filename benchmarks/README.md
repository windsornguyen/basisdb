# Benchmarks: BasisDB, Turso, SQLite, Postgres and etcd

Five workloads compare BasisDB with Turso's concurrent-writes engine,
SQLite, Postgres and etcd on one dedicated EC2 instance with local NVMe.
Each workload has a script that reproduces it and a page with its table:

| Workload | Script | Results |
|---|---|---|
| W1, hot-key read-modify-write counter | `w1.sh` | [`w1.md`](w1.md) |
| W2, write skew | `w2.sh` | [`w2.md`](w2.md) |
| W3, Turso's concurrent insert test | `w3.sh` | [`w3.md`](w3.md) |
| W4, ten-minute soak | `w4.sh` | [`w4.md`](w4.md) |
| W5, kill the writer | `w5.sh` | [`w5.md`](w5.md) |

Raw CSVs are in `results/`, with `results/host.txt` (the host and every
version, as `host.sh` recorded them) and `results/noise.log` (the load
average before and after every cell). `pilot/` holds a partial pilot run on a shared lab workstation, which
is not a result.

## Host

- Instance: i4i.4xlarge in us-east-1, on demand, dedicated to the run.
  Ubuntu 24.04 (`ami-0b9493369813fed42`, Canonical's
  `ubuntu-noble-24.04-amd64-server-20261129`), kernel 7.0.0-1018-aws.
- CPU: Intel Xeon Platinum 8375C at 2.90 GHz, 8 physical cores, 16 vCPUs.
  vCPUs n and n+8 share a core. 123 GiB of memory.
- Disk: the instance's local NVMe (Amazon EC2 NVMe Instance Storage, 3.4
  TiB), ext4, mounted `noatime`, holding every database. The root EBS
  volume holds nothing the benchmarks write. fio measures a 4 KiB write
  followed by `fdatasync` at 32 µs mean, 21 µs minimum.
- Run on 2026-11-30, UTC.

## Systems

| System | Version | How it runs | Durability |
|---|---|---|---|
| BasisDB | `bdb 0.1.0-alpha.2`, built from main; the commit for each workload is below | 1 node, or 3 nodes on 127.0.0.1-3; kvload over loopback HTTP through the Go client in `go/` | `disk = "stable"`: each node fsyncs its Raft log before acknowledging; the leader answers after a majority |
| etcd | 3.6.17, `etcd-v3.6.17-linux-amd64.tar.gz` sha256 `5c6365e0…0909c` | 1 node, or 3 nodes on 127.0.0.1-3; kvload over loopback gRPC through `go.etcd.io/etcd/client/v3` v3.6.17 | default: every Raft entry is fsynced to the WAL before it is acknowledged |
| Turso (MVCC) | commit `8cdb22087ac55d5c66d9e622d53f94f2344733e8`, release 0.8.0 | In process: `journal_mode = mvcc`, `BEGIN CONCURRENT`, io_uring, group commit on | `synchronous = FULL`, the default |
| Turso (WAL) | the same commit | In process: Turso's default WAL journal, `BEGIN IMMEDIATE`, io_uring | `synchronous = FULL` |
| SQLite | 3.50.2, bundled by rusqlite 0.37.0, the copy Turso's harness links | In process: `journal_mode = WAL`, `BEGIN IMMEDIATE`, 60 s busy timeout | `synchronous = FULL` |
| Postgres | 18.7, built from `postgresql-18.7.tar.bz2` sha256 `441dfae4…411bfd` | Server on a Unix socket; sqlbench through the `postgres` crate, statements prepared once per connection, `SERIALIZABLE` | `fsync = on`, `synchronous_commit = on`, `wal_sync_method = fdatasync`, `full_page_writes = on` |

Each workload runs one BasisDB build:

| Workloads | BasisDB commit | What it includes |
|---|---|---|
| W3 | `887acfc53a4f42c1f7b11ed5fca74fdec21008bd` | Group commit: every queued WAL record synced with one fsync (PR #30) |
| W1, W2, W4, W5 | `8e2719d8a9cbdd85aeb68be61456c046531d7446` | Atomic mutations in transactions (PR #33), used by W1's atomic cell, and a cap on client connections below the descriptor limit (PR #36) |

`results/host.txt` records the host and versions for W3, and
`results/host-8e2719d.txt` for the rest.

Every system acknowledges a commit only after it is on stable storage. The
settings that differ from a system's defaults:

- Postgres: `shared_buffers = 8GB`, `max_wal_size = 32GB` and
  `max_connections = 400`, so 256 clients can connect and no checkpoint
  falls inside a 30 s cell. It runs at `SERIALIZABLE`, the level that
  stops write skew, and retries serialization failures (SQLSTATE 40001)
  and deadlocks (40P01) as its documentation tells applications at that
  level to.
- etcd: `--quota-backend-bytes` is 8 GiB, its documented maximum, so the
  soak cannot fill the 2 GiB default.
- Turso and SQLite: none. Turso's harness checkpoints from a separate
  connection every second, as it ships; sqlbench leaves each engine's
  automatic checkpointing on.
- BasisDB: none beyond what `bdb init` writes.

## Method

**Labels.** Every throughput and latency figure states the nodes it ran
on (1, or 3 with replication), the rows each transaction writes, and that
every commit is acknowledged after an fsync. Single-key and 100-row
transactions are reported in separate rows and never mixed. The write
target for BasisDB is 20,000 transactions a second on a 3-node durable
cluster, reported separately for single-key and 100-row transactions.

**Classes.** Turso (both modes) and SQLite are embedded: they run in the
benchmark's own process, with no network hop and no request decoding.
BasisDB, Postgres and etcd are servers reached over a local connection.
Every table carries a class column and groups its rows by class, and each
page compares systems within a class before it states the gap between
classes. BasisDB's embedded mode is not part of these runs.

**Cores.** Every system under test runs on the same 4 physical cores,
vCPUs 0-3 and 8-11. A 3-node cluster puts all three nodes on those same
cores, so one node and three nodes get the same CPU and the 3-node runs
measure what replication costs on one machine, not how a cluster scales
out. Load generators run on the other 4 cores, vCPUs 4-7 and 12-15.
Turso and SQLite run in process, so their connection threads, the
application, share the engine's cores; Postgres, BasisDB and etcd are
servers, and their clients run on the load cores. Every BasisDB and etcd
operation crosses loopback (HTTP/1.1 with protobuf for BasisDB, gRPC for
etcd), and every Postgres one its Unix socket; that cost is in their
latencies and is not subtracted.

**Cells.** A cell is one system at one setting. It measures 30 s after a
3 s warmup whose operations run but are not counted, unless the workload
says otherwise, on a fresh database or cluster that is deleted afterwards.
`cell.sh` bounds every cell in time and idles the disk 3 s after it. Every
cell runs three times, the runs interleaved with every other system's, and
the tables give the median of the three, with the lowest and highest run
for throughput. Latency is per logical operation, from its first attempt
to its acknowledged commit through every retry, as nearest-rank
percentiles over the measured window. Retries per op count aborts:
`BEGIN CONCURRENT` conflicts for Turso, serialization failures for
Postgres, lost compares for BasisDB and etcd. SQLite and Turso's WAL mode
queue writers on a lock and never abort.

**Load generators.** `sql/` is sqlbench, a Rust harness for Turso, SQLite
and Postgres, built against the same Turso checkout and with Turso's
toolchain and release profile. Its lockfile began as Turso's; the
`postgres` crate moved tokio from 1.47.0 to 1.54.1, which only drives
Turso's async API. `kvload/` is a Go load generator for BasisDB and etcd,
driving both through one etcd-shaped interface, so both run the same
code. W3's Turso and SQLite numbers come from Turso's own
`perf/throughput` harness.

**Workloads.** Each runs every system the way the system documents for
several writers; each page says how.

## Reproduce

From a workstation with AWS credentials, launch the instance, then copy a
checkout of this branch to it:

```console
export AWS_PROFILE=staging
export AWS_REGION=us-east-1
export BENCH_KEY=~/.ssh/id_ed25519.pub
benchmarks/ec2.sh launch
rsync -a --exclude target --exclude .git ./ ubuntu@<address>:basisdb/
```

On the instance, prepare the NVMe and the pinned tools, build, and run the
workloads. `setup.sh` checks every download against its sha256, and
`<commit>` is what `git rev-parse HEAD` printed in the checkout you copied.

```console
~/basisdb/benchmarks/setup.sh /mnt/bench
~/basisdb/benchmarks/build.sh /mnt/bench
export BENCH_WORK=/mnt/bench
~/basisdb/benchmarks/host.sh /mnt/bench/results/host.txt <commit>
~/basisdb/benchmarks/w3.sh /mnt/bench/results
~/basisdb/benchmarks/w5.sh /mnt/bench/results
~/basisdb/benchmarks/w2.sh /mnt/bench/results
~/basisdb/benchmarks/w1.sh /mnt/bench/results
~/basisdb/benchmarks/w4.sh /mnt/bench/results
```

The five take about six and a half hours. Copy `/mnt/bench/results` back
into `benchmarks/results`, print the tables, and terminate the instance:

```console
rsync -a ubuntu@<address>:/mnt/bench/results/ benchmarks/results/
(cd benchmarks/report && go run . ../results)
benchmarks/ec2.sh terminate <instance-id>
```

Pinned downloads, all fetched by `setup.sh`:

| Download | Version | sha256 |
|---|---|---|
| rustup-init | 1.29.3 | `b1c8cb14e30889e7e2999e6b69e62d9e9b9ffc0f4df8180564d306d9680e6c55` |
| Go | 1.26.11 | `9849f4e04ee35303714e34fbc3ac8ab44ea3e448a95aa182f91e3b9b79c710ec` |
| protoc | 36.2 | `121f6c7afe1d4d0e3ea6aab9432038599250134cbf4474cb1167d2c7decd4278` |
| etcd | 3.6.17 | `5c6365e03d0c81f605458f3f9a115f6daaebca08d1fb42d3ab0f1a38fd30909c` |
| Postgres | 18.7 | `441dfae4280cae3e0425e5f876f80559fb0731c140f1aae22b3e5a54d0411bfd` |

Turso is cloned at its commit, and the Rust toolchains (1.88 for Turso and
sqlbench, 1.100 for BasisDB) come from each tree's `rust-toolchain.toml`.

## Files

| Path | What it is |
|---|---|
| `ec2.sh` | Launches and terminates the instance |
| `setup.sh` | Mounts the NVMe and installs every pinned tool |
| `build.sh` | Builds bdb, Turso's harness, sqlbench and kvload |
| `host.sh` | Records the host, the versions and the disk's fsync latency |
| `env.sh` | The core sets and run count every workload script shares |
| `w1.sh` to `w5.sh` | One workload each, three runs of every cell |
| `cell.sh` | Runs one bounded cell and logs the load around it |
| `run-sql.sh` | One sqlbench cell on a fresh Turso or SQLite file or Postgres server |
| `run-kv.sh` | One kvload cell on a fresh 1- or 3-node BasisDB or etcd cluster |
| `run-throughput.sh` | One run of Turso's `perf/throughput` harness |
| `kill-sql.sh` | W5 for Turso, SQLite and Postgres |
| `postgres.sh` | Creates, starts, crashes and stops a scratch Postgres server |
| `sql/`, `kvload/`, `report/` | The two load generators and the table printer |

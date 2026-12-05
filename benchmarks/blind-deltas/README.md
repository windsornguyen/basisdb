# Blind delta writes against read-modify-write

## Question

A mutation that is associative, such as adding to a counter or adding an id
to a posting list, can be written as a delta without reading the current
value. Reads and compaction fold the deltas onto the base. Should BasisDB
write such mutations blind?

The gain should appear only when the read in a read-modify-write costs I/O,
which means the data is larger than memory. Azure DocumentDB's Bw-Tree
reports up to about 17 times fewer I/Os for blind incremental updates than
for read-modify-write once its index outgrew a 4 MB memory budget (Shukla et
al., "Schema-Agnostic Indexing with Azure DocumentDB", VLDB 2015, section 5.5
and figure 16, https://www.vldb.org/pvldb/vol8/p1668-shukla.pdf). This
experiment measures the effect on our hardware, with the data in memory and
at ten times the memory cap.

## Method

The test vehicle is RocksDB, a disk-backed LSM tree, driven from Rust through
the `rocksdb` crate. This is a measurement, not BasisDB code. Each workload
runs in two modes:

- **rmw:** `get`, then `put`, with nothing else between them.
- **blind:** `merge` with an associative merge operator. A full merge folds
  the operands onto the base. A partial merge folds a run of operands into
  one operand, which is valid because the operators are associative.

Four writer threads share the database. Writer `i` owns the keys congruent to
`i` modulo 4, so no two writers touch a key and the read-modify-write needs no
lock. Both modes run the same writers on the same keys.

### Workloads

- **Counters:** an 8-byte little-endian counter per key. Each operation adds a
  random 64-bit amount, wrapping. Keys are chosen uniformly, or by Zipf with
  exponent 0.99.
- **Postings:** each key is a term whose value is a sorted list of 8-byte
  document ids. Each operation adds one new document id to a term chosen by
  Zipf with exponent 0.99. New ids increase, as an indexer's do, so an id
  lands at the end of its list. In blind mode an operand is a list of one id
  and the merge is a sorted set union. In rmw mode the writer reads the list,
  inserts the id and writes the list back.

Zipf ranks are scattered over each writer's keys by multiplying by a prime
modulo the key count, so hot keys do not share blocks.

### Sizes

The load writes every key with its base value: counters start at zero, and
each term starts with 64 random ids, a 512-byte list. Compression is off, so
bytes on disk are bytes in memory.

| Size | Counters | Terms | Live SST bytes | Memory cap |
|---|---|---|---|---|
| fits | 96,000,000 | 4,000,000 | about 2.1 GB each | none, and the database is read into the page cache before the warmup |
| 10x | 960,000,000 | 40,000,000 | about 21 GB each | 2 GiB, page cache included |

The cap is a cgroup limit: `sudo systemd-run --scope -p MemoryMax=2G`. The
block cache is 512 MiB in every run. Index and filter blocks live in the block
cache, so the cap bounds them too. The bottom level has no Bloom filter,
because every read looks up a key that exists.

The load writes sorted SST files and ingests them, so every run starts from
the same fully compacted database. Each run starts from a checkpoint of it,
which hard-links the SST files, so no run sees another's writes.

### Durability

Every cell runs three ways, which separates the read cost from the sync cost:

- **sync:** each operation is its own write with `sync = true`.
- **batch:** 100 operations share one synced write, as group commit does.
  A read-modify-write of a key already changed in the pending batch reads the
  pending value.
- **no-wal:** the write-ahead log is off.

### Measurement

Before each run the script takes the lock that benchmarks sharing a host
hold through their measured runs, then syncs and drops the page cache. Each run warms
up for 30 seconds and measures for 120. Within the window it records:

- operations per second;
- p50 and p99 latency, from the start of an operation to the end of the write
  that commits it, so a batched operation waits for its batch;
- read and write IOPS and MB/s of the NVMe device, from `/proc/diskstats`;
- the process's CPU time as a percentage of one core;
- RocksDB's cumulative compaction line, read after the window.

Every cell runs 3 times. The tables give the median with the lowest and
highest run in parentheses. The rmw and blind runs of a cell run back to
back, and the rounds interleave, so drift on the host falls on both modes.

### Correctness check

One key in 64, chosen by hash, is in a model. Each writer records every
argument it applies to a sampled key, in order. After the window the run reads
every sampled key it touched and compares the value with one computed from
the base value and the arguments, without the merge operator or the rmw step.
A run with any mismatch exits with an error, and the summary refuses to print
when any run failed. The tables give the number of keys checked per run.

## Host

- **Instance:** AWS EC2 i4i.2xlarge `i-013776487bca81bda` in us-east-1,
  dedicated to this experiment: 8 vCPUs of an Intel Xeon
  Platinum 8375C at 2.90 GHz (4 cores, 2 threads each), 61 GiB of memory.
- **Disk:** the instance's local 1.7 TiB NVMe SSD, ext4 with `noatime`.
- **OS:** Ubuntu 24.04.5, kernel 7.0.0-1018-aws.
- **Date:** 2026-11-30.
- **Build:** Rust 1.100, release profile, on Ubuntu 24.04 with glibc 2.39.
- **Crates:** `rocksdb` 0.25.0 with RocksDB 11.8.1 (`librocksdb-sys`
  0.19.0+11.8.1), `rand` 0.10.4, `rand_distr` 0.6.0, `hdrhistogram` 7.6.0,
  `nix` 0.32.0, `clap` 4.6.10, `serde` 1.0.229, `serde_json` 1.0.154 and
  `anyhow` 1.0.105. `Cargo.lock` pins the rest.

Nothing else ran on the instance, so the runs pointed `BLIND_LOCK` at a lock
file of their own.

## Commands

```bash
cargo build --release
```

```bash
export BLIND_LOCK=/data/blind/bench.lock
```

```bash
./run.sh target/release/blind-deltas /data/blind/work nvme1n1 /data/blind/results.jsonl
```

`run.sh` loads both datasets at one size, runs every cell, removes the data,
and moves to the next size. At the end it prints the summary tables with
`blind-deltas summarize`.

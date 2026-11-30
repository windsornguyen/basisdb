# W3 hardware ceiling

This directory measures how fast the hardware itself can run W3, so that
BasisDB's W3 numbers have a ceiling to compare with. A W3 transaction writes
100 rows and is durable when it is acknowledged. Here each row is a 24-byte
random key and a 96-byte value, so a transaction is 12,000 bytes of rows plus
a 24-byte header.

`w3` is a small C program with no dependencies beyond libc and pthreads. It
measures four things, each on its own:

| Mode | What it measures |
|---|---|
| `sync` | One `pwrite` and one `fdatasync` per append to a preallocated file, 10,000 times. |
| `mem` | Inserts into an in-memory B+tree, 100 rows per transaction, with no durability. First on one thread, then on every hardware thread with a partition each. |
| `wal` | A group-commit WAL. Producer threads copy 12 KB records into a queue. One writer thread takes everything queued, writes it with one `pwrite`, calls `fdatasync` once, then wakes every producer it covered. Each producer waits for its ack before it sends the next record. |
| `net` | A loopback server in front of both. An acceptor hands connections to 4 epoll I/O threads. Each I/O thread reads length-prefixed 12 KB requests, applies the rows to its own B+tree partition, and appends the record to the group-commit WAL. The writer's `fdatasync` then wakes the I/O threads, which send an 8-byte ack. A client in a forked process drives N closed-loop connections from 4 threads. |

After every `wal` and `net` cell, `w3 verify` reads the WAL file back. It
rebuilds each record from its stream and counter, compares it byte for byte,
and requires each stream's counters to run 1, 2, 3 without a gap. The run
fails unless every stream holds at least as many records as it saw
acknowledged. Every cell below passed.

## Method

- Each cell runs once, for 15 s. txn/s counts acknowledged transactions over
  the cell. Latency runs from the append, or the request write, to the ack.
- The WAL file is 32 GiB. `run.sh` reserves it with `fallocate` and writes
  zeros through it once. Every later append then overwrites written blocks,
  so `fdatasync` flushes data and never journals an extent conversion. The
  `sync` table shows what that conversion costs.
- The WAL stores each record in 3 whole 4 KiB pages, 12,288 bytes, padded
  with zeros. A write that ends inside an uncached page makes the kernel read
  that page from disk before it writes, and that read lands in front of the
  next `fdatasync`. On the GCP host, unaligned 12,024-byte appends after
  dropping the page cache take 242 µs at p50 and 2.8 ms at p99, against
  102 µs and 135 µs for page-aligned 12,288-byte appends. A WAL with one
  producer runs at 1,717 txn/s unaligned and 8,266 txn/s aligned.
- The B+tree has 64 keys per node and compares the first 8 key bytes as an
  integer before it reads a row. Each partition starts over empty after 4 Mi
  rows, which bounds memory and keeps the tree four levels deep. `mem`
  includes generating the random rows.
- One binary runs on both hosts: `make` with GCC 13.3 on Ubuntu 24.04,
  `-O2 -march=x86-64-v3`, statically linked, sha256 `ca024cac…08d516ad0`.
- The raw output of each run is in `results/`.

## Hosts

Both hosts run Ubuntu 24.04 with kernel 7.0.0-1018 and ext4 on local NVMe.
Both runs took place on 2026-11-30, UTC.

| | EC2 i4i.2xlarge | GCP n2-standard-16, us-central1-a |
|---|---|---|
| CPU | Intel Xeon Platinum 8375C at 2.90 GHz | Intel Xeon at 2.80 GHz |
| Cores | 4 cores, 8 hardware threads | 8 cores, 16 hardware threads |
| Memory | 64 GiB | 64 GiB |
| Disk | Amazon EC2 NVMe Instance Storage, 1.7 TiB, mounted `noatime` | One 375 GB local NVMe SSD, mounted `relatime` |

The n2-standard-16 must have at least two local SSDs. The run formats and
uses one of them. The EC2 host is shared, so the run holds the host's
benchmark lock and nothing else measures while it runs.

## Results

### fdatasync

| Append | EC2 p50 | EC2 p99 | GCP p50 | GCP p99 |
|---|---|---|---|---|
| 4 KiB, written blocks | 31 µs | 45 µs | 93 µs | 112 µs |
| 12 KiB, written blocks | 37 µs | 60 µs | 110 µs | 143 µs |
| 4 KiB, blocks `fallocate` left unwritten | 117 µs | 166 µs | 265 µs | 341 µs |

### In-memory index

| Threads | EC2 txn/s | GCP txn/s |
|---|---|---|
| 1 | 27,471 | 18,712 |
| all hardware threads (8 on EC2, 16 on GCP) | 119,931 | 175,499 |

### Group-commit WAL

| Producers | Host | txn/s | fdatasync/s | records per fdatasync | p50 | p99 |
|---|---|---|---|---|---|---|
| 1 | EC2 | 17,551 | 17,551 | 1.0 | 54 µs | 89 µs |
| 16 | EC2 | 61,176 | 7,647 | 8.0 | 261 µs | 318 µs |
| 64 | EC2 | 87,040 | 2,727 | 31.9 | 734 µs | 918 µs |
| 256 | EC2 | 96,635 | 756 | 127.8 | 2.60 ms | 3.10 ms |
| 1 | GCP | 8,012 | 8,012 | 1.0 | 125 µs | 154 µs |
| 16 | GCP | 33,326 | 4,166 | 8.0 | 467 µs | 634 µs |
| 64 | GCP | 33,326 | 1,042 | 32.0 | 2.00 ms | 2.98 ms |
| 256 | GCP | 33,325 | 261 | 127.6 | 7.84 ms | 10.88 ms |

### Loopback server

| Connections | Host | txn/s | fdatasync/s | records per fdatasync | p50 | p99 |
|---|---|---|---|---|---|---|
| 1 | EC2 | 8,019 | 8,019 | 1.0 | 123 µs | 161 µs |
| 16 | EC2 | 53,520 | 15,028 | 3.6 | 285 µs | 502 µs |
| 64 | EC2 | 66,419 | 13,243 | 5.0 | 928 µs | 1.70 ms |
| 256 | EC2 | 68,084 | 13,301 | 5.1 | 3.86 ms | 6.50 ms |
| 1 | GCP | 4,541 | 4,541 | 1.0 | 218 µs | 295 µs |
| 16 | GCP | 33,329 | 4,749 | 7.0 | 456 µs | 814 µs |
| 64 | GCP | 33,324 | 1,189 | 28.0 | 2.00 ms | 2.34 ms |
| 256 | GCP | 33,331 | 261 | 127.7 | 8.04 ms | 8.28 ms |

## What limits each host

On GCP the disk's write bandwidth sets every ceiling from 16 producers up.
33,325 records of 12,288 bytes a second is 409.5 MB/s, and the WAL and the
server stop at that rate whatever the concurrency.

On EC2 the WAL reaches 96,635 txn/s, 1.19 GB/s, at 256 producers. The server
stops near 68,000 txn/s with only 5 records per `fdatasync`, so the disk is
not what limits it. Its 4 I/O threads insert every row into the B+tree, and
`mem` puts that near 15,000 transactions a second per thread when every
hardware thread is busy. The client shares the same 8 hardware threads.

## Against BasisDB

BasisDB's one-node W3 run in PR #44 reaches 2,048 txn/s at 64 connections,
with p99 32.48 ms. That run uses an i4i.4xlarge limited to 4 cores, the
same core count as the i4i.2xlarge here, with local NVMe on which a 4 KiB
append and `fdatasync` takes 32 µs on average. Its rows are smaller, keys
`t/<id>` and values `run1_<id>`, so this baseline writes several times more
bytes per transaction than BasisDB did.

| Layer, 64 connections or producers | EC2 txn/s | GCP txn/s | EC2 p99 | Over BasisDB's 2,048 txn/s on EC2 |
|---|---|---|---|---|
| In-memory index, 1 thread | 27,471 | 18,712 | | 13× |
| In-memory index, all hardware threads | 119,931 | 175,499 | | 59× |
| Group-commit WAL | 87,040 | 33,326 | 918 µs | 42× |
| Loopback server | 66,419 | 33,324 | 1.70 ms | 32× |
| BasisDB, PR #44 | 2,048 | | 32.48 ms | 1× |

BasisDB holds 2,047 to 2,067 txn/s from 8 to 64 connections in PR #44 while
its p50 doubles with each doubling of connections. Throughput that flat
points at a fixed rate in BasisDB's write path, not at a saturated disk or
CPU: the same disk and core count acknowledge 32 times as many transactions
here.

## Running it

Build on a Linux host with a C compiler and static libc, then run against a
directory on the disk under test:

```sh
make
./run.sh ./w3 /data/baseline
```

`run.sh` names the CPU, kernel and disk, then prints one line per cell. It
deletes the files it writes when it exits. `CELL_SECONDS`, `WAL_GIB` and
`IO_THREADS` change the cell length, the WAL size and the server's I/O
threads.

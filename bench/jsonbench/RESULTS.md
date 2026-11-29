# JSONBench: BasisDB against ClickHouse

The five JSONBench queries over Bluesky events, 1M and 10M rows. BasisDB
declares nothing: `bdb-columnar load` shreds the raw NDJSON. ClickHouse runs
twice. The no-hints table is `data JSON` with `ORDER BY tuple()`, the
like-for-like with BasisDB. The hinted table is JSONBench's own DDL, with
typed paths and an `ORDER BY` on them, the ceiling.

- **Hardware:** occ-thdrpr-ts, AMD Ryzen Threadripper 9980X (64 cores, 128
  threads), NVMe, shared with other work. Both systems run under
  `taskset -c 64-95`: 32 logical CPUs, the second threads of cores 0 to 31.
- **ClickHouse:** 26.12.1.920, default configuration, `TZ=UTC`, ports moved
  off the defaults. Its default `max_threads` is 64, the host's physical
  cores, so every client call passes `--max_threads 32` to match the pinned
  set. BasisDB's rayon pool sizes itself from the affinity mask, 32 threads.
- **BasisDB:** commit `3163650`, release build.
- **Script:** `bench/jsonbench/run.sh`. It fetches JSONBench's DDL and
  queries at commit `e63711f` and checks their sha256.

## Method

Each query runs once cold for each system, after `sync`, dropping the OS page
cache and `SYSTEM DROP FILESYSTEM CACHE`. Then three rounds run every query on
BasisDB, ClickHouse no-hints and ClickHouse hinted in turn, so load from other
work on the host falls on all three alike. Hot is the best of the three rounds.
ClickHouse times are `clickhouse client --time`. BasisDB times are the wall
time of one `bdb-columnar query` process, which reads the segment files,
runs the plan and prints the result.

The no-hints table rejects the published text. A JSON path is `Dynamic`, which
ClickHouse refuses as a `GROUP BY` or `ORDER BY` key and as the argument of
`IN`, `fromUnixTimestamp64Micro` and `min`. Its variant sets
`allow_suspicious_types_in_group_by` and `allow_suspicious_types_in_order_by`,
casts `data.time_us` to `Int64`, as PostgreSQL's `::BIGINT` does, and casts
the collection to `String` for Q3's `IN`. BasisDB needs none of this.

## Results agree

`run.sh check` runs each query with every output column as an ascending
tie-break, `NULLS FIRST`, which is how BasisDB orders ties. Q4 returns
microseconds and Q5 whole milliseconds of the microsecond span, as the
BasisDB plans do. All five queries return identical tables on all three
systems, at 1M and at 10M. One mapping applies: the hinted table's typed
`commit.collection` reads a missing value as `''`, its type's default, where
JSON reads `NULL`, so Q1 to Q3 compare its `''` group with the `NULL` group.

The published Q5 uses `date_diff('milliseconds', min, max)`, which counts
millisecond boundaries crossed. It returns 1 ms more than the truncated span
on some rows: 813,007 against 813,006 at 1M, and 7,902,219 against 7,902,218
at 10M.

Three source documents, in files 5, 6 and 7, are each split across two lines
by a raw newline. ClickHouse's retry with `input_format_allow_errors_ratio`
and BasisDB's `--skip-invalid` both leave out the same 6 lines, so 10M is
9,999,994 rows in every table.

## 1M rows (file_0001)

| | BasisDB cold | BasisDB hot | no-hints cold | no-hints hot | hinted cold | hinted hot |
|---|---|---|---|---|---|---|
| Q1 | 0.106 | 0.092 | 0.130 | 0.117 | 0.004 | 0.003 |
| Q2 | 0.150 | 0.130 | 0.135 | 0.124 | 0.018 | 0.016 |
| Q3 | 0.119 | 0.106 | 0.085 | 0.082 | 0.008 | 0.006 |
| Q4 | 0.188 | 0.175 | 0.019 | 0.013 | 0.034 | 0.015 |
| Q5 | 0.206 | 0.186 | 0.019 | 0.013 | 0.016 | 0.015 |
| Load (s) | 4.28 | | 3.92 | | 3.65 | |
| Size (bytes) | 114,637,847 | | 112,286,491 | | 102,099,657 | |

Seconds. Load averages around the rounds: 110.55 before round 1, 101.86
after round 3.

## 10M rows (file_0001 to file_0010)

| | BasisDB cold | BasisDB hot | no-hints cold | no-hints hot | hinted cold | hinted hot |
|---|---|---|---|---|---|---|
| Q1 | 0.298 | 0.198 | 1.099 | 1.051 | 0.005 | 0.004 |
| Q2 | 0.409 | 0.322 | 1.142 | 1.116 | 0.037 | 0.034 |
| Q3 | 0.326 | 0.237 | 0.679 | 0.688 | 0.015 | 0.011 |
| Q4 | 0.932 | 0.794 | 0.061 | 0.043 | 0.033 | 0.025 |
| Q5 | 0.968 | 0.826 | 0.069 | 0.046 | 0.030 | 0.027 |
| Load (s) | 10.06 | | 38.32 | | 37.06 | |
| Size (bytes) | 1,155,674,399 | | 1,123,011,231 | | 1,036,345,896 | |

Seconds. Load averages around the rounds: 12.38 before round 1, 14.84,
16.53 and 18.09 after rounds 1, 2 and 3. ClickHouse loads the ten files one
after another, as JSONBench's `load_data.sh` does. BasisDB loads them in
parallel.

## The 2x bar at 10M

The bar is BasisDB hot within 2x of ClickHouse no-hints hot on every query.

| | BasisDB / no-hints | Bar |
|---|---|---|
| Q1 | 0.19x | met |
| Q2 | 0.29x | met |
| Q3 | 0.34x | met |
| Q4 | 18.5x | missed |
| Q5 | 18.0x | missed |

BasisDB is 3 to 5 times faster than the no-hints table on Q1 to Q3, where
ClickHouse groups by a `Dynamic` key. It is 18 times slower on Q4 and Q5,
which group about 930,000 filtered rows by `did`.

## Where Q5 spends its time

One `perf record -g` of `bdb-columnar query` on Q5 at 10M, 3,264 samples at
1 kHz, covers 3.3 CPU seconds in 0.83 s of wall time, so the 32 threads are
mostly idle. The top cost is reading segments. `read_segment` uses Arrow's
`FileReader`, which loads each segment's whole record batch, about 115 MB,
into a zeroed buffer before decoding the four columns Q5 needs. The kernel
takes 30% of the samples, much of it faulting in and unmapping those
buffers. `MutableBuffer::try_from_len_zeroed` takes 11.7% and `read` 6.8%.
zstd decompression of the needed columns takes 15.9%, string hashing for
the group keys 13.5%, and freeing memory 10.7%. The main thread alone holds 14% of the samples,
in the final merge, `finish`'s full sort of every group before the limit,
and dropping the groups and segments.

The next step is projection pushdown: read only the byte ranges of the
needed columns from each segment file.

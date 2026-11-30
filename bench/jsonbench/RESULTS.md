# JSONBench: BasisDB against ClickHouse

The five JSONBench queries over Bluesky events, 1M and 10M rows. BasisDB
declares nothing: `bdb-columnar load` shreds the raw NDJSON. ClickHouse runs
twice. The no-hints table is `data JSON` with `ORDER BY tuple()`, the
like-for-like with BasisDB. The hinted table is JSONBench's own DDL, with
typed paths and an `ORDER BY` on them, the ceiling.

- **Hardware:** a 64-core lab workstation (AMD Ryzen Threadripper 9980X),
  128 threads, NVMe, shared with other work. Both systems run under
  `taskset -c 64-95`: 32 logical CPUs, the second threads of cores 0 to 31.
- **ClickHouse:** 26.12.1.920, default configuration, `TZ=UTC`, ports moved
  off the defaults. Its default `max_threads` is 64, the host's physical
  cores, so every client call passes `--max_threads 32` to match the pinned
  set. BasisDB's rayon pool sizes itself from the affinity mask, 32 threads.
- **BasisDB:** release builds. The 10M table is the `perf(columnar)` commit
  that keeps group keys as bytes in one arena, step 3 of the ladder below.
  The 1M table is step 1, which reads only the projected columns.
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
| Q1 | 0.034 | 0.016 | 0.123 | 0.127 | 0.005 | 0.003 |
| Q2 | 0.068 | 0.058 | 0.123 | 0.126 | 0.018 | 0.015 |
| Q3 | 0.046 | 0.030 | 0.090 | 0.075 | 0.009 | 0.006 |
| Q4 | 0.116 | 0.095 | 0.025 | 0.013 | 0.020 | 0.015 |
| Q5 | 0.134 | 0.112 | 0.021 | 0.013 | 0.021 | 0.015 |
| Load (s) | 4.28 | | 3.92 | | 3.65 | |
| Size (bytes) | 114,637,847 | | 112,286,491 | | 102,099,657 | |

Seconds. Load averages: 9.12 before round 1, 9.12, 10.07 and 10.07 after
rounds 1, 2 and 3.

## 10M rows (file_0001 to file_0010)

| | BasisDB cold | BasisDB hot | no-hints cold | no-hints hot | hinted cold | hinted hot |
|---|---|---|---|---|---|---|
| Q1 | 0.060 | 0.037 | 1.049 | 1.129 | 0.009 | 0.004 |
| Q2 | 0.336 | 0.150 | 1.181 | 1.135 | 0.064 | 0.056 |
| Q3 | 0.111 | 0.068 | 0.743 | 0.713 | 0.023 | 0.015 |
| Q4 | 0.241 | 0.197 | 0.091 | 0.073 | 0.037 | 0.039 |
| Q5 | 0.266 | 0.218 | 0.091 | 0.074 | 0.040 | 0.030 |
| Load (s) | 10.06 | | 38.32 | | 37.06 | |
| Size (bytes) | 1,155,674,399 | | 1,123,011,231 | | 1,036,345,896 | |

Seconds. Load averages: 31.50 before round 1, 48.04, 55.56 and 58.16 after
rounds 1, 2 and 3, higher than in earlier runs, so every system is slower
than in the ladder's earlier rows. ClickHouse loads the ten files one after
another, as JSONBench's `load_data.sh` does. BasisDB loads them in parallel,
so the load row is not a like-for-like comparison yet.

## The 2x bar at 10M

The bar is BasisDB hot within 2x of ClickHouse no-hints hot on every query.
The first column is the commit before the ladder, `f84a374`, run the same
way.

| | Before, BasisDB / no-hints | Now, BasisDB / no-hints | Bar |
|---|---|---|---|
| Q1 | 0.198 / 1.051 = 0.19x | 0.037 / 1.129 = 0.03x | met |
| Q2 | 0.322 / 1.116 = 0.29x | 0.150 / 1.135 = 0.13x | met |
| Q3 | 0.237 / 0.688 = 0.34x | 0.068 / 0.713 = 0.10x | met |
| Q4 | 0.794 / 0.043 = 18.5x | 0.197 / 0.073 = 2.7x | missed |
| Q5 | 0.826 / 0.046 = 18.0x | 0.218 / 0.074 = 2.9x | missed |

When neither side declares a schema, BasisDB is 8 to 30 times faster than
ClickHouse on Q1 to Q3, where ClickHouse groups by a `Dynamic` key, and 2.7
and 2.9 times slower on Q4 and Q5, which group 895,614 filtered rows into
327,190 groups by `did`. Against JSONBench's typed DDL, ClickHouse is faster
on every query: 9x on Q1, 2.7x on Q2, 4.5x on Q3, 5.1x on Q4 and 7.3x on Q5.

## Performance ladder

Each `perf(columnar)` commit removes the top cost of the last profile. Hot
seconds at 10M, pinned and interleaved as above. Each step's run times
ClickHouse no-hints alongside, and the host's load changes between runs, so
the ratio to no-hints in the same run is the comparable number.

| Step | Q1 | Q2 | Q3 | Q4 | Q5 | no-hints Q4, Q5 | Q4, Q5 ratio |
|---|---|---|---|---|---|---|---|
| Before the ladder (`f84a374`) | 0.198 | 0.322 | 0.237 | 0.794 | 0.826 | 0.043, 0.046 | 18.5x, 18.0x |
| 1. Read only the projected columns | 0.030 | 0.171 | 0.056 | 0.650 | 0.725 | 0.044, 0.048 | 14.8x, 15.1x |
| 2. Partitioned merge and top-K | 0.027 | 0.150 | 0.058 | 0.238 | 0.278 | 0.042, 0.050 | 5.7x, 5.6x |
| 3. Byte keys in one arena per table | 0.037 | 0.150 | 0.068 | 0.197 | 0.218 | 0.073, 0.074 | 2.7x, 2.9x |

After step 2, Q5's profile had no serial tail, and the busiest threads held
390 samples each. The kernel held 61% of the samples, 32% in `osq_lock` and
`native_queued_spin_lock_slowpath`, reached from `malloc` and `realloc`
through `mprotect`: glibc grows each thread's arena under the process's mmap
lock, so the per-group key, string and state allocations contended on one
lock. Step 3 encodes keys as bytes in one arena per table, with states in one
flat vector, so a group costs no allocation. The kernel's share fell to 32%.
The top cost is now zstd decompression of the needed columns, 25% of the
samples, then the kernel's page faults on freshly decompressed buffers, 15%.

### Load

Step 4 of the ladder, batch kernels for filters on dictionary keys, is not
taken. After step 3, Q3's profile with DWARF call graphs puts all filter
evaluation, the dictionary-key comparisons included, at 1.7% of the samples,
so a faster kernel cannot move the queries.

Step 5 is the load. Seconds, pinned and interleaved, best of three rounds.
One file is the like-for-like: each system loads one gzipped file of
1,000,000 lines into one part or segment.

| | One file (1M) | Ten files (10M) |
|---|---|---|
| BasisDB before step 5 | 4.43 | 9.91 |
| BasisDB after step 5 | 3.16 | 6.76 |
| ClickHouse no-hints | 3.55 | 43.0, one file at a time |
| ClickHouse hinted | 3.36 | 43.4, one file at a time |

Parsing moved from `serde_json` to `sonic-rs`, which took the 10M load from
9.91 s to 6.76 s and one file from 4.43 s to 3.16 s. Splitting lines with
`memchr` over one decompressed buffer, and deriving each column's path from
its key prefix instead of keeping a path vector per row, each measured within
noise on their own. Inserting all ten files into ClickHouse at once, the
like-for-like at 10M, failed for lack of disk on the shared host
(`NOT_ENOUGH_SPACE` reserving 1.71 GiB), so `run.sh load-parallel` is in the
script but has no number yet.

## Where Q5 spends its time

Before projection pushdown, one `perf record -g` of `bdb-columnar query` on
Q5 at 10M took 3,264 samples at 1 kHz, 3.3 CPU seconds in 0.83 s of wall
time. The top cost was reading segments. Arrow's `FileReader` loads each
segment's whole record batch, about 115 MB, into a zeroed buffer before it
decodes the four columns Q5 needs. The kernel took 30% of the samples, much
of it faulting in and unmapping those buffers,
`MutableBuffer::try_from_len_zeroed` 11.7% and `read` 6.8%. `read_segment` now reads only the
projected columns' byte ranges, which cut Q1 at 10M from 0.198 s to 0.030 s.

Q4 and Q5 barely moved, and the same profile after the change says why. It
took 2,716 samples, and the kernel's share fell to 19%. The main thread
holds 470 of them, about half the wall time, in serial work after the
parallel scan: freeing the groups (`_int_free_chunk` 9.1%, dropping
`output::Group` 3.6%), the last merge of the segments' group maps, and
`finish`'s full sort of all 327,190 groups before the `LIMIT 3`
(`Scalar::total_cmp` and `quicksort` 4.4%). Every group owns a key vector, a
`String` and an aggregate vector, built once per segment and merged on one
thread. The next step is aggregation partitioned by key hash, so threads
merge disjoint partitions in parallel, with keys that allocate nothing per
group and a top-k selection in place of the full sort.

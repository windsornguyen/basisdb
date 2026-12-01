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
  that compares one dictionary key without a loop per row, step 12 of the
  ladder below. The 1M table is step 1, which reads only the projected
  columns.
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
| Q1 | 0.057 | 0.032 | 1.216 | 1.112 | 0.007 | 0.004 |
| Q2 | 0.158 | 0.118 | 1.227 | 1.137 | 0.042 | 0.033 |
| Q3 | 0.061 | 0.030 | 0.686 | 0.685 | 0.016 | 0.011 |
| Q4 | 0.078 | 0.040 | 0.073 | 0.047 | 0.035 | 0.027 |
| Q5 | 0.101 | 0.077 | 0.106 | 0.048 | 0.039 | 0.027 |
| Load (s) | 6.76 | | 56.34 | | 48.40 | |
| Size (bytes) | 1,066,274,639 | | 1,122,239,543 | | 1,036,345,896 | |

Seconds. Load averages: 36.34 before round 1, 36.72, 36.98 and 34.58 after
rounds 1, 2 and 3. ClickHouse loads the ten files one after another, as
JSONBench's `load_data.sh` does. BasisDB loads them in parallel, so the load
row is not a like-for-like comparison yet.

## The 2x bar at 10M

The bar is BasisDB hot within 2x of ClickHouse no-hints hot on every query.
The first column is the commit before the ladder, `f84a374`, run the same
way.

| | Before, BasisDB / no-hints | Now, BasisDB / no-hints | Bar |
|---|---|---|---|
| Q1 | 0.198 / 1.051 = 0.19x | 0.032 / 1.112 = 0.03x | met |
| Q2 | 0.322 / 1.116 = 0.29x | 0.118 / 1.137 = 0.10x | met |
| Q3 | 0.237 / 0.688 = 0.34x | 0.030 / 0.685 = 0.04x | met |
| Q4 | 0.794 / 0.043 = 18.5x | 0.040 / 0.047 = 0.85x | met |
| Q5 | 0.826 / 0.046 = 18.0x | 0.077 / 0.048 = 1.6x | met |

When neither side declares a schema, BasisDB is 10 to 35 times faster than
ClickHouse on Q1 to Q3, where ClickHouse groups by a `Dynamic` key, faster on
Q4, and 1.6 times slower on Q5, which groups 895,614 filtered rows into
327,190 groups by `did`. Against JSONBench's typed DDL, ClickHouse is faster
on every query: 8x on Q1, 3.6x on Q2, 2.7x on Q3, 1.5x on Q4 and 2.9x on Q5.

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
| 6. Top K within each merge partition | 0.026 | 0.125 | 0.052 | 0.114 | 0.115 | 0.043, 0.046 | 2.7x, 2.5x |
| 7. Segments as record batches of one morsel | 0.026 | 0.124 | 0.053 | 0.093 | 0.127 | 0.045, 0.045 | 2.1x, 2.8x |
| 8. Decode each batch where it is aggregated | 0.030 | 0.121 | 0.036 | 0.086 | 0.097 | 0.047, 0.048 | 1.8x, 2.0x |
| 9. Dictionary when smaller | 0.032 | 0.124 | 0.055 | 0.076 | 0.084 | 0.052, 0.053 | 1.5x, 1.6x |
| 10. Partition states without a vector per group | 0.029 | 0.107 | 0.059 | 0.063 | 0.069 | 0.047, 0.046 | 1.3x, 1.5x |
| 11. Skip batches past a min or max top K | 0.030 | 0.115 | 0.052 | 0.041 | 0.077 | 0.056, 0.054 | 0.73x, 1.4x |
| 12. One dictionary key without a loop per row | 0.026 | 0.113 | 0.028 | 0.038 | 0.084 | 0.044, 0.046 | 0.86x, 1.8x |

After step 2, Q5's profile had no serial tail, and the busiest threads held
390 samples each. The kernel held 61% of the samples, 32% in `osq_lock` and
`native_queued_spin_lock_slowpath`, reached from `malloc` and `realloc`
through `mprotect`: glibc grows each thread's arena under the process's mmap
lock, so the per-group key, string and state allocations contended on one
lock. Step 3 encodes keys as bytes in one arena per table, with states in one
flat vector, so a group costs no allocation. The kernel's share fell to 32%.
The top cost is now zstd decompression of the needed columns, 25% of the
samples, then the kernel's page faults on freshly decompressed buffers, 15%.

Steps 6 to 12 each remove the top cost of the profile before them.

- **6.** After step 3, 20.7% of the Q5 samples sat in
  `native_queued_spin_lock_slowpath` under `free`: all 327,190 groups became
  output rows, and the rows past the limit were freed on threads that had not
  allocated them. Each merge partition now keeps only its first K rows.
- **7.** Each segment was one record batch, so ten threads decoded the ten
  segments while the rest waited, then one thread spent 40 ms unmapping the
  decoded columns. Segments are now record batches of 65,536 rows that share
  the segment's dictionaries.
- **8.** All 160 batches were decoded before the scan, about 560 MB of fresh
  pages at once, and the page allocator's lock took 16% to 23%. Each batch is
  now decoded on the thread that aggregates it and freed before the next.
- **9.** `did` has about 300,000 distinct values per 1M-row segment, above the
  old 1/8 cardinality rule, so its text was decompressed whole. A string
  column is now a dictionary whenever its distinct values take fewer bytes
  than its values, which also shrinks the 10M table by 11%.
- **10.** Sorting a batch's group states into partitions built a vector per
  group, 8% of the Q5 samples.
- **11.** Q4 keeps the three groups with the smallest `min`. Any three groups'
  minimums so far bound it, so a batch whose selected rows all lie above the
  bound can change no result group and is skipped before its `did` column is
  decoded. A first pass orders the batches by their least selected value and
  proves no selected input is null.
- **12.** Comparing one dictionary key per row through `contains` kept the
  filter from vectorizing, 10.6% of the Q4 samples, now 2.3%.

Measured and not kept: freeing segments in parallel, LZ4 frames in place of
zstd (the table grows to 2.14 GB and every query slows), starting a file's
batches while other files decode their dictionaries, and ending each batch's
body buffer at its last projected column, all within noise or slower.

### Load

Step 4 of the ladder, batch kernels for filters on dictionary keys, was not
taken after step 3, when Q3's profile put all filter evaluation at 1.7% of
the samples. Once step 11 removed most of Q4's grouping, the one-key
comparison was 10.6% of Q4, and step 12 takes it.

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

After step 12, Q5 at 10M keeps 32 threads busy except for about 10 ms at the
start, when each of the ten files decodes its 10 MB `did` dictionary on one
thread. zstd decompression is 19% of the samples, then `table::resolve`,
which turns each batch's dictionary keys into strings for the merge, 8%,
`GroupTable::entry` 8% and `memcmp` 6% on the 41-byte merge keys. All 16
batches of a file share one `did` dictionary, so the next step is to
aggregate a file's batches by dictionary key into one dense state array, so
each key resolves once per file and the batch-level hash table goes away.


## Native macOS encoding check (2026-12-01)

This is a laptop comparison, separate from the Linux lab results above.
Measurements use Apple Silicon on macOS.
Both BasisDB release binaries and ClickHouse 26.12.1.1318 use six workers.
No CPU affinity or forced filesystem cache eviction is used. Each query
warms once, then runs in three interleaved rounds across the before build,
after build, ClickHouse no-hints and ClickHouse hinted. The table reports
the best warm wall time, including process startup, for every system.
The JSON also records ClickHouse engine time for comparison with `run.sh`.

The before build is `f36dd1d`. The after build adds per-segment selection
among raw, bit-packed and delta integer buffers, stores only valid integer
values, and retains zstd IPC for strings. Existing columnar tables must be
reloaded because their segment format changes. The ten Bluesky files yield
9,999,994 rows, with the same six malformed lines omitted by all four
configurations. All five queries match, including the pinned script's
casts, tie breaks and timestamp-span semantics.

| Query | Before (ms) | After (ms) | ClickHouse no-hints (ms) | ClickHouse hinted (ms) |
|---|---:|---:|---:|---:|
| Q1 | 37.5 | 37.5 | 1343.4 | 30.7 |
| Q2 | 150.5 | 147.4 | 1195.1 | 89.2 |
| Q3 | 51.6 | 46.4 | 744.1 | 43.5 |
| Q4 | 38.1 | 34.6 | 173.8 | 41.1 |
| Q5 | 77.0 | 69.3 | 175.9 | 42.4 |

Q5 is 10.0% faster. Segment plus catalog size grows from 1,066,274,639 to
1,134,846,286 bytes, or 6.43%. Loading slows
from 9.33 to 15.98 seconds. These are single load measurements, not averages.

A separate native `sample` capture runs repeated Q5 in one process with six
workers, for five seconds at 1 ms intervals. `ZSTD_decompressSequences` is
the top CPU leaf before (6,607 samples), and falls to 616 after, below memory
comparison, nullable-value expansion, integer decoding and group lookup.
String decompression remains. Counts are observations from separate captures,
not normalized CPU percentages or a Linux profile.

[Raw measurements and binary hashes](results/columnar-macos.json) include all
rounds, row counts and profile excerpts. The native runner is
[`macos.py`](macos.py). It takes explicit before/after binaries, a native
ClickHouse binary, the cached dataset and SQL paths, and a new work directory:

```text
python3 bench/jsonbench/macos.py --before /path/to/bdb-before \
  --after /path/to/bdb-after --clickhouse /path/to/clickhouse \
  --data /path/to/bluesky --cache /path/to/pinned-jsonbench-sql \
  --work /path/to/new-run --files 10 --threads 6 --rounds 3
```

The runner starts an isolated ClickHouse server on free loopback ports and
stops it on exit. It retains table files and reports in the work directory.
The ClickHouse binary and Bluesky data are installed separately and reusable.

The [isolated codec reproduction](DECODE.md) separates the SIMD kernel gains
from the current segment decoder and documents a subsequent raw-path fix.

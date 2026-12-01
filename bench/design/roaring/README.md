# Sets of rows

**Before.** A grouped `COUNT(DISTINCT)` keeps a hash set of ids per group.
Deleted rows, filter results and equality filters have no set structure.

**Approach.** Roaring bitmaps against a hash set, a dense bitmap and sorted
row lists, on 10,485,760 rows in segments of 65,536, which is one roaring
container per segment. Times are nanoseconds per row.

| Exact `COUNT(DISTINCT id)`, ids over 2^20 | Hash set | Roaring | Dense bitmap |
|---|---|---|---|
| 40 groups, one thread | 14.0 | 19.5 | 1.3 |
| 40 groups, 16 threads | 9.7 | 4.1 | 4.3 |
| 40 groups, memory | 18.6 MB | 2.3 MB | 5.2 MB |
| 100,000 groups, one thread | 48.7 | 187.2 | |

| Sum of live rows, deleted fraction | 0.01% | 1% | 10% | 50% |
|---|---|---|---|---|
| No deletion vector | 0.14 | 0.16 | 0.16 | 0.16 |
| Dense mask, 8 KiB per segment | 0.39 | 0.39 | 0.38 | 0.39 |
| Roaring, sum minus deleted | 0.16 | 0.19 | 0.52 | 1.32 |
| Roaring size per segment | 0.03 KiB | 1.3 KiB | 8 KiB | 8 KiB |

| `count, sum WHERE code = v`, selectivity | 0.001% | 0.1% | 1% | 10% |
|---|---|---|---|---|
| Scan of one-byte codes | 0.31 | 0.33 | 0.30 | 0.31 |
| Roaring posting list | 0.000 | 0.004 | 0.035 | 0.51 |

AND of two selections: a dense bitmap and roaring both take 0.002 to 0.003
ns per row at every selectivity. Sorted row lists take 0.04 at 1% and 1.3
at 50%.

**Adopted.**
- Deletion vectors are roaring, read as sum minus deleted: within 15% of no
  deletes up to 1% deleted, at a few bytes per segment.
- Selection vectors are bitmaps, never sorted row lists.
- `COUNT(DISTINCT)` over dictionary ids uses a dense bitmap per group when
  groups are few, roaring when partial results merge across threads, and a
  hash set when groups are many.
- A posting list beats a scan below about 5% selectivity, so the optimizer
  chooses it from column statistics.

AMD Threadripper 9980X (Zen 5), shared, 16 pinned cores.
`RUSTFLAGS='-C target-cpu=native' cargo run --release`.

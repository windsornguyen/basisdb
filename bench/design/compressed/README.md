# Operating on bit-packed columns

**Before.** Decode each bit-packed block to `u32`, then compare or count.

**Approach.** Compare the packed codes in place: XOR with the key repeated at
the block's width, then count zero fields with a carry-free mask test and
popcount, eight to sixteen values per AVX-512 step. Also measured: per-block
min/max and per-block histograms, stored at encode time. One segment of
1,048,576 rows in arrival order, one core.

| Operation | Decode, then operate | On packed codes | Per-block histogram | Self-sorted runs |
|---|---|---|---|---|
| `count WHERE collection = k`, 6-bit codes | 60.7 µs | 25.7 µs | 2.6 µs | 0.004 µs |
| `count WHERE did = k`, 19-bit codes | 84.7 µs | 59.2 µs | | |
| `count GROUP BY collection` | 288 µs | 494 µs | 28.3 µs | 0.033 µs |

Packed comparison needs AVX-512: portable 64-bit code ran 0.70x as fast
as decoding for 6-bit codes and 0.36x for 19-bit codes. Per-block min/max skipped blocks only for the rarest key. Histograms
add 41% to the column.

**Adopted.** Filters on packed codes with AVX-512 kernels for unsorted
columns. Sorted columns use runs, which need neither min/max nor histograms.

Idle 8-core Zen 5 VM (AMD EPYC 9B45), one pinned core. x86-64 only.
`RUSTFLAGS='-C target-cpu=native' cargo run --release`.

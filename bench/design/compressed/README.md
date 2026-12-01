# Operating on bit-packed columns

**Before.** Decode each bit-packed block to `u32`, then compare or count.

**Approach.** Compare the packed codes in place: XOR with the key repeated at
the block's width, then count zero fields with a carry-free mask test and
popcount, eight to sixteen values per AVX-512 step. Also measured: per-block
min/max and per-block histograms, stored at encode time. One segment of
1,048,576 rows in arrival order, one core.

| Operation | Decode, then operate | On packed codes | Per-block histogram | Self-sorted runs |
|---|---|---|---|---|
| `count WHERE collection = k`, 6-bit codes | 50.5 µs | 23.7 µs | 2.3 µs | 0.004 µs |
| `count WHERE did = k`, 19-bit codes | 75.0 µs | 54.4 µs | | |
| `count GROUP BY collection` | 245 µs | 428 µs | 22.5 µs | 0.023 µs |

Packed comparison needs AVX-512: portable 64-bit code ran 0.6x as fast as
decoding. Per-block min/max skipped blocks only for the rarest key. Histograms
add 41% to the column.

**Adopted.** Filters on packed codes with AVX-512 kernels for unsorted
columns. Sorted columns use runs, which need neither min/max nor histograms.

AMD Threadripper 9980X (Zen 5), shared. x86-64 only.
`RUSTFLAGS='-C target-cpu=native' cargo run --release`.

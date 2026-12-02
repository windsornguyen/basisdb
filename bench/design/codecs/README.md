# Decoding integer columns

**Before.** zstd on every column.

**Approach.** Bit-packing at each block's minimal width, timestamps
delta-coded first. One segment of 1,048,576 values, one core.

| Column | zstd decode | Bit-packed decode | Size |
|---|---|---|---|
| 40-key dictionary | 1.31 GB/s | 86.0 GB/s | 16% smaller |
| 300,000-key dictionary | 1.69 GB/s | 68.4 GB/s | 15% larger |
| Timestamps | 1.23 GB/s | 30.5 GB/s | 38% smaller |

**Adopted.** Bit-packed integers, zstd for strings.

Idle 8-core Zen 5 VM (AMD EPYC 9B45), one pinned core.
`RUSTFLAGS='-C target-cpu=native' cargo run --release`.

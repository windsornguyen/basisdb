# Decoding integer columns

**Before.** zstd on every column.

**Approach.** Bit-packing at each block's minimal width, timestamps
delta-coded first. One segment of 1,048,576 values, one core.

| Column | zstd decode | Bit-packed decode | Size |
|---|---|---|---|
| 40-key dictionary | 1.29 GB/s | 105 GB/s | 16% smaller |
| 300,000-key dictionary | 1.86 GB/s | 77 GB/s | 15% larger |
| Timestamps | 1.44 GB/s | 34 GB/s | 38% smaller |

**Adopted.** Bit-packed integers, zstd for strings.

AMD Threadripper 9980X (Zen 5), shared.
`RUSTFLAGS='-C target-cpu=native' cargo run --release`.

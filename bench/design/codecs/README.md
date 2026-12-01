# Bit-packing against zstd

One segment of 1,048,576 values per column, one core, cache-resident, every
round trip verified.

| Column | zstd-1 decode | Bit-packed decode | Size against zstd |
|---|---|---|---|
| 40-key dictionary | 1.29 GB/s | 105 GB/s | 16% smaller |
| 300,000-key dictionary | 1.86 GB/s | 77 GB/s | 15% larger |
| Timestamps, delta then bit-packed | 1.44 GB/s | 34 GB/s | 38% smaller |

AMD Threadripper 9980X (Zen 5), shared lab workstation. Repro:
`RUSTFLAGS='-C target-cpu=native' cargo run --release`.

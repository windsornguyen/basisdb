# Isolated integer decode benchmarks

Measured on Apple Silicon and macOS using `bitpacking` 0.9.3
(`BitPacker4x`, NEON) and zstd 1.6.0 at level 1. These synthetic workloads
measure decoder behavior separately from query latency. Absolute throughput
depends on hardware, input distribution and other active workloads.

## Method

Each column has 1,048,576 values. Dictionary IDs are uniform modulo a seeded
xorshift generator, with 40 or 300,000 possible IDs. The primary dictionary
arrays use u32, matching Arrow dictionary keys. Two sensitivity cases use
the same IDs as u64 and include wide-output reconstruction. Timestamps start
at 1,732,206,349,000,000 microseconds and grow by 0..999 microseconds per row.
The control is full-width random u64. The seed is `0x9e3779b97f4a7c15`.

One active benchmark thread decodes warm buffers. Cache residency and CPU
affinity are not enforced. Seven rounds interleave four methods and rotate
their order. Each method calibrates a power-of-two iteration count for at
least 100 ms. Results are median decimal GB/s of decoded logical bytes.
Generation, compression and full equality checks are outside timing.
Every encoding round-trips, including the zstd frame for the raw control.

The kernel and zstd baseline reuse output buffers and contexts. Dictionary
kernels unpack directly to u32. Timestamp kernels store a u64 base per block,
unpack sorted u32 offsets with SIMD prefix sums and reconstruct u64 values.
Kernel metadata is prepared outside timing. Encoded size includes one width
byte per 128 values, plus an 8-byte base for timestamps. The incompressible
control uses raw storage and copying on both sides.

The segment decoder includes allocation, checked reconstruction and u64
output even for dictionary keys. It excludes I/O, Arrow array construction
and nullable-value expansion. A fourth, allocating zstd/raw-copy baseline
separates allocation cost from decoding cost.

## Results

| Column | zstd-1 GB/s | Kernel GB/s | Speedup | Kernel size vs zstd |
|---|---:|---:|---:|---:|
| 40-key u32 dictionary | 0.99 | 45.38 | 45.9x | -26.6% |
| 300,000-key u32 dictionary | 1.35 | 37.13 | 27.5x | -18.2% |
| Delta timestamps, u64 | 1.38 | 21.35 | 15.4x | -35.1% |
| Random u64, raw | 46.67 | 46.69 | 1.0x | +0.0% |

The current decoder reaches 4.24 / 4.05 / 9.04 GB/s for the compressible
columns, against allocating zstd baselines of 0.99 / 1.34 / 1.39 GB/s.
It reconstructs each value into a u64 vector, uses scalar zigzag prefix sums
for deltas and checks per-value bounds. The direct kernels use native u32
output or SIMD sorted-delta unpacking under narrower input assumptions.
The u64 sensitivity cases and every timed round are retained in the JSON.

## Raw-path control

The initial raw decoder reaches 3.15 GB/s versus a contemporaneous 46.35 GB/s
allocating-copy baseline. The runtime-width per-value copy is a bottleneck.

Fixed 4-byte and 8-byte chunk decoding removes that bottleneck. A follow-up
capture reaches 50.50 GB/s versus a 51.63 GB/s allocating-copy baseline.
Compare each decoder with its contemporaneous baseline, since host load
varies between captures. Round-trip and query differential tests pass.

## Reproduce

```text
cargo test --release -p basisdb-columnar --locked isolated_decode -- --ignored --nocapture
cargo test --release -p basisdb-columnar --locked isolated_raw_decode -- --ignored --nocapture
```

[`decode_bench.rs`](../../basisdb-columnar/src/decode_bench.rs) emits
`DECODE_JSON` and `RAW_DECODE_JSON` records with calibrated iteration counts,
all round durations, median/best throughputs and encoded sizes.
[Captured measurements](results/codec-decode-macos.json) preserve the data.
The [10M-row query measurements](RESULTS.md) are a separate experiment and
predate the raw-path correction.

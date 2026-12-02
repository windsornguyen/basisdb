# Hardware floors

**Question.** How close does each adopted approach come to what the machine
can do at all?

**Approach.** The simplest Rust loop for each primitive the experiments use:
read, copy, compare, sort, hash, and thread dispatch.

| Floor | Value |
|---|---|
| Read, 4 MiB from cache, 1 thread | 109.8 GB/s |
| Read, 1 GiB from DRAM, 1 thread | 49.0 GB/s |
| Read, 4 MiB from cache, 16 threads | 418.0 GB/s |
| Read, 1 GiB from DRAM, 16 threads | 54.2 GB/s |
| Copy, 1 GiB, 1 thread | 26.1 GB/s |
| Count `u32 == key`, 1,048,576 values | 38.4 µs |
| Comparison sort, 1,048,576 `u64` | 11.06 ms |
| Counting sort, 1,048,576 keys in 0..492 | 1.15 ms |
| Scatter pass alone | 0.87 ms |
| Hash map hit, 1,024 / 1,048,576 entries, SipHash | 5.34 / 23.47 ns |
| Hash map hit, 1,024 / 1,048,576 entries, foldhash | 1.45 / 7.43 ns |
| Empty parallel loop over 8 items | 3.98 µs |
| `rayon::join` from inside the pool | 0.22 µs |

**Adopted approaches against their floors.**

| Operation | Adopted | Floor | Ratio |
|---|---|---|---|
| Unpack 6-bit codes | 110 GB/s | 109.8 GB/s cache read | 1.0x |
| Bit-packed decode, 40-key dictionary | 86.0 GB/s | 109.8 GB/s | 0.78x |
| Filter on packed 6-bit codes | 25.7 µs | 38.4 µs count over `u32` | 0.67x the time |
| Fused counting-sort seal, sort phase | 0.91 ms | 0.87 ms scatter | 1.05x |
| Self-sorted grouped count, one segment | 0.004 µs | 0.003 µs to read its runs | 1.3x |
| Ordered seek | 1 read | 1 read | 1x |

Parallel dispatch costs 4 µs, so the self-sorted grouped count is fastest on
one thread: 0.7 µs against 2.4 µs on eight.

Idle 8-core Zen 5 VM (AMD EPYC 9B45). `floors st` pinned to one core,
`floors mt` to all 16 threads.
`RUSTFLAGS='-C target-cpu=native' cargo run --release -- st`.

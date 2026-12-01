# Sealing a self-sorted segment

**Before.** A comparison sort, 17.1 ms on top of a 7.2 ms seal of 1,048,576
rows.

**Approach.** The sort columns have 492 combinations: pack them into one key,
count, take a prefix sum, scatter, and read the runs from the counts.

| Seal | Extra over arrival order |
|---|---|
| Comparison sort | 17.1 ms |
| Counting sort | 7.5 ms |
| Counting sort, runs from the counts | 4.4 ms |

**Adopted.** The fused counting sort.

AMD Threadripper 9980X (Zen 5), shared.
`RUSTFLAGS='-C target-cpu=native' cargo run --release`.

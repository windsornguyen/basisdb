# Sealing a self-sorted segment

**Before.** A comparison sort, 17.9 ms on top of a 7.5 ms seal of 1,048,576
rows.

**Approach.** The sort columns have 492 combinations: pack them into one key,
count, take a prefix sum, scatter, and read the runs from the counts.

| Seal | Extra over arrival order |
|---|---|
| Comparison sort | 17.9 ms |
| Counting sort | 7.9 ms |
| Counting sort, runs from the counts | 4.7 ms |

The sort phase of the fused seal takes 0.91 ms, within 5% of a bare scatter.
The rest is reordering the other columns.

**Adopted.** The fused counting sort.

Idle 8-core Zen 5 VM (AMD EPYC 9B45), one pinned core.
`RUSTFLAGS='-C target-cpu=native' cargo run --release`.

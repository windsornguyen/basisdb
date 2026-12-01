# Counting by low-cardinality groups

**Before.** Segments sealed in arrival order; a grouped count hashes every row.

**Approach.** Each segment sorts by its lowest-cardinality columns and
run-length encodes them. 10,000,000 Bluesky-shaped rows.

| | Arrival order | Self-sorted |
|---|---|---|
| Runs in `collection` | 8,987,682 | 1,210 |
| Grouped count, one thread | 6.9 ms | 0.7 µs |
| Filtered grouped count, one thread | 8.0 ms | 1.4 µs |

A bitmap of each segment's paths skipped no segment.

**Adopted.** Self-sorted segments; grouped counts read runs.

AMD Threadripper 9980X (Zen 5), shared.
`RUSTFLAGS='-C target-cpu=native' cargo run --release`.

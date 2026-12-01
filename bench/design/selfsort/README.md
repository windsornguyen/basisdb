# Counting by low-cardinality groups

**Before.** Segments are sealed in arrival order, and a grouped count touches
every row.

**Approach.** Each segment sorts by its lowest-cardinality columns and
run-length encodes them. 10,000,000 Bluesky-shaped rows.

| | Arrival order | Self-sorted |
|---|---|---|
| Runs in `collection` | 8,987,682 | 1,210 |
| Grouped count, hash table | 50.6 ms | |
| Grouped count, array indexed by code | 4.66 ms | 0.7 µs |
| Filtered grouped count | 7.85 ms | 1.5 µs |

A bitmap of each segment's paths skipped no segment.

**Adopted.** Self-sorted segments. Grouped counts read runs.

Idle 8-core Zen 5 VM (AMD EPYC 9B45), one pinned core.
`RUSTFLAGS='-C target-cpu=native' cargo run --release`.

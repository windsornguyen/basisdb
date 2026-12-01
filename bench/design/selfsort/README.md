# Self-sorting segments

10,000,000 Bluesky-shaped rows in segments of 1,048,576. Each segment sorts by
its own lowest-cardinality columns and run-length encodes them. Every segment
chose `kind, operation, collection`.

| | Arrival order | Self-sorted |
|---|---|---|
| Runs in `collection` | 8,987,682 | 1,210 |
| `GROUP BY collection`, one thread | 6.9 ms | 0.7 µs |
| Filtered grouped count, one thread | 8.0 ms | 1.4 µs |
| Seal per segment | 6.6 ms | 21.6 ms |

Grouped counts read runs instead of rows. A bitmap of each segment's paths
skipped no segment: rows without `operation` were 5% of the stream, less than
one segment.

AMD Threadripper 9980X (Zen 5), shared lab workstation. Repro:
`RUSTFLAGS='-C target-cpu=native' cargo run --release`.

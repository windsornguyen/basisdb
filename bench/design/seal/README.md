# Self-sorted seal

Self-sorting a segment by `kind, operation, collection` cost 14.9 ms more per
1,048,576 rows than sealing in arrival order, most of it a comparison sort.
The three columns have 3 × 4 × 41 = 492 combinations, so one packed key and a
counting sort replace it.

| Seal, per segment | Total | Premium over arrival |
|---|---|---|
| Arrival order | 7.2 ms | |
| Comparison sort | 24.3 ms | 17.1 ms |
| Counting sort | 14.7 ms | 7.5 ms |
| Counting sort, run-length columns read from the counts | 11.5 ms | 4.4 ms |

Packing and counting take 0.8 ms and the run-length columns 4 µs. The rest of
the premium is one pass that scatters the remaining columns into sorted order.
Every variant produced identical columns and query results.

AMD Threadripper 9980X (Zen 5), shared lab workstation. Repro:
`RUSTFLAGS='-C target-cpu=native' cargo run --release`.

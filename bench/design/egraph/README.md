# Plan choice in an e-graph

Engine requirements are markers pushed down one operator per rewrite. One rule
crosses from sorted runs to columnar through a cut. Extraction picks the
cheapest plan, and an operator with no physical rule extracts at infinite cost.

| Operators | Median | p99 | E-nodes |
|---|---|---|---|
| 5 | 23 µs | 31 µs | 31 |
| 20 | 142 µs | 181 µs | 116 |
| 50 | 502 µs | 788 µs | 272 |

With an index the filter runs on sorted runs; without one the plan is all
columnar. Saturation takes about one iteration per plan level, so the
iteration limit comes from plan depth: at the default of 30, 76 of 200 plans
of 50 operators returned no plan.

`egg` 0.11, Apple M5 Max. Repro: `cargo run --release`.

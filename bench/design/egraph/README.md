# Choosing a plan across engines

**Before.** One fixed plan shape, one engine.

**Approach.** `egg` 0.11: rewrites push an engine requirement down one operator
at a time, a cut moves rows between engines, extraction returns the cheapest
plan, and an unplannable operator extracts at infinite cost.

| Operators | Median | p99 |
|---|---|---|
| 5 | 23 µs | 31 µs |
| 20 | 142 µs | 181 µs |
| 50 | 502 µs | 788 µs |

At the default limit of 30 iterations, 76 of 200 plans of 50 operators stopped
early with no plan.

**Adopted.** The e-graph, with its iteration limit set from plan depth.

Apple M5 Max. `cargo run --release`.

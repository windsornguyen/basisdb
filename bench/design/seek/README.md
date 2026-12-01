# Seeking a position in a stream

**Before.** Batches are keyed by their last sequence number, and a seek
binary-searches the batch keys, one read per probe.

**Approach.** A tile index of the batch boundaries of every 1,024 records,
against one ordered read for the first batch key at or after the target.

| Records | Binary search | Tile index | Ordered read |
|---|---|---|---|
| 10^3 | 3 reads | 2 | 1 |
| 10^6 | 12 | 2 | 1 |
| 10^8 | 19 | 2 | 1 |

**Adopted.** One range read with a limit of 1.

Counts reads in a simulation, so any machine gives these numbers.
`cargo run --release`.

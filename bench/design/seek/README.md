# Seek in a dense sequence

A stream numbers its records 1, 2, 3 and stores them in batches keyed by
their last sequence number. Finding the batch that holds record `s` costs one
round trip per read.

| Records | Binary search, reads | Tile index, reads | Ordered range read |
|---|---|---|---|
| 10^3 | 3 | 2 | 1 |
| 10^6 | 12 | 2 | 1 |
| 10^8 | 19 | 2 | 1 |

A tile index of 1,024 records costs 0.07% more bytes written. The first key at
or after `s` is the target batch, so one range read with a limit of 1 needs no
index at all. All 60,000 random seeks agreed across strategies.

Simulated in memory, Apple M5 Max. Repro: `cargo run --release`.

# Swizzled keys for UUIDv7

UUIDv7 identifiers grow with time, so new keys land in one range. A SHA-256
bucket prefix spreads them. An XOR of random identifier bits into the bucket
bits does the same, and decodes back.

| | Hash prefix | Swizzle |
|---|---|---|
| Write skew, max over mean per second | 1.177 | 1.183 |
| Encode | 15.2 ns | 1.3 ns |
| Key size | 18 B | 16 B |
| Sorted runs per second of streams | 256 | 16 |

Both match a uniformly random bucket (1.177). The XORed bits must come from
the random tail: taken from the counter, skew rises to 2.2.

1,000,000 identifiers over 10 minutes plus 100,000 in one second, Apple M5
Max. Repro: `cargo run --release`.

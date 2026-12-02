# Spreading time-ordered keys

**Before.** UUIDv7 keys are prefixed with the first byte of their SHA-256.

**Approach.** XOR four random bits from the identifier's tail into the bucket
bits.

| | SHA-256 prefix | Swizzle |
|---|---|---|
| Write skew, max over mean per second | 1.178 | 1.178 |
| Encode | 48.5 ns | 4.4 ns |
| Key size | 18 B | 16 B |
| Range scans to list one second of new keys | 256 | 16 |

Bits taken from UUIDv7's counter instead raise skew to 2.3.

**Adopted.** Swizzle with random tail bits.

Idle 8-core Zen 5 VM (AMD EPYC 9B45), one pinned core.
`cargo run --release`.

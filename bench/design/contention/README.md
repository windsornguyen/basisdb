# Concurrency control under contention

**Question.** BasisDB commits interactive transactions optimistically. A
transaction compares the mod revisions it read and retries when a compare
fails. When keys are hot, which strategy commits the most transactions per
second? The candidates are retry budgets, backoff, read refresh, aging
priority, wound-wait locking, commutative deltas, and the single-round
timestamp commit that [the transaction spec](../../../spec/08-transactions.md)
chose for one-shot transactions.

**Setup.** An in-memory store of 10,000 accounts, each a version and a
balance that opens at 1,000. Keys follow a Zipfian distribution with theta
0, 0.9, 0.99 or 1.2, or a hot-key case that puts one key in every
transaction and draws the rest uniformly.

- Transfer reads two accounts, moves 1 to 100 from the source when the
  source covers it, and writes both.
- Read-mostly reads 8 keys and writes a ninth whose value comes from the
  first read alone.

A commit window of 0, 50 us or 1 ms stands for one consensus round. OCC
waits it between its reads and its validation, locking holds every lock
through it, and timestamp commit spends it on admission. Each thread is a
client with one transaction in flight. Each cell runs 1.5 s at 1, 8, 32 or
128 threads, pinned to as many CPUs. `results/occ-thdrpr-ts.csv` holds all
960 cells. After every transfer cell the run checks that the total balance is
unchanged, that no escrow reservation is left held, and, except for the blind
delta, that no balance is negative. It held in every cell.

Goodput at 128 threads, in committed transactions per second:

| Transfer | 0.99, 0 | 0.99, 50 us | 0.99, 1 ms | hot, 0 | hot, 50 us | hot, 1 ms |
|---|---|---|---|---|---|---|
| `occ-retry` | 286k | 69k | 5.3k | 59k | 13k | 952 |
| `occ-backoff` | 435k | 89k | 5.4k | 57k | 20k | 950 |
| `occ-budget` | 664k | 476k | 50k | 59k | 13k | 952 |
| `occ-refresh` | 284k | 69k | 5.2k | 57k | 13k | 951 |
| `occ-aging` | 16k | 14k | 3.4k | 3.8k | 1.7k | 635 |
| `2pl-wound-wait` | 1.23M | 90k | 5.0k | 366k | 18k | 937 |
| `ts-order` | 296k | 222k | 121k | 138k | 110k | 114k |
| `delta-blind` | 3.33M | 2.22M | 121k | 715k | 595k | 121k |
| `escrow` | 2.25M | 2.29M | 121k | 482k | 395k | 121k |

| Read-mostly | 0.99, 0 | 0.99, 50 us | 0.99, 1 ms | hot, 0 | hot, 50 us | hot, 1 ms |
|---|---|---|---|---|---|---|
| `occ-retry` | 187k | 74k | 8.4k | 134k | 16k | 952 |
| `occ-backoff` | 172k | 112k | 7.4k | 122k | 20k | 949 |
| `occ-budget` | 270k | 140k | 21k | 131k | 17k | 951 |
| `occ-refresh` | 232k | 86k | 15k | 342k | 305k | 121k |
| `occ-aging` | 4.4k | 11k | 5.6k | 11k | 2.8k | 638 |
| `2pl-wound-wait` | 328k | 59k | 3.4k | 206k | 17k | 936 |
| `ts-order` | 93k | 85k | 118k | 122k | 110k | 116k |

At a 1 ms window, 121k is the ceiling: 128 clients each commit once per
round.

| Strategy | What it does | What the numbers show |
|---|---|---|
| `occ-retry` | Retries at once, without limit | A hot key admits one commit per window, 952 per second at 1 ms, while each loser retries about 128 times and p99 latency reaches 1 s. |
| `occ-backoff` | Full jitter below a ceiling that doubles from 10 us to 10 ms | It cuts attempts per commit from 15.5 to 2.4 on the hot key at 50 us and gains up to 1.5x at short windows, but the window, not the retries, bounds a hot key at 1 ms. |
| `occ-budget` | Retries draw from a token bucket that earns a tenth of a retry per transaction, and a transaction fails when it is empty | Its higher goodput at theta 0.99 comes from shedding load: it fails 12% to 54% of transactions, mostly the contended ones, and on the hot key it fails 71% to 99% for no gain. |
| `occ-refresh` | When every read key is unchanged and only a blind write moved, installs at the newer version without re-executing | It equals retry for transfers, which write only keys they read, and on read-mostly with a hot written key it removes the conflict and reaches 342k, 305k and 121k where retry gets 134k, 16k and 952. |
| `occ-aging` | A failed transaction registers its first-attempt timestamp on its keys, and a validator that finds an older registered waiter on a key it writes aborts itself | Yielding by abort costs a full attempt per yield, so it collapses to 4,195 attempts per commit at theta 0.99 and is last in nearly every contended cell. |
| `2pl-wound-wait` | Shared and exclusive locks in key order, older transactions wound younger holders not yet in their commit window, and waiters are granted oldest first | It leads the exact strategies other than escrow at the 0 window under contention, 1.23M at theta 0.99, because waiting is cheaper than retrying, but a held lock spans the round, so a hot key still commits once per window, with p99 at 137 ms. |
| `ts-order` | Single-round timestamp commit: admitted at a timestamp in one window, then applied at each key's owner in timestamp order, reads at the versions below it, and a failed balance check takes the failure branch | It reaches the ceiling at 1 ms for every skew in both workloads, 120 times OCC and 2PL on the hot key with p99 at 2.4 ms, and at short windows its queue bookkeeping costs it against OCC and 2PL when contention is low. |
| `delta-blind` | Adds and subtracts without reading | It is fastest everywhere because nothing conflicts, and it drops the invariant: the lowest balance reached -121,542. |
| `escrow` | Reserves the amount from the unheld balance, waits the window, then moves it | It keeps the invariant at nearly the delta's speed and matches the 121k ceiling at 1 ms, which makes it the fastest exact strategy for transfers. |

**Timestamp commit against OCC.** OCC commits at most once per window on a
key that every transaction reads and writes, because a validation that waits
a round fails against any transaction that installed during it. Timestamp
commit fixes the order at admission, so the rounds of conflicting
transactions overlap and the hot key costs it nothing at 1 ms. Per regime at
128 threads, among strategies that keep the invariant:

| Regime | 0 window | 50 us | 1 ms |
|---|---|---|---|
| Transfer, theta 0 | escrow, then any OCC | escrow, then any OCC | escrow and `ts-order` at the ceiling |
| Transfer, theta 0.99 | escrow, then `2pl-wound-wait` | escrow, then `ts-order` | escrow and `ts-order` at the ceiling |
| Transfer, hot key | escrow, then `2pl-wound-wait` | escrow, then `ts-order` | escrow and `ts-order` at the ceiling |
| Read-mostly, theta 0 | `occ-refresh` and every OCC | `occ-refresh` and every OCC | `ts-order` |
| Read-mostly, theta 0.99 | `2pl-wound-wait` | `occ-budget`, by shedding | `ts-order` |
| Read-mostly, hot key | `occ-refresh` | `occ-refresh` | `occ-refresh` and `ts-order` at the ceiling |

Only interactive transactions take the OCC path in the spec. For them, read
refresh is the one variant that raises goodput without dropping work, and
only where blind writes collide. Backoff helps a little at short windows. A
retry budget sheds load rather than adding goodput, and aging by abort makes
contention worse. Under a real round, a hot key read and written by
interactive transactions commits about once per round whatever the retry
policy. Moving such keys into one-shot transactions, or into escrow
operations, is what raises goodput.

**Model limits.** Each key is its own owner, so every transaction is
cross-owner, and the model leaves out the wait for closed timestamps and the
bit exchange for cross-range compares. Read-mostly copies a value from one
key to another, which the spec allows only within one range, so it stands
for a single-range transaction. The 0 window measures each mechanism's
in-memory cost, which a replicated commit never sees alone. The host was
shared, and blocking strategies lose most when a preempted thread holds
what others wait for. The `ts-order` cells ran last, at a load average of 13
to 30 against about 9 for the rest, and an earlier run of its transfer cells
at lower load reached 448k and 169k at the 0 window, so its 0 and 50 us
numbers understate it.

A shared 128-core x86 build host, an AMD Threadripper 9980X.
`./run.sh results/occ-thdrpr-ts.csv` runs the sweep, and
`design-contention <threads> <milliseconds> [strategy]` runs one thread
count.

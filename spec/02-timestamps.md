# Timestamp Model

Every version in BasisDB carries a commit timestamp drawn from bounded
physical time under interval time, or from a process-wide revision floor in
local mode. This document defines the bounded-time provider, the timestamp
type, how a range assigns timestamps to its log entries, how a range closes
timestamps, and the commit-wait rule that turns timestamp order into real-time
order.

## Invariants

1. **Containment.** Under interval time, every interval the provider returns
   contains real UTC.
2. **Order within a range.** Each log entry of a range carries a timestamp
   greater than the timestamp of every earlier entry of that range.
3. **Closed is final.** Once an entry that closes timestamp `c` is committed,
   no entry at or below `c` is ever admitted to the range. A range's closed
   timestamp never decreases, across restarts and leader changes.
4. **Uniqueness.** Within a range, a timestamp names at most one transaction.
5. **Commit-wait.** Under interval time, BasisDB acknowledges a write at
   timestamp `t`, and returns a read at snapshot `s`, only after the provider
   reports `now().earliest > t` (or `> s`). Local mode orders operations with a
   process-wide revision floor instead ([Local mode](#local-mode)).
6. **No silent mode change.** When bounded time is unavailable, every
   operation that needs it fails with a typed time-source error.

## Provider Contract

The provider returns an interval that contains real UTC:

```text
now() -> ClockReading {
    earliest
    latest
}
healthy() -> bool
```

The provider guarantees:

1. Real UTC is within the closed interval `[earliest, latest]`.
2. `earliest <= latest`.
3. The reported status is healthy.
4. The width `latest - earliest` is within configured policy.
5. Synchronization status and time-scale behavior, including leap seconds,
   are defined.

BasisDB validates every observable condition. The platform and provider remain
responsible for real-time containment. The interval is a correctness input,
not an estimate used for observability.

BasisDB uses `basistime`, the Dedalus Labs Apache-2.0 crate published from
github.com/dedalus-labs/basistime, as its provider, and specifies no time
crate of its own. `TimeProvider::now_interval()` returns `[earliest, latest]`
in microseconds since the Unix epoch, and `TimeProvider::healthy()` reports
status. Its providers read:

- the host's clock-bound daemon, the production provider, whose deployment
  rules are in [05-aws-time-infrastructure.md](05-aws-time-infrastructure.md)
- an NTP daemon's reported error bound
- the kernel's NTP error estimate
- an assumed bound that widens the local clock by a configured offset on both
  sides

The configuration names exactly one provider. BasisDB never detects one or
chooses among them. When the named provider is unhealthy or its interval
exceeds policy, every operation that needs the interval refuses with a typed
time-source error naming that provider. BasisDB never falls back to another
provider or to the bare local clock.

In this document `now()` means `now_interval()`.

## The Revision

A commit timestamp is one unsigned 64-bit integer, the **revision**:

```rust
/// (microseconds since the Unix epoch, UTC) << 11 | logical
struct Revision(u64);
```

- Bits 11 to 62 are microseconds since the Unix epoch in the provider's
  time scale, 52 bits that last until 2112-09-17.
- The low 11 bits are the logical counter, which orders up to 2,048 commits
  in one microsecond on one range.
- The top bit is always 0, so every revision is below 2^63.
- Plain integer order is timestamp order: microseconds first, then logical.
- The successor of a revision is the revision plus 1. When a microsecond's
  logical counter is exhausted at 2,047, the successor is the next
  microsecond with logical 0. The carry is plain addition, so every replica
  computes the same successor.
- Revision 0 precedes every version and names an empty snapshot. Values at
  or above 2^63 are never assigned.

**From the interval.** The provider reports whole microseconds, so a
revision taken from `now().latest` is `latest << 11`, with logical 0. The
instant of a revision `r` is `r >> 11` microseconds, and commit-wait compares
`now().earliest` with that instant.

**On the wire.** The API's `revision` fields keep their name and their 64-bit
integer type, and mean commit time instead of a per-range log index. Revisions
from different ranges compare directly. JSON carries a revision as a decimal
string, as for every 64-bit integer, so no JSON parser rounds it.

**Signed consumers.** The top bit stays 0 until 2112-09-17, so a signed
64-bit integer, as in SQL `BIGINT`, holds every revision as a non-negative
number in the same order, and signed and unsigned readers agree.

**Text form.** Tools and docs print a revision at a fixed width: its UTC
instant with exactly six microsecond digits, `Z`, `#`, and the logical
counter as exactly four digits from `0000` to `2047`:

```text
2026-11-30T05:12:41.123456Z#0003   =   3678239869180837891
```

Decoding: `3678239869180837891 >> 11 = 1796015561123456` Unix microseconds,
which is 2026-11-30T05:12:41.123456Z, and `3678239869180837891 & 0x7FF = 3`.

Text order equals integer order. Every text form has the same length, the
same separators at the same positions, and only ASCII digits elsewhere. Its
fields run from most to least significant: year, month, day, hour, minute,
second, microsecond, logical. Every revision falls in years 1970 to 2112, so
the year always has four digits, and the provider's time scale has no 60th
second. Comparing two forms byte by byte therefore compares their fields in
significance order, which is comparing microseconds, then logical, which is
comparing the integers.

`basistime` provides `parse` and `format`, which round-trip every revision
exactly. The API and SQL accept a revision in either form.

The storage encoding is in [14-storage.md](14-storage.md#keys).

## Two Positions, Two Meanings

Each committed entry of a range has two positions:

- Its **log index** is its replication position. Raft uses it for
  replication, commit, apply order, snapshots and log truncation.
- Its **timestamp** is its MVCC version. Reads, snapshots, conflict
  validation, change streams and garbage collection use it.

The two orders agree for the entries a range assigns itself. They differ for
cross-range transactions, which the coordinator places at a future timestamp
before the range applies them
([08-transactions.md](08-transactions.md#cross-range-transactions)). Every
range manifest records both the applied index and the closed timestamp
([14-storage.md](14-storage.md#the-manifest)).

## Assigning Timestamps in a Range

Under interval time, the leader of a range assigns every entry it proposes a
timestamp:

```text
entry.timestamp = max(last + 1, revision(now().latest))
```

In local mode, the leader assigns `entry.timestamp` from the process-wide
revision floor `R` instead ([Local mode](#local-mode)).

`last` is the greatest timestamp of any entry in the leader's log, including
entries it proposed that are not yet committed. Every entry carries one,
including entries that write nothing. When the result names a cross-range
transaction the range has admitted (`pending`,
[08-transactions.md](08-transactions.md#range-state)) or the transaction
timestamp of an unapplied admission entry in the leader's log, the leader takes
the next revision that names none.

Under interval time, the leader may assign a timestamp above `now().latest`,
for example to close a timestamp a reader asked for. It never assigns one
below.

A new leader derives `last` from the greater of its manifest's `closed`
timestamp and the greatest entry timestamp in its own log, and collects the
timestamps of `pending` transactions and the transaction timestamps of any
unapplied admission entries in its own log, before it proposes anything.
Entries the old leader proposed and the new leader does not hold were never
committed, so nothing depends on them.

A follower checks the rule when it applies an entry. An entry whose timestamp
does not exceed the previous entry's is a corruption error, never a silent
reorder.

## Coordinator Timestamps

A cross-range transaction takes its timestamp from its coordinator, not from
any range. Under interval time:

```text
t = revision(now().latest + lead)
```

In local mode, the coordinator picks `t` above `max(R, revision(local_utc))`
within the maximum admission lead ([Local mode](#local-mode)).

`lead` is the **admission lead**, a duration that only sets how often
participants refuse the transaction as late. Safety never depends on it. Its
bound, and what too small or too large a lead costs, are in
[08-transactions.md](08-transactions.md#admission-lead).

The admission rule and the protocol are in
[08-transactions.md](08-transactions.md#cross-range-transactions).

## Uniqueness

A range never applies two transactions at one timestamp:

- The entries a leader assigns are strictly increasing, and skip the
  timestamps of admitted transactions and the transaction timestamps of
  unapplied admission entries in its log, so no two writes share one.
- Every entry timestamp is at or below `closed` once applied, so admission
  above `closed` never collides with one.
- A range refuses to admit a cross-range transaction at the timestamp of a
  transaction it has already admitted. The coordinator retries at a new
  timestamp, exactly as for a late refusal.

Two transactions at one timestamp therefore share no range, touch disjoint
keys, and commute. The global serial order is timestamp order, broken by
transaction identity for transactions on disjoint ranges.

## Closed Timestamps

A range's closed timestamp `closed` is a promise: every write the range will
ever hold at or below `closed` is already in its committed log.

**Closing.** Applying an entry closes the entry's timestamp. `closed` is the
timestamp of the last applied entry. It lives in the log, so a restarted
replica and a new leader recover it by replay, and a snapshot carries it in
its manifest.

**Admission.** A cross-range transaction at `t` is admitted only by an entry
applied while `closed < t`
([08-transactions.md](08-transactions.md#admission)). The check runs at apply
time, so every replica makes the same decision.

**Advancing an idle range.** A range without writes appends an empty entry when
a reader or a pending transaction waits for a timestamp above `closed`, and at
most once per configured close interval while followers serve reads. An idle
range with no waiters appends nothing.

**Closing the future.** A leader may close a timestamp ahead of its clock when
a reader asks for it, up to `now().latest` plus the configured maximum skew
under interval time, or up to `max(R, revision(local_utc + skew))` in local
mode, where `skew` is the configured maximum skew. It refuses a request beyond
that with a typed error. Under interval time, a write proposed after a future
close takes a timestamp above it, and so waits longer in commit-wait.

**What closed does not promise.** A closed timestamp fixes the set of writes
at or below it. It does not mean they are applied. A cross-range transaction
admitted at `t <= closed` may still be waiting for its outcome. The resolved
timestamp in [01-mvcc.md](01-mvcc.md#resolved-timestamps) adds that
condition.

## Commit-Wait

Under interval time, BasisDB acknowledges a write at timestamp `t` only after:

```text
now().earliest > (t >> 11) microseconds
```

Under interval time, a read at snapshot `s` returns only after `now().earliest`
passes the instant of `s` the same way. Below, `now().earliest > t` means this
comparison.

The order of a write is:

1. Read a valid interval.
2. Assign the timestamp.
3. Make the write durable in every participant's committed log.
4. Wait until a fresh interval has `earliest > t`.
5. Acknowledge.

Replication overlaps the wait. A single-range write waits about twice the
provider's uncertainty from step 1. A cross-range write waits about the
admission lead plus twice the uncertainty, which overlaps its admission round.
Write latency therefore depends on the host's clock. A hardware clock with a
published error bound gives an interval tens of microseconds wide. A host whose
only source is NTP gets the root distance of its NTP path, which ranges from
under a millisecond to tens of milliseconds over the internet, and every write
on it waits that long. Operators measure their interval width before choosing
a platform.

**Why writes wait.** Suppose `T1` is acknowledged before `T2` starts. At the
acknowledgment real time is past `t1`, because `earliest > t1`. `T2` takes a
timestamp at or above some `now().latest`, which is at or above real time.
Both bounds are whole microseconds, so `earliest > t1 >> 11` puts real time,
and every later `latest`, at least one microsecond past `t1`'s instant.
Therefore `t2 > t1`, and timestamp order respects real-time order.

**Why reads wait.** A write at `t` becomes readable once its range resolves
`t`, which can happen before real time reaches `t`. Suppose read `R1` at `s1`
sees a write at `t <= s1` and returns before real time reaches `t`. A read
`R2` that starts after `R1` returns may pick `s2 < t` and miss the write, so
`R1` and `R2` contradict real-time order. Requiring `earliest > s1` before
`R1` returns puts real time past `t` and makes `s2 > t`. A read at a past
snapshot satisfies the rule without waiting.

## Provider Modes

### Interval time

Interval time, configured as `clock = "interval"`, requires an approved
provider. Startup fails when the required capability is absent. Operations
that depend on the interval fail when the provider becomes unhealthy or its
interval exceeds policy.

The daemon and kernel providers measure their intervals. The assumed bound
only asserts one, and the node reports which provider it runs.

### Local mode

Local mode serves one process without bounded-time hardware. It uses no
bounded-time interval, makes no interval-containment claim, and skips
wall-clock commit-wait. Before recovery, the process acquires an exclusive
lock on its data directory and holds it until shutdown
([10-consensus.md](10-consensus.md#range-replication)). Durability and external
consistency in standalone local mode assume a disk that does not roll back
([14-storage.md](14-storage.md#machines-that-roll-back)).

Local mode keeps the same revision type, range rules and closed timestamps, so
a local database promotes to a cluster without rewriting its versions. Instead
of interval bounds and commit-wait, the process keeps one monotonic revision
floor `R`. At startup, before proposing new range entries or serving reads or
writes, each range loads its manifest and replays any committed entries through
its recovered commit index. Without applying uncommitted entries to its state
machine, each range then scans any remaining unapplied entries through its
recovered log end under the deterministic admission and transaction-state rules
of [08-transactions.md](08-transactions.md#admission) (`closed`, `watermark`,
`pending` and `decided`) to compute `last` and every transaction timestamp that
would be in `pending`. The process seeds `R` from the greatest `last` or
resulting `pending` timestamp across all of its ranges
([08-transactions.md](08-transactions.md#range-state)). It uses
`max(R >> 11, local_utc)` as its UTC instant for retention bounds, and caps
reader-requested future closes and snapshot reads at
`max(R, revision(local_utc + skew))` for the configured maximum `skew`.
Closing an admitted cross-range transaction's timestamp is bounded instead by
the maximum admission lead, checked when the transaction was admitted
([08-transactions.md](08-transactions.md#admission)). It fails closed with a typed time-source error
if `local_utc` falls outside `[0, 2^52)` microseconds or a candidate revision
reaches `2^63`.

Every range proposal atomically assigns `entry.timestamp` at or above
`max(last + 1, R + 1, revision(local_utc))` and at or above any timestamp it
closes, skips `pending` timestamps and the transaction timestamps of unapplied
admission entries in that range's log, and raises `R` to at least
`entry.timestamp`. Every current read takes
`s = max(R, revision(local_utc))` and raises `R` to at least `s`. A
cross-range coordinator picks `t` above `max(R, revision(local_utc))` within
the maximum admission lead (and above every reported `closed` on retry). Any
wall-clock admission lead anchors to `local_utc`, not `R`, so sustained
cross-range writes do not ratchet `R` ahead of wall time. Participants close
`t` without waiting on the wall clock, and any coordinator or status query
raises `R` to at least `t` before reporting a commit. One exclusively locked
process therefore orders every read and write in real time across its ranges
and across restarts even when `local_utc` steps backward.

Promoting a local database to interval time seeds `R` the same way from every
range's manifest and recovered log without applying uncommitted entries. When
`R >> 11` lies within `now().latest` plus configured skew, startup waits until
`now().earliest > (R >> 11)` before proposing new range entries or admitting
interval-time reads or writes. Beyond that skew bound, startup fails closed
with a typed time-source error. Once promoted, the cluster claims external
consistency across machines only with a bounded-time provider.

## Logical Clocks

A logical or hybrid logical clock can carry causal metadata and order events.
It cannot prove a bound around real UTC by itself. BasisDB never uses one as a
replacement for a failed provider.

## Failure Rules

BasisDB fails closed when:

- the provider cannot return an interval
- the provider reports an unhealthy status
- the interval width exceeds policy
- timestamps move outside the provider contract
- the host loses the required clock capability

The node becomes unready for operations that need bounded time: assigning
timestamps, closing, commit-wait and current reads. Reads at a snapshot the
range has already resolved need no interval and keep working. The node does
not change consistency mode.

## Separate Clocks

Elapsed time uses a monotonic clock. This covers retries, election timers,
lease durations and close intervals. Transaction timestamps use bounded UTC
under interval time, or the revision floor in local mode. Mixing the two
domains is an error.

## Rationale and Rejected Alternatives

**One integer.** A single 64-bit revision compares with one instruction,
indexes as one fixed-width column, and fits every API field that already
carries a revision, signed or unsigned. Eleven logical bits rather than
twelve keep the top bit clear until 2112, at the cost of half the commits per
microsecond, which no range approaches. Microseconds match the precision of the bounded-time
provider, whose uncertainty is tens of microseconds, so finer physical bits
would only record noise. The logical bits carry the order within a
microsecond, which a range needs only when it commits more than once in one.

**A time crate of BasisDB's own.** `basistime` already defines the interval,
its health and every provider, so a second crate would repeat it.

**A pair of nanoseconds and a logical counter.** Twelve bytes in every stored
key, a two-field comparison everywhere, and no fit in a 64-bit field. The extra
precision is below what the provider can bound.

**Log index as the version.** A log index needs no
clock and is dense, so change streams are gapless. It cannot name one snapshot
across ranges, it means nothing after a merge, and a cross-range transaction
cannot share one version across ranges whose logs advance independently.
BasisDB keeps the log index for replication and uses the timestamp as the
version.

**One central timestamp service.** A single replicated counter gives every
transaction a unique, dense timestamp without bounded time. Every
transaction then pays a round trip to one place, the service becomes a
regional dependency of every range, and real-time order still needs a
separate argument. Per-range assignment from bounded time removes the round
trip and the shared dependency.

**A transaction identity inside the version.** Versions of `(timestamp,
transaction)` make timestamps unique by construction, at the cost of 16 more
bytes in every stored key. Refusing a duplicate timestamp at admission costs a
rare retry instead.

**Closing through leader leases.** A leader could promise closed timestamps
through its lease and publish them on heartbeats, so an idle range never
appends to close. A new leader would then have to recover a promise that
lives in no log, bounded by the old leader's lease measured in bounded time.
Logged closing costs one empty entry per waited-for close and needs no
second proof. Lease-based closing is an optimization that requires its own
proof.

**Closing only on the clock.** A range could refuse to close ahead of its
clock. A reader whose interval runs ahead of the leader's would then wait for
the leader's clock. Closing on request up to a skew bound serves that reader
at once.

## Tests

| Invariant | Model test | Fault injection | History check |
|---|---|---|---|
| Containment | Contract tests feed malformed, inverted, too-wide and unhealthy intervals, and each fails with its typed error. | The production provider loses synchronization, steps the clock and suspends the host. The node becomes unready and never assigns a timestamp. | None. A mock proves protocol logic, not the host guarantee. |
| Order within a range | Random proposals across leader changes give strictly increasing entry timestamps in every applied log, including 3,000 commits in one microsecond, which carry into the next microsecond at logical 2,047. A mutant that drops `last + 1` must fail. | Kill the leader between proposal and commit, with a new leader whose clock lags by the full uncertainty. `always("entry timestamps increase")`. | None. |
| Closed is final | Random admissions at random timestamps against a model of `closed`. A mutant that checks admission at proposal instead of at apply must admit below `closed`. | Partition the leader after it proposes an empty entry. `always("no admission at or below a committed closed")` and `sometimes("late refusal")`. | Elle list-append across ranges finds no G-single or G2 cycle. |
| Uniqueness | Two coordinators pick one timestamp for overlapping ranges, and at most one is admitted per range. A leader proposing a write while an admission entry is unapplied in its log skips that admission's transaction timestamp, including after a leader change. | `sometimes("duplicate timestamp refused")` under a coordinator clock fault that repeats timestamps. | Elle finds no G0 write cycle. |
| Commit-wait | Boundary tests at `earliest` equal to the instant of `t`, one microsecond past it, and a stale interval. Encoding tests round-trip `parse` and `format` for random revisions and logical 0000 and 2047, check that sorting text forms sorts the integers, and decode `revision >> 11` to Unix microseconds. A revision whose top bit is set is refused. Local-mode tests step the wall clock backward during single-range and cross-range operations, restart after log truncation and after committed or uncommitted pending admissions in the manifest and in the log to verify recovery of `R` without applying uncommitted entries, verify that repeated future snapshot reads cannot ratchet `R` past `max(R, revision(local_utc + skew))`, and reject promotion when `R >> 11` exceeds `now().latest` plus skew. | Skew within the uncertainty bound. `always("ack only after earliest > t")` and `always("read returns only after earliest > s")`. In local mode, step the host clock backward live and across restarts while running single-range and cross-range reads and writes. | Elle with real-time edges finds no strict-serializability anomaly. |
| No silent mode change | Startup without the provider fails. Losing it at run time fails every bounded-time operation with the typed error. | Kill the provider daemon mid-run. `always("no write acknowledged without a healthy interval")`. | None. |

## References

- J. C. Corbett et al., "Spanner: Google's Globally-Distributed Database",
  OSDI 2012.
- S. Kulkarni, M. Demirbas et al., "Logical Physical Clocks", OPODIS 2014.

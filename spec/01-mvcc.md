# Multi-Version Concurrency Control

BasisDB keeps every committed write as a version stamped with its commit
timestamp. A read names a timestamp and sees the newest version of each key at
or below it. Writers never overwrite what a reader can still see, so reads
never block writes and writes never block reads.

This document defines versions, the visibility rule, when a timestamp is safe
to read, change streams and garbage collection. Timestamps are defined in
[02-timestamps.md](02-timestamps.md), transactions in
[08-transactions.md](08-transactions.md) and the stored form in
[14-storage.md](14-storage.md).

## Invariants

1. **One timestamp per write.** Every version carries the commit timestamp of
   the transaction that wrote it. All writes of one transaction share it.
2. **Visibility.** A read at `s` returns, for each key, the newest committed
   version at or below `s`, or nothing when that version is a tombstone or
   none exists. It never returns an intent.
3. **Final answers.** A replica answers a read at `s` only once the range has
   resolved `s` for the read's keys. From then on every replica of the range
   gives the same answer at `s` until garbage collection passes `s`.
4. **Timestamp order.** The state of a range after applying a log prefix
   equals the state from applying the same writes one at a time in timestamp
   order.
5. **Whole transactions.** A read at `s` sees all of a transaction's writes or
   none of them, on every range and in every physical engine.
6. **No resurrection.** Garbage collection never removes a version that some
   read at or above the watermark can see, and never exposes an older version
   in its place.
7. **Monotonic watermark.** A range's garbage-collection watermark is
   replicated and never decreases. A read below it fails with a typed
   `Compacted` error, never an older answer.
8. **Folding is invisible.** Folding blind deltas, in any grouping, changes
   no read at or above the watermark.

## Versions

A version is one of five kinds:

- A **value** holds the key's data and its record metadata.
- A **tombstone** hides every older version of the key.
- A **range tombstone** `[a, b)@t` hides every version below `t` of every
  key in `[a, b)`, whatever the number of keys
  ([Range Deletes](#range-deletes)).
- A **delta** is a blind mutation of the key's value, written without
  reading it ([Blind Deltas](#blind-deltas)).
- An **intent** is a provisional write of an unfinished transaction. Intents
  exist only in the opt-in intent mode
  ([08-transactions.md](08-transactions.md#intents)). One-shot and
  interactive transactions write none.

A value's record metadata is:

- its **create timestamp**, the timestamp of the put that created the key
  since its last delete
- its **version count**, the number of puts since that creation, 1 for the
  creating put
- its **mod timestamp**, which is the version's own timestamp

Compares in transactions read these fields
([08-transactions.md](08-transactions.md#transaction-shapes)).

## Visibility

```text
visible(key, s) =
    the version v of key with the greatest v.timestamp <= s,
    if v is a value, and
    no range tombstone [a, b)@t has a <= key < b and v.timestamp < t <= s
```

Within a range a timestamp names at most one transaction, so at most one
version of a key exists at any timestamp
([02-timestamps.md](02-timestamps.md#uniqueness)). When the newest version at
or below `s` is a delta, the visible value is the fold of the key's deltas
onto its newest full value or tombstone below them.

## Range Deletes

`DeleteRange [a, b)` at `t` writes one range tombstone `[a, b)@t`. Applying it
inserts one record, in time logarithmic in the store's size, however many
keys the span holds.

- **Reads.** A read at `s >= t` sees no version below `t` of any key in the
  span. A read at `s < t` still sees the older versions. A key written in the
  span after `t` is visible again from its new version on.
- **Metadata.** A range tombstone resets the create timestamp and version
  count of every key it covers, as a tombstone does, so the next write to a
  covered key is its creating write. A fold of deltas stops at it.
- **Transactions.** It is an ordinary operation in a log entry. It composes
  with compares, other operations and cross-range commit like any write. A
  pending transaction that writes into the span delays the one entry that
  holds the delete, never a write per key.
- **Change streams.** A stream emits one delete-range event carrying the span
  and the revision, not one event per key.
- **The deleted count.** Counting the deleted keys needs a scan, so the
  `DeleteRange` count is opt-in with `count: true`, and the default is
  constant time. Requesting the previous key-value pairs returns them, at a
  cost proportional to the keys deleted.
- **Garbage collection.** Below the watermark, a range tombstone acts as the
  anchor tombstone of every key it covers whose newest version at or below
  the watermark is older than it: those versions go. The range tombstone goes
  once no version below it remains in its span and it lies at or below the
  watermark.
- **Splits.** A split cuts each range tombstone at the split key, and each
  child keeps its part.

## Blind Deltas

The log applies every entry exactly once and in order. A mutation can
therefore be written without reading the key's current value exactly when it
is associative: for the mutation's combine operation `⊕`,
`apply(apply(v, a), b) = apply(v, a ⊕ b)` for every base `v`, so its deltas
form a monoid acting on the value. The applier then writes a delta version
and performs no lookup.

**Which mutations qualify.** Deltas fold only when they share one mutation
and one width:

| Mutation | `a ⊕ b` | Identity | Blind |
|---|---|---|---|
| Add, wrapping at the width | `a + b` modulo `2^width` | 0 | Yes |
| Max | `max(a, b)` | 0 | Yes |
| Min | `min(a, b)` | `2^width - 1` | Yes |
| Append if it fits | none | none | No |

An absent base reads as the identity for add and as absent for max and min,
whose first delta then sets the value, and both rules agree with sequential
application. Deltas of different mutations or widths still apply in order. A
fold stops at the first one that does not match.

**Why append-if-fits is not blind.** Its size check depends on the base. Let
the limit be `L`, with `|base| + |x| <= L < |base| + |x| + |y|`. Appending
`x`, then `y`, gives `base·x`, because `y` does not fit after `x`. Appending `x·y`
once gives `base`, because `x·y` does not fit. No `⊕` exists, so
append-if-fits reads the base when it applies.

**Which writes are blind.** A blind write is a qualifying mutation, or a put,
in a branch with no compare and no read on that key, on a key whose value
type the schema fixes as bytes. A mutation on a key whose type the schema does
not fix reads the key when it applies, to refuse a mutation on a document.

**Metadata folds too.** A delta and a blind put carry relative metadata: one
more write, and the create timestamp of whatever they fold onto. A tombstone
resets both. Folding down the key's versions to the nearest full value with
exact metadata, or to a tombstone, or to the key's first version, gives the
exact version count and create timestamp with no read on the applier. The
first version after a tombstone or after nothing is the creating write.

**Where folding happens.** Reads fold at read time
([14-storage.md](14-storage.md#blind-deltas)). Compaction folds a run of
adjacent versions only when all of them lie at or below the watermark, where
no read can fall between them, so every read at or above the watermark sees
the run whole. Associativity makes the folded result independent of how
compactions grouped the run across files and levels. Above the watermark,
compaction may replace a delta with the full value it folds to, at the same
timestamp, which changes no read and shortens later ones.

## Resolved Timestamps

A range has **resolved** timestamp `s` for a set of keys when:

1. its closed timestamp is at or above `s`, so every write at or below `s` is
   in the committed log, and
2. no admitted cross-range transaction at or below `s` that writes those keys
   still awaits its outcome, and no entry deferred behind one does.

The **resolved timestamp** of a range is the greatest `s` it has resolved for
all of its keys. Condition 2 makes a pending transaction block reads only on
the keys it writes. A read of other keys proceeds at once.

Closing is defined in [02-timestamps.md](02-timestamps.md#closed-timestamps).
Pending and deferred entries are defined in
[08-transactions.md](08-transactions.md#apply-order-inside-a-range).

## Reads

**Snapshot read.** A read at an explicit timestamp `s` may run on any replica
of the range. The replica serves it once it has resolved `s` for the read's
keys. Under interval time, a read above `now().latest` plus the configured
maximum skew fails with a typed error. In local mode, a read above
`max(R, revision(local_utc + skew))` fails with a typed error, where `skew` is
the configured maximum skew ([02-timestamps.md](02-timestamps.md#local-mode)).
A read below the watermark fails with `Compacted`.

**Current read.** Under interval time, a read with no timestamp takes
`s = now().latest` on the serving node, then reads as a snapshot read at `s`.
When the replica's closed timestamp is below `s`, it asks the leader to close
`s`. An idle range closes it with one empty entry, which costs the same
consensus round as confirming leadership. The read returns only after
`now().earliest > s` ([02-timestamps.md](02-timestamps.md#commit-wait)). In
local mode, a current read takes `s = max(R, revision(local_utc))`, raises `R`
to at least `s`, resolves `s`, and returns without wall-clock commit-wait
([02-timestamps.md](02-timestamps.md#local-mode)). A current read that starts
after a write was acknowledged sees it, on any replica.

**Multi-range read.** A read-only transaction takes one `s` and reads every
range at it. It writes nothing and never aborts. Each range's
answer at `s` is final once resolved, and a cross-range transaction writes all
its ranges at one timestamp, so the ranges agree.

**Waiting.** A read waits only for the events that resolve `s`: an entry that
closes `s`, or the outcome of a pending transaction it overlaps. A read whose
deadline passes first fails with a typed error that names what it waited for.

## Apply Order and Timestamp Order

Replicas apply entries in log order. Versions order by timestamp. The two
orders differ for cross-range transactions, which a range admits at a future
timestamp and applies later.

BasisDB keeps invariant 4 with one rule: an entry that reads or writes a key
that an earlier-timestamped pending transaction writes waits until that
transaction's outcome is applied. Entries on other keys apply at once. The
rule is a function of the log prefix, so every replica defers the same
entries. The mechanism is in
[08-transactions.md](08-transactions.md#apply-order-inside-a-range).

A store therefore receives versions out of timestamp order across keys, and in
timestamp order within each key. It publishes visibility by resolved
timestamp, not by last applied entry.

## Change Streams

A change stream over a key range emits every version with a timestamp above
its start, in timestamp order, then key order within one timestamp. It emits a
timestamp only once the range has resolved it, because a pending transaction
can still add versions below the greatest timestamp applied so far.

Timestamps are sparse, so a gap between two timestamps says nothing about
missing writes. Each stream message carries the range's resolved timestamp as
a progress mark: no later message holds a version at or below it. A
consumer resumes from the last timestamp it received, exclusive.

A stream whose next timestamp falls below the watermark ends with
`Compacted`.

A delete-range event carries the span and its revision. A consumer applies
it to every key it holds in the span.

An event for a blind delta carries the delta and the folded value. The change
stream computes the folded value, not the applier: when a stream starts it
reads the folded value of each key it emits at its start timestamp, keeps
the last folded value of every key it has emitted, and folds each delta onto
it in timestamp order. The applier stays free of reads, and only keys that a
stream watches pay for folding.

## Snapshots Across Ranges and Engines

One timestamp names one snapshot of the whole database. A transaction or query
uses one snapshot across every range and every physical engine it touches,
together with the catalog and schema versions at that snapshot.

Every physical engine of a range materializes the same log, so each agrees
with the others at every resolved timestamp. An engine that materializes
asynchronously, such as a columnar projection, serves `s` only once it has
applied the entry that resolved `s`. Engines may encode versions differently,
and each implements this visibility contract.

## Schema and Catalog Versions

Catalog changes are transactions with timestamps. A query resolves data,
schema, indexes and projection metadata at one snapshot.

An online schema change creates new metadata and may start a backfill. It does
not make the new representation readable until the catalog records that its
required snapshot is complete.

## Garbage Collection

Each range has a watermark `w`. Every read at or above `w` is served exactly.
Versions that no such read can see are removed.

**The anchor rule.** For each key, the newest version at or below `w` is its
anchor and stays when it is a value. Every older version goes. A tombstone
anchor goes too, under tombstone elision below. Removing every version below
`w` without the anchor would resurrect stale data or lose live data.

**Tombstone elision.** A tombstone exists only to hide older versions of its
key, so it is written, and kept, only while some older version of the key
could still be visible to a read. One rule covers every case. A tombstone at
`t` may be left out, or removed together with every version of its key below
`t`, when either:

1. the key has no older version anywhere, so the tombstone hides nothing, or
2. `t` is at or below the watermark, so no permitted read falls between the
   tombstone and the versions it hides, and the operation removing them holds
   every version of the key below `t`, so none survives elsewhere to
   reappear.

A read within the retention needs no pin, so a delete above the watermark
keeps its tombstone whenever an older version exists, even if no pin covers
that version. Pinned reads keep the memtable and files they read, so they
never observe a removal. [14-storage.md](14-storage.md#garbage-collection)
applies the rule at apply, flush and compaction.

**Advancing.** The leader advances `w` with a log entry, so every replica
applies the same watermark at the same position. It never advances `w` past
the smallest of:

1. `now().earliest` (or `max(R >> 11, local_utc)` in local mode,
   [02-timestamps.md](02-timestamps.md#local-mode)) minus the configured
   retention
2. every protected timestamp registered in the range
3. the snapshot of every pending transaction the range holds, and its
   timestamp when it has no snapshot
4. the range's resolved timestamp
5. the freshness watermark of every dependent projection
6. every backup or recovery point that references the range

**Protected timestamps.** A read that may outlive the retention, such as a
backup, a long transaction or a change stream, registers its snapshot through
the range's log before it starts and removes the registration when it ends.
Under interval time, each registration carries a lease expiry in bounded time.
In local mode, each registration carries a lease duration measured on the
process's monotonic clock
([02-timestamps.md](02-timestamps.md#separate-clocks)). On local startup, each
persisted registration starts a fresh lease duration on the new process's
monotonic clock. On promotion to interval time, each persisted registration
converts to a bounded-time expiry at `now().latest` plus its lease duration. A
crashed holder therefore releases its protection without depending on
wall-clock steps. A read within the retention needs no registration.

**Retention pressure.** The range reports the age and stored bytes its oldest
protection holds back. When stored history passes policy, the range refuses
new registrations with a typed error. It never deletes versions a registered
or running read still needs.

**Running reads.** A replica holds the files a running read uses until the
read finishes, even after the watermark passes the read's snapshot
([14-storage.md](14-storage.md#garbage-collection)). A read that has not
pinned its files rechecks the watermark when it finishes and fails with
`Compacted` if the watermark passed it.

Physical removal happens in compaction
([14-storage.md](14-storage.md#garbage-collection)).

## Rationale and Rejected Alternatives

**Log indexes as versions.** A log index needs no clock and
is dense, so change streams number every write. It names nothing across
ranges, so it cannot express a cross-range snapshot or a cross-range
transaction, and it loses meaning when ranges merge. Timestamps replace it as
the version, and the log index stays the replication position.

**Publishing visibility at the last applied entry.** A store that publishes one
`applied` version refuses any version that does not exceed it. With
cross-range transactions applied after later local writes, that rule either
rejects valid entries or exposes a snapshot that is still missing a write.
Publishing by resolved timestamp is the smallest correct rule.

**Folding in the applier for events.** The applier could read each
mutated key, with a cache for hot keys, and emit folded values itself. That
puts a read back on the one serial path every write crosses, for every write
whether or not anything watches the key, and a cache miss stalls the range.

**Blind writes for every mutation.** Treating append-if-fits as blind would
make a folded read differ from sequential application, as the counterexample
above shows.

**Blocking every read behind any pending transaction.** Simpler than condition
2 of the resolved timestamp, but one slow participant would stall every read
of the range. Blocking only overlapping keys confines the cost to the keys
that are actually uncertain.

**Counting entries for retention.** Compacting history older than a fixed
number of log entries is simple. The number means a different length of
time on every range, and it bounds no reader's snapshot. A retention in time,
plus explicit protection for longer reads, gives every reader a guarantee it
can state.

**Collecting the oldest running read from every replica.** The leader could
gather each replica's oldest pinned snapshot and stay below it. A report can
be stale by the time the watermark entry applies, so a newly pinned read on a
follower could lose its versions. Retention in time needs no reports, and the
registrations that remain are in the log.

## Tests

| Invariant | Model test | Fault injection | History check |
|---|---|---|---|
| One timestamp per write | A Hegel model drives random transactions, and every version a transaction wrote carries its timestamp on every engine. | None. | Elle list-append across ranges finds no G1a or G1b anomaly. |
| Visibility | The model replays the history from scratch at every read, at exact timestamp boundaries, with tombstones and recreated keys. A mutant that reads `< s` instead of `<= s` must fail. | None. | Elle finds no G1c anomaly. |
| Final answers | Reads at random `s` on random replicas, before and after pending transactions resolve, match the model and never change. A mutant that serves `s` with `closed < s` must fail. | Partition a participant while followers serve reads. `always("an answer at s never changes")` and `sometimes("read waited for a pending transaction")`. | Elle with real-time edges finds no stale read. |
| Timestamp order | Admissions arrive out of timestamp order on 3 replicas, and digests at equal applied index match a serial reference in timestamp order. A mutant that applies deferred entries early must fail. | Kill and restart replicas between admission and outcome. `always("digests match at equal applied index")`. | Elle finds no G2 cycle. |
| Whole transactions | Multi-range reads at random `s` see each cross-range transaction on all its ranges or none. | Crash a coordinator after admission. `always("applied anywhere implies admitted everywhere")`. | Elle finds no read skew across ranges. |
| No resurrection | Compaction at random watermarks keeps every read at or above the watermark equal to the model. Mutants that drop the anchor, or keep a tombstone anchor and drop its key's older value, must fail. | Advance the watermark while reads and change streams run. `always("no read at or above w changed")`. | None. |
| Folding is invisible | A Hegel model draws random sequences of puts, tombstones and deltas of mixed mutations and widths, splits them at random points, folds the pieces in random compaction groupings at random watermarks, and checks every read at or above the watermark, including version counts and create timestamps, against sequential application. A planted mutation that is not associative, such as append-if-fits marked blind, must fail it. | Compact under load while change streams run. `always("a stream's folded value equals a read at its timestamp")`. | Elle list-append with atomic adds finds no lost update. |
| Range deletes | A Hegel model runs random workloads twice, once with range tombstones and once with a per-key tombstone for every live key in the span, and both give identical reads at every revision, including after garbage collection with pinned reads and after range splits. A mutant that hides versions at or above `t` must fail. | Large deletes run concurrently with writes into the span, watches, compaction and snapshots. `always("no read at s >= t sees a pre-t version of a deleted key")`, `always("reads at s < t see the pre-t versions")`, `always("replica digests match at equal applied index")` and `always("each watch sees the delete event exactly once")`. | Elle list-append with range deletes finds no G1 or G2 anomaly. |
| Tombstone elision | The Hegel model elides every tombstone the rule allows, at apply, at flush and in compaction, and compares against a model that keeps every tombstone. Reads at every revision at or above the watermark, and every pinned read, are identical. A mutant that drops a key created and deleted in one memtable while the delete is above the watermark must fail a read between the two versions. | Delete keys that were never written, and keys created and deleted between flushes, while reads, pins and compaction run. `always("an elided tombstone changes no read")`. | Elle list-append finds no resurrected value. |
| Monotonic watermark | A read below the watermark fails with `Compacted` and never returns data. | Restart replicas and change leaders while the watermark advances. `always("watermark never decreases")`. | None. |

## References

- D. P. Reed, "Naming and Synchronization in a Decentralized Computer
  System", MIT, 1978.
- P. A. Bernstein and N. Goodman, "Multiversion Concurrency Control: Theory
  and Algorithms", ACM TODS 8(4), 1983.

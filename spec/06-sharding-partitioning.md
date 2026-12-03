# Sharding and Placement

BasisDB partitions physical dialects into ranges. Each range is one
Raft-replicated state machine with an explicit placement policy.

Local mode starts with one range and one replica. Distributed mode adds ranges
and replicas without changing transaction semantics.

## Range Descriptor

```text
Range {
    id
    physical_dialect
    start
    end
    raft_group
    replicas
    generation
    placement_policy
}
```

`[start, end)` is interpreted by the named physical dialect. A row-key span,
object-extent span, and columnar partition need not share one encoding.

For each dialect namespace, live range descriptors must be exhaustive and
non-overlapping.

## Replication

Each distributed range has an independent Raft group. A committed command is
applied in the same order on every replica.

Local mode uses a one-replica group. It may remove network hops, but it retains
the same log and state-machine invariants.

## Ownership and Fencing

One replica coordinates writes for a range. Ownership is fenced by the Raft
term and a monotonically increasing lease sequence.

```text
Lease {
    range_id
    replica_id
    raft_term
    sequence
}
```

Timeout measurement uses a monotonic clock. A bounded UTC interval is used only
when a lease protocol needs a real-time proof.

A stale owner cannot commit after a newer fence is durable. A read at a
timestamp requires the replica to have resolved that timestamp
([01-mvcc.md](01-mvcc.md#resolved-timestamps)).

## Who Decides

Ownership of a key changes only through an entry committed in the log of a
range that owns it. A range refuses a request for a key outside the span its
own committed state gives it, whatever a cached route says. The range
directory is an index of those decisions, published after each commits, so a
stale directory can delay a request but never misroute a write.

A range that must learn another range's decision asks that range, which
answers only from committed entries. To answer a decision it has not yet
committed, it first commits the opposite decision, so the answer can never
change.

| Change | Decided in | Crosses groups |
|---|---|---|
| Split | the splitting range's log | no |
| Move | the moving range's log, as a membership change | no |
| Merge | the left range's log, after the right range's fence | yes |

## Splits

A split is one entry in the splitting range's log, `Split { at, id, generation }`.
Applying it at index `i`:

1. The range's span becomes `[start, at)` and its generation advances.
2. A child range with the new `id` takes `[at, end)` at the same generation. It
   starts as its own Raft group on the same replicas, from a snapshot manifest
   the parent writes at `i`
   ([14-storage.md](14-storage.md#snapshots-are-manifests)), so no data is
   copied.
3. Each child keeps the parent's closed timestamp and watermark, and every
   pending transaction that touches its span
   ([08-transactions.md](08-transactions.md#failure-cases)). A transaction
   that touches both children is pending on both, and both answer to its
   identity.

Any key is a valid boundary, since every row, document and index entry is one
key ([07-sql-kv-unification.md](07-sql-kv-unification.md#the-catalog)). The
leader proposes a split when the range's data passes a size threshold, 512 MiB
by default, at the median key of its files. The admin RPC `SplitRange` splits
at a given key, for tests and for splitting ahead of a bulk load.

## Moves

A move changes where a range's replicas run, never what the range owns, so it
is a membership change in the range's own log
([10-consensus.md](10-consensus.md#membership-changes)):

1. Add a learner on the destination node. It installs the latest snapshot
   manifest and catches up from the log.
2. Promote the learner to voter.
3. Remove the replica it replaces.

A range never drops below its replica count, and moves one replica at a time.
The rebalancer moves replicas toward the nodes holding the fewest, within
placement policy, so a node that joins fills up. A move does not change the
range's generation, and clients find the new leader through the refusal that
names it.

## Merges

A merge joins a range `R` into its left neighbor `L`. Both run in different Raft
groups, so the right range votes and the left range decides:

1. **Colocate.** Moves place a replica of `R` beside every replica of `L`, and
   `R`'s membership stays fixed until the merge ends.
2. **Fence.** `R` commits a write fence for merge `m` at index `i`. Writes
   ordered after the fence are refused at apply, and reads continue. The fence
   is `R`'s vote.
3. **Decide.** `L` commits `Merge { m, right, fence_index }`. Applying it, each
   replica of `L` absorbs `R`'s snapshot manifest at `i` from the replica beside
   it, waiting until that replica has applied through `i`. `L`'s span becomes
   `[L.start, R.end)` and its generation advances. It takes the larger closed
   timestamp and `R`'s pending transactions.
4. **Retire.** `R` asks `L` for the decision. If `Merge { m }` committed, `R`
   retires, and its replicas are collected once no manifest names their files.
   If `L` committed `AbortMerge { m }` first, `R` releases its fence and serves
   again.

`Merge { m }` and `AbortMerge { m }` share one log, so whichever commits first
decides, and applying the other is a no-op. A merge is proposed when two
neighbors together hold less than half the split threshold and share a
placement policy.

## Range Directory

Range 0 holds the directory: one descriptor per range under `meta/`, keyed by
the range's exclusive end key, with the unbounded last range at the end. A
change publishes its new descriptors after its decision commits, comparing
the previous generation so two changes to one range cannot both publish.

Nodes and clients cache descriptors. A keyed request carries
`basisdb-range: <id>/<generation>`. A range whose committed generation or span
differs refuses it before proposing anything, with the current descriptor, and
the caller refreshes and retries the same idempotent operation.

One directory range serves up to about 100,000 ranges, so with the default
split threshold a cluster holds about 50 TB. Past that, range 0 splits into
metadata ranges and a root range indexes them, keyed by end key the same way,
so no key changes.

## Placement Policy

Placement constraints describe:

- replica count;
- required and prohibited regions;
- failure-domain separation;
- preferred leader locality;
- data residency;
- storage and hardware class;
- physical-engine capability.

Hard constraints fail when the cluster cannot satisfy them. Preferences may
affect cost without weakening a hard constraint.

The planner lowers locality requirements from Placement IR into range
descriptors. Operators can inspect the resulting decision.

## Transaction Routing

A single-range transaction commits through one Raft group. A cross-range
transaction uses the distributed protocol in
[08-transactions.md](08-transactions.md).

Range movement and splitting preserve transaction identity. A request routed
across a generation change either reaches the authoritative range or returns a
typed retry result. Children inherit the parent's closed timestamp, watermark
and pending transactions
([08-transactions.md](08-transactions.md#failure-cases)).

## Follower Reads

A follower serves a snapshot only when:

1. it has applied an entry that closes the snapshot's timestamp;
2. no pending transaction below that timestamp writes the keys it reads;
3. the requested schema and projections are available;
4. placement policy permits serving from that replica.

Geographic proximity is not a consistency proof.

## Hotspots

BasisDB can respond to a hotspot by:

- splitting at a measured boundary;
- moving the leader;
- adding replicas for safe reads;
- selecting a different physical projection;
- applying admission control;
- requesting an explicit repartitioning change.

The system reports which action it selected and why.

## Properties

| Invariant | Property | Where | Status |
|---|---|---|---|
| Who decides | Every key has exactly one owning range at every revision | cluster driver | pending |
| Splits | A split loses and duplicates no key | `basisdb-node` property | pending |
| Merges | A merge either completes or leaves both ranges serving | cluster driver | pending |
| Range Directory | A stale route is refused, never served | cluster driver | pending |

## Tests

Placement tests cover:

- exhaustive, non-overlapping ranges;
- split and merge during reads and writes;
- stale generation fencing;
- leader and replica movement;
- directory loss and recovery;
- hard locality and residency constraints;
- follower closed-timestamp enforcement;
- cross-range transactions during topology changes;
- local one-replica recovery.

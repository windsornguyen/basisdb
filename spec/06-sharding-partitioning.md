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
committed, an unfenced range first commits the opposite decision, so the
answer can never change. A fenced range refuses with a retryable error until
its fence ends.

| Change | Decided in | Crosses groups |
|---|---|---|
| Split | the splitting range's log | no |
| Move | the moving range's log, as a membership change | no |
| Merge | the left range's log, after the right range's fence | yes |

## Splits

A split is one entry in the splitting range's log, `Split { at, id, generation }`.
The leader takes the child's `id` from a counter in range 0 before proposing.
Applying the entry at index `i` checks that the range is not fenced, that
`start < at < end`, that `generation` is one more than the range's own, and
that the range holds no pending transaction and no deferred entry. Any failed
check makes the entry a no-op. Before proposing a split and until it commits,
the leader refuses new admissions with a retryable error, so pending work
drains instead of racing the split. A pending transaction decides
within one commit round and a deferred entry applies once the pending
transactions ahead of it decide, so draining takes about one round plus
commit-wait. A range under constant cross-range load splits only in such a gap.
When the checks pass:

1. The range's span becomes `[start, at)` and its generation becomes
   `generation`.
2. A child range with the new `id` takes `[at, end)` at the same generation.
   A replica in the parent's membership at `i` publishes its private level-0
   runs and sealed memtable at `i` as shared objects
   ([14-storage.md](14-storage.md#snapshots-are-manifests)). Those published
   level-0 objects, and any inherited level-0 objects already matched by log
   span, stay matched by log span in shared compaction
   ([14-storage.md](14-storage.md#shared-compaction)), using their parent span
   through `i` in the parent and the child's bootstrap span `(0, 1]` in the
   child, while higher-level shared objects keep their identical content hashes
   across replicas. If the replica holds no tombstone covering its replica id
   for the child and holds no durable manifest for the child yet, it first
   writes the child's first durable manifest at Raft index `1`, term `1` from
   those objects, so the sweeper sees the child's objects named by the child
   member before the parent moves on. It then writes the parent's durable
   manifest at `i`, recording the unpublished split (child id and `i`), and
   starts the child as its own Raft group on the parent's membership at `i` if
   not already running or tombstoned, keeping any durable Raft term and vote an
   uninitialized replica of the child has already persisted. No replica of the
   parent publishes a snapshot at or past `i` or truncates its log through `i`
   until the child has committed an entry in its own log, proving a quorum of
   the child holds a durable manifest. A replica not in the parent's membership
   at `i` updates only the parent's span and generation and creates no child. No
   data is copied, and no private file is shared between two ranges. On restart,
   a replica boots every range with a durable manifest not covered by a
   tombstone, and replays the split when its parent manifest predates `i`.
3. Each child keeps the parent's closed timestamp, watermark, protected
   timestamps, sessions, decided outcomes and merge decisions.

Each member in a range's configuration carries `(replica_id, slot, incarnation)`,
and every move or rollback rejoin assigns a higher `replica_id` than any
previous replica of the range, with manifests and private runs stored under
that `replica_id` ([14-storage.md](14-storage.md#layout)). A replica that leaves
a range writes a durable tombstone for `(range_id, replica_id)` blocking that
replica id and any lower one, so no restart, stale message or replayed split
recreates the removed replica while a later move or rollback rejoin can still
add a new replica with a higher id on the same node. A replica whose range
retires writes a durable range-level tombstone for `range_id`, blocking every
replica of that range permanently. A node that receives a Raft message
addressed to `(replica_id, slot, incarnation)` for its current `(slot,
incarnation)` for a replica it does not host, and holds no tombstone covering
`(range_id, replica_id)`, writes a durable tombstone covering every lower
replica id of that range, retires any local replica with a lower id, and
creates an uninitialized replica for `replica_id` at index `0`, term `0`. That
uninitialized replica never starts an election until it holds a durable
manifest, votes only for candidates with last log index at least `1`, and
installs a snapshot from the leader. A replica that installs the parent's
snapshot past `i` after the child commits joins the child this way, so a
lagging replica still catches up to the child. Session ids are unique across
the cluster, so a session copied into both children never collides with
another.

The leader proposes a split when the range's data passes a size threshold,
512 MiB by default, at the median key of its files, or of its memtable when it
has no files. When a tenant boundary lies near the median, the split takes the
nearest one, so a growing tenant ends up in ranges of its own. Any key is a valid boundary, since every row, document and index
entry is one key ([07-sql-kv-unification.md](07-sql-kv-unification.md#the-catalog)).
The admin RPC `SplitRange` splits at a given key, for tests and for splitting
ahead of a bulk load.

## Moves

A move changes where a range's replicas run, never what the range owns, so it
is a membership change in the range's own log
([10-consensus.md](10-consensus.md#membership-changes)):

1. Add a learner on the destination node with a higher `replica_id` than any
   previous replica of the range. It installs the latest snapshot
   manifest and catches up from the log. A learner that fails to catch up is
   removed.
2. Promote the learner to voter.
3. Remove the replica it replaces, transferring leadership first when that
   replica leads.

A range never drops below its replica count, and moves one replica at a time.
The rebalancer moves replicas toward the nodes holding the fewest, within
placement policy, so a node that joins fills up. A move does not change the
range's generation, and clients find the new leader through the refusal that
names it.

## Merges

A merge joins a range `R` into its left neighbor `L`. Both run in different Raft
groups, so the right range votes and the left range decides:

1. **Prepare.** Both leaders refuse new admissions with a retryable error
   until the merge ends, and the merge proceeds once both ranges hold no
   pending transaction or deferred entry. `R` finishes any membership change and keeps its
   membership fixed until the merge ends.
2. **Fence.** `R` commits
   `Fence { m, generation, left, left_start, left_generation }` at index `i`,
   recording `L`'s id, `L.start` and `L`'s generation. It applies only if `R`
   is not already fenced, its generation equals `generation`, and it holds no
   pending transaction or deferred entry. Otherwise it is a no-op. While
   fenced, `R` applies nothing except `FenceRelease { m }`. Every other entry,
   including writes, transaction admissions, watermark advances,
   protected-timestamp registrations, splits and merge decisions, is a no-op
   that refuses with a retryable error, leaving `R`'s state and closed
   timestamp at their values at `i`, the fence's timestamp. It serves reads at
   or below that timestamp, answers `Status` queries whose outcome is already
   committed at or before `i`, and answers only merge decisions committed at or
   before `i`. Applying `FenceRelease { m }` when `R` is fenced for `m` ends
   the fence and advances the closed timestamp to the release entry's
   timestamp. Otherwise it is a no-op. The fence is `R`'s vote. `R`'s leader
   then writes a snapshot manifest of shared files at `i` with a
   create-if-absent write, reusing the existing snapshot manifest at `i` if an
   earlier leader or snapshot already wrote one.
3. **Decide.** `L` commits
   `Merge { m, left, generation: left_generation + 1, right, manifest }` at an
   entry timestamp above `R`'s closed timestamp at `i`. If `L` is itself
   fenced, the entry is a no-op that refuses with a retryable error, and `R`
   retries once `L`'s fence ends. That wait cannot cycle because merges always
   point left and the first range has no left neighbor. If `L` already holds a
   decision for `m`, the entry is a no-op. Otherwise applying it records
   `AbortMerge { m }` instead if `L`'s id is not `left`, if `L.end` is not
   `R.start`, if `generation` is not one more than `L`'s own, if `L` holds a
   pending transaction or deferred entry, or if the two watermarks differ.
   Otherwise each replica of `L` seals and flushes its memtable and absorbs
   `R`'s manifest into a durable manifest at the `Merge` entry, with `R`'s
   absorbed files matched by content hash in shared compaction rather than by
   `L`'s log span. `L`'s span becomes `[L.start, R.end)`, its generation
   advances, its closed timestamp becomes the entry's timestamp, and it takes
   the union of both ranges' protected timestamps, decided outcomes and merge
   decisions. A session present in both keeps the higher sequence and its
   reply. A transaction decides once, so the union never holds two outcomes for
   one transaction.
4. **Retire.** `R` asks `left` for the decision, or the range now owning
   `left_start` once `left` has itself merged away, since that range inherited
   `left`'s decisions. If `Merge { m }` committed, `R` retires once every
   current member of `L` has a durable manifest at or past the `Merge` entry,
   or `L` has itself retired, which occurs only after `L`'s own merge absorbed
   a snapshot at or past `Merge { m }`. Until then `R`'s snapshot manifest
   stays published, so its shared objects stay named. Its files are collected
   once no manifest names them. If `AbortMerge { m }` committed first, `R`
   commits `FenceRelease { m }` and serves again.

`Merge { m }` and `AbortMerge { m }` share one log, so whichever commits first
decides, and applying the other is a no-op. A range keeps every merge decision for
its lifetime, carried through its own splits and merges, so a delayed
`Merge { m }` always finds the earlier `AbortMerge { m }`. Decisions are a
few bytes each, and merges are rare. A merge is proposed when two neighbors together hold less than
half the split threshold, share a placement policy and have equal watermarks.
The leader of the range with the lower watermark raises it first, when no
protected timestamp holds it down.

Requiring drained ranges keeps every pending transaction inside one range for
its whole life, so no split or merge ever divides, joins or reroutes one. The
cost is that a range under constant cross-range load splits or merges only
between transactions, and new admissions retry for that moment.

## Range Directory

Range 0 is the metadata group. It owns no user keys, so user splits never
move it, and it holds the directory: one descriptor per user range, keyed by
the range's exclusive end key, with the unbounded last range at the end. Each
descriptor carries the range's id, its generation and the log index of its
latest membership change. A range starts its next split, merge or move only
after range 0 holds the descriptors of its previous one (and, for a split
child, its initial descriptor with membership index `1`), so changes publish
in the order they were decided. A change publishes its descriptors in one
range 0 transaction after its decision commits (and, for a split, after the
child has committed an entry in its own log), and the range's leader resends
it until it lands, recording the unpublished change in the range's manifest
until range 0 commits it so a new leader can resend it after log truncation:

- A split compares the parent's id and previous generation.
- A merge compares both ranges' ids and previous generations, replaces them
  with the merged descriptor, and keeps a record mapping `R`'s id to its
  span, so a status query addressed to `R` reaches the ranges that now own
  that span.
- A move compares the range's id and generation, and replaces the replica
  set only if its membership index is newer.

Nodes and clients cache descriptors. A keyed request carries
`basisdb-range: <id>/<generation>`. A range checks it against its own
committed span and generation before proposing and again at apply, and a read
checks again after it resolves its timestamp. On a mismatch it refuses with
its current descriptor, or both children's after a split, and the caller
refreshes and retries. A write or admission refused on a mismatch resolves its
attempt through status before starting a new one
([08-transactions.md](08-transactions.md#identity-and-retries)).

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

A range's replica count is odd, 3 by default. A cluster with fewer nodes
than the count places every range on all of its nodes, and a range tolerates
the failure of fewer than half its replicas. One node is local mode: one
replica, with the same log and invariants. Two nodes keep every range on both
nodes, which is safe but tolerates no failure, so losing either node stops
writes until it returns. `bdb status` warns when any range tolerates no
failure.

The planner lowers locality requirements from Placement IR into range
descriptors. Operators can inspect the resulting decision.

## Transaction Routing

A single-range transaction commits through one Raft group. A cross-range
transaction uses the distributed protocol in
[08-transactions.md](08-transactions.md).

Range movement and splitting preserve transaction identity. A request routed
across a generation change either reaches the authoritative range or returns a
typed retry result. Children and merged ranges inherit the transaction state
listed in [Splits](#splits) and [Merges](#merges).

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
| Moves | A move keeps every acknowledged key readable and the range reachable | cluster driver | pending |
| Splits | No split or merge applies while its range holds a pending transaction | cluster driver | pending |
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

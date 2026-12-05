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

## Splits and Merges

Ranges split when size, load, or recovery cost exceeds policy. A split:

1. chooses a boundary valid for the physical dialect;
2. records child descriptors and generations transactionally;
3. transfers state through snapshots or shared immutable files;
4. activates routing only after both children can serve;
5. retires the parent after stale requests are fenced.

Adjacent ranges may merge when their placement and physical formats are
compatible. The merge has the same atomic routing requirement.

BasisDB does not silently rewrite keys to spread a hotspot. Salting or
repartitioning changes access behavior and requires an explicit schema or
placement decision.

## Range Directory

The range directory maps a physical-dialect key to its current range
descriptor. Directory records are versioned, replicated metadata.

Clients and nodes may cache records. A stale route returns the current
generation and destination. The caller retries the same idempotent operation.

Directory availability must not depend on one unreplicated process. The root
metadata set remains small and strongly replicated.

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

## Gateways

Every node is a gateway, and there is no separate router tier. Any node
accepts a client connection on any protocol and coordinates its requests.
The gateway finds each key's range in its cached copy of the range directory,
sends the request to that range's leader, and on a stale route refreshes and
retries ([Range Directory](#range-directory)). It coordinates cross-range
transactions ([Transaction Routing](#transaction-routing)), serves snapshot
reads from the nearest replica that may serve them once it has resolved their
timestamp ([Follower Reads](#follower-reads)), and merges multi-range scans
in key order. Nodes are interchangeable, so clients reach any of them through DNS or
a plain layer-4 load balancer, and leader and replica balancing spread the
work behind them ([Hotspots](#hotspots)).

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

Size splits keep ranges small but do not follow load. Three mechanisms spread
load, and each reports what it did and why.

**Load-based splits.** Each range leader counts requests and CPU time per
second over a 10-second decaying window, and keeps a reservoir sample of 20
request keys. When a range stays above its load threshold for 10 seconds, the
leader proposes a split through the ordinary split path, which drains the
range first. When the range holds more than one tenant, it splits at the
tenant boundary that isolates the busiest tenant. Otherwise it picks the
sampled key that best balances requests on its two sides, counting a request
that spans the key as a cost. A key that carries most of the load alone
cannot be split, so the leader reports it as a hot key instead. Range 0 and
other metadata ranges split by size only. Two neighbors split for load merge back
only after their combined load stays below half the threshold for 5
minutes, so splits do not flap.

**Leader and replica balancing.** Leadership moves from a node whose leader
load exceeds the cluster mean by 10 percent to another replica of the same
range. New and moved replicas go to the less loaded of two nodes drawn at
random from those that placement allows. Two random choices keep the most
loaded node within `O(log log n)` of the mean, where one random choice leaves
it at `O(log n / log log n)`, and avoid every balancer sending work to the
same least loaded node. When a node is lost, each of its replicas is
placed again on its own by the same rule, among the surviving nodes its
range's placement allows, and a range with no allowed node reports a
placement failure. Placing each replica independently keeps the move count
linear and the load bound unchanged under node losses.

**Hash-sharded keys.** A key that grows with time, such as a timestamp, a
serial id or a `uuid_v7()`, sends every insert to the last range of its
table, and no split fixes that. BasisDB never salts keys silently. A table
or index declared `USING HASH (buckets = n)`, 16 by default and recorded in
its description, adds a bucket right after its row or index prefix in each
typed key tuple, `(tenant, 2, id, 0, bucket, primary key...)` for a table and
`(tenant, 2, id, index id, bucket, index key...)` for an index
([07-sql-kv-unification.md](07-sql-kv-unification.md#the-catalog)), so the
tenant, dataset and row or index prefixes stay intact. The bucket is the
xxHash64, modulo `n`, of the encoded primary key for a table, or of the
indexed columns alone for an index, so an equality read on the indexed
columns finds its bucket. Inserts spread over `n` buckets. A point read
computes its bucket, and a range scan reads all `n` buckets and merges them
in primary-key or index-key order.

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

## References

- Y. Azar, A. Z. Broder, A. R. Karlin and E. Upfal, "Balanced Allocations",
  SIAM Journal on Computing 29(1), 1999.
- H. Kaplan, S. Sapir and U. Stemmer, "Load Balancing Under Adaptive Bin
  Deletions", APPROX/RANDOM 2026.

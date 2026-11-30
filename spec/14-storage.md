# Storage, Durability, and Machines That Sleep

A node's memory is a cache and its local disk is not a durability boundary.
The replicated log is the database. State is materialized from the log into
storage that outlives any one machine. This document states that design, the
problems it removes, and the systems it borrows from.

## The Problem

The first implementation keeps every key and value in each replica's memory.
Its Raft snapshot is the whole state written as one file on the serving node
and streamed to a lagging peer. Three limits follow:

- Data size is capped by the smallest replica's memory.
- Snapshot cost grows with data size and competes with the apply path.
- Catch-up copies the whole dataset across the network from a peer.

Dedalus Machines add a fourth. A Machine restored from its last epoch rolls its
filesystem back past writes it already made. Raft assumes stable storage: a
node never forgets its term, its vote, or a log entry it acknowledged. A node
that forgets can vote twice in one term and elect two leaders.

## Principles

### The log is the database

Aurora sends only redo log records across the network and materializes pages
in storage, with no checkpoints on the writer (Verbitski et al., SIGMOD 2017,
§3.2). DSQL makes a journal write the commit point and states that storage
nodes do not sync to disk (Brooker et al., arXiv 2607.13276, §5). Neon commits
when a quorum of safekeepers acknowledges the WAL record and rebuilds any lost
pageserver from WAL and object storage.

BasisDB's commit point is the Raft log. Everything else, including in-memory
state, snapshots and sorted files, is a materialization of a log prefix that
can be rebuilt.

### Snapshots live in object storage and never stall serving

MemoryDB never snapshots on a serving node. An ephemeral process restores the
last snapshot from S3, replays the log to a recorded tail, writes a new
snapshot, and uploads it. Serving throughput and latency stay flat
(Taleb et al., SIGMOD-Companion 2024, §4.2.2 and §6.2.2). Snapshots are
verified before use by a running checksum of the log prefix they cover and a
rehearsal restore (§7.2.1).

BasisDB takes the same shape:

- A snapshot is the state at one log index, read through MVCC at that version.
  The applier keeps applying while the snapshot is written.
- Snapshots are written to object storage under the range's prefix and named
  by index. A snapshot records the checksum of the log prefix it covers.
- A Raft `InstallSnapshot` carries a reference to a snapshot object, not its
  bytes. A lagging or new replica restores from object storage and replays the
  log tail. No peer streams data to it, as in MemoryDB's restore path (§4.2.1)
  and DynamoDB's log-based recovery (Elhemali et al., USENIX ATC 2022, §5.1).

### Data larger than memory is a log-structured merge tree

The in-memory MVCC keyspace orders `(key, version)` with the newest version
first. That is the memtable of a log-structured merge tree. Sealed memtables
flush to immutable sorted files with the same ordering, as CockroachDB and
TiKV store MVCC versions in Pebble and RocksDB. Sorted files live on object
storage. A snapshot then becomes a manifest, the list of files plus a log
index. SlateDB implements this design in Rust on object storage, with
metadata-only checkpoints that pin one manifest. It is the first candidate to
adopt before writing our own.

### Fence with epochs, not leases

Aurora fences an old writer by changing the volume epoch in a write quorum
rather than waiting for a lease to expire (Verbitski et al., SIGMOD 2018,
§2.4). SlateDB fences an old writer by raising `writer_epoch` with a
conditional write to object storage. MemoryDB lets only a replica that has seen
the latest log entry append the next leadership entry, so stale replicas are
fenced by construction (§4.1.2).

BasisDB applies this to Machines that roll back. Each node takes an
incarnation number from a counter in object storage, updated only with
conditional writes. Object storage does not roll back when the Machine does.
A node that cannot prove its local state is current rejoins the cluster as a
new member with a higher incarnation, and Raft's membership change retires the
old identity. The rule follows the recovery problem posed by Michael, Ports
et al., "Recovering Shared Objects Without Stable Storage" (DISC 2017): a
recovering replica must not act on state it cannot prove is current.

A node whose counter object does not exist has never voted, because object
storage does not roll back. It creates the object at incarnation 1 and boots
normally, so a fresh cluster forms without any rejoin.

A graceful sleep records a digest of the node's Raft state in the counter
object. The next boot consumes that proof with one conditional write and
resumes as the same member. A second boot from the same epoch finds the proof
consumed and rejoins as a new member.

A rejoining node never opens its old state as Raft state, and never deletes
it at boot. It moves the old state aside as `stale-<incarnation>` and removes
it only after its new identity becomes a voter. If a majority of members
restart without proof, the cluster stays down rather than elect two leaders,
and every node keeps its stale state for operator recovery with
`bdb recover --force-new-cluster`.

### Compute sleeps, the log stays small and awake

DSQL query processors hold no durable state. They are restored from a
memory snapshot taken once after boot, and a failure aborts only the
in-flight transaction (§3). Neon suspends idle compute and resumes in a few
hundred milliseconds, with cold buffers. Aurora Serverless v2 declined to
scale to zero because a cold buffer pool hurts the returning customer
(Barnhart et al., PVLDB 17(12) 2024, §2.2).

BasisDB separates the two tiers. Query execution, including SQL and columnar
scans, is stateless and may sleep. The replicated log and its storage are
small and stay resident. A whole cluster may still sleep gracefully, since
each node resumes through the epoch proof above.

## Reads

DSQL storage blocks a read until it has applied up to the read timestamp, and
read-only transactions never abort (§4). BasisDB reads the same way. A read at
revision `r` waits until the replica has applied `r`. The default revision is
the read index, which makes the read linearizable. Reads below the
garbage-collection watermark fail with a typed error rather than return an
older value.

## Limits

DSQL bounds a transaction to 3,000 rows and 10 MiB and rejects reads older
than five minutes (§8.1 and §5.3). BasisDB states its limits as numbers and
refuses requests past them with typed errors. The leader checks each limit at
admission, before a request enters the log. Applied entries always apply, so
replicas whose configuration differs never diverge.

- A transaction carries at most 1,024 operations and 256 KiB of keys and
  values. The encoded entry then fits one 2 MiB Raft message.
- `[storage] max_store_bytes` caps the key and value bytes of every version
  the store holds, including retained history and deleted data, until sorted
  files land. Deletes and compaction are always admitted, so a full store can
  recover. Nodes in one cluster share one limit.
- A read or watch below the retained history fails with `Compacted`.

## Testing

DSQL checks its protocols in TLA+ and P, runs deterministic simulation with
turmoil, injects faults in production, and differentially tests SQL against
Aurora PostgreSQL (§6). MemoryDB checks linearizability with Porcupine
(§7.2.2.2). BasisDB keeps its Raft simulator and fault-injection runs, and adds:

- An epoch-rollback rule in the simulator, with a mutation that disables the
  incarnation check and must produce two leaders in one term.
- A harness fault that restores a node's data directory from an older copy.
- Snapshot verification by log-prefix checksum and rehearsal restore.
- Differential SQL tests against PostgreSQL for the SQL dialect.

## Order of Work

1. Incarnations and member replacement, so Machines that roll back are safe.
2. Recovery after a majority of members restart without stable state. No
   quorum of current members remains, so the cluster refuses writes, and each
   such node keeps the state it could not prove current in
   `stale-<incarnation>` under its data directory. `bdb recover
   --force-new-cluster`, run on one stopped node, keeps the most advanced of
   its live and stale states by last log term and index, as etcd's
   `--force-new-cluster` does. It appends a configuration naming only that
   node at a new incarnation, which the counter object vouches for, and warns
   that writes acknowledged after that state's last entry may be lost. The
   other nodes then rejoin as new incarnations.
3. Snapshots at a version, written in the background with no apply pause.
4. Snapshots in object storage, with `InstallSnapshot` carrying a reference.
5. Sorted files on object storage behind the MVCC keyspace, evaluating SlateDB
   first.
6. A journal interface behind the Raft log, so a conditional-append log in
   object storage can replace replicated local disks where that is cheaper.

## References

- Brooker et al., "Aurora DSQL: Scalable, Multi-Region OLTP", arXiv 2607.13276.
- Taleb et al., "Amazon MemoryDB: A Fast and Durable Memory-First Cloud
  Database", SIGMOD-Companion 2024.
- Verbitski et al., "Amazon Aurora: Design Considerations for High Throughput
  Cloud-Native Relational Databases", SIGMOD 2017.
- Verbitski et al., "Amazon Aurora: On Avoiding Distributed Consensus for
  I/Os, Commits, and Membership Changes", SIGMOD 2018.
- Elhemali et al., "Amazon DynamoDB: A Scalable, Predictably Performant, and
  Fully Managed NoSQL Database Service", USENIX ATC 2022.
- Barnhart et al., "Resource Management in Aurora Serverless", PVLDB 17(12),
  2024.
- Michael, Ports et al., "Recovering Shared Objects Without Stable Storage",
  DISC 2017.
- Neon architecture documentation, neon.tech.
- SlateDB design documentation, slatedb.io.

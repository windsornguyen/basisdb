# Answered Questions

BasisDB answers hard design questions with a few primitives. The right
primitives make the standard design almost no extra work. Each answer below
names the prior art and takes one of these forms:

- **Falls out.** The answer is a composition of primitives BasisDB already
  has, and it is at least as simple and as fast as the prior art.
- **Borrowed.** The prior art is close to optimal, so BasisDB copies its
  design and names, and the primitives only replace the parts that assumed
  another system.

An answer marked **Direction** names the approach and its hard parts, and the
linked spec carries the protocol once it is designed. This spec never
carries a protocol itself.

When a question has no answer from the primitives, the missing piece becomes a
primitive, not a special case. Each answer ends with its trade-offs, stated as
the question a reader should ask and its answer.

## Primitives

| Primitive | Guarantee | Spec |
|---|---|---|
| One log decides | A fact is true once one Raft group commits it. Another party learns it by asking that group, which answers only from committed entries, and an undecided question is first decided by committing the opposite answer | [10-consensus.md](10-consensus.md), [06-sharding-partitioning.md](06-sharding-partitioning.md#who-decides) |
| Compare at a version | A transaction commits only if what it read is unchanged since its snapshot | [08-transactions.md](08-transactions.md) |
| Manifest | A snapshot is a small list of shared, immutable files, so copying state costs one object | [14-storage.md](14-storage.md#snapshots-are-manifests) |
| Generation | A version number on a shape, and a request carrying an older one is refused | [06-sharding-partitioning.md](06-sharding-partitioning.md#range-directory) |
| Change feed | Every committed change to a key range since a revision, in order | [01-mvcc.md](01-mvcc.md#change-streams) |
| Envelope key | Each file has its own data key, wrapped by a key-encryption key | [14-storage.md](14-storage.md#encryption-at-rest) |
| Lease | A record with an expiry timestamp, renewed by its holder through one log and expired through that log once real time, as bounded clocks prove it, passes the expiry | [01-mvcc.md](01-mvcc.md#garbage-collection), [02-timestamps.md](02-timestamps.md), [06-sharding-partitioning.md](06-sharding-partitioning.md#ownership-and-fencing) |

## How does a range split, move or merge?

**Falls out** of one log, the manifest and the generation. Prior art: range
splits and merges in CockroachDB and TiKV.

A split is one entry in the splitting range's log, a move is a membership
change, and a merge is decided in the left range's log after the right range
fences itself. A child starts from its parent's manifest, and a merged range
absorbs its neighbor's manifest, so nothing is copied ([06-sharding-partitioning.md](06-sharding-partitioning.md)).

*Why not let the directory decide who owns a key?* The directory would become
a second authority, and a range acting on a stale cache could accept a write
for keys it no longer owns. The range's own committed span decides, and the
directory only routes.

*What does a merge cost that a split does not?* A round between two groups:
the right range's fence is a vote, and it stays fenced until it learns the
left range's decision.

*Why must a range drain before it splits or merges?* A pending transaction
then never spans a topology change, so none is divided, joined or rerouted,
while children and merged ranges still keep decided outcomes and timestamps.
The cost is a moment of refused admissions, which coordinators resolve and
retry.

## How does a transaction larger than one log entry commit?

**Direction, borrowed.** Prior art: Percolator's provisional writes and
primary lock, and CockroachDB's write intents and transaction records.

Writes stage as intents in each range, each naming one transaction record,
and the record's range decides the outcome by one log, as every other
decision in BasisDB is made. Spec 08's [Intents](08-transactions.md#intents)
section lists the requirements, and it will carry the protocol. Its hard
parts: how a reader that meets an intent learns the outcome without waiting
forever on a dead coordinator, how compares on keys a transaction never
wrote stay serializable, and how the closed timestamp and watermark treat an
unresolved intent.

*Why not keep buffering writes at the coordinator?* The commit entry must
then hold the whole write set, and a `COPY` of millions of rows does not fit
in one log entry.

*Does every reader pay for intents?* Only a reader that meets one. An intent
sorts at its timestamp in the same keyspace, before any resolved version at
that timestamp, so a read's seek finds it with no second lookup
([14-storage.md](14-storage.md#keys)).

*How does a reader tell a dead coordinator from a slow one?* The transaction
record is a lease: it carries an expiry timestamp the coordinator renews, and
once the record's leader sees `now().earliest` pass it, a reader may commit
`Aborted` into an undecided record.

## How does an index build while writes continue?

**Borrowed** lifecycle, with the fence falling out of compare at a version.
Prior art: online, asynchronous schema change in F1.

F1 moves an index through delete-only, write-only and public, backfilling while write-only, and
uses schema leases so no two live servers are more than one state apart.
BasisDB keeps the lifecycle and backfill of
[11-indexes-schema.md](11-indexes-schema.md#online-backfill), where a backfill
entry carries its source version so a newer write or delete always wins, and
a unique index validates before it becomes readable. It replaces the leases:
every statement compares the table's description at the version it read
([16-sql.md](16-sql.md#statements)), and each lifecycle step rewrites the
description, so a write planned under the previous step fails its compare.
Exactly one step is live for writers.

*What does dropping the leases cost?* Each lifecycle step fails the table's
in-flight writes once. A single statement reruns on its own, and a
transaction inside `BEGIN` returns `40001` to its client. F1 lets two steps
coexist to avoid that, at the price of wall-clock bounds. An index changes
step a handful of times in its life.

*Does comparing the description make it a hot key?* Not while the table and
its description share one range: ordinary statements only read and compare
it, so it causes no conflicts until a schema change. Once a table spans
ranges, the description's range joins every write as a participant
([08-transactions.md](08-transactions.md#cross-range-transactions)). Keeping
that cost off large tables is open: each range could hold a copy of its
table's description, renewed as a lease, so a schema change rewrites every
copy instead.

## How do nodes of two releases share a cluster?

**Borrowed.** Prior art: the cluster version of CockroachDB and etcd, and
Kafka's `metadata.version`.

Raft makes replicas agree on the order of entries, not that every binary can
read them. Log commands and snapshots carry their encoding's version
([10-consensus.md](10-consensus.md#upgrades)), so old data stays readable.
One key in range 0 holds the cluster version, which decides when a new
encoding may first be written: a node whose binary is older refuses to
start, and the version advances, through one log, once every node reports a
binary that reads the new encoding.

*Why not let each writer pick the newest encoding it knows?* A replica on the
old release would meet a command it cannot apply, and skipping it would make
replicas diverge.

*What can never change this way?* An encoding already written must stay
readable by every later release, since old files outlive the upgrade.

## How is data encrypted at rest?

**Borrowed.** Prior art: envelope encryption in managed databases, which keep
data keys wrapped by a key in a key management service, and SQLCipher's
passphrase-derived keys for embedded databases.

Encryption is on by default. Each file has a fresh data key wrapped by a
key-encryption key from a key file, a passphrase or a key service, and every
frame is authenticated
([14-storage.md](14-storage.md#encryption-at-rest)).

*Is it ready for quantum computers?* Data is sealed with AES-256, which a
quantum computer weakens at most to the strength of a 128-bit key. RSA and
elliptic-curve keys are what quantum computers break, so BasisDB never seals
data with them. Every connection that crosses machines, node to node, client
to node and node to a key service, uses a hybrid post-quantum key exchange,
which protects recorded traffic. Certificates stay classical until
post-quantum signatures are available.

*What does it cost?* A 16-byte tag per frame, and no common operation waits
more than a millisecond on cryptography, except opening a passphrase store
and a key service's round trip per data key.

## How are tenants isolated in storage?

**Falls out** of tenant-first keys, envelope keys and placement. Prior art:
tenant prefixes in multi-tenant databases, and per-tenant keys.

Every tenant key starts with its tenant
([07-sql-kv-unification.md](07-sql-kv-unification.md#the-catalog)), so a
tenant's data is contiguous. Small tenants share ranges under the cluster's
key, and a growing tenant splits into ranges of its own at its tenant
boundaries ([06-sharding-partitioning.md](06-sharding-partitioning.md#splits)).
A range that holds one tenant seals every file it writes under that tenant's
key ([14-storage.md](14-storage.md#encryption-at-rest)).

Erasing a tenant takes four steps:

1. Split the tenant into ranges of its own at its tenant boundaries.
2. Compact those ranges so every file they name is sealed under the tenant's
   key.
3. Delete the tenant's data and retire its ranges, so no live range, manifest
   or sweeper needs the key, and wait for the log segments holding its writes
   to truncate.
4. Destroy the tenant's key.

Every file and manifest sealed under the tenant's key, including the tenant's
ranges in any backup taken after step 2, becomes unreadable at once.
Pre-split shared files are sealed under the cluster's key, and neighbor
ranges still name them until compaction replaces those files. Any backup
taken before step 2, or while another range still names those files, pins
them and keeps that pre-split data readable under the cluster's key until
backup retention deletes the backup.

*Why not a key per record?* Wrapping a key per record costs a lookup and a
tag on every value. A key per range costs one wrap per file, and isolating a
tenant at its boundaries costs at most two splits.

## How does a database branch, and merge back?

**Falls out** for branching, from the manifest. **Direction** for merging
back, which needs intents. Prior art: Neon's copy-on-write timelines, and
three-way merges in Git.

A branch at timestamp `s` starts from its source's manifests, reads the
source's versions at or below `s` only, and takes writes in its own ranges,
so it copies no data. The source keeps its history since `s` through a
protected timestamp ([01-mvcc.md](01-mvcc.md#garbage-collection)).

Merging back is one long transaction that started at `s`. It applies the
branch's writes and compares every key and key range the branch read or
wrote as unchanged on the source since `s`, as an interactive transaction
does ([08-transactions.md](08-transactions.md#interactive-transactions)).
Rows, index entries, catalog entries and the ranges a constraint check scans
are all keys and key ranges, so a unique index, a foreign key or a schema
change made on either side conflicts, and the merge reports it instead of
overwriting. The branch keeps that read set as it commits, and the merge
runs through intents, since a branch's changes rarely fit one log entry.

*Why not combine both sides' edits to one key?* A value has a type but no
merge function, so combining edits would invent data. The conflict goes back
to the user.

## How does a session hold a lock that dies with it?

**Falls out** of bounded time and one log, fenced by compare at a version.
Prior art: Chubby's sessions and sequencers, and etcd's leases.

Compares replace locks for data, but an application's advisory lock must
outlive one transaction and end when its client dies. Only time tells a dead
client from a slow one, so a lock is a lease: a record with an expiry
timestamp, renewed through the range's log while the client's session stays
alive. Once the leader's `now().earliest` passes the expiry, it proposes the
expiry as a log entry, so every replica removes the lock at the same index,
and a session node stops serving the lease once its own `now().latest`
passes the expiry ([02-timestamps.md](02-timestamps.md)). Clients have no
bounded clocks, and a request delayed after that check can still land past
the expiry, so the lock alone is advisory. Preventing overlap takes comparing
the lock's key at its create timestamp in BasisDB, or passing that create
timestamp as a fencing token to an external system, as Chubby's sequencers do.
The same record shape tells a reader that an intent's coordinator is dead.

*Why not keep the lock until the client releases it?* A crashed client never
releases it, and the lock blocks every other client forever.

## References

- D. Peng and F. Dabek, "Large-scale Incremental Processing Using Distributed
  Transactions and Notifications", OSDI 2010.
- R. Taft et al., "CockroachDB: The Resilient Geo-Distributed SQL Database",
  SIGMOD 2020.
- I. Rae et al., "Online, Asynchronous Schema Change in F1", VLDB 2013.
- M. Burrows, "The Chubby Lock Service for Loosely-Coupled Distributed
  Systems", OSDI 2006.
- Neon, "Deep dive into Neon storage engine",
  <https://neon.com/blog/get-page-at-lsn>.
- Cockroach Labs, "Parallel Commits",
  <https://www.cockroachlabs.com/blog/parallel-commits/>.

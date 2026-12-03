# Answered Questions

BasisDB answers hard design questions with a few primitives. Each answer
below names the prior art and takes one of two forms:

- **Falls out.** The answer is a composition of primitives BasisDB already
  has, and it is at least as simple and as fast as the prior art.
- **Borrowed.** The prior art is close to optimal, so BasisDB copies its
  design and names, and the primitives only replace the parts that assumed
  another system.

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
| Lease | A record that ends when its holder stops renewing it | not yet specified |

## How does a range split, move or merge?

**Falls out** of one log, the manifest and the generation. Prior art: range
splits and merges in CockroachDB and TiKV.

A split is one entry in the splitting range's log, a move is a membership
change, and a merge is decided in the left range's log after the right range
fences itself. Children and absorbed ranges start from manifests, so nothing
is copied ([06-sharding-partitioning.md](06-sharding-partitioning.md)).

*Why not let the directory decide who owns a key?* The directory would become
a second authority, and a range acting on a stale cache could accept a write
for keys it no longer owns. The range's own committed span decides, and the
directory only routes.

*What does a merge cost that a split does not?* A round between two groups:
the right range's fence is a vote, and it stays fenced until it learns the
left range's decision.

## How does a transaction larger than one log entry commit?

**Borrowed**, with its decision rule falling out of one log. Prior art:
Percolator's provisional writes and primary lock, and CockroachDB's write
intents and transaction records.

Writes stage as intents in each range, each naming one transaction record.
Committing writes the record once. A reader that meets an intent below its
snapshot asks the record, using the status query of
[08-transactions.md](08-transactions.md#failure-cases). If the record is
undecided and its holder has stopped renewing it, the reader commits
`Aborted` into the record first, the same rule a merge uses. Spec 08's
[Intents](08-transactions.md#intents) section carries the protocol.

*Why not keep buffering writes at the coordinator?* The commit entry must
then hold the whole write set, and a `COPY` of millions of rows does not fit
in one log entry.

*Does every reader pay for intents?* Only a reader that meets one. An intent
sorts before its key's versions, so finding one costs no second lookup
([14-storage.md](14-storage.md#keys)).

*How does a reader tell a dead coordinator from a slow one?* It cannot
without time, so the record carries a lease, the one primitive this answer
adds.

## How does an index build while writes continue?

**Borrowed** lifecycle, with the fence falling out of compare at a version.
Prior art: online, asynchronous schema change in F1.

F1 moves an index through delete-only, write-only, backfill and public, and
uses schema leases so no two live servers are more than one state apart.
BasisDB keeps the states
([11-indexes-schema.md](11-indexes-schema.md#online-backfill)) and drops the
leases: every statement compares the table's description at the version it
read ([16-sql.md](16-sql.md#statements)), and each state step rewrites the
description. A write planned under the previous state fails its compare and
reruns under the new one, so exactly one state is live for writers. The
backfill scans at the fence timestamp and writes each entry only if it is
absent, and writes after the fence maintain the index themselves.

*What does dropping the leases cost?* Each state step makes the table's
in-flight writes rerun once. F1 lets two states coexist to avoid that, at the
price of wall-clock bounds. An index changes state a handful of times in its
life, so a few reruns cost less than a lease protocol.

*Does comparing the description make it a hot key?* It is read and compared,
never written, by ordinary statements, so it causes no conflicts until a
schema change.

## How do nodes of two releases share a cluster?

**Borrowed.** Prior art: the cluster version of CockroachDB and etcd, and
Kafka's `metadata.version`.

Raft makes replicas agree on the order of entries, not that every binary can
read them. One key in range 0 holds the cluster version. A node whose binary
is older than it refuses to start. A new entry kind or file format is written
only once the cluster version reaches it, and the version advances, through
one log, once every node reports a binary that supports it.

*Why not put a version on every message and file?* Every reader would then
branch on versions forever. One gate means each format has exactly one
moment from which it may appear.

*What can never change this way?* A format already written must stay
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
data with them, and uses a hybrid post-quantum key exchange wherever a key
crosses machines.

*What does it cost?* A 16-byte tag per frame, and encryption at memory speed
on processors with AES instructions.

## How are tenants isolated in storage?

**Falls out** of envelope keys and placement. Prior art: per-tenant keys in
multi-tenant databases.

A tenant's data lives only in its own ranges, since a tenant boundary is a
range boundary and merges never cross one. A tenant's key wraps the data keys
of its ranges' files, and each log record is sealed under its range's key, so
destroying a tenant's key makes all of its data unreadable.

*Why not a key per record?* Wrapping a key per record costs a lookup and a
tag on every value. A key per file costs one wrap per file.

## How does a database branch, and merge back?

**Falls out** of the manifest, compare at a version and the change feed.
Prior art: Neon's copy-on-write timelines, and three-way merges in Git.

A branch at timestamp `s` starts from its source's manifests at `s`, so it
copies no data, and it takes writes in its own ranges. Merging it back is one
transaction: it applies the branch's changes since `s`, read from the change
feed, and compares each changed key on the source as unchanged since `s`. A
key changed on both sides fails the compare and is reported as a conflict.
The transaction is large, so it runs through intents.

*Why not combine both sides' edits to one key?* A value has a type but no
merge function, so combining edits would invent data. The conflict goes back
to the user.

*What keeps the source's old data alive for the branch?* A branch registers a
protected timestamp at `s` ([01-mvcc.md](01-mvcc.md#garbage-collection)), and
files are deleted only once no manifest names them.

## How does a session hold a lock that dies with it?

**Missing primitive.** Prior art: Chubby's sessions and etcd's leases.

Compares replace locks for data, but an application's advisory lock must
outlive one transaction and end when its client dies. Only time tells a dead
client from a slow one, so this needs the lease primitive: a record its
holder renews, and keys attached to it vanish when it lapses. The same lease
tells a reader that an intent's coordinator is dead.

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

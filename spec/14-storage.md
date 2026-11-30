# Storage and Durability

The Raft log is the only write-ahead log. Every physical engine materializes a
prefix of that log into immutable files, and one manifest per range replica
names the files, the applied index and the range's timestamps. Files live in
object storage. Apart from the Raft log, local disk and RAM hold only caches.

Status: implemented are the Raft log in a local segmented write-ahead log, an
in-memory MVCC store, whole-state snapshot files streamed to lagging peers,
incarnations for machines that roll back, and forced recovery of a cluster.
The engines, the manifest, snapshots as manifests and shared compaction are
targets.

## Invariants

1. **One write-ahead log.** An entry is durable exactly when the committed
   Raft log holds it. No engine keeps a log of its own, and no engine write
   makes durable anything the log does not hold.
2. **Rebuildable state.** Every file is a deterministic function of a log
   prefix and the files it replaced. Replaying the log from a manifest's
   applied index reproduces the replica's state.
3. **Atomic manifest.** A replica's durable state is exactly one manifest. A
   swap replaces it whole, and a crash leaves either the old or the new one.
4. **Manifest before truncation.** A replica truncates its log through index
   `i` only after a durable manifest has applied `i`.
5. **Immutable files.** A file never changes once a manifest names it. A
   shared object's name is the SHA-256 of its content.
6. **Reachable files stay.** A file or blob is deleted only when no live
   manifest, snapshot, backup or unapplied log entry can name it.
7. **Fencing by path.** A replica writes only under a path that names its
   incarnation.
8. **Key order.** Stored keys sort by user key ascending, then timestamp
   descending, then kind.
9. **Provable currency.** A node never acts on Raft state it cannot prove is
   current.

## The Log Is the Write-Ahead Log

A range commits an entry when a quorum of its replicas has written it to the
Raft log on local disk and synced it. That is the commit point. Ranges on one
node may share one physical log file so that one sync covers many ranges. Each
range's log stays logically separate, with its own indexes and truncation.

Applying an entry writes the range's memtable in RAM and syncs nothing. A
crash loses the memtable, and replay from the manifest's applied index
rebuilds it.

A value larger than the blob threshold never enters the log. The proposer
uploads it as a content-addressed blob first, and the entry carries a
pointer: the blob's SHA-256 and its length. The blob threshold is configured
per cluster, starting at 32 KiB, and benchmarks set the default.

## Engines

Each range materializes the same log through one or more physical engines:

- **Sorted runs** hold rows, key-value pairs and documents. A memtable seals
  into level-0 runs, and compaction merges them into larger levels.
- **Columnar segments** hold analytical projections. Each row carries its
  commit timestamp, and deletes are recorded as timestamped delete marks, so a
  scan at `s` applies the visibility rule of
  [01-mvcc.md](01-mvcc.md#visibility). A columnar engine may lag the log and
  declares its applied index.
- **Blobs** hold large values and object bytes, addressed by content.

Each engine owns its file format, its read path and its compaction. The
manifest alone decides which files exist.

## Keys

A stored key for the sorted-run engine is:

```text
stored_key = escape(user_key) || 0x00 0x00
          || be64(u64::MAX - revision)
          || kind
```

- `escape` replaces every `0x00` byte of the user key with `0x00 0xFF` and
  copies every other byte.
- `0x00 0x00` terminates the escaped key.
- `revision` is the commit timestamp as one integer
  ([02-timestamps.md](02-timestamps.md#the-revision)), and `be64` is its
  fixed-width big-endian encoding.
- `kind` is one byte: `0x01` intent, `0x02` value, `0x03` tombstone, `0x04`
  delta. Other values are reserved and fail decoding with a corruption error.

The suffix after the terminator is always 9 bytes. The user-key prefix of a
stored key is everything except its last 9 bytes, and filters index that
prefix.

**Point read at `s`.** Seek to the first stored key at or after
`escape(k) || 0x00 0x00 || be64(u64::MAX - s) || 0x00`. If that key starts with
`escape(k) || 0x00 0x00`, it is the newest version of `k` at or below `s`.
Otherwise `k` has no version at or below `s`.

**Scan of `[a, b)` at `s`.** Iterate stored keys in
`[escape(a) || 0x00 0x00, escape(b) || 0x00 0x00)`, keeping the first version
at or below `s` of each user key.

### Why the encoding is sufficient

1. **The escaped key is prefix-free.** Inside an escaped key every `0x00` is
   followed by `0xFF`, so `0x00 0x00` occurs only as the terminator. No
   escaped key is a proper prefix of another.
2. **Byte order equals user-key order.** Compare the escaped forms of two keys
   at their first differing user-key byte. Two non-zero bytes compare as
   themselves. `0x00` against a non-zero byte `b` compares `0x00 0xFF` against
   `b`, and `0x00 < b`. When one key ends first, its terminator `0x00 0x00`
   meets either a non-zero byte, which is larger, or an escaped zero `0x00
   0xFF`, which is larger at its second byte. Every case agrees with byte
   order on the user keys, with the shorter key first.
3. **The suffix never decides between two keys.** By 1 and 2, two different
   user keys differ inside their escaped forms or terminators, before any
   suffix byte.
4. **Newest first.** A fixed-width big-endian unsigned integer compares
   bytewise as a number, and subtracting from the maximum inverts its order.
   Plain integer order of revisions is timestamp order, so a key's versions
   sort from the newest timestamp to the oldest. The logical counter is the
   low bits of the same integer, so ties within a microsecond, and the carry
   into the next microsecond at logical 4,095, need no separate field or
   case.
5. **Kind never reorders versions.** Within a range a key has at most one
   version per timestamp, except an intent and its resolved version in intent
   mode, where the intent sorts first so readers find it.
6. **Scans are contiguous.** Every stored key of a user key in `[a, b)` sorts
   at or after `escape(a) || 0x00 0x00` and before `escape(b) || 0x00 0x00`, by
   1 through 3.

Without escaping, the suffix breaks order. The inverted revision of any
assignable timestamp starts with a byte above `0x00`, today `0x99`. The key
`a` then encodes as `0x61 0x99 ...`, which sorts after the key `a\0` at `0x61
0x00 ...`, although `a` precedes `a\0`.

User keys are at most 1,280 bytes, the longest namespaced key the API admits,
so a stored key is at most 2,571 bytes. Dialects and tables order their keys
above this layer ([07-sql-kv-unification.md](07-sql-kv-unification.md)).

## Values

A stored value starts with a format byte, then depends on the kind:

- A **value** holds a metadata flag, then either exact metadata, the create
  revision (8 bytes, uninverted big-endian) and the version count (unsigned
  LEB128), or nothing for relative metadata. A payload tag and the payload
  follow. The tag selects inline bytes, an encoded document, or a blob pointer
  of a 32-byte SHA-256 and an unsigned LEB128 length.
- A **tombstone** holds nothing after the format byte.
- A **delta** holds the mutation, the width, the operand, and the number of
  writes it folds, an unsigned LEB128 that is 1 for a single delta.
- An **intent** is reserved for the intent mode.

The mod timestamp is the version's own timestamp in the key, so it is not
repeated.

## Blind Deltas

A blind write ([01-mvcc.md](01-mvcc.md#blind-deltas)) inserts a delta, or a
value with relative metadata, into the memtable at its timestamp. The applier
performs no point lookup, so a hot counter costs one memtable insert per
write and never waits on a cold read.

**Reads.** A point read at `s` seeks as before. If the first version is a
delta or carries relative metadata, the read steps to older versions of the
key until it reaches a value with exact metadata, a tombstone, or the key's
end, then folds upward in timestamp order. Seeks across levels already visit
each key's versions newest first, so folding costs the steps through the
chain and no extra seek.

**Compaction.** Folding follows the rule in
[01-mvcc.md](01-mvcc.md#blind-deltas):

- Versions at or below the watermark fold into one. With the key's base in
  the inputs, the result is the anchor, a full value with exact metadata or
  nothing. Without it, adjacent matching deltas fold into one delta whose
  write count is their sum, and the versions in older files stay.
- Above the watermark, a delta whose base is in the inputs may become the full
  value it folds to, at the same timestamp. Every timestamp stays.

Flushes never fold, so replicas' level-0 runs stay identical. A delta chain
above the watermark grows with writes between compactions, so the leader
counts chain lengths in each output and compacts a key range early when a
chain passes the configured bound.

**Indexes.** Secondary and inverted indexes over schemaless documents are
maintained the same way. A document write emits blind postings: an add for
each path and value it writes, and a remove for each path and value the
write itself names as replaced. A posting is a delta whose count folds by
addition, so indexing every path of every document costs no read on the
applier. A write that does not name the values it replaces leaves their
postings in place. Every posting carries the version of the document that
wrote it, a reader drops a posting whose version is not the document's newest
at its snapshot, and compaction drops such postings below the watermark. Index
lifecycle is in [11-indexes-schema.md](11-indexes-schema.md).

## Flushes

Flush boundaries are log entries. The leader proposes a flush entry when its
memtable passes the size threshold, and a follower under memory pressure asks
the leader for one. Every replica seals its memtable at that entry, so every
replica's level-0 runs cover the same log spans and hold the same versions.

A replica writes each sealed memtable as a private level-0 run covering the
log span `(a, b]`, uploads it under its own path, and swaps its manifest to
name it with applied index `b`. It may then truncate its log through `b`,
keeping whatever Raft still needs for lagging peers.

Flushes keep every version. Garbage collection happens in compaction.

## The Manifest

```rust
struct Manifest {
    format: u32,
    range: RangeId,
    generation: Generation,
    span: KeySpan,
    slot: Slot,
    incarnation: Incarnation,
    /// One more than the manifest it replaced.
    sequence: u64,
    applied_index: LogIndex,
    applied_term: Term,
    /// A running checksum of every applied entry.
    log_checksum: [u8; 32],
    membership: Configuration,
    /// The timestamp of the last applied entry.
    closed: Revision,
    watermark: Revision,
    protected: Vec<Protection>,
    /// Pending, deferred and decided transactions (08-transactions.md).
    transactions: FileRef,
    sessions: FileRef,
    sorted_runs: Vec<FileRef>,
    columnar: Vec<FileRef>,
}

struct FileRef {
    /// A path under this replica, or a shared object's SHA-256.
    location: Location,
    bytes: u64,
    sha256: [u8; 32],
    level: u8,
    /// The keys the range reads from it, which may be narrower than its content.
    keys: KeySpan,
    timestamps: (Revision, Revision),
    log_span: (LogIndex, LogIndex),
    /// Blobs its versions point to.
    blobs: Option<FileRef>,
}
```

**Swapping.** Manifests are immutable objects at
`manifests/<sequence>` under the replica's path. A `CURRENT` object names the
current one. A swap writes the new manifest, then replaces `CURRENT` with a
conditional write that succeeds only if `CURRENT` still names the previous
sequence. A crash before the swap leaves the old manifest current and the new
one unreferenced. A failed conditional write means another writer holds this
incarnation's path, and the replica stops with a fencing error.

**Narrow key spans.** A file reference may cover fewer keys than the file
holds. A split gives each child references to the parent's files with the
child's span, so a split copies no data.

## Snapshots Are Manifests

A snapshot at index `i` is a manifest at applied index `i` whose files are all
shared objects.

1. The leader publishes its private runs as shared objects by content and
   writes a snapshot manifest under the range's `snapshots/` path.
2. `InstallSnapshot` carries the snapshot manifest's location and SHA-256,
   never file bytes.
3. The receiver checks the checksum, writes a manifest for its own slot and
   incarnation naming the same shared objects, and replays the log from
   `i + 1`. No peer streams data to it, and nothing on the serving path pauses.

A snapshot manifest also serves new replicas, replica moves and backups. A
backup pins its snapshot manifest ([01-mvcc.md](01-mvcc.md#garbage-collection)).

## Shared Compaction

Each replica flushes its own level-0 runs. The leader compacts:

1. It merges level-0 runs over a log span `(a, b]` and any higher-level files
   they overlap, applies the anchor rule and folds deltas at the range's
   current watermark ([Blind Deltas](#blind-deltas)), and uploads the
   outputs as shared objects.
2. It proposes a compaction entry naming the replaced log span, the replaced
   shared files, the outputs with their metadata, and the watermark used.
3. Every replica applying the entry swaps its manifest: it drops its own runs
   inside `(a, b]` and the replaced shared files, and names the outputs. A
   replica that has not yet flushed through `b` applies the swap after it
   does.

Flush boundaries are identical on every replica, so the outputs hold exactly
the versions each replica's own runs held, minus what the watermark removes.
Outputs whose entry never commits are unreferenced and swept. A new leader
drops an unfinished compaction and starts its own. The leader may run
compaction in a separate worker, because only the entry it proposes matters.

## Layout

```text
<root>/<cluster>/incarnations/<slot>
<root>/<cluster>/objects/<sha256>
<root>/<cluster>/ranges/<range>/snapshots/<index>-<term>
<root>/<cluster>/ranges/<range>/replicas/<slot>-<incarnation>/CURRENT
<root>/<cluster>/ranges/<range>/replicas/<slot>-<incarnation>/manifests/<sequence>
<root>/<cluster>/ranges/<range>/replicas/<slot>-<incarnation>/runs/<first>-<last>
```

Shared objects live once per cluster, so a split, a move or a snapshot shares
them across ranges. A replica that rejoins under a new incarnation writes a
new path and never shares private files with the state it retired. A stale
writer of an old incarnation can write only into a path no live member reads.
Two writers of one shared object write identical bytes.

## Caches

RAM holds the memtable, decoded blocks and filters. Local disk holds the Raft
log and cached copies of files. Any cached file may be evicted at any time,
and a read that misses fetches from object storage. A replica opening a
range fetches its manifest, index blocks and filters first, so later point
reads touch at most one data block per level.

Every file read checks its SHA-256 or block checksums. A mismatch is a typed
corruption error. BasisDB never skips a corrupt file.

## Garbage Collection

**Versions.** Leader compaction applies the anchor rule at the watermark
recorded in the compaction entry, which never exceeds the range's replicated
watermark ([01-mvcc.md](01-mvcc.md#garbage-collection)).

**Running reads.** A replica keeps the files a running read uses until the
read finishes, even after a swap retires them.

**Private files.** A replica deletes its own files once its current manifest
no longer names them and no running read holds them.

**Shared objects.** A cluster sweeper marks every object named by the
current manifest of every member, by every snapshot and backup manifest, and
by every file's blob list. It deletes an unmarked object only when it is older
than the grace period and every member's durable manifest has applied the
entry that retired it. A lagging member therefore never loses an object its
next entry adopts. Removed members do not count. The grace period covers
uploads whose entries have not yet committed.

## Recovery

A replica boots from its `CURRENT` manifest. It loads its transaction state
and sessions, opens files lazily, and replays committed entries after the
applied index. A replica whose local state cannot be proven current follows
the incarnation rules below and installs a snapshot manifest under its new
identity.

## Machines That Roll Back

Machines restored from an older disk image forget writes they already made.
Raft assumes stable storage: a node never forgets its term, its vote, or an
entry it acknowledged. A node that forgets can vote twice in one term and help
elect two leaders.

Status: implemented.

- Each node takes an incarnation from a counter object in object storage,
  changed only by conditional writes. Object storage does not roll back with
  the machine.
- A node whose counter object does not exist has never voted. It creates the
  object at incarnation 1 and boots normally, so a new cluster forms without
  a rejoin.
- A graceful shutdown records a digest of the node's Raft state in the counter
  object. The next boot consumes that proof with one conditional write and
  resumes as the same member. A second boot from the same image finds the
  proof consumed.
- A node that cannot prove its state current rejoins as a new member with a
  higher incarnation, and a membership change retires the old identity. It
  moves its old state aside as `stale-<incarnation>` and deletes it only after
  its new identity becomes a voter.
- If a majority of members restart without proof, the range refuses writes
  rather than risk two leaders. `bdb recover --force-new-cluster`, run on one
  stopped node, keeps the most advanced of its live and stale states by last
  log term and index, appends a configuration naming only that node at a new
  incarnation, and warns that writes acknowledged after that state's last
  entry may be lost. The other nodes then rejoin as new incarnations.

Manifests in object storage shrink that loss: a member that restarts without
proof still finds its last flushed state intact.

## Limits

BasisDB states its limits as numbers and refuses requests past them with
typed errors. The leader checks each limit before a request enters the log.
Applied entries always apply, so replicas whose configuration differs never
diverge.

- A transaction carries at most 1,024 operations and 256 KiB of keys and
  inline values. Blob pointers count by their size, not their blob's.
- `[storage] max_store_bytes` caps the bytes of every version the in-memory
  store holds. Once sorted runs land it caps the memtable instead. Deletes,
  compaction and flushes are always admitted, so a full store can recover.
- A read or change stream below the watermark fails with `Compacted`.

## Order of Work

1. Versions become timestamps, with `closed` and the transaction state in the
   log, and entries in a binary encoding, before any file format exists.
2. The manifest, with snapshots written in the background at an applied index.
3. Sorted runs in object storage, flushed per replica at flush entries.
4. Shared compaction and snapshots as manifests, with `InstallSnapshot`
   carrying a reference.
5. Blind deltas for qualifying mutations, folded by reads and compaction.
6. Blobs for large values.
7. Columnar segments under the manifest.
8. A journal interface behind the Raft log, so a conditional-append log in
   object storage can replace replicated local disks for ranges that sleep or
   write rarely.

## Rationale and Rejected Alternatives

**An engine with its own write-ahead log.** Two logs mean two durability
points, two recovery procedures and every write synced twice. The Raft log
already orders and persists every entry.

**A general-purpose storage library with its own manifest and fencing.** It
would bring a second authority for which files exist, a second writer fence
and its own garbage collection, each of which must agree with Raft and MVCC.
BasisDB may reuse such a library's file format and block cache, never its
manifest.

**Whole-state snapshots streamed between peers.** Implemented today. Cost
grows with the data, the snapshot competes with the apply path, and a lagging
peer copies everything across the network. A manifest of shared objects costs
one small object.

**Every replica compacting every level.** Triples compaction CPU and object
writes, and replicas' files differ physically, so nothing can be shared or
handed to a new replica.

**The leader writing every file, flushes included.** Followers would download
data they already hold in memory, and the leader would carry every range's
write bandwidth. Private flushes cost nothing to share, and only the large,
long-lived levels are worth sharing.

**Flushing at any index, tagging each version with its log index.** Lets a
replica flush whenever it likes and split runs at any index, at 8 bytes per
version. Flush entries cost one tiny entry per flush and keep runs aligned.

**The log itself in object storage.** A conditional append to object storage
takes tens of milliseconds per commit, and the fast tiers live in one zone. It
fits ranges that sleep or write rarely, so it stays a later journal behind the
log interface.

**Other key layouts.** Length-prefixed keys break order across keys of
different lengths. A timestamp before the key breaks key-ordered scans.
Uninverted timestamps make a point read seek past every newer version.
Variable-width timestamps break byte order. A separate keyspace for intents
costs a second lookup on every read.

## Tests

| Invariant | Model test | Fault injection | History check |
|---|---|---|---|
| One write-ahead log | A Hegel state machine drives writes, flushes, compactions, crashes and reopens against a model of every version. A reopened store equals the model at its manifest's applied index, and replay reaches the committed state. A mutant that acknowledges before the log commits must lose a write. | Kill nodes at every sync and upload boundary. `always("an acknowledged write survives restart")`. | Elle list-append finds no lost write. |
| Rebuildable state | Metamorphic runs: one operation log under different memtable sizes, run sizes, compaction policies and cache sizes returns identical answers. | `always("replica digests match at equal applied index")`. | None. |
| Atomic manifest | An object-storage wrapper fails, delays or stops any request. `CURRENT` always names a complete manifest. A mutant that swaps `CURRENT` before uploading its files must fail. | Object storage under faults in its own container. `sometimes("swap lost to a crash")`. | None. |
| Manifest before truncation | A mutant that truncates before the manifest is durable must lose entries on reopen. | Crash between truncation and upload. `always("no applied entry is missing after restart")`. | Elle finds no lost write. |
| Immutable files | Every read verifies SHA-256. A flipped byte fails with a corruption error. | Corrupt a cached file on disk. `always("corruption is reported, never served")`. | None. |
| Reachable files stay | Sweeps run against compactions, snapshot installs and lagging followers. A mutant that ignores lagging members must delete an object a follower later needs. | `always("no manifest names a missing object")` and `sometimes("a lagging follower adopted a compaction")`. | None. |
| Fencing by path | Two writers of one incarnation race on `CURRENT`, and exactly one wins. | Restore a node's data directory from an older copy. The simulator mutant that disables the incarnation check must elect two leaders in one term. `always("one leader per term")`. | Elle finds no anomaly across rollbacks. |
| Blind deltas | The model of 01-mvcc.md runs against the engine: random puts, tombstones and deltas, flushed and compacted in random groupings across levels, read at every timestamp at or above the watermark, equal sequential application. A planted append-if-fits marked blind, and a compaction that folds above the watermark, must each fail. | `always("a blind write performs no read on the applier")`, checked by counting store lookups per applied entry. | Elle list-append with atomic adds finds no lost update. |
| Key order | Random keys with `0x00` and `0xFF` bytes, prefixes of one another, and boundary revisions, including logical 4,095 and its carry into the next microsecond, sort as `(key, revision descending, kind)` and round-trip. A mutant without escaping must fail. | None. | None. |
| Provable currency | Boot from a consumed proof rejoins under a new incarnation. | Antithesis restores machines from old images. `always("no node votes twice in one term")`. | Jepsen register and CAS workloads stay linearizable. |

## References

- P. O'Neil, E. Cheng, D. Gawlick and E. O'Neil, "The Log-Structured
  Merge-Tree (LSM-Tree)", Acta Informatica 33(4), 1996.
- L. Lu, T. S. Pillai, A. C. Arpaci-Dusseau and R. H. Arpaci-Dusseau,
  "WiscKey: Separating Keys from Values in SSD-Conscious Storage", FAST 2016.
- A. Verbitski et al., "Amazon Aurora: Design Considerations for High
  Throughput Cloud-Native Relational Databases", SIGMOD 2017.
- S. Taleb et al., "Amazon MemoryDB: A Fast and Durable Memory-First Cloud
  Database", SIGMOD-Companion 2024.
- E. Michael, D. R. K. Ports et al., "Recovering Shared Objects Without Stable
  Storage", DISC 2017.

# Storage and Durability

The Raft log is the only write-ahead log. Every physical engine materializes a
prefix of that log into immutable files, and one manifest per range replica
names the files, the applied index and the range's timestamps. Files live in
object storage. Apart from the Raft log, local disk and RAM hold only caches.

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
   shared object's name is the SHA-256 of its stored bytes.
6. **Reachable files stay.** A file or blob is deleted only when no live
   manifest, snapshot, backup or unapplied log entry can name it.
7. **Fencing by path.** A replica writes only under a path that names its
   incarnation.
8. **Key order.** Stored keys sort by user key ascending, then timestamp
   descending, then kind.
9. **Provable currency.** A node never acts on Raft state it cannot prove is
   current.

## The Log Is the Write-Ahead Log

An entry commits when a quorum of replicas has synced it to the Raft log on
local disk. Ranges on one node may share one physical log file, so one sync
covers many, while each range's log keeps its own indexes and truncation.
Applying an entry writes the memtable in RAM and syncs nothing, and a crash
rebuilds the memtable by replay from the manifest's applied index.

The Raft log sits behind a journal interface, so a range that sleeps or
writes rarely may log to object storage with conditional appends instead.

A value larger than the blob threshold, 32 KiB until benchmarks set it, never
enters the log. The proposer uploads it as a content-addressed blob first,
and the entry carries its SHA-256, its 16-byte file id and its length.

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
   into the next microsecond at logical 2,047, need no separate field or
   case. This holds for every u64, so it holds for every revision below
   2^63.
5. **Kind never reorders versions.** Within a range a key has at most one
   version per timestamp, except an intent and its resolved version in intent
   mode, where the intent sorts first so readers find it.
6. **Scans are contiguous.** Every stored key of a user key in `[a, b)` sorts
   at or after `escape(a) || 0x00 0x00` and before `escape(b) || 0x00 0x00`, by
   1 through 3.

Without escaping, the suffix breaks order. Every revision is below 2^63, so
its inverted form is at least 2^63 and starts with a byte of at least `0x80`,
`0xCC` for revisions in 2026. The key `a` then encodes as `0x61 0xCC ...`, which sorts after
the key `a\0` at `0x61 0x00 ...`, although `a` precedes `a\0`. The same bound
means a suffix never begins with `0x00`.

User keys are at most 1,280 bytes, the longest namespaced key the API admits,
so a stored key is at most 2,571 bytes. Dialects and tables order their keys
above this layer ([07-sql-kv-unification.md](07-sql-kv-unification.md)).

## Values

A stored value starts with a reserved zero byte, then depends on the kind:

- A **value** holds a metadata flag, then either exact metadata, the create
  revision (8 bytes, uninverted big-endian) and the version count (unsigned
  LEB128), or nothing for relative metadata. A payload tag and the payload
  follow. The tag selects inline bytes, an encoded document, or a blob pointer
  of a 32-byte SHA-256, a 16-byte file id and an unsigned LEB128 length.
- A **tombstone** holds nothing after the reserved byte.
- A **delta** holds the mutation, the width, the operand, and the number of
  writes it folds, an unsigned LEB128 that is 1 for a single delta.
- An **intent** is reserved for the intent mode.

The mod timestamp is the version's own timestamp in the key, so it is not
repeated.

## Blind Deltas

A blind write ([01-mvcc.md](01-mvcc.md#blind-deltas)) inserts a delta, or a
value with relative metadata, into the memtable with no point lookup, so a
hot counter costs one insert per write and never waits on a cold read.

**Reads.** When the newest version is a delta or carries relative metadata,
a point read steps down the key's versions to a value with exact metadata, a
tombstone, or the key's end, then folds upward. Seeks already visit versions
newest first, so folding adds steps, not seeks.

**Compaction.** Folding follows the rule in
[01-mvcc.md](01-mvcc.md#blind-deltas):

- Versions at or below the watermark fold into one. With the key's base in
  the inputs, the result is the anchor, a full value with exact metadata or
  nothing. Without it, adjacent matching deltas fold into one delta whose
  write count is their sum, and the versions in older files stay.
- Above the watermark, a delta whose base is in the inputs may become the full
  value it folds to, at the same timestamp. Every timestamp stays.

Flushes never fold. The leader compacts a key range early when a delta chain
above the watermark passes the configured length.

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

## Range Tombstones

A range delete ([01-mvcc.md](01-mvcc.md#range-deletes)) is stored as one
range tombstone `[a, b)@t`, in a range-key space kept in separate blocks of
the same sorted runs.

**Fragments.** Within one run, range tombstones are cut at every start and
end key they contain into non-overlapping fragments. Each fragment holds its
span and the stack of timestamps of every tombstone that covers it, newest
first. Fragments sort by `escape(start) || 0x00 0x00`, and since they do not
overlap, by end key too. A flush and every compaction re-fragment their
output, so fragments stay non-overlapping within each run.

**Reads.** A point read of `k` at `s` seeks the fragment covering `k` in each
run it consults, takes the newest timestamp at or below `s` in that fragment,
and hides any point version below the greatest such timestamp. A scan steps
through fragments alongside point keys. The range-key blocks are small and
cached with the index blocks.

**Compaction.** At or below the watermark:

- A point version below a covering range tombstone at or below the watermark
  goes, and a fragment's stack keeps only its newest timestamp at or below
  the watermark, since that one hides everything the older ones hid.
- An input file goes whole, unread, when its key bounds lie inside one
  fragment whose timestamp is at or below the watermark and the file's
  maximum timestamp is below that timestamp. The per-file key and timestamp
  bounds in the manifest decide it.
- A range tombstone goes once the compaction includes the oldest files that
  overlap its span, so no version below it remains anywhere in the range.

**Splits.** A file reference's narrow key span clips the fragments it holds,
so a split cuts range tombstones at the split key with no rewrite.

## Flushes

Flush boundaries are log entries. The leader proposes a flush entry when its
memtable passes the size threshold, and a follower under memory pressure asks
the leader for one. Every replica seals its memtable at that entry, so every
replica's level-0 runs cover the same log spans and hold the same versions,
apart from tombstones elided because they hide nothing.

A replica writes each sealed memtable as a private level-0 run covering the
log span `(a, b]`, uploads it under its own path, and swaps its manifest to
name it with applied index `b`. It may then truncate its log through `b`,
keeping whatever Raft still needs for lagging peers.

Flushes keep every version, except tombstones the elision rule removes
([Garbage Collection](#garbage-collection)). Other garbage collection happens
in compaction.

## The Manifest

```rust
struct Manifest {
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
    /// The random id sealed into the file's header and frames.
    id: [u8; 16],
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

**Swapping.** Manifests are immutable objects at `manifests/<sequence>` under
the replica's path, and the greatest sequence is current. A swap writes
`manifests/<sequence>` at one more than the current sequence with a
create-if-absent write, then deletes every older manifest so the listing stays
small. A crash before the create leaves the old manifest current, and a crash
between the create and the prune leaves the new manifest current and the older
ones for the next commit to delete. A create that finds the sequence already
present means another writer holds this incarnation's path, and the replica
stops with a fencing error.

**Narrow key spans.** A file reference may cover fewer keys than the file
holds. A split gives each child references to the parent's files with the
child's span, so a split copies no data.

## Snapshots Are Manifests

A snapshot at index `i` is a manifest at applied index `i` whose files are all
shared objects.

1. The leader publishes its private runs as shared objects by stored bytes and
   writes a snapshot manifest under the range's `snapshots/` path.
2. `InstallSnapshot` carries the snapshot manifest's location and SHA-256,
   never file bytes.
3. The receiver checks the checksum, writes a manifest for its own slot and
   incarnation naming the same shared objects, and replays the log from
   `i + 1`. No peer streams data to it, and nothing on the serving path pauses.

It also serves new replicas, moves and backups, and a backup pins it.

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

Flush boundaries are identical on every replica, so the outputs read exactly
as each replica's own runs did, minus what the watermark removes. Outputs of
an entry that never commits are swept. A new leader drops an unfinished
compaction, and compaction may run in a separate worker, since only the entry
matters.

## Layout

```text
<root>/<cluster>/incarnations/<slot>
<root>/<cluster>/objects/<sha256>
<root>/<cluster>/ranges/<range>/snapshots/<index>-<term>
<root>/<cluster>/ranges/<range>/replicas/<slot>-<incarnation>/manifests/<sequence>
<root>/<cluster>/ranges/<range>/replicas/<slot>-<incarnation>/runs/<first>-<last>
```

Shared objects live once per cluster, so splits, moves and snapshots share
them. A replica that rejoins writes a new path, a stale writer of an old
incarnation writes only where no live member reads, and two writers of one
shared object write identical bytes.

## Caches

RAM holds the memtable, decoded blocks and filters, and local disk holds the
Raft log and cached files. Any cached file may be evicted, and a miss fetches
from object storage. Opening a range fetches only its manifest. Each run loads
its footer, index, filter and range tombstones on first use and caches them, so
later point reads touch at most one data block per level. Every file read checks
its checksums, and a mismatch is a typed corruption error, never a skipped file.

## Garbage Collection

**Versions.** Leader compaction applies the anchor rule at the watermark
recorded in the compaction entry, which never exceeds the range's replicated
watermark ([01-mvcc.md](01-mvcc.md#garbage-collection)).

**Tombstones.** The elision rule of
[01-mvcc.md](01-mvcc.md#garbage-collection) applies in three places:

- **Apply.** A delete of a key with no version in the memtable and none in any
  file writes no tombstone. A filter's definite absence decides it, and a
  filter's maybe writes the tombstone.
- **Flush.** A key whose versions all lie in the sealed memtable, none in any
  file, flushes nothing when its newest version is a tombstone at or below
  the watermark applied at the flush entry. A key created and deleted in one
  memtable thus vanishes at flush, but only once the watermark passes the
  delete. Before that, a read between the two versions still needs both.
- **Compaction.** A tombstone at or below the watermark goes, with every
  version beneath it, once the inputs include the oldest files that hold the
  key.

Each replica answers filters for its own files, so replicas may elide
different tombstones. An elided tombstone hides nothing, so reads and digests
agree and only physical runs differ.

**Running reads.** A replica keeps the files a running read uses until the
read finishes, even after a swap retires them.

**Private files.** A replica deletes its own files once its current manifest
does not name them and no running read holds them.

**Shared objects.** A cluster sweeper marks every object named by the
current manifest of every member, by every snapshot and backup manifest, and
by every file's blob list. It deletes an unmarked object only when it is older
than the grace period and every member's durable manifest has applied the
entry that retired it. A lagging member therefore never loses an object its
next entry adopts. Removed members do not count. The grace period covers
uploads whose entries have not yet committed.

## Recovery

A replica boots from its greatest-sequence manifest, loads its transaction state
and sessions, opens files lazily, and replays the log after the applied index. A
replica that cannot prove its state current rejoins under the rules below.

## Machines That Roll Back

A machine restored from an older disk image forgets its term, its vote and
entries it acknowledged, and a node that forgets can help elect two leaders in
one term.

- Each node takes an incarnation from a counter object in object storage,
  which changes only by conditional writes and never rolls back. A node with
  no counter object has never voted and starts at incarnation 1.
- A graceful shutdown records a digest of the node's Raft state in the
  counter. The next boot consumes that proof with one conditional write and
  resumes as the same member. A second boot from the same image finds it
  consumed.
- A node without proof rejoins as a new member at a higher incarnation. It
  keeps its old state as `stale-<incarnation>` until its new identity votes.
- If a majority restart without proof, the range refuses writes. `bdb recover
  --force-new-cluster` on one stopped node keeps its most advanced state by
  last log term and index, names only that node at a new incarnation, and
  warns that later acknowledged writes may be lost. The others rejoin.

Manifests in object storage shrink that loss: a member without proof still
finds its last flushed state.

## Limits

BasisDB states its limits as numbers and refuses requests past them with
typed errors. The leader checks each limit before a request enters the log.
Applied entries always apply, so replicas whose configuration differs never
diverge.

- A transaction carries at most 1,024 operations and 256 KiB of keys and
  inline values. A range delete counts as one operation whatever its span. Blob pointers count by their size, not their blob's.
- `[storage] max_store_bytes` caps the bytes of every version the in-memory
  store holds. Once sorted runs land it caps the memtable instead. Deletes,
  compaction and flushes are always admitted, so a full store can recover.
- A read or change stream below the watermark fails with `Compacted`.

## Encryption at Rest

Encryption is on by default. An attacker who copies a data directory, a
backup or an object store bucket learns file sizes, paths and access
patterns, never contents, and one who changes a byte is detected when it is
read.

**Keys.** Every immutable file, every log segment and every write of a store
header or incarnation object has its own fresh 256-bit data key. Its header
records the format version, the key-encryption key's id, its own random 128-bit
id and the wrapped data key. A key-encryption key protects data keys, and comes
from one of three sources:

| Source | Use | Derivation |
|---|---|---|
| Key file | The default. `bdb init` writes 32 random bytes with mode `0600`, outside the data and run directories | None |
| Passphrase | Local and in-process databases, opened like a password-protected file | Argon2id (RFC 9106) with a 16-byte random salt, 19 MiB, two passes and one lane, all stored in the store header, bounded before open and preserved across rewrites, run once at open |
| Key service | Clusters whose keys live in a key management service | The service wraps and unwraps data keys in its own authenticated format with the same associated data below, and its keys never reach the node |

With any key source, the wrap's associated data is the format version, the
key-encryption key's id, the object's kind and the id of the object that holds
it. With a key file or passphrase, every wrapped data key carries its own
random 256-bit salt, and HKDF-SHA-256 of the key-encryption key and that salt,
with a fixed domain label, gives a one-time wrapping key. AES-256-GCM under
that key, with a zero nonce, wraps the data key with that associated data. A
one-time key makes the fixed nonce safe and puts no limit on how many keys one
key-encryption key protects. Each write of the store header or an incarnation
object draws a fresh data key, wrapped under a fresh salt or by the key
service, and seals its payload as a single frame under that data key. A wrong
key or passphrase therefore fails at open, before any data is read, and
rewriting a store header or incarnation object never reuses a key and nonce.
`encryption = "off"` turns encryption off explicitly, and a store written under
one setting refuses to open under another.

**File identity.** Every file, log segment, store header and incarnation object
gets a random 128-bit id before it is written, stored in its header and sealed
with the format version and object kind (data file, replica manifest, snapshot
manifest, backup manifest, incarnation object, store header or log segment)
into every frame's or record's associated data. A `FileRef` or blob pointer
records the id of the file it names, and a reader passes the kind and id it
expects, so a file swapped for another valid file fails authentication. Objects
that no `FileRef` names also seal their own position: a store header,
incarnation object and log segment each seal their node's slot, a replica
manifest seals its range's id, slot, incarnation and sequence, a snapshot
manifest seals its range's id, index and term, and a backup manifest seals its
backup id and records the id and SHA-256 of each snapshot manifest it pins.
Forging one from a data file or moving one to another kind, range, slot or
position therefore fails authentication, while renaming its directory changes
nothing it sealed. A shared object's name is the SHA-256 of its encrypted
bytes, so publishing a private run copies its bytes unchanged, and two writers
of one object still write identical bytes.

**Frames.** Every object other than a log segment is a sequence of frames, each
sealed with AES-256-GCM under its data key, and a zero-byte file writes one
empty final frame. The nonce is the frame's index, which never repeats because
a data key seals one object. Along with the identity fields listed above, the
associated data seals the frame's index and whether the frame is the last, so
swapping, reordering, truncating or substituting across object kinds fails
authentication. Each frame costs a 16-byte tag, and a read decrypts only the
frames it needs.

**Ranges and tenants.** Each range has one key-encryption key for its lifetime:
the tenant's when created for one tenant, and the cluster's otherwise. Every
file a range writes, manifests, runs, blobs, columnar segments, transaction and
session state alike, has its data key wrapped by that key. Ranges merge without
rewriting only when they share a key-encryption key. Merging ranges that do not
share one rewrites every tenant-sealed file and blob they reference under the
cluster's key, so no cluster-sealed range, snapshot or shared backup ever names
a file or blob sealed under a tenant's key. Erasing a tenant runs four steps in
order:

1. Fence the tenant's writes, split the tenant into ranges of its own at its
   tenant boundaries
   ([06-sharding-partitioning.md](06-sharding-partitioning.md#splits-and-merges)),
   and wait for its cross-range transactions to finish across participants
   ([08-transactions.md](08-transactions.md)).
2. Flush and compact those ranges, rewriting any cluster-sealed files and blobs
   they reference, so every file they name is sealed under the tenant's key.
3. Retire those ranges, dropping their files rather than keeping MVCC history,
   and replace their spans with empty ranges sealed under the cluster's key
   whose `closed` and `watermark` start strictly above the retired ranges'
   `closed` timestamps. An empty replacement range merges into an adjacent
   cluster-key range only once that neighbor's watermark reaches or passes its
   own. Wait until every live node that held the tenant's ranges has dropped
   the retired replicas, advanced its live ranges' manifests past the tenant's
   log records, rotated its active log segment if needed, truncated the log
   segments holding those records and deleted any `stale-<incarnation>` logs.
   Then durably record in cluster metadata, under the cluster's key, the
   tenant's erased key id together with every range id and single-tenant backup
   id ever sealed under it.
4. Destroy the tenant's key.

No live range needs the destroyed key. Recovery drops any local replica of a
recorded erased range whose manifest header names its erased key id and
truncates its old log segments once any remaining live ranges' manifests cover
the log. When the cluster object sweeper reads a single-tenant backup manifest
of a recorded erased backup whose header names its erased key id, it skips it.
When it reads a snapshot manifest of a recorded erased range whose header names
its erased key id, it first verifies any pinning backup manifest's SHA-256 and
expected id, then skips it. An erased key id anywhere else, or any unwrap
failure for a live key, is an authentication error that aborts recovery or the
sweep. Every copy sealed under the tenant's key, including any backup taken
after step 2, becomes unreadable at once, and no other tenant's data ever
depends on the destroyed key. Copies sealed under the cluster's key, including
pre-split sibling files, cluster-sealed objects retired in step 2, earlier
backups, and logs on unreachable removed nodes or nodes that held pre-split
replicas, become unreadable only as sibling compaction, the object sweeper,
backup retention, log truncation and node recovery or disk disposal delete
them.

**Log segments.** A log segment grows one record at a time and has its own
data key, generated fresh and never reused. Its records are sealed with a
segment-wide counter as the nonce and the format version, the log-segment kind,
the node's slot, the segment's id and the counter as associated data, so
dropping, reordering, splicing or moving records across nodes fails
authentication. Initializing a store syncs the first segment's initial record
before writing and syncing the store header with that segment's id. Every
later segment seals its predecessor's id and final record count in its first
record. Once a new oldest segment has at least one synced record, the store
header is rewritten atomically and synced with its id before older segments
are truncated, so recovery deletes any leftover segments older than that id
and checks an unbroken chain from that segment to the newest. Recovery never
appends to an existing segment: it cuts back only an unsynced torn write at
the end of the newest segment, discards a newest segment after the oldest if
that leaves no complete record, syncs the kept prefix of the newest remaining
segment, and opens a new segment with a new key, so a crash cannot reuse a
nonce. Any authentication failure in a synced record or a closed segment, or a
missing or empty oldest retained segment, is corruption, fatal to that replica
([10-consensus.md](10-consensus.md)). A segment interleaves ranges, so its key
is wrapped by the cluster's key-encryption key.

**Quantum computers.** Data is sealed only with AES-256, which a quantum
computer weakens at most to the strength of a 128-bit key (Grover's
algorithm). RSA and elliptic curves fall to Shor's algorithm, so no data or
data key is ever sealed with them. Asymmetric cryptography appears only where
a connection crosses machines: node to node, client to node, and node to a
key service. Every such TLS connection requires the hybrid key exchange
X25519MLKEM768, so a recorded session stays secret while either the curve or
the lattice problem behind ML-KEM holds, which also hedges against
cryptanalytic advances on either alone. Certificates still sign with
classical algorithms until post-quantum signatures (ML-DSA, FIPS 204) are
available from certificate authorities, so the hybrid exchange protects
against recording now and decrypting later, not against an attacker who can
already break signatures on a live connection.

**Cost.** No operation waits on cryptography for more than a millisecond
except opening a passphrase store and a key service's wrap or first unwrap of
a data key:

| Operation | Cost |
|---|---|
| Seal or open a 64 KiB frame with AES-256-GCM | about 10 microseconds on a core with AES instructions, faster than the disk |
| Wrap or unwrap a data key | a few microseconds with a key file or passphrase. With a key service, one round trip per data key to wrap it and one to unwrap it, then cached for as long as the file or segment stays open |
| X25519MLKEM768 key exchange | about 100 microseconds of computation, and 1,184 bytes more in the client's hello and 1,088 in the server's, once per connection |
| Argon2id at passphrase open | about 50 milliseconds, once per process |

Argon2id is slow on purpose, so a stolen store resists passphrase guessing,
and a passphrase store is only as strong as its passphrase.

**Not covered.** An attacker who replaces the whole store, manifest included,
with an older copy, cuts an open log segment back to an earlier record, or
drops trailing log segments produces a valid older state. Quorum and
incarnations fence those instead
([Machines That Roll Back](#machines-that-roll-back)). Keys in process memory,
swap, core dumps and diagnostic logs need the host's protection.

## Rationale and Rejected Alternatives

**An engine with its own write-ahead log.** Two durability points, two
recovery procedures, and every write synced twice.

**A storage library with its own manifest and fencing.** A second authority
for which files exist, a second writer fence and a second garbage collector,
each of which must agree with Raft and MVCC. BasisDB may reuse such a
library's file format and block cache, never its manifest.

**Whole-state snapshots streamed between peers.** Their
cost grows with the data and competes with apply. A manifest of shared
objects costs one small object.

**Every replica compacting every level.** Triples compaction CPU and object
writes, and leaves nothing to share with a new replica.

**The leader writing every file.** Followers would download data they already
hold in memory. Only the large, long-lived levels are worth sharing.

**Flushing at any index.** Needs the log index in every version, 8 bytes
each, to split runs later. Flush entries keep runs aligned for one tiny entry
per flush.

**A tombstone per deleted key.** A delete costs time, log size
and events in proportion to the keys it covers, and a pending transaction
then defers one write per key.

**The log in object storage.** Tens of milliseconds per commit, and the fast
tiers live in one zone, so it serves only quiet ranges, through the journal
interface.

**Other key layouts.** Length prefixes break order across key lengths. A
timestamp before the key breaks scans. Uninverted timestamps make a point
read seek past every newer version. Variable-width timestamps break byte
order. A separate intent keyspace costs a second lookup on every read.

**Encryption off by default.** Most deployments would never turn it on,
and a store cannot be encrypted in place later.

**Unauthenticated encryption such as AES-CTR.** Hides data but lets a changed
byte decrypt into a different valid-looking value. A checksum detects
accidents, not an attacker who recomputes it.

**RSA or elliptic curves for data or data keys.** A quantum computer recovers
the private key and with it every wrapped data key ever stored.

**A pure post-quantum key exchange.** One new assumption guards every
connection. The hybrid exchange costs a few dozen bytes more than pure ML-KEM
and needs both assumptions to fail.

## Tests

| Invariant | Model test | Fault injection | History check |
|---|---|---|---|
| One write-ahead log | A Hegel state machine drives writes, flushes, compactions, crashes and reopens against a model of every version. A reopened store equals the model at its manifest's applied index, and replay reaches the committed state. A mutant that acknowledges before the log commits must lose a write. | Kill nodes at every sync and upload boundary. `always("an acknowledged write survives restart")`. | Elle list-append finds no lost write. |
| Rebuildable state | Metamorphic runs: one operation log under different memtable sizes, run sizes, compaction policies and cache sizes returns identical answers. | `always("replica digests match at equal applied index")`. | None. |
| Atomic manifest | An object-storage wrapper fails, delays or stops any request. The greatest-sequence manifest always names a complete set of files. A mutant that writes the manifest before uploading its files, or deletes the current manifest while pruning, must fail. | Object storage under faults in its own container. `sometimes("swap lost to a crash")`. | None. |
| Manifest before truncation | A mutant that truncates before the manifest is durable must lose entries on reopen. | Crash between truncation and upload. `always("no applied entry is missing after restart")`. | Elle finds no lost write. |
| Immutable files | Every read verifies SHA-256. A flipped byte fails with a corruption error. | Corrupt a cached file on disk. `always("corruption is reported, never served")`. | None. |
| Reachable files stay | Sweeps run against compactions, snapshot installs and lagging followers. A mutant that ignores lagging members must delete an object a follower later needs. | `always("no manifest names a missing object")` and `sometimes("a lagging follower adopted a compaction")`. | None. |
| Fencing by path | Two writers of one incarnation race on the next `manifests/<sequence>`, and exactly one wins. | Restore a node's data directory from an older copy. The simulator mutant that disables the incarnation check must elect two leaders in one term. `always("one leader per term")`. | Elle finds no anomaly across rollbacks. |
| Blind deltas | The model of 01-mvcc.md runs against the engine: random puts, tombstones and deltas, flushed and compacted in random groupings across levels, read at every timestamp at or above the watermark, equal sequential application. A planted append-if-fits marked blind, and a compaction that folds above the watermark, must each fail. | `always("a blind write performs no read on the applier")`, checked by counting store lookups per applied entry. | Elle list-append with atomic adds finds no lost update. |
| Range tombstones | The range-delete model of 01-mvcc.md runs against the engine across flushes, overlapping deletes, fragmentation, whole-file drops and splits. A mutant that drops a whole file whose maximum timestamp equals the tombstone's must fail. | Delete large spans while writes, watches, compactions and snapshot installs run. `sometimes("a file dropped unread")` and `always("replica digests match at equal applied index")`. | Elle list-append with range deletes finds no anomaly. |
| Tombstone elision | The elision model of 01-mvcc.md runs against the engine at apply, flush and compaction, with filters forced to answer maybe at random. Reads at every revision and pin match a store that keeps every tombstone. | `always("replica digests match at equal applied index")` while replicas elide different tombstones. | None. |
| Key order | Random keys with `0x00` and `0xFF` bytes, prefixes of one another, and boundary revisions, including logical 2,047 and its carry into the next microsecond, sort as `(key, revision descending, kind)` and round-trip. A mutant without escaping must fail. | None. | None. |
| Provable currency | Boot from a consumed proof rejoins under a new incarnation. | The fault-injection harness restores machines from old images. `always("no node votes twice in one term")`. | Jepsen register and CAS workloads stay linearizable. |

## References

- NIST, "Module-Lattice-Based Key-Encapsulation Mechanism Standard",
  FIPS 203, 2024.
- NIST, "Transition to Post-Quantum Cryptography Standards", IR 8547, 2024.
- NIST, "Recommendation for Block Cipher Modes of Operation: Galois/Counter
  Mode (GCM) and GMAC", SP 800-38D, 2007.
- H. Krawczyk and P. Eronen, "HMAC-based Extract-and-Expand Key Derivation
  Function (HKDF)", RFC 5869, 2010.
- A. Biryukov, D. Dinu, D. Khovratovich and S. Josefsson, "Argon2 Memory-Hard
  Function for Password Hashing and Proof-of-Work Applications", RFC 9106,
  2021.
- D. McGrew and J. Viega, "The Galois/Counter Mode of Operation (GCM)", 2004.
- K. Kwiatkowski, B. Westerbaan et al., "Post-quantum hybrid ECDHE-MLKEM key
  agreement for TLS 1.3", IETF draft-ietf-tls-ecdhe-mlkem.
- NSA, "Immediate Actions to Push Toward Post-Quantum", PP-26-4956, 2026.
- Cloudflare, "Post-quantum cryptography is still safe", 2026,
  <https://blog.cloudflare.com/pq-is-still-safe/>.
- Zetetic, "SQLCipher Design", <https://www.zetetic.net/sqlcipher/design/>.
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

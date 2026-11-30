# Range Runtime

A range replica runs three OS threads, and each owns its state outright: a
Ready loop owns the Raft state machine and the WAL, an applier owns the
key-value state, and an image writer owns the snapshot file. They talk only
through channels. No lock guards the Raft state, and no runtime work blocks a
thread of the async runtime. Async code (the client API, peer RPCs, shutdown)
sends an input and awaits a reply on a oneshot channel.

## Levels

The Ready loop is level-triggered. Every turn compares four pairs of levels
and closes each gap with an idempotent step:

| Gap | Lower level | Upper level | Closed by |
|---|---|---|---|
| Persist | `durable`: the Raft state the WAL holds | the node's hard state and log | one WAL record and one `fdatasync` |
| Send | messages sent | the outbox | the transport |
| Apply | `applied`, reported by the applier | `commit`, which the turn reaches only after the persist gap closes | handing entries to the applier |
| Snapshot | `snapshotted`, the newest synced snapshot file | `applied` | an image, then compacting the log |

A wake only says "look again". `Applied(index)` and `Compacted(index)` raise a
level to the maximum seen, so a lost, repeated or reordered wake changes
nothing a later turn would not do. The outbox, the log and the levels live in
the loop's own state, never only in a channel. Repeated wakes collapse into
one turn, and the turn converges the current state instead of acting on the
event that woke it.

## Threads and channels

| Thread | Owns | Reads | Writes |
|---|---|---|---|
| `raft-<range>` | `RaftNode`, `durable`, `RaftWal`, the outbox, read-index and membership waiters | `inputs` | the WAL, the transport, `applies`, `status` |
| `apply-<range>` | writes to `KvState` and its `Store`, proposal waiters | `applies` | `inputs`, `images` |
| `image-<range>` | `snapshot/current` and its temporary file | `images` | `inputs` |

- **`inputs`**: `Propose`, `Message`, `Install` (a snapshot streamed to
  `snapshot/incoming`), `SnapshotReport`, `ReadIndex`, `Configure`,
  `Transfer`, `CaughtUp`, `Applied(index)`, `Compacted(index)` and `Stop`.
- **`applies`**: one ordered stream from the loop: `Wait(index, term, reply)`,
  `Apply(entries)`, `Install(meta, state)`, `Fail(above)`, `Imaged` and
  `Stop`. The applier skips any entry at or below its applied index, so a
  repeated hand-off applies nothing twice.
- **`images`**: one image at a time, from the applier to the image writer.
- **`status`** (watch): the leader, role, term, commit, applied and last log
  indexes, and the configuration, published after every turn that changes
  them.

## One turn

A turn persists, sends, applies and advances, in that order, except that the
leader sends its appends before it persists (Raft thesis §10.2.1).

1. Block on `inputs` until one arrives or the next tick is due.
2. Drain and step every queued input, then tick as many times as elapsed.
   Effects join the outbox and the waiters.
3. If the node leads, send its outbox now.
4. Close the persist gap: stage one record from `durable` to the node's state,
   write it, `fdatasync` once, and tell the node the write completed.
5. Send the rest of the outbox: votes, acks and snapshot transfers.
6. Close the apply gap: hand `Wait` for each new proposal, `Fail` if the node
   lost leadership, then the entries up to `commit`.
7. Answer the read-index and membership waiters whose condition holds now,
   and publish `status`.

The applier closes the snapshot gap. Once `snapshot_entries` entries applied
past the last image and no image is being written, it images the state and
hands the image to the image writer. `Compacted(index)` lets the loop drop the
log through `index` and hands `Imaged` back to the applier, which checks the
gap again, so the tail of the log is imaged without waiting for a new entry.

## Why the order is safe

- **A follower acks only durable state.** Step 5 follows step 4's sync
  (Figure 3.1, "Updated on stable storage before responding to RPCs").
- **The leader's early send is safe.** Its own copy counts toward commit only
  after step 4 reports the write (§10.2.1).
- **Apply never outruns the WAL, and follows log order.** Step 6 follows step
  4, so `commit` never passes what `durable` holds, and one thread writes
  `applies` in index order.
- **A waiter meets only its own entry.** Its `Wait` precedes the entry on the
  same channel, and it completes only if the entry at its index carries its
  term. Election Safety, Leader Append-Only and Log Matching make
  `(index, term)` unique. `Fail(above)` follows a lost leadership in the same
  turn, so a deposed leader's callers learn at once.
- **The snapshot file is never behind the WAL.** An installed snapshot is
  renamed into place and synced in step 4 before the record that drops the log
  (Figure 5.3, step 5). A local compaction waits for `Compacted(index)` from the
  image writer, which reports only a synced file.
- **A linearizable read sees its read index.** A new leader's read waits until
  an entry of its term commits (§6.4 step 1), the loop answers `ReadIndex` once
  a quorum confirms the term, and the reader waits on `status` until the
  applier passes that index.

## Readers and shutdown

Reads take the `KvState` read lock. The applier takes the write lock for one
entry at a time, so a reader waits behind at most one entry, never a batch.

`Stop` ends the loop after its turn, so step 4 has synced every queued input's
record. The loop leaves the durable `Persistent` for the clean-shutdown record
and sends `Stop` on `applies`, and the applier drains every handed entry. The
runtime reports its end only once all three threads have dropped the WAL and
the snapshot file, so the next boot never races them. Dropping the runtime's
driver sends `Stop` the same way.

## Proof

The loop reaches the disk, the network and the applier only through an `Io`
trait. A seeded simulator in the node's tests runs three loops over a
simulated disk, network and snapshot transfer, and drives them with random
delivery, loss, duplication, ticks, proposals, reads, compactions and crashes.
After every turn it checks that:

- a follower's ack, vote or snapshot ack follows the record or file it
  acknowledges,
- apply follows log order, applies each index once and never passes the WAL,
  and every replica applies the same term at each index,
- a waiter names its own `(index, term)` and is registered before its entry
  applies,
- a deposed leader fails its waiters in the turn it loses leadership,
- a read is served only once the leader commits an entry of its term, and is
  refused only by a node that does not lead,
- the WAL never drops entries the snapshot file lacks, and a snapshot file
  never goes backwards,
- `Stop` through the loop leaves no queued input unwritten.

A mutant that breaks each rule fails the simulator.

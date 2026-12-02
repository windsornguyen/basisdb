# Range Runtime

A range replica runs four OS threads, and each owns its state outright: a
Ready loop owns the Raft state machine, a WAL writer owns the WAL, an applier
owns the key-value state, and an image writer writes the snapshot file. They
talk only through channels. No lock guards the Raft state, and no runtime work blocks a
thread of the async runtime. Async code (the client API, peer RPCs, shutdown)
sends an input and awaits a reply on a oneshot channel.

## Levels

The Ready loop is level-triggered. Every turn compares four pairs of levels
and closes each gap with an idempotent step:

| Gap | Lower level | Upper level | Closed by |
|---|---|---|---|
| Persist | `durable`: the last index the WAL holds | the node's hard state and log | WAL records, and one `fdatasync` for every record queued while the last one synced |
| Send | messages sent | the outbox | the transport |
| Apply | `applied`, reported by the applier | `min(commit, durable)` | handing entries to the applier |
| Snapshot | `snapshotted`, the newest synced snapshot file | `applied` | an image, then compacting the log |

A wake only says "look again". `Applied(index)`, `Written(seq, index)` and
`Compacted(index)` raise a level to the maximum seen, so a lost, repeated or reordered wake changes
nothing a later turn would not do. The outbox, the log and the levels live in
the loop's own state, never only in a channel. Repeated wakes collapse into
one turn, and the turn converges the current state instead of acting on the
event that woke it.

## Threads and channels

| Thread | Owns | Reads | Writes |
|---|---|---|---|
| `raft-<range>` | `RaftNode`, the staged Raft state, `durable`, the outbox, read-index and membership waiters | `inputs` | `records`, the transport, `applies`, `status` |
| `wal-<range>` | `RaftWal` | `records` | the WAL, `inputs` |
| `apply-<range>` | writes to `KvState` and its `Store`, proposal waiters | `applies` | `inputs`, `images` |
| `image-<range>` | `snapshot/current` and its temporary file | `images` | `inputs` |

The applier and the image writer run at a lower scheduling priority than the
Ready loop and the WAL writer, so a node short of CPU still ticks, heartbeats
and syncs inside an election timeout.

- **`inputs`**: `Propose`, `Message`, `Install` (a snapshot streamed to
  `snapshot/incoming`), `SnapshotReport`, `ReadIndex`, `Configure`,
  `Transfer`, `CaughtUp`, `Applied(index)`, `Written(seq, index)`,
  `Compacted(index)` and `Stop`.
- **`records`**: staged records in order, from the loop to the WAL writer,
  which writes every record queued with one sync and answers
  `Written(seq, index)` for the last.
- **`images`**: one image at a time, from the applier to the image writer.
- **`status`** (watch): the leader, role, term, commit, applied and last log
  indexes, and the configuration, published after every turn that changes
  them.

## One turn

A turn persists, sends, applies and advances, in that order, except that the
leader sends its appends before it persists (Raft thesis §10.2.1). The sync
runs on the WAL writer, so a slow `fdatasync` never holds up ticks, heartbeats
or the leader's appends.

1. Block on `inputs` until one arrives or the next tick is due.
2. Drain and step every queued input, then tick as many times as elapsed.
   Effects join the outbox and the waiters.
3. If the node leads, send its outbox now.
4. Close the persist gap: if the node's state moved, stage one record and
   queue it for the WAL writer. The writer syncs everything queued behind the
   record it is writing together, so a slow sync turns into a larger group
   commit.
5. Send the rest of the outbox, votes, acks and snapshot transfers, once the
   record holding what they promise is written. `Written` releases them
   and tells a leading node its own copy is on disk.
6. Close the apply gap: hand `Wait` for each new proposal, `Fail` if the node
   lost leadership, then the entries up to `min(commit, durable)`.
7. Answer the read-index and membership waiters whose condition holds now,
   and publish `status`.

The applier closes the snapshot gap. Once `snapshot_entries` entries applied
past the last image and no image is being written, it images the state and
hands the image to the image writer. Once the image is synced, the writer sends
`Compacted` with the image's index less `snapshot_catch_up_entries`, so the log
keeps a tail that a lagging follower catches up from instead of installing a
snapshot. A restart drops that tail until the next snapshot. `Compacted` lets
the loop drop the log through its index and hands `Imaged` back to the
applier, which checks the gap again, so the tail of the log is imaged without
waiting for a new entry.

## Why the order is safe

- **A follower acks only durable state.** A message that a step produced waits
  for the record that holds the state it was produced from (Figure 3.1,
  "Updated on stable storage before responding to RPCs").
- **The leader's early send is safe.** Its own copy counts toward commit only
  after `Written` reports the record (§10.2.1).
- **Apply never outruns the WAL, and follows log order.** Step 6 hands nothing
  past `durable`, and one thread writes `applies` in index order.
- **A waiter meets only its own entry.** Its `Wait` precedes the entry on the
  same channel, and it completes only if the entry at its index carries its
  term. Election Safety, Leader Append-Only and Log Matching make
  `(index, term)` unique. `Fail(above)` follows a lost leadership in the same
  turn, so a deposed leader's callers learn at once.
- **The snapshot file is never behind the WAL.** An installed snapshot is
  renamed into place and its directory synced in step 4 before the record that
  drops the log is staged (Figure 5.3, step 5). A local compaction waits for
  `Compacted(index)` from the image writer, which reports only a synced file.
- **Compacting the log never rewrites it.** The record that drops the log is a
  small compaction record: the hard state and the snapshot's index, term and
  configuration, with no entries. Recovery finds the last one, starts the log
  after its snapshot, and replays every record over it, skipping the entries
  the snapshot covers. Once a compaction is synced, the WAL deletes its oldest
  sealed segments while every entry they hold is at or below the snapshot, so
  the records behind a compaction wait for one small append, never a copy.
- **A linearizable read sees its read index.** A new leader's read waits until
  an entry of its term commits (§6.4 step 1), the loop answers `ReadIndex` once
  a quorum confirms the term, and the reader waits on `status` until the
  applier passes that index.

## Readers and shutdown

Reads take the `KvState` read lock. The applier takes the write lock for one
entry at a time, so a reader waits behind at most one entry, never a batch.

`Stop` ends the loop once every staged record is written and none is left
to stage, so every queued input's record is synced. The loop leaves the durable `Persistent` for the clean-shutdown record
and sends `Stop` on `applies`, and the applier drains every handed entry. The
runtime reports its end only once all four threads have dropped the WAL and
the snapshot file, so the next boot never races them. Dropping the runtime's
driver sends `Stop` the same way.

## Proof

The loop reaches the disk, the network and the applier only through an `Io`
trait. A seeded simulator in the node's tests runs three loops over a
simulated disk, network and snapshot transfer, and drives them with random
delivery, loss, duplication, ticks, proposals, reads, compactions and crashes.
After every turn it checks that:

- a follower's ack, vote or snapshot ack follows the record or file it
  acknowledges, records queue in order and land late, together or not at
  all after a crash,
- apply follows log order, applies each index once and never passes the WAL,
  and every replica applies the same term at each index,
- a waiter names its own `(index, term)` and is registered before its entry
  applies,
- a deposed leader fails its waiters in the turn it loses leadership,
- a read is served only once the leader commits an entry of its term, and is
  refused only by a node that does not lead,
- the WAL never drops entries the snapshot file lacks, and a snapshot file
  never goes backwards,
- a restarted replica's WAL recovers exactly the state its last landed record
  left, after compactions deleted segments, including restarts right after one,
- `Stop` through the loop waits for every record and leaves no queued input
  unwritten.

A mutant that breaks each rule fails the simulator.

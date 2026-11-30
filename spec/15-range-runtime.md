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
| Apply | `applied`, reported by the applier | `min(commit, durable last index)` | handing entries to the applier |
| Snapshot | `snapshotted`, the newest synced snapshot file | `applied` | an image, then compacting the log |

A wake only says "look again". `Applied(index)` and `Compacted(index)` raise a
level to the maximum seen, so a lost, repeated or reordered wake changes
nothing a later turn would not do. The outbox, the log and the levels live in
the loop's own state, never only in a channel. This is the controller
pattern of Kubernetes: `client-go`'s work queue collapses repeated adds of one
key in its `dirty` set (`util/workqueue/queue.go`), and a controller's
`syncHandler` reads the current state and converges it rather than acting on
the event that woke it (`sample-controller/controller.go`).

## Threads and channels

| Thread | Owns | Reads | Writes |
|---|---|---|---|
| `raft-<range>` | `RaftNode`, `durable`, `RaftWal`, the outbox, read-index and membership waiters | `inputs` | the WAL, the transport, `applies`, `status` |
| `apply-<range>` | writes to `KvState` and its `Store`, proposal waiters | `applies` | `inputs`, `images`, `applied` |
| `image-<range>` | `snapshot/current` and its temporary file | `images` | `inputs` |

- **`inputs`**: `Propose`, `Message`, `Install` (a snapshot streamed to
  `snapshot/incoming`), `SnapshotReport`, `ReadIndex`, `Configure`,
  `Applied(index)`, `Compacted(index)` and `Stop`.
- **`applies`**: one ordered stream from the loop: `Wait(index, term, reply)`,
  `Apply(entries)`, `Install(meta, state)`, `Fail(above)` and `Stop`. The
  applier skips any entry at or below its applied index, so a repeated hand-off
  applies nothing twice.
- **`images`**: one image at a time, from the applier to the image writer.
- **`status`** and **`applied`** (watch): the leader, term, mode, commit index
  and configuration, and the applied index with the current `Arc<Store>`.

## One turn

The turn follows etcd's Ready handling (`contrib/raftexample/raft.go`,
`serveChannels`: save, send, apply, advance) with the leader's early send of
etcd's server (`server/etcdserver/raft.go`, after Raft thesis §10.2.1).

1. Block on `inputs` until one arrives or the next tick is due.
2. Drain and step every queued input, then tick as many times as elapsed.
   Effects join the outbox and the waiters.
3. If the node leads, send its outbox now.
4. Close the persist gap: stage one record from `durable` to the node's state,
   write it, `fdatasync` once, and tell the node the write completed.
5. Send the rest of the outbox: votes, acks and snapshot transfers.
6. Close the apply gap: hand `Wait` for each new proposal, then the entries up
   to `min(commit, durable last index)`.
7. Answer the read-index and membership waiters whose condition holds now,
   close the snapshot gap, and publish `status`.

## Why the order is safe

- **A follower acks only durable state.** Step 5 follows step 4's sync
  (Figure 3.1, "Updated on stable storage before responding to RPCs").
- **The leader's early send is safe.** Its own copy counts toward commit only
  after step 4 reports the write (§10.2.1).
- **Apply never outruns the WAL, and follows log order.** Step 6 hands only
  entries `durable` holds, and one thread writes `applies` in index order.
- **A waiter meets only its own entry.** Its `Wait` precedes the entry on the
  same channel, and it completes only if the entry at its index carries its
  term. Election Safety, Leader Append-Only and Log Matching make
  `(index, term)` unique. `Fail(above)` follows a lost leadership in channel
  order.
- **The snapshot file is never behind the WAL.** An installed snapshot is
  renamed into place and synced in step 4 before the record that drops the log
  (Figure 5.3, step 5). A local compaction waits for `Compacted(index)` from the
  image writer, which reports only a synced file.
- **A linearizable read sees its read index.** The loop answers `ReadIndex`
  once a quorum confirms the term, and the reader waits on `applied` until the
  applier passes that index.

## Readers and shutdown

Key reads take the `Arc<Store>` from `applied` and read the MVCC store at its
published version, never waiting for a batch. The applier takes the `KvState`
write lock once per batch. Only reads of ingested tables and the watch feed's
subscription take its read lock.

`Stop` ends the loop after its turn, so step 4 has synced every staged record.
The loop replies with the durable `Persistent`, sends `Stop` on `applies`, and
joins the applier, which drains every handed entry.

## Proof

The turn's decisions are a pure function from the node's effects and the
levels to an ordered list of actions. A seeded simulator in the node's tests
drives it against random inputs, crashes and duplicated or dropped wakes, and
checks after every action that a follower's ack follows the record it
acknowledges, that apply follows log order and applies each index once, that
a waiter completes only with its own `(index, term)`, that the snapshot file
never trails the WAL, and that `Stop` drops no staged record. A mutant that
breaks each rule fails the simulator.

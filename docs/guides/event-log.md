# Build an Event Log on BasisDB

This guide builds a durable, ordered event log on BasisDB's versioned key-value
operations: `Txn`, `Range`, `Watch` and `DeleteRange`. One log is a stream of
records with dense offsets, written by many producers, each of which retries
safely, and read and tailed by many consumers.

## Keys

A stream owns one key prefix. Every key below sits under `s/<stream>/`.

| Key | Value | Written by |
|-----|-------|------------|
| `s/<stream>/head` | The stream's metadata and its last offset | Create, Append, Close |
| `s/<stream>/r/<offset>` | One record. The offset is a 20-digit zero-padded decimal, so keys sort in offset order. | Append |
| `s/<stream>/p/<producer>` | The producer's highest sequence and the offset it got | Append |
| `s/<stream>/tombstone` | Present once the stream is withdrawn | Withdraw |

## Create

Write the head only if it does not exist. A create retried after a lost reply
finds the head and compares it with the request.

```text
Txn
  compare: version(s/<stream>/head) == 0
  success: put s/<stream>/head = {last: 0, closed: false, ...metadata}
  failure: range s/<stream>/head
```

## Append

One `Txn` writes the records, the producer marks and the new head together.
The compare on the head's `mod_revision` is the commit point. If another append
committed first, the compare fails, the failure branch returns the current
head, and the producer retries against it.

```text
read:  head := Range s/<stream>/head            (mod_revision h, last offset n)
       mark := Range s/<stream>/p/<producer>    (sequence q)
check: refuse if head.closed or a tombstone exists
       a sequence at or below q is a retry: return the offset recorded with it
Txn
  compare: mod(s/<stream>/head) == h
  success: put s/<stream>/r/<n+1> ... s/<stream>/r/<n+k> = records
           put s/<stream>/p/<producer> = {sequence: q+k, offset: n+k}
           put s/<stream>/head = {last: n+k, ...}
  failure: range s/<stream>/head
```

A transaction carries at most 1,024 compares, 1,024 operations and 256 KiB of
keys and values, so one append holds at most about 1,000 records. Offsets stay dense because only
the transaction that wins the head compare assigns them.

## Read

Read a page of records at one revision, so the page never mixes two appends or
half of a withdrawal.

```text
Range key: s/<stream>/r/<after+1>  range_end: s/<stream>/r/~  limit: 256
      revision: 0   (linearizable: the leader's read index)
```

`more: true` means another page follows. Pass the returned `revision` on the
next page to keep reading the same snapshot. A read at revision 0 goes to the
leader. A read at a past revision is served by any replica that has applied it,
so consumers can page from followers.

## Follow

Tail the stream from the last offset read.

```text
Watch key: s/<stream>/r/  range_end: s/<stream>/r/~  start_revision: <revision of the last page> + 1
```

Events arrive in revision order, each revision once. A watch only ends on
compaction, disconnect or shutdown. A tail that reads slowly, or that falls
behind writes to other streams, is not ended: the server catches it up from the
stored history. When the connection drops or the node shuts down, read with
`Range` from the last delivered offset and watch again from that page's
revision. When compaction passes the next revision the watch needs, the watch
ends with `OUT_OF_RANGE` naming the watermark, as a `start_revision` at or below
the watermark does: read the current state with `Range` and watch from there.

## Close and withdraw

```text
Close:    Txn compare mod(head) == h   success: put head {closed: true}
Withdraw: Txn compare mod(head) == h
              success: put s/<stream>/tombstone
                       delete_range s/<stream>/r/  ..  s/<stream>/r/~
                       delete_range s/<stream>/p/  ..  s/<stream>/p/~
```

The tombstone and the deletes commit together, so a reader sees either the
whole stream or the tombstone.

## Limits

- A value is at most 64 KiB.
- A transaction is at most 1,024 compares, 1,024 operations and 256 KiB of keys
  and values.
- Store size is capped by `[storage] max_store_bytes` until data moves to
  sorted files on object storage (`spec/14-storage.md`).
- History older than `[storage] retain_versions` revisions is compacted, so a
  follower that falls further behind than that resynchronizes with `Range`.

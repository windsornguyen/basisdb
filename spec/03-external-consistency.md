# External Consistency

BasisDB provides external consistency across machines only when a valid
bounded-time provider is active. One local-mode process provides single-machine
external consistency through its process-wide revision floor
([02-timestamps.md](02-timestamps.md#local-mode)).

External consistency means transaction order respects real time. If transaction
`T1` completes before transaction `T2` begins, `T1` must appear before `T2` in
the serial history. This property is also called strict serializability.

## Required Invariants

The protocol depends on four invariants:

1. Every committed transaction has one global commit timestamp.
2. Conflict resolution follows commit timestamp order.
3. The bounded-time interval contains real UTC.
4. A commit is not acknowledged until its timestamp is certainly in the past.

Raft alone does not establish these invariants across independent ranges.
Multi-version concurrency control (MVCC), distributed transaction
coordination, and bounded time complete the protocol.

## Write Protocol

For a single-range transaction:

1. Evaluate reads and preconditions at a stable MVCC snapshot.
2. Read `[earliest, latest]` from the bounded-time provider.
3. Choose a commit timestamp at or after `latest`.
4. Replicate the deterministic commit command through Raft.
5. Apply the committed versions at that timestamp.
6. Wait until a new `earliest` is greater than the commit timestamp.
7. Return success.

For a cross-range transaction, the coordinator picks one timestamp ahead of
its clock, and every participant durably admits the transaction at it or
refuses it as late. The transaction commits exactly when every participant
admitted it, and every participant applies it at that timestamp. The
coordinator performs commit-wait before returning success. The protocol is in
[08-transactions.md](08-transactions.md#cross-range-transactions).

Retries use the same transaction identity. A retry cannot create a second
logical commit.

## Why Commit-Wait Works

Assume `T1` returns before `T2` starts. When `T1` returns, real time is later
than `T1`'s commit timestamp because commit-wait has completed.

`T2` then chooses a timestamp at or after its provider's `latest` bound. That
bound is at or after real time. Therefore `T2` receives a later timestamp than
`T1`.

The serialization order now respects the observed real-time order.

## Read Protocol

A read-write transaction reads from its chosen MVCC snapshot and validates
conflicts before commit.

A read-only transaction reads every range at one timestamp, once each range
has resolved it: closed it, with no pending transaction below it on the keys
read ([01-mvcc.md](01-mvcc.md#resolved-timestamps)). Under interval time, a
current read takes `now().latest` as its timestamp and returns only after
`now().earliest` passes it. In local mode, it uses the revision floor `R` and
skips wall-clock commit-wait ([02-timestamps.md](02-timestamps.md#local-mode)).

Any replica that has resolved the timestamp may serve the read. Replica
proximity alone is insufficient.

## Provider Failure

Under interval time, if bounded time is unavailable or outside policy,
operations that promise cross-machine external consistency fail with a typed
time-source error.

BasisDB does not:

- acknowledge first and wait later;
- use wall-clock point estimates as bounds;
- switch to an HLC consistency mode;
- route the request to a weaker implementation.

Recovery may restore service after the provider is healthy and the node has
re-established its clock contract.

## Local Mode

One local-mode process provides external consistency on a single machine
without bounded-time hardware. It holds an exclusive lock on a store whose
disk does not roll back and orders every read and write through its monotonic
revision floor ([02-timestamps.md](02-timestamps.md#local-mode)).

Local mode does not claim cross-machine external consistency. Moving a
database into distributed interval time requires an explicit configuration,
capability check, and bounded-time catch-up past every local revision.

## Verification

Correctness tests must cover:

- overlapping and non-overlapping transactions;
- single-range and cross-range commits;
- coordinator failure before and after every participant admits;
- leader changes during commit-wait;
- bounded-time loss and excessive uncertainty;
- retry idempotency;
- follower reads and closed-timestamp advancement;
- Jepsen strict-serializability histories.

The history must record invocation and completion times. Serializability alone
cannot verify the real-time ordering requirement.

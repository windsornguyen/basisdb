# BasisDB Whole-Design TLA+ Model

`BasisDB.tla` composes BasisDB's range ownership protocol
(`spec/06-sharding-partitioning.md`) and single-round timestamp commit protocol
(`spec/08-transactions.md`) at a coarse level: 2 keys, 2 ranges, at most one
topology change (a `Split` from 1 range to 2, or a `Merge` from 2 ranges to 1),
and 2 compare-and-branch transactions in a write-skew pattern, with deferred
entries, range 0 directory publishing, stale cached routes, coordinator crashes,
status queries, and a lossy, duplicating network.

The model checks that ownership and the directory partition the keyspace,
splits and merges apply only on drained ranges, fenced ranges apply no
mutations, stale routes are never admitted, and transactions stay atomic and
serializable with no lost or reordered writes across a topology change.

## Running TLC

From this directory, with Java 21 and `tla2tools.jar` installed:

```bash
java -XX:+UseParallelGC -cp ~/.local/share/tla/tla2tools.jar \
  tlc2.TLC -workers auto -config BasisDB.cfg BasisDB.tla
```

Or run every model in the repository with `ci/check-models.sh`.

## Action Mapping

| TLA+ Action | Spec Section | Rust Implementation |
| --- | --- | --- |
| `Split`, `PublishSplitToDirectory` | `spec/06-sharding-partitioning.md` (Splits, Range Directory), `spec/08-transactions.md` (Failure Cases: Splits) | Planned, extends `basisdb-node/src/range.rs` (`Range`, `Span`, `Ranges`) |
| `Fence`, `DecideMerge`, `AbortMerge`, `Retire`, `ReleaseFence`, `QueryMergeDecision`, `AnswerMergeDecision`, `ResendDirectoryPublish`, `PublishMergeToDirectory` | `spec/06-sharding-partitioning.md` (Merges, Who Decides, Range Directory), `spec/08-transactions.md` (Failure Cases: Merges) | Planned, extends `basisdb-node/src/range.rs` and `basisdb-node/src/command.rs` |
| `RefreshRouteCache` | `spec/06-sharding-partitioning.md` (Range Directory) | Planned, refreshes cached descriptors from range 0 |
| `StartTxn`, `CoordinatorCrash` | `spec/08-transactions.md` (Cross-Range Transactions: Plan, Pick `t`, Admit, Failure Cases: Coordinator crash) | Planned cross-range coordinator, single-range path in `basisdb-node/src/txn.rs` (`KvApi::txn_apply`) |
| `AdvanceClosed` | `spec/08-transactions.md` (Invariants: Closed promise) | Planned closed-timestamp progression (`basisdb-mvcc/src/store.rs`, `Store::applied`) |
| `HandleAdmit`, `HandleAdmitReply` | `spec/06-sharding-partitioning.md` (Range Directory), `spec/08-transactions.md` (Admission) | Planned generation-checked admission, single-range admission in `basisdb-node/src/txn.rs` (`admit`) |
| `EvaluateAtTimestamp`, `HandleEvalReply`, `CoordinatorDecideCommit` | `spec/08-transactions.md` (Evaluate at `t`, Choose the branch) | `basisdb-mvcc/src/txn.rs` (`Compare::holds`), `basisdb-mvcc/src/store.rs` (`Store::holds`) |
| `SendStatusQuery`, `CoordSendStatusQuery`, `HandleStatusQuery`, `HandleStatusReply`, `CoordHandleStatusReply` | `spec/06-sharding-partitioning.md` (Range Directory), `spec/08-transactions.md` (Identity and Retries, Failure Cases) | Planned `Status` recovery RPC across participants and generation handoffs |
| `ReceiveDecide`, `ApplyDeferred` | `spec/08-transactions.md` (Apply, Apply Order Inside a Range) | `basisdb-mvcc/src/store.rs` (`Store::apply`), `basisdb-node/src/txn.rs` (`KvState::apply_txn`) |
| `DropMessage`, `DuplicateMessage` | `spec/06-sharding-partitioning.md`, `spec/08-transactions.md` | Lossy, duplicating network over `basisdb-node/src/transport.rs` (`PeerTransport`) |

## Invariant Mapping

| Invariant or Property | Spec Section | Rust / Runtime Guarantee |
| --- | --- | --- |
| `TypeOK` | `spec/06-sharding-partitioning.md`, `spec/08-transactions.md` | State-machine type safety across ownership and transaction state |
| `UniqueOwner` | `spec/06-sharding-partitioning.md` (Who Decides, Properties) | Every key has exactly one owning range at every state (`basisdb-node/src/range.rs`) |
| `DirectoryPartitionsKeyspace` | `spec/06-sharding-partitioning.md` (Range Descriptor, Range Directory) | Range 0 directory descriptors stay exhaustive and non-overlapping |
| `NoTopologyChangeWhilePending` | `spec/06-sharding-partitioning.md` (Splits, Merges, Properties), `spec/08-transactions.md` (Failure Cases: Splits) | No split, fence, or merge applies while its range holds a pending transaction or deferred entry |
| `ClosedPromise`, `ClosedMonotonic`, `FencedClosedFrozen` | `spec/08-transactions.md` (Invariants: Closed promise), `spec/06-sharding-partitioning.md` (Merges, step 2) | No range admits at or below its closed timestamp, closed never decreases, and a fenced range's closed timestamp stays frozen |
| `StaleRouteNeverAdmitted` | `spec/06-sharding-partitioning.md` (Range Directory, Properties) | Stale routes and non-serving ranges never admit a transaction |
| `StatusResolutionSound` | `spec/06-sharding-partitioning.md` (Range Directory), `spec/08-transactions.md` (Identity and Retries, Failure Cases) | Coordinator `Status` resolution after a stale-route or fence refusal agrees with the committed or durably refused outcome |
| `Atomicity` | `spec/08-transactions.md` (Guarantees, Invariants: One branch) | Every participant decides and applies the same outcome |
| `CommitRule` | `spec/08-transactions.md` (Invariants: Commit rule) | Commit requires every planned participant's admission, and abort requires at least one participant's durable refusal |
| `DecisionNeverChanges` | `spec/08-transactions.md` (Outcome), `spec/06-sharding-partitioning.md` (Splits, Merges) | Decided outcomes never change and are preserved across splits and merges |
| `PendingConsistent` | `spec/08-transactions.md` (Admission, Range state) | Pending holds only transactions without a decided or applied outcome |
| `WaitsPointDown` | `spec/08-transactions.md` (Invariants: Waits point down) | Admitted timestamps on a range are unique, so wait edges point strictly down |
| `SerializabilityAcrossTopologyChanges` | `spec/08-transactions.md` (Guarantees, Why It Is Safe), `spec/06-sharding-partitioning.md` (Splits, Merges, Properties) | Committed transactions serialize in timestamp order and every key's current owner preserves all applied writes and decided outcomes across splits and merges |

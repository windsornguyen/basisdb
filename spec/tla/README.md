# BasisDB Whole-Design TLA+ Model

`BasisDB.tla` checks safety across BasisDB's range ownership protocol
(`spec/06-sharding-partitioning.md`) and single-round timestamp commit protocol
(`spec/08-transactions.md`). Composing both protocols checks ownership handoffs,
stale routing, and transaction recovery across topology changes.

The model verifies five guarantees:

- Ownership and the range 0 directory partition the keyspace.
- Splits and merges require drained ranges.
- Fenced ranges apply no mutations.
- No range admits a stale route.
- Transactions stay atomic and serializable with no lost or reordered writes
  across a topology change.

The bounded model covers 2 keys, 2 ranges, at most one topology change, and 2
compare-and-branch transactions in a write-skew pattern. The topology change is
a `Split` from 1 range to 2 or a `Merge` from 2 ranges to 1. Executions include
deferred entries, range 0 directory publishing, stale cached routes,
coordinator crashes, status queries, and a lossy, duplicating network.

## Running TLC

Check `BasisDB.tla` against `BasisDB.cfg` from `spec/tla/`. TLC requires Java
21 and `tla2tools.jar`.

```bash
java -XX:+UseParallelGC -cp ~/.local/share/tla/tla2tools.jar \
  tlc2.TLC -workers auto -config BasisDB.cfg BasisDB.tla
```

Run `ci/check-models.sh` to check every model in the repository.

## Action Mapping

Each model action maps to its specification rule and Rust implementation
status.

| TLA+ Action | Spec Section | Rust Implementation |
| --- | --- | --- |
| `Split`, `PublishSplitToDirectory` | `spec/06-sharding-partitioning.md` (Splits, Range Directory), `spec/08-transactions.md` (Failure Cases: Splits) | Planned: extends `basisdb-node/src/range.rs` (`Range`, `Span`, `Ranges`) |
| `Fence`, `DecideMerge`, `AbortMerge`, `Retire`, `ReleaseFence`, `QueryMergeDecision`, `AnswerMergeDecision`, `ResendDirectoryPublish`, `PublishMergeToDirectory` | `spec/06-sharding-partitioning.md` (Merges, Who Decides, Range Directory), `spec/08-transactions.md` (Failure Cases: Merges) | Planned: extends `basisdb-node/src/range.rs` and `basisdb-node/src/command.rs` |
| `RefreshRouteCache` | `spec/06-sharding-partitioning.md` (Range Directory) | Planned: refreshes cached descriptors from range 0 |
| `StartTxn`, `CoordinatorCrash` | `spec/08-transactions.md` (Cross-Range Transactions: Plan, Pick `t`, Admit, Failure Cases: Coordinator crash) | Planned cross-range coordinator. Single-range path lives in `basisdb-node/src/txn.rs` (`KvApi::txn_apply`) |
| `AdvanceClosed` | `spec/08-transactions.md` (Invariants: Closed promise) | Planned closed-timestamp progression (`basisdb-mvcc/src/store.rs`, `Store::applied`) |
| `HandleAdmit`, `HandleAdmitReply` | `spec/06-sharding-partitioning.md` (Range Directory), `spec/08-transactions.md` (Admission) | Planned generation-checked admission. Single-range admission lives in `basisdb-node/src/txn.rs` (`admit`) |
| `EvaluateAtTimestamp`, `HandleEvalReply`, `CoordinatorDecideCommit` | `spec/08-transactions.md` (Evaluate at `t`, Choose the branch) | `basisdb-mvcc/src/txn.rs` (`Compare::holds`), `basisdb-mvcc/src/store.rs` (`Store::holds`) |
| `SendStatusQuery`, `CoordSendStatusQuery`, `HandleStatusQuery`, `HandleStatusReply`, `CoordHandleStatusReply` | `spec/06-sharding-partitioning.md` (Range Directory), `spec/08-transactions.md` (Identity and Retries, Failure Cases) | Planned `Status` recovery RPC across participants and generation handoffs |
| `ReceiveDecide`, `ApplyDeferred` | `spec/08-transactions.md` (Apply, Apply Order Inside a Range) | `basisdb-mvcc/src/store.rs` (`Store::apply`), `basisdb-node/src/txn.rs` (`KvState::apply_txn`) |
| `DropMessage`, `DuplicateMessage` | `spec/06-sharding-partitioning.md`, `spec/08-transactions.md` | Lossy, duplicating network over `basisdb-node/src/transport.rs` (`PeerTransport`) |

## Invariant Mapping

Each invariant or temporal property enforces a safety guarantee from
`spec/06-sharding-partitioning.md` or `spec/08-transactions.md`.

| Invariant or Property | Spec Section | Rust / Runtime Guarantee |
| --- | --- | --- |
| `TypeOK` | `spec/06-sharding-partitioning.md`, `spec/08-transactions.md` | State-machine type safety across ownership and transaction state |
| `UniqueOwner` | `spec/06-sharding-partitioning.md` (Who Decides, Properties) | Every key has exactly one owning range in every state (`basisdb-node/src/range.rs`) |
| `DirectoryPartitionsKeyspace` | `spec/06-sharding-partitioning.md` (Range Descriptor, Range Directory) | Range 0 directory descriptors cover the keyspace without overlap |
| `NoTopologyChangeWhilePending` | `spec/06-sharding-partitioning.md` (Splits, Merges, Properties), `spec/08-transactions.md` (Failure Cases: Splits) | No split, fence, or merge applies while its range holds a pending transaction or deferred entry |
| `ClosedPromise`, `ClosedMonotonic`, `FencedClosedFrozen` | `spec/08-transactions.md` (Invariants: Closed promise), `spec/06-sharding-partitioning.md` (Merges, step 2) | No range admits at or below its closed timestamp. Closed timestamps never decrease. A fenced range freezes its closed timestamp |
| `StaleRouteNeverAdmitted` | `spec/06-sharding-partitioning.md` (Range Directory, Properties) | No range admits a transaction from a stale route or while not serving |
| `StatusResolutionSound` | `spec/06-sharding-partitioning.md` (Range Directory), `spec/08-transactions.md` (Identity and Retries, Failure Cases) | Coordinator `Status` resolution after a stale-route or fence refusal matches the committed outcome or a durable refusal |
| `Atomicity` | `spec/08-transactions.md` (Guarantees, Invariants: One branch) | Every participant decides and applies the same outcome |
| `CommitRule` | `spec/08-transactions.md` (Invariants: Commit rule) | Commit requires admission by every planned participant. Abort requires a durable refusal by at least one participant |
| `DecisionNeverChanges` | `spec/08-transactions.md` (Outcome), `spec/06-sharding-partitioning.md` (Splits, Merges) | Decided outcomes never change. Splits and merges preserve them |
| `PendingConsistent` | `spec/08-transactions.md` (Admission, Range state) | Every pending transaction has no decided or applied outcome |
| `WaitsPointDown` | `spec/08-transactions.md` (Invariants: Waits point down) | Each range admits distinct timestamps. Every wait edge points to a strictly lower timestamp |
| `SerializabilityAcrossTopologyChanges` | `spec/08-transactions.md` (Guarantees, Why It Is Safe), `spec/06-sharding-partitioning.md` (Splits, Merges, Properties) | Committed transactions serialize in timestamp order. Each key's current owner preserves every applied write and decided outcome across splits and merges |

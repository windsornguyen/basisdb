# CrossRangeCommit TLA+ Model

`CrossRangeCommit.tla` checks BasisDB's single-round timestamp commit protocol
across ranges (`spec/08-transactions.md`): parallel admission, late and
duplicate timestamp refusals, closed-timestamp advancement, MVCC versioned
reads below `t`, `TransactionState.deferred` entries, deferral of evaluation
and apply behind lower-timestamp pending or deferred writes, compare refusals,
coordinator crashes, asynchronous participant pauses, and status-query recovery
over a lossy, duplicating network.

The workload models two concurrent cross-range compare-and-branch transactions
where both transactions write both ranges and update each record's version
count from state strictly below `t` (`tx 1` compares `k1 = 0` on `r1`, `tx 2`
compares `k2 = 0` on `r2` or deterministically refuses its compare), checking
closed-promise safety, atomicity, commit-rule soundness, decision immutability,
pending consistency, downward-only waits, serializability in timestamp order,
and whole-transaction snapshots.

Each participant range's Raft group is modeled as an atomic committed state
machine.

## Running TLC

From this directory, with Java 21 and `tla2tools.jar` installed:

```bash
java -XX:+UseParallelGC -cp ~/.local/share/tla/tla2tools.jar \
  tlc2.TLC -workers auto -config CrossRangeCommit.cfg CrossRangeCommit.tla
```

Or run every model in the repository with `ci/check-models.sh`.

## Action Mapping

| TLA+ Action | Spec Section | Rust Implementation |
| --- | --- | --- |
| `StartTxn` | `spec/08-transactions.md` (Cross-Range Transactions: Plan, Pick `t`, Admit) | Planned cross-range coordinator, single-range entry point is `basisdb-node/src/txn.rs` (`KvApi::txn_apply`, `admit`) |
| `CoordinatorCrash` | `spec/08-transactions.md` (Failure Cases: Coordinator crash) | Stateless coordinator, no durable coordinator record |
| `AdvanceClosed` | `spec/08-transactions.md` (Invariants: Closed promise), `spec/02-timestamps.md` | Planned closed-timestamp advancement, single-range applied revision is `basisdb-mvcc/src/store.rs` (`Store::applied`) |
| `HandleAdmit` | `spec/08-transactions.md` (Cross-Range Transactions: Admission) | Planned `TransactionState` admission apply in range state machine (`spec/08-transactions.md`) |
| `HandleAdmitReply` | `spec/08-transactions.md` (Cross-Range Transactions: Abort on a refusal) | Planned coordinator refusal handling |
| `EvaluateAtTimestamp` | `spec/08-transactions.md` (Cross-Range Transactions: Evaluate at `t`, Apply Order Inside a Range) | `basisdb-mvcc/src/txn.rs` (`Compare::holds`) and `basisdb-mvcc/src/store.rs` (`Store::holds`), cross-range deferral planned |
| `HandleEvalReply`, `CoordinatorDecideCommit` | `spec/08-transactions.md` (Cross-Range Transactions: Choose the branch) | Planned coordinator branch conjunction over participant answers |
| `SendStatusQuery`, `HandleStatusQuery`, `HandleStatusReply` | `spec/08-transactions.md` (Failure Cases: Coordinator crash) | Planned `Status` query RPC and empty closing entry on unadmitted ranges |
| `ReceiveDecide`, `ApplyDeferred` | `spec/08-transactions.md` (Cross-Range Transactions: Apply, Apply Order Inside a Range) | `basisdb-mvcc/src/store.rs` (`Store::apply`) and `basisdb-node/src/txn.rs` (`KvState::apply_txn`), cross-range decide and deferral planned |
| `DropMessage`, `DuplicateMessage` | `spec/08-transactions.md` (Identity and Retries) | Network fault model, idempotent retry by transaction identity |

## Invariant Mapping

| Invariant or Property | Spec Section | Rust / Runtime Guarantee |
| --- | --- | --- |
| `TypeOK` | `spec/08-transactions.md` (Range state) | Type safety of `Txn`, `TxnOutcome`, `Record`, `Version` in `basisdb-mvcc/src/txn.rs` and `basisdb-mvcc/src/store.rs` |
| `ClosedPromise`, `ClosedMonotonic` | `spec/08-transactions.md` (Invariants: Closed promise) | No range admits at or below its closed timestamp, and closed never decreases |
| `Atomicity` | `spec/08-transactions.md` (Guarantees, Invariants: One branch) | Every participant decides and applies the same outcome and branch (`TxnOutcome`) |
| `CommitRule` | `spec/08-transactions.md` (Invariants: Closed promise, Durable answers, Commit rule) | Commit implies every participant durably admitted `tx`, abort implies some participant durably refused `tx` (`closed >= t` or `Duplicate`) |
| `DecisionNeverChanges` | `spec/08-transactions.md` (Outcome, Identity and Retries) | Once a participant records a decided outcome for a transaction identity, that outcome never changes |
| `PendingConsistent` | `spec/08-transactions.md` (Admission, Range state) | Pending holds only transactions without a decided or applied outcome |
| `WaitsPointDown` | `spec/08-transactions.md` (Invariants: Waits point down) | Admitted timestamps on a range are unique, so wait edges point strictly down |
| `Serializability` | `spec/08-transactions.md` (Guarantees, Invariants: One branch, Timestamp order, Why It Is Safe) | Committed transactions have distinct timestamps, compare refusals write nothing, and every applied write and version count equals serial execution in timestamp order (`Store::apply`) |
| `WholeTransactions` | `spec/08-transactions.md` (Guarantees), `spec/01-mvcc.md` (Invariants: Whole transactions) | At every timestamp resolved across all ranges, every range exposes the same committed snapshot |

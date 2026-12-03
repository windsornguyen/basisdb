# CrossRangeCommit TLA+ Model

`CrossRangeCommit.tla` checks BasisDB's single-round timestamp commit protocol
across ranges (`spec/08-transactions.md`): parallel admission, late and
duplicate timestamp refusals, closed-timestamp advancement, MVCC versioned
reads below `t`, deferral behind lower-timestamp pending writes, coordinator
crashes, participant crashes and recovery, and status-query resolution over a
lossy, duplicating network.

The workload models two concurrent cross-range compare-and-branch transactions
in a write-skew pattern (`tx 1` compares `k1 = 0` on `r1` and writes `k2` on
`r2`; `tx 2` compares `k2 = 0` on `r2` and writes `k1` on `r1`), checking
atomicity, commit-rule soundness, decision immutability, and serializability in
timestamp order.

Each participant range's Raft group is modeled as an atomic committed state
machine.

## Running TLC

From this directory, with Java 21 and `tla2tools.jar` installed:

```bash
java -XX:+UseParallelGC -cp ~/.local/share/tla/tla2tools.jar \
  tlc2.TLC -workers auto -deadlock -config CrossRangeCommit.cfg CrossRangeCommit.tla
```

Or run every model in the repository with `ci/check-models.sh`.

## Action Mapping

| TLA+ Action | Spec Section | Rust Implementation |
| --- | --- | --- |
| `StartTxn` | `spec/08-transactions.md` (Cross-Range Transactions: Plan, Pick `t`, Admit) | Planned cross-range coordinator; single-range entry point is `basisdb-node/src/txn.rs` (`KvApi::txn_apply`, `admit`) |
| `CoordinatorCrash` | `spec/08-transactions.md` (Failure Cases: Coordinator crash) | Stateless coordinator; no durable coordinator record |
| `ParticipantCrash`, `ParticipantRecover` | `spec/08-transactions.md` (Failure Cases: Participant down, Participant leader change) | Durable range log and manifest recovery (`basisdb-node/src/runtime.rs`, `basisdb-storage/src/manifest.rs`) |
| `AdvanceClosed` | `spec/08-transactions.md` (Invariants: Closed promise); `spec/02-timestamps.md` | Planned closed-timestamp advancement; single-range applied revision is `basisdb-mvcc/src/store.rs` (`Store::applied`) |
| `HandleAdmit` | `spec/08-transactions.md` (Cross-Range Transactions: Admission) | Planned `TransactionState` admission apply in range state machine (`spec/08-transactions.md`) |
| `HandleAdmitReply` | `spec/08-transactions.md` (Cross-Range Transactions: Abort on a refusal) | Planned coordinator refusal handling |
| `EvaluateAtTimestamp` | `spec/08-transactions.md` (Cross-Range Transactions: Evaluate at `t`; Apply Order Inside a Range) | `basisdb-mvcc/src/txn.rs` (`Compare::holds`) and `basisdb-mvcc/src/store.rs` (`Store::holds`); cross-range deferral planned |
| `HandleEvalReply`, `CoordinatorDecideCommit` | `spec/08-transactions.md` (Cross-Range Transactions: Choose the branch) | Planned coordinator branch conjunction over participant bits |
| `SendStatusQuery`, `HandleStatusQuery`, `HandleStatusReply` | `spec/08-transactions.md` (Failure Cases: Coordinator crash) | Planned `Status` query RPC and empty closing entry on unadmitted ranges |
| `ApplyDecide` | `spec/08-transactions.md` (Cross-Range Transactions: Apply; Apply Order Inside a Range) | `basisdb-mvcc/src/store.rs` (`Store::apply`) and `basisdb-node/src/txn.rs` (`KvState::apply_txn`); cross-range decide entry planned |
| `DropMessage`, `DuplicateMessage` | `spec/08-transactions.md` (Identity and Retries) | Network fault model; idempotent retry by transaction identity |

## Invariant Mapping

| Invariant | Spec Section | Rust / Runtime Guarantee |
| --- | --- | --- |
| `TypeOK` | `spec/08-transactions.md` (Range state) | Type safety of `Txn`, `TxnOutcome`, `Record`, `Version` in `basisdb-mvcc/src/txn.rs` and `basisdb-mvcc/src/store.rs` |
| `Atomicity` | `spec/08-transactions.md` (Guarantees; Invariants: One branch) | Every participant decides and applies the same outcome and branch (`TxnOutcome`) |
| `CommitRule` | `spec/08-transactions.md` (Invariants: Closed promise, Durable answers, Commit rule) | Commit implies every participant durably admitted `tx`; abort implies some participant durably refused `tx` (`closed >= t` or `Duplicate`) |
| `DecisionNeverChanges` | `spec/08-transactions.md` (Outcome; Identity and Retries) | Once a participant records a decided outcome for a transaction identity, that outcome never changes |
| `Serializability` | `spec/08-transactions.md` (Guarantees; Invariants: Timestamp order; Why It Is Safe) | Committed transactions have distinct timestamps and every applied branch and MVCC write equals serial execution in timestamp order (`Store::apply`) |

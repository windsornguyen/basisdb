# RangeOwnership TLA+ Model

`RangeOwnership.tla` checks BasisDB's range ownership protocol: proposal and
apply validation on splits and fences, moves, concurrent and chained merges
(`ProposeFence`, `ApplyFence`, `DecideMerge`, `AbortMergeOnRequest`,
`PersistMergeManifest`, `Retire`, `ReleaseFence`), replica tombstones across
split restarts and moves, drained-range checks for pending transactions and
deferred entries, range 0 directory publishing, stale cached routes, leader
crashes at any step, and a lossy, duplicating network.

Each range's Raft group is modeled as an atomic, totally ordered state machine.
Raft internals are checked separately in `dedalus-labs/raft`.

## Running TLC

From this directory, with Java 21 and `tla2tools.jar` installed:

```bash
java -XX:+UseParallelGC -cp ~/.local/share/tla/tla2tools.jar \
  tlc2.TLC -workers auto -config RangeOwnership.cfg RangeOwnership.tla
```

Or run every model in the repository with `ci/check-models.sh`.

## Action Mapping

| TLA+ Action | Spec Section | Rust Implementation |
| --- | --- | --- |
| `ProposeSplit`, `ApplySplit`, `RestartReplicaCheckSplit` | `spec/06-sharding-partitioning.md` (Splits) | Planned, extends `basisdb-node/src/range.rs` (`Range`, `Span`, `Ranges`) and `basisdb-node/src/command.rs` (`KvCommand`) |
| `AddLearner`, `PromoteLearner`, `RemoveReplica` | `spec/06-sharding-partitioning.md` (Moves) | `basisdb-node/src/admin.rs` (`AdminService::change_membership`, `AdminService::set_members`, `admit`) |
| `TransferLeadership` | `spec/06-sharding-partitioning.md` (Moves) | `basisdb-node/src/admin.rs` (`AdminService::transfer_leadership`) |
| `LeaderCrash`, `ElectLeader` | `spec/06-sharding-partitioning.md` (Ownership and Fencing, Who Decides) | `basisdb-node/src/runtime.rs` (`RaftRuntime` leader lifecycle) |
| `BeginPendingTxn`, `CompletePendingTxn`, `BeginDeferredEntry`, `DrainDeferredEntry` | `spec/06-sharding-partitioning.md` (Splits, Merges), `spec/08-transactions.md` (Cross-Range Transactions) | Planned, drains `TransactionState.pending` and `TransactionState.deferred` before splits and merges |
| `ProposeFence`, `ApplyFence` | `spec/06-sharding-partitioning.md` (Merges, step 2) | Planned, generation-checked range-log fence entry on right range `R` |
| `ResendMergeRequest`, `DecideMerge`, `AbortMergeOnRequest`, `IgnoreDuplicateMergeRequest`, `PersistMergeManifest` | `spec/06-sharding-partitioning.md` (Merges, steps 3 and 4, Who Decides) | Planned, range-log `Merge` and `AbortMerge` entries on left range `L` and durable manifest barrier |
| `QueryMergeDecision`, `AnswerMergeDecision` | `spec/06-sharding-partitioning.md` (Who Decides, Merges, step 4) | Planned, committed-state decision query committing `AbortMerge` if serving and undecided |
| `Retire`, `ReleaseFence` | `spec/06-sharding-partitioning.md` (Merges, step 4) | Planned, retires `R` with tombstones after `Merge` manifests persist or releases fence on `AbortMerge` |
| `ResendDirectoryPublish`, `PublishSplitToDirectory`, `PublishMergeToDirectory`, `PublishMoveToDirectory` | `spec/06-sharding-partitioning.md` (Range Directory) | Planned, conditional range 0 transactions under `meta/` |
| `RefreshRouteCache`, `ApplyOrRefuseClientRequest` | `spec/06-sharding-partitioning.md` (Range Directory) | `basisdb-node/src/range.rs` (`Ranges::for_key`, `Ranges::for_span`, `Span::covers`), generation check planned |
| `DropMessage`, `DuplicateMessage` | `spec/06-sharding-partitioning.md` (Range Directory, Merges) | Network fault model over `basisdb-node/src/transport.rs` (`PeerTransport`) |

## Invariant Mapping

| Invariant | Spec Section | Rust / Runtime Guarantee |
| --- | --- | --- |
| `TypeOK` | `spec/06-sharding-partitioning.md` (Range Descriptor) | Type safety of `RangeId`, `Span`, and descriptor fields in `basisdb-node/src/range.rs` |
| `UniqueOwner` | `spec/06-sharding-partitioning.md` (Range Descriptor, Who Decides, Properties) | Every key has exactly one owning range (`Ranges::spans`, `Ranges::for_key`) |
| `AppliedWithinCommittedSpan` | `spec/06-sharding-partitioning.md` (Who Decides, Range Directory, Properties) | Requests apply only on the unique serving owner whose committed span and generation match (`Span::covers`, `Ranges::for_keys`) |
| `MergeCompletesOrLeavesBothServing` | `spec/06-sharding-partitioning.md` (Merges, Properties) | `Merge` and `AbortMerge` are mutually exclusive, every committed merge decision is retained across splits and merges, a retired range's span is owned by a live range, and serving ranges never overlap |
| `FencedStateFrozen` | `spec/06-sharding-partitioning.md` (Merges, step 2) | A fenced range never changes its span, generation, merge decisions, or membership while fenced |
| `NoTopologyChangeWhilePending` | `spec/06-sharding-partitioning.md` (Splits, Merges, Properties), `spec/08-transactions.md` (Failure Cases: Splits) | No split, fence, or merge applies while its range holds a pending transaction or deferred entry |
| `DirectoryPartitionsKeyspace` | `spec/06-sharding-partitioning.md` (Range Descriptor, Range Directory) | Range 0 directory descriptors stay exhaustive and non-overlapping |
| `ReplicaCountMaintained` | `spec/06-sharding-partitioning.md` (Moves) | A live range never drops below its target replica count during a move (`AdminService::change_membership`) |
| `RetiredObjectsNamed` | `spec/06-sharding-partitioning.md` (Merges, step 4) | A range retires only after the left range's members persist durable manifests naming its shared objects |
| `NoTombstonedReplicaActive` | `spec/06-sharding-partitioning.md` (Splits, Moves) | A retired range hosts no replicas, and any active replica or learner has a higher replica id than any leave tombstone on that node |

----------------------------- MODULE BasisDB -----------------------------
(*
 * Verify safety across BasisDB's range ownership (spec/06) and single-round
 * timestamp commit (spec/08) protocols.
 *
 * Composing both protocols checks ownership handoffs, stale routing, and
 * transaction recovery. Ownership stays unique. Topology changes
 * wait for drained ranges with no pending transactions and no deferred
 * entries. Fenced ranges apply no mutations. Transactions stay atomic and
 * serializable with no lost or reordered writes across splits and merges.
 *
 * Bounds cover 2 keys, 2 ranges, at most one topology change, and 2
 * compare-and-branch transactions in a write-skew pattern. The topology
 * change is a Split from 1 range to 2 or a Merge from 2 ranges to 1.
 *)

EXTENDS Integers, FiniteSets, TLC

CONSTANTS
    MaxTimestamp,   \* Transaction commit timestamps span 1..MaxTimestamp
    MaxMsgCopies,   \* Maximum duplicate copies of one message in flight
    MaxInFlight,    \* Maximum total messages in flight
    Nil             \* Model value for absence

Keys            == {1, 2}
RangeIds        == {1, 2}
Txns            == {1, 2}
Timestamps      == 1..MaxTimestamp
\* Merge or fence release advances closed timestamps one step past MaxTimestamp.
ClosedTimes     == 0..(MaxTimestamp + 1)
AllVersionTimes == 0..MaxTimestamp
Generations     == 0..2
Values          == {0, 1, 2}

RangeStatuses  == {"unborn", "serving", "fenced", "retired"}
MergeOutcomes  == {"undecided", "merged", "aborted"}
TxnOutcomes    == {"none", "committed_success", "committed_failure", "aborted"}
WriteOutcomes  == {"committed_success", "committed_failure"}
CoordPhases    == {"init", "active", "resolving", "done", "crashed"}

SpanOne    == [start |-> 1, end |-> 2]
SpanTwo    == [start |-> 2, end |-> 3]
SpanFull   == [start |-> 1, end |-> 3]
ValidSpans == {SpanOne, SpanTwo, SpanFull}

SpanKeys(sp) == {k \in Keys : sp.start <= k /\ k < sp.end}

VARIABLES
    \* Range ownership state (spec 06).
    rangeStatus,            \* [RangeIds -> RangeStatuses]
    rangeSpan,              \* [RangeIds -> ValidSpans \cup {Nil}]
    rangeGeneration,        \* [RangeIds -> Generations]
    rangeFence,             \* [RangeIds -> BOOLEAN]: TRUE when a merge fences range 2
    rangeMergeDecision,     \* [RangeIds -> MergeOutcomes] (single merge attempt)
    topologyChanges,        \* 0..1: limits model to at most one split or merge
    directory,              \* [RangeIds -> [span, generation] \cup {Nil}]
    cachedDirectory,        \* Client/coordinator directory snapshot, current or stale
    topologyWhilePending,   \* Latch: TRUE if split, fence, or merge applies on an undrained range

    \* Range transaction and MVCC storage state (spec 08).
    closed,                 \* [RangeIds -> ClosedTimes]
    pending,                \* [RangeIds -> [Txns -> BOOLEAN]]
    everAdmitted,           \* [RangeIds -> [Txns -> BOOLEAN]]
    duplicateRefused,       \* [RangeIds -> [Txns -> BOOLEAN]]
    deferred,               \* [RangeIds -> [Txns -> TxnOutcomes]]
    decided,                \* [RangeIds -> [Txns -> TxnOutcomes]]
    firstDecided,           \* [RangeIds -> [Txns -> TxnOutcomes]]
    applied,                \* [RangeIds -> [Txns -> TxnOutcomes]]
    appliedWrite,           \* [Txns -> BOOLEAN]: TRUE after tx writes WriteKey(tx)
    versions,               \* [RangeIds -> [Keys -> [AllVersionTimes -> Values \cup {Nil}]]]
    evalSent,               \* [Txns -> BOOLEAN]
    closedPromiseViolation, \* Latch: TRUE if Admit admits with t <= closed[r]
    staleAdmitViolation,    \* Latch: TRUE if Admit admits while not serving or with a wrong generation

    \* Coordinator volatile state. Crashes lose it and decisions clear it.
    txTs,                   \* [Txns -> Timestamps \cup {Nil}]
    txParticipants,         \* [Txns -> SUBSET RangeIds]
    txExpectedGen,          \* [Txns -> [RangeIds -> Generations]]
    coordPhase,             \* [Txns -> CoordPhases]
    coordAdmitted,          \* [Txns -> [RangeIds -> BOOLEAN]]
    coordBit,               \* [Txns -> BOOLEAN \cup {Nil}]
    coordResolved,          \* [Txns -> TxnOutcomes]: outcome coordinator resolves via Status

    \* Network message bag.
    messages

ownershipVars == <<rangeStatus, rangeSpan, rangeGeneration, rangeFence,
                   rangeMergeDecision, topologyChanges, directory,
                   cachedDirectory, topologyWhilePending>>
txnVars       == <<closed, pending, everAdmitted, duplicateRefused, deferred,
                   decided, firstDecided, applied, appliedWrite, versions,
                   evalSent, closedPromiseViolation, staleAdmitViolation>>
coordVars     == <<txTs, txParticipants, txExpectedGen, coordPhase,
                   coordAdmitted, coordBit, coordResolved>>
networkVars   == <<messages>>

vars == <<ownershipVars, txnVars, coordVars, networkVars>>

-----------------------------------------------------------------------------
\* Message bag helpers.

WithMessage(m, msgs) ==
    IF m \in DOMAIN msgs THEN
        [msgs EXCEPT ![m] = IF msgs[m] < MaxMsgCopies THEN msgs[m] + 1 ELSE MaxMsgCopies]
    ELSE
        msgs @@ (m :> 1)

WithoutMessage(m, msgs) ==
    IF m \in DOMAIN msgs THEN
        IF msgs[m] > 1 THEN
            [msgs EXCEPT ![m] = msgs[m] - 1]
        ELSE
            [k \in (DOMAIN msgs) \ {m} |-> msgs[k]]
    ELSE
        msgs

AddMessages(S, msgs) ==
    LET AddAll[T \in SUBSET S] ==
            IF T = {} THEN msgs
            ELSE LET x == CHOOSE e \in T : TRUE
                 IN WithMessage(x, AddAll[T \ {x}])
    IN AddAll[S]

BagSize(msgs) ==
    LET Sum[S \in SUBSET DOMAIN msgs] ==
            IF S = {} THEN 0
            ELSE LET x == CHOOSE e \in S : TRUE
                 IN msgs[x] + Sum[S \ {x}]
    IN Sum[DOMAIN msgs]

Send(m) ==
    LET next == WithMessage(m, messages) IN
    /\ BagSize(next) <= MaxInFlight
    /\ messages' = next

SendSet(S) ==
    LET next == AddMessages(S, messages) IN
    /\ BagSize(next) <= MaxInFlight
    /\ messages' = next

Discard(m) == messages' = WithoutMessage(m, messages)

Reply(response, request) ==
    LET next == WithMessage(response, WithoutMessage(request, messages)) IN
    /\ BagSize(next) <= MaxInFlight
    /\ messages' = next

Max2(a, b) == IF a >= b THEN a ELSE b

-----------------------------------------------------------------------------
\* Transaction workload (write-skew pattern over keys {1, 2}).
\* tx 1 compares key 1 = 0 and writes key 2 (1 on success, 2 on failure).
\* tx 2 compares key 2 = 0 and writes key 1 (1 on success, 2 on failure).

CompareKey(tx) == IF tx = 1 THEN 1 ELSE 2
WriteKey(tx)   == IF tx = 1 THEN 2 ELSE 1

WriteValue(outcome) == IF outcome = "committed_success" THEN 1 ELSE 2

\* MVCC read of key k on range r strictly below timestamp t.
ValueBelow(r, k, t) ==
    LET writtenTimes == {s \in AllVersionTimes : s < t /\ versions[r][k][s] # Nil}
        latest       == CHOOSE s \in writtenTimes : \A u \in writtenTimes : u <= s
    IN versions[r][k][latest]

\* Evaluate tx's compare on range r if r owns CompareKey(tx), else TRUE.
EvalCompare(tx, r, t) ==
    IF rangeSpan[r] # Nil /\ CompareKey(tx) \in SpanKeys(rangeSpan[r])
    THEN ValueBelow(r, CompareKey(tx), t) = 0
    ELSE TRUE

HasPending(r)  == \E tx \in Txns : pending[r][tx]
HasDeferred(r) == \E tx \in Txns : deferred[r][tx] # "none"
IsDrained(r)   == ~HasPending(r) /\ ~HasDeferred(r)

\* TRUE if a lower-timestamp pending transaction or deferred Decide entry on r
\* writes a key that tx compares or writes.
BlockedByLowerPending(tx, r, t) ==
    \E other \in Txns :
        /\ other # tx
        /\ (pending[r][other] \/ deferred[r][other] \in WriteOutcomes)
        /\ txTs[other] < t
        /\ WriteKey(other) \in SpanKeys(rangeSpan[r])
        /\ (WriteKey(other) = CompareKey(tx) \/ WriteKey(other) = WriteKey(tx))

HasAdmittedAtTimestamp(r, tx, t) ==
    \E other \in Txns :
        /\ other # tx
        /\ everAdmitted[r][other]
        /\ txTs[other] = t

HasCommittedMerge ==
    \E r \in RangeIds : rangeStatus[r] \in {"serving", "fenced"} /\ rangeMergeDecision[r] = "merged"

OwnsKey(r, k) ==
    /\ rangeSpan[r] # Nil
    /\ k \in SpanKeys(rangeSpan[r])
    /\ \/ rangeStatus[r] = "serving"
       \/ (rangeStatus[r] = "fenced" /\ ~HasCommittedMerge)

OwnersOf(k) == {r \in RangeIds : OwnsKey(r, k)}
OwnerOf(k)  == CHOOSE r \in RangeIds : OwnsKey(r, k)

EmptyAdmitted   == [r \in RangeIds |-> FALSE]
InitialVersions == [k \in Keys |-> [t \in AllVersionTimes |-> IF t = 0 THEN 0 ELSE Nil]]

-----------------------------------------------------------------------------
\* Initial states start with 1 range owning {1, 2} (enables Split) or 2 ranges
\* owning {1} and {2} (enables Merge).

CommonTxnInit ==
    /\ closed = [r \in RangeIds |-> 0]
    /\ pending = [r \in RangeIds |-> [tx \in Txns |-> FALSE]]
    /\ everAdmitted = [r \in RangeIds |-> [tx \in Txns |-> FALSE]]
    /\ duplicateRefused = [r \in RangeIds |-> [tx \in Txns |-> FALSE]]
    /\ deferred = [r \in RangeIds |-> [tx \in Txns |-> "none"]]
    /\ decided = [r \in RangeIds |-> [tx \in Txns |-> "none"]]
    /\ firstDecided = [r \in RangeIds |-> [tx \in Txns |-> "none"]]
    /\ applied = [r \in RangeIds |-> [tx \in Txns |-> "none"]]
    /\ appliedWrite = [tx \in Txns |-> FALSE]
    /\ versions = [r \in RangeIds |-> InitialVersions]
    /\ evalSent = [tx \in Txns |-> FALSE]
    /\ closedPromiseViolation = FALSE
    /\ staleAdmitViolation = FALSE
    /\ txTs = [tx \in Txns |-> Nil]
    /\ txParticipants = [tx \in Txns |-> {}]
    /\ txExpectedGen = [tx \in Txns |-> [r \in RangeIds |-> 0]]
    /\ coordPhase = [tx \in Txns |-> "init"]
    /\ coordAdmitted = [tx \in Txns |-> EmptyAdmitted]
    /\ coordBit = [tx \in Txns |-> Nil]
    /\ coordResolved = [tx \in Txns |-> "none"]
    /\ messages = << >>

InitSingleRange ==
    /\ rangeStatus = [r \in RangeIds |-> IF r = 1 THEN "serving" ELSE "unborn"]
    /\ rangeSpan = [r \in RangeIds |-> IF r = 1 THEN SpanFull ELSE Nil]
    /\ rangeGeneration = [r \in RangeIds |-> IF r = 1 THEN 1 ELSE 0]
    /\ rangeFence = [r \in RangeIds |-> FALSE]
    /\ rangeMergeDecision = [r \in RangeIds |-> "undecided"]
    /\ topologyChanges = 0
    /\ directory = [r \in RangeIds |->
                        IF r = 1 THEN [span |-> SpanFull, generation |-> 1] ELSE Nil]
    /\ cachedDirectory = [r \in RangeIds |->
                        IF r = 1 THEN [span |-> SpanFull, generation |-> 1] ELSE Nil]
    /\ topologyWhilePending = FALSE
    /\ CommonTxnInit

InitTwoRanges ==
    /\ rangeStatus = [r \in RangeIds |-> "serving"]
    /\ rangeSpan = [r \in RangeIds |-> IF r = 1 THEN SpanOne ELSE SpanTwo]
    /\ rangeGeneration = [r \in RangeIds |-> 1]
    /\ rangeFence = [r \in RangeIds |-> FALSE]
    /\ rangeMergeDecision = [r \in RangeIds |-> "undecided"]
    /\ topologyChanges = 0
    /\ directory = [r \in RangeIds |->
                        IF r = 1 THEN [span |-> SpanOne, generation |-> 1]
                        ELSE [span |-> SpanTwo, generation |-> 1]]
    /\ cachedDirectory = [r \in RangeIds |->
                        IF r = 1 THEN [span |-> SpanOne, generation |-> 1]
                        ELSE [span |-> SpanTwo, generation |-> 1]]
    /\ topologyWhilePending = FALSE
    /\ CommonTxnInit

Init == InitSingleRange \/ InitTwoRanges

-----------------------------------------------------------------------------
\* Topology change actions (spec 06: Split, Fence, DecideMerge, AbortMerge,
\* Retire, ReleaseFence, Directory publish, and route cache refresh).

\* Split range 1 ([1, 3)) at key 2 into range 1 ([1, 2)) and range 2 ([2, 3)).
\* Range 1 must hold no pending transaction and no deferred entry.
\* Child range 2 inherits closed, decided outcomes, and MVCC versions for its keys.
Split ==
    /\ topologyChanges = 0
    /\ rangeStatus[1] = "serving"
    /\ rangeSpan[1] = SpanFull
    /\ rangeStatus[2] = "unborn"
    /\ IsDrained(1)
    /\ rangeStatus' = [rangeStatus EXCEPT ![2] = "serving"]
    /\ rangeSpan' = [rangeSpan EXCEPT ![1] = SpanOne, ![2] = SpanTwo]
    /\ rangeGeneration' = [rangeGeneration EXCEPT ![1] = 2, ![2] = 2]
    /\ topologyChanges' = 1
    /\ topologyWhilePending' = (topologyWhilePending \/ ~IsDrained(1))
    /\ closed' = [closed EXCEPT ![2] = closed[1]]
    /\ decided' = [decided EXCEPT ![2] = decided[1]]
    /\ firstDecided' = [firstDecided EXCEPT ![2] = firstDecided[1]]
    /\ applied' = [applied EXCEPT ![2] = applied[1]]
    /\ versions' = [versions EXCEPT ![2] = versions[1]]
    /\ Send([type |-> "PublishSplit"])
    /\ UNCHANGED <<rangeFence, rangeMergeDecision, directory, cachedDirectory,
                   pending, everAdmitted, duplicateRefused, deferred,
                   appliedWrite, evalSent, closedPromiseViolation,
                   staleAdmitViolation, coordVars>>

\* Range 0 publishes the split descriptors after Split commits.
PublishSplitToDirectory(m) ==
    /\ m \in DOMAIN messages
    /\ m.type = "PublishSplit"
    /\ directory[1] # Nil
    /\ directory[1].generation = 1
    /\ directory' = [directory EXCEPT
            ![1] = [span |-> SpanOne, generation |-> 2],
            ![2] = [span |-> SpanTwo, generation |-> 2]]
    /\ Discard(m)
    /\ UNCHANGED <<rangeStatus, rangeSpan, rangeGeneration, rangeFence,
                   rangeMergeDecision, topologyChanges, cachedDirectory,
                   topologyWhilePending, txnVars, coordVars>>

\* Right range 2 commits Fence as its vote to merge into left range 1.
\* Range 2 must hold no pending transaction and no deferred entry.
Fence ==
    /\ topologyChanges = 0
    /\ rangeStatus[2] = "serving"
    /\ rangeSpan[2] = SpanTwo
    /\ IsDrained(2)
    /\ rangeStatus' = [rangeStatus EXCEPT ![2] = "fenced"]
    /\ rangeFence' = [rangeFence EXCEPT ![2] = TRUE]
    /\ topologyChanges' = 1
    /\ topologyWhilePending' = (topologyWhilePending \/ ~IsDrained(2))
    /\ Send([type |-> "MergeRequest", rightClosed |-> closed[2], leftGen |-> directory[1].generation])
    /\ UNCHANGED <<rangeSpan, rangeGeneration, rangeMergeDecision,
                   directory, cachedDirectory, txnVars, coordVars>>

\* Left range 1 commits DecideMerge when drained and its generation matches.
\* It absorbs range 2's span, MVCC versions for key 2, and decided outcomes.
\* It advances closed above range 2's closed timestamp at fence.
DecideMerge(m) ==
    /\ m \in DOMAIN messages
    /\ m.type = "MergeRequest"
    /\ rangeStatus[1] = "serving"
    /\ rangeSpan[1] = SpanOne
    /\ rangeGeneration[1] = m.leftGen
    /\ rangeMergeDecision[1] = "undecided"
    /\ IsDrained(1)
    /\ LET newClosed == Max2(closed[1], m.rightClosed) + 1
           mergedDec == [tx \in Txns |->
                            IF decided[1][tx] # "none" THEN decided[1][tx]
                            ELSE decided[2][tx]]
           mergedFirst == [tx \in Txns |->
                            IF firstDecided[1][tx] # "none" THEN firstDecided[1][tx]
                            ELSE firstDecided[2][tx]]
           mergedApp == [tx \in Txns |->
                            IF applied[1][tx] # "none" THEN applied[1][tx]
                            ELSE applied[2][tx]]
           mergedVer == [versions[1] EXCEPT ![2] = versions[2][2]]
           nextMsgs  == AddMessages(
                          {[type |-> "PublishMerge"],
                           [type |-> "MergeDecisionReply", outcome |-> "merged"]},
                          WithoutMessage(m, messages))
       IN
       /\ BagSize(nextMsgs) <= MaxInFlight
       /\ rangeSpan' = [rangeSpan EXCEPT ![1] = SpanFull]
       /\ rangeGeneration' = [rangeGeneration EXCEPT ![1] = 2]
       /\ rangeMergeDecision' = [rangeMergeDecision EXCEPT ![1] = "merged"]
       /\ topologyWhilePending' = (topologyWhilePending \/ ~IsDrained(1))
       /\ closed' = [closed EXCEPT ![1] = newClosed]
       /\ decided' = [decided EXCEPT ![1] = mergedDec]
       /\ firstDecided' = [firstDecided EXCEPT ![1] = mergedFirst]
       /\ applied' = [applied EXCEPT ![1] = mergedApp]
       /\ versions' = [versions EXCEPT ![1] = mergedVer]
       /\ messages' = nextMsgs
       /\ UNCHANGED <<rangeStatus, rangeFence, topologyChanges, directory, cachedDirectory,
                      pending, everAdmitted, duplicateRefused, deferred, appliedWrite,
                      evalSent, closedPromiseViolation, staleAdmitViolation, coordVars>>

\* Left range 1 commits AbortMerge when undrained or rejecting the merge.
AbortMerge(m) ==
    /\ m \in DOMAIN messages
    /\ m.type = "MergeRequest"
    /\ rangeStatus[1] = "serving"
    /\ rangeMergeDecision[1] = "undecided"
    /\ rangeMergeDecision' = [rangeMergeDecision EXCEPT ![1] = "aborted"]
    /\ Reply([type |-> "MergeDecisionReply", outcome |-> "aborted"], m)
    /\ UNCHANGED <<rangeStatus, rangeSpan, rangeGeneration, rangeFence,
                   topologyChanges, directory, cachedDirectory,
                   topologyWhilePending, txnVars, coordVars>>

\* Range 2 retires on a DecideMerge reply.
Retire(m) ==
    /\ m \in DOMAIN messages
    /\ m.type = "MergeDecisionReply"
    /\ m.outcome = "merged"
    /\ rangeStatus[2] = "fenced"
    /\ rangeStatus' = [rangeStatus EXCEPT ![2] = "retired"]
    /\ rangeFence' = [rangeFence EXCEPT ![2] = FALSE]
    /\ Discard(m)
    /\ UNCHANGED <<rangeSpan, rangeGeneration, rangeMergeDecision, topologyChanges,
                   directory, cachedDirectory, topologyWhilePending, txnVars, coordVars>>

\* Range 2 releases its fence on an AbortMerge reply (spec 06: Merges step 2).
\* It advances closed to the release entry's timestamp and resumes serving.
ReleaseFence(m) ==
    /\ m \in DOMAIN messages
    /\ m.type = "MergeDecisionReply"
    /\ m.outcome = "aborted"
    /\ rangeStatus[2] = "fenced"
    /\ rangeStatus' = [rangeStatus EXCEPT ![2] = "serving"]
    /\ rangeFence' = [rangeFence EXCEPT ![2] = FALSE]
    /\ closed' = [closed EXCEPT ![2] = closed[2] + 1]
    /\ Discard(m)
    /\ UNCHANGED <<rangeSpan, rangeGeneration, rangeMergeDecision, topologyChanges,
                   directory, cachedDirectory, topologyWhilePending,
                   pending, everAdmitted, duplicateRefused, deferred, decided,
                   firstDecided, applied, appliedWrite, versions, evalSent,
                   closedPromiseViolation, staleAdmitViolation, coordVars>>

\* Fenced range 2 queries range 1 for the merge decision after message loss.
QueryMergeDecision ==
    /\ rangeStatus[2] = "fenced"
    /\ [type |-> "QueryMergeDecision"] \notin DOMAIN messages
    /\ Send([type |-> "QueryMergeDecision"])
    /\ UNCHANGED <<ownershipVars, txnVars, coordVars>>

\* Range 1 answers QueryMergeDecision from committed state (spec 06: Who Decides).
\* If undecided, range 1 commits AbortMerge and replies aborted.
AnswerMergeDecision(m) ==
    /\ m \in DOMAIN messages
    /\ m.type = "QueryMergeDecision"
    /\ rangeStatus[1] = "serving"
    /\ IF rangeMergeDecision[1] # "undecided" THEN
           /\ Reply([type |-> "MergeDecisionReply", outcome |-> rangeMergeDecision[1]], m)
           /\ UNCHANGED <<ownershipVars, txnVars, coordVars>>
       ELSE
           /\ rangeMergeDecision' = [rangeMergeDecision EXCEPT ![1] = "aborted"]
           /\ Reply([type |-> "MergeDecisionReply", outcome |-> "aborted"], m)
           /\ UNCHANGED <<rangeStatus, rangeSpan, rangeGeneration, rangeFence,
                          topologyChanges, directory, cachedDirectory,
                          topologyWhilePending, txnVars, coordVars>>

\* Range 1 resends an unacknowledged directory update to range 0 after message loss.
ResendDirectoryPublish ==
    /\ rangeGeneration[1] = 2
    /\ directory[1].generation = 1
    /\ LET pubMsg == IF rangeSpan[1] = SpanOne
                     THEN [type |-> "PublishSplit"]
                     ELSE [type |-> "PublishMerge"]
       IN /\ pubMsg \notin DOMAIN messages
          /\ Send(pubMsg)
    /\ UNCHANGED <<ownershipVars, txnVars, coordVars>>

\* Range 0 publishes the merged descriptor after DecideMerge commits.
PublishMergeToDirectory(m) ==
    /\ m \in DOMAIN messages
    /\ m.type = "PublishMerge"
    /\ directory[1] # Nil
    /\ directory[2] # Nil
    /\ directory[1].generation = 1
    /\ directory[2].generation = 1
    /\ directory' = [directory EXCEPT
            ![1] = [span |-> SpanFull, generation |-> 2],
            ![2] = Nil]
    /\ Discard(m)
    /\ UNCHANGED <<rangeStatus, rangeSpan, rangeGeneration, rangeFence,
                   rangeMergeDecision, topologyChanges, cachedDirectory,
                   topologyWhilePending, txnVars, coordVars>>

\* Client/coordinator refreshes its cached route table from range 0's directory.
RefreshRouteCache ==
    /\ cachedDirectory # directory
    /\ cachedDirectory' = directory
    /\ UNCHANGED <<rangeStatus, rangeSpan, rangeGeneration, rangeFence,
                   rangeMergeDecision, topologyChanges, directory,
                   topologyWhilePending, txnVars, coordVars, networkVars>>

-----------------------------------------------------------------------------
\* Transaction protocol actions (spec 08, routed through cachedDirectory).

\* Coordinator plans participants from cachedDirectory (current or stale).
\* It picks timestamp t and sends Admit with each participant's expected generation.
StartTxn(tx, t) ==
    /\ coordPhase[tx] = "init"
    /\ t \in Timestamps
    /\ LET parts == {r \in RangeIds : cachedDirectory[r] # Nil} IN
       /\ parts # {}
       /\ txTs' = [txTs EXCEPT ![tx] = t]
       /\ txParticipants' = [txParticipants EXCEPT ![tx] = parts]
       /\ txExpectedGen' = [txExpectedGen EXCEPT ![tx] =
            [r \in RangeIds |-> IF r \in parts THEN cachedDirectory[r].generation ELSE 0]]
       /\ coordPhase' = [coordPhase EXCEPT ![tx] = "active"]
       /\ SendSet({[type |-> "Admit", tx |-> tx, ts |-> t, to |-> r,
                    expectedGen |-> cachedDirectory[r].generation] : r \in parts})
       /\ UNCHANGED <<ownershipVars, txnVars, coordAdmitted, coordBit, coordResolved>>

\* Coordinator crashes at any active step and loses all volatile state.
CoordinatorCrash(tx) ==
    /\ coordPhase[tx] = "active"
    /\ coordPhase' = [coordPhase EXCEPT ![tx] = "crashed"]
    /\ coordAdmitted' = [coordAdmitted EXCEPT ![tx] = EmptyAdmitted]
    /\ coordBit' = [coordBit EXCEPT ![tx] = Nil]
    /\ UNCHANGED <<ownershipVars, txnVars, txTs, txParticipants, txExpectedGen,
                   coordResolved, networkVars>>

\* A live serving range advances its closed timestamp.
AdvanceClosed(r) ==
    /\ rangeStatus[r] = "serving"
    /\ closed[r] < MaxTimestamp
    /\ closed' = [closed EXCEPT ![r] = closed[r] + 1]
    /\ UNCHANGED <<ownershipVars, pending, everAdmitted, duplicateRefused, deferred,
                   decided, firstDecided, applied, appliedWrite, versions, evalSent,
                   closedPromiseViolation, staleAdmitViolation, coordVars, networkVars>>

\* Participant decides Admit in spec 08 (Admission) order.
\* It checks serving status and generation, then recorded decision, then closed and duplicate timestamps.
HandleAdmit(m) ==
    /\ m \in DOMAIN messages
    /\ m.type = "Admit"
    /\ LET r  == m.to
           tx == m.tx
           t  == m.ts
       IN
       /\ rangeStatus[r] \in {"serving", "fenced"}
       /\ IF rangeStatus[r] # "serving" \/ rangeGeneration[r] # m.expectedGen THEN
              \* Refuse fenced ranges or stale generations without mutating range state (spec 08: Admission).
              /\ Reply([type |-> "AdmitReply", tx |-> tx, from |-> r, answer |-> "stale_route"], m)
              /\ UNCHANGED <<ownershipVars, txnVars, coordVars>>
          ELSE IF decided[r][tx] # "none" THEN
              /\ Reply([type |-> "AdmitReply", tx |-> tx, from |-> r,
                        answer |-> IF decided[r][tx] = "aborted" THEN "late" ELSE "admitted"], m)
              /\ UNCHANGED <<ownershipVars, txnVars, coordVars>>
          ELSE IF everAdmitted[r][tx] THEN
              /\ Reply([type |-> "AdmitReply", tx |-> tx, from |-> r, answer |-> "admitted"], m)
              /\ UNCHANGED <<ownershipVars, txnVars, coordVars>>
          ELSE IF duplicateRefused[r][tx] THEN
              /\ Reply([type |-> "AdmitReply", tx |-> tx, from |-> r, answer |-> "duplicate"], m)
              /\ UNCHANGED <<ownershipVars, txnVars, coordVars>>
          ELSE IF t <= closed[r] THEN
              /\ Reply([type |-> "AdmitReply", tx |-> tx, from |-> r, answer |-> "late"], m)
              /\ UNCHANGED <<ownershipVars, txnVars, coordVars>>
          ELSE IF HasAdmittedAtTimestamp(r, tx, t) THEN
              /\ duplicateRefused' = [duplicateRefused EXCEPT ![r][tx] = TRUE]
              /\ Reply([type |-> "AdmitReply", tx |-> tx, from |-> r, answer |-> "duplicate"], m)
              /\ UNCHANGED <<ownershipVars, closed, pending, everAdmitted, deferred,
                             decided, firstDecided, applied, appliedWrite, versions,
                             evalSent, closedPromiseViolation, staleAdmitViolation, coordVars>>
          ELSE
              /\ pending' = [pending EXCEPT ![r][tx] = TRUE]
              /\ everAdmitted' = [everAdmitted EXCEPT ![r][tx] = TRUE]
              /\ closedPromiseViolation' = (closedPromiseViolation \/ t <= closed[r])
              /\ staleAdmitViolation' = (staleAdmitViolation
                                         \/ rangeStatus[r] # "serving"
                                         \/ rangeGeneration[r] # m.expectedGen)
              /\ Reply([type |-> "AdmitReply", tx |-> tx, from |-> r, answer |-> "admitted"], m)
              /\ UNCHANGED <<ownershipVars, closed, duplicateRefused, deferred,
                             decided, firstDecided, applied, appliedWrite, versions,
                             evalSent, coordVars>>

\* Coordinator aborts on a durable refusal (late or duplicate).
\* On a stale-route or fence refusal, the coordinator resolves through Status instead of aborting (spec 06, spec 08).
HandleAdmitReply(m) ==
    /\ m \in DOMAIN messages
    /\ m.type = "AdmitReply"
    /\ LET tx == m.tx
           r  == m.from
       IN
       /\ coordPhase[tx] = "active"
       /\ IF m.answer = "admitted" THEN
              /\ coordAdmitted' = [coordAdmitted EXCEPT ![tx][r] = TRUE]
              /\ Discard(m)
              /\ UNCHANGED <<ownershipVars, txnVars, txTs, txParticipants,
                             txExpectedGen, coordPhase, coordBit, coordResolved>>
          ELSE IF m.answer = "stale_route" THEN
              /\ coordPhase' = [coordPhase EXCEPT ![tx] = "resolving"]
              /\ coordAdmitted' = [coordAdmitted EXCEPT ![tx] = EmptyAdmitted]
              /\ coordBit' = [coordBit EXCEPT ![tx] = Nil]
              /\ Discard(m)
              /\ UNCHANGED <<ownershipVars, txnVars, txTs, txParticipants,
                             txExpectedGen, coordResolved>>
          ELSE
              /\ LET next == AddMessages(
                               {[type |-> "Decide", tx |-> tx,
                                 outcome |-> "aborted", to |-> p] :
                                   p \in {q \in txParticipants[tx] : coordAdmitted[tx][q]}},
                               WithoutMessage(m, messages))
                 IN /\ BagSize(next) <= MaxInFlight
                    /\ messages' = next
              /\ coordPhase' = [coordPhase EXCEPT ![tx] = "done"]
              /\ coordAdmitted' = [coordAdmitted EXCEPT ![tx] = EmptyAdmitted]
              /\ coordBit' = [coordBit EXCEPT ![tx] = Nil]
              /\ UNCHANGED <<ownershipVars, txnVars, txTs, txParticipants,
                             txExpectedGen, coordResolved>>

\* Compare participant evaluates tx's compare at t once t is closed and unblocked.
EvaluateAtTimestamp(r, tx) ==
    /\ rangeStatus[r] = "serving"
    /\ pending[r][tx]
    /\ ~evalSent[tx]
    /\ CompareKey(tx) \in SpanKeys(rangeSpan[r])
    /\ LET t == txTs[tx] IN
       /\ closed[r] >= t
       /\ ~BlockedByLowerPending(tx, r, t)
       /\ evalSent' = [evalSent EXCEPT ![tx] = TRUE]
       /\ Send([type |-> "EvalReply", tx |-> tx, from |-> r, bit |-> EvalCompare(tx, r, t)])
       /\ UNCHANGED <<ownershipVars, closed, pending, everAdmitted, duplicateRefused,
                      deferred, decided, firstDecided, applied, appliedWrite, versions,
                      closedPromiseViolation, staleAdmitViolation, coordVars>>

HandleEvalReply(m) ==
    /\ m \in DOMAIN messages
    /\ m.type = "EvalReply"
    /\ LET tx == m.tx IN
       /\ coordPhase[tx] = "active"
       /\ coordBit' = [coordBit EXCEPT ![tx] = m.bit]
       /\ Discard(m)
       /\ UNCHANGED <<ownershipVars, txnVars, txTs, txParticipants, txExpectedGen,
                      coordPhase, coordAdmitted, coordResolved>>

CoordinatorDecideCommit(tx) ==
    /\ coordPhase[tx] \in {"active", "resolving"}
    /\ coordBit[tx] # Nil
    /\ \A r \in txParticipants[tx] : coordAdmitted[tx][r]
    /\ LET branch == IF coordBit[tx] = TRUE
                     THEN "committed_success"
                     ELSE "committed_failure"
       IN
       /\ coordPhase' = [coordPhase EXCEPT ![tx] = "done"]
       /\ coordAdmitted' = [coordAdmitted EXCEPT ![tx] = EmptyAdmitted]
       /\ coordBit' = [coordBit EXCEPT ![tx] = Nil]
       /\ SendSet({[type |-> "Decide", tx |-> tx, outcome |-> branch, to |-> p]
                     : p \in txParticipants[tx]})
       /\ UNCHANGED <<ownershipVars, txnVars, txTs, txParticipants,
                      txExpectedGen, coordResolved>>

\* Range 0 records right range R's retired span on PublishMergeToDirectory so
\* Status queries for a retired right range reach the range owning its span (spec 06).
RetiredSpan(r) ==
    IF r = 2 /\ directory[1] # Nil
       /\ directory[1].span = SpanFull /\ directory[1].generation = 2
    THEN SpanTwo
    ELSE Nil

RoutesStatusTarget(p, gen, target) ==
    /\ directory[target] # Nil
    /\ LET pKeys == IF p = 1 /\ gen = 1 /\ directory[2] # Nil /\ directory[2].generation = 2
                    THEN Keys
                    ELSE IF directory[p] # Nil
                    THEN SpanKeys(directory[p].span)
                    ELSE IF RetiredSpan(p) # Nil
                    THEN SpanKeys(RetiredSpan(p))
                    ELSE {}
       IN SpanKeys(directory[target].span) \cap pKeys # {}

SuccOfParticipant(r, p, gen) ==
    \/ (r = p /\ rangeGeneration[r] >= gen)
    \/ (p = 1 /\ gen = 1 /\ r = 2 /\ rangeGeneration[2] = 2)
    \/ (p = 2 /\ r = 1 /\ rangeMergeDecision[1] = "merged")

SendStatusQuery(r, tx) ==
    /\ rangeStatus[r] = "serving"
    /\ pending[r][tx]
    /\ closed[r] >= txTs[tx]
    /\ IF txParticipants[tx] = {r} THEN
          /\ ~BlockedByLowerPending(tx, r, txTs[tx])
          /\ LET branch == IF EvalCompare(tx, r, txTs[tx])
                           THEN "committed_success" ELSE "committed_failure"
                 msg    == [type |-> "Decide", tx |-> tx, outcome |-> branch, to |-> r]
             IN /\ msg \notin DOMAIN messages
                /\ Send(msg)
       ELSE
          \E p \in txParticipants[tx] \ {r}, target \in RangeIds :
              /\ RoutesStatusTarget(p, txExpectedGen[tx][p], target)
              /\ LET msg == [type        |-> "Status",
                             tx          |-> tx,
                             ts          |-> txTs[tx],
                             targetRange |-> p,
                             targetGen   |-> txExpectedGen[tx][p],
                             from        |-> r,
                             to          |-> target]
                 IN /\ msg \notin DOMAIN messages
                    /\ Send(msg)
    /\ UNCHANGED <<ownershipVars, txnVars, coordVars>>

CoordSendStatusQuery(tx, p, target) ==
    /\ coordPhase[tx] = "resolving"
    /\ p \in txParticipants[tx]
    /\ ~coordAdmitted[tx][p]
    /\ RoutesStatusTarget(p, txExpectedGen[tx][p], target)
    /\ LET msg == [type        |-> "Status",
                   tx          |-> tx,
                   ts          |-> txTs[tx],
                   targetRange |-> p,
                   targetGen   |-> txExpectedGen[tx][p],
                   from        |-> 0,
                   to          |-> target]
       IN /\ msg \notin DOMAIN messages
          /\ Send(msg)
    /\ UNCHANGED <<ownershipVars, txnVars, coordVars>>

HandleStatusQuery(m) ==
    /\ m \in DOMAIN messages
    /\ m.type = "Status"
    /\ LET r   == m.to
           tx  == m.tx
           t   == m.ts
           p   == m.targetRange
           gen == m.targetGen
       IN
       /\ rangeStatus[r] \in {"serving", "fenced"}
       /\ SuccOfParticipant(r, p, gen)
       /\ IF decided[r][tx] # "none" THEN
              /\ Reply([type |-> "StatusReply", tx |-> tx, targetRange |-> p,
                        from |-> r, to |-> m.from,
                        status |-> "decided", outcome |-> decided[r][tx], bit |-> Nil], m)
              /\ UNCHANGED <<ownershipVars, txnVars, coordVars>>
          ELSE IF r # p \/ rangeGeneration[r] > gen THEN
              /\ Reply([type |-> "StatusReply", tx |-> tx, targetRange |-> p,
                        from |-> r, to |-> m.from,
                        status |-> "refused", outcome |-> "none", bit |-> Nil], m)
              /\ UNCHANGED <<ownershipVars, txnVars, coordVars>>
          ELSE IF pending[r][tx] THEN
              /\ rangeStatus[r] = "serving"
              /\ closed[r] >= t
              /\ ~BlockedByLowerPending(tx, r, t)
              /\ Reply([type |-> "StatusReply", tx |-> tx, targetRange |-> p,
                        from |-> r, to |-> m.from,
                        status |-> "admitted", outcome |-> "none",
                        bit |-> EvalCompare(tx, r, t)], m)
              /\ UNCHANGED <<ownershipVars, txnVars, coordVars>>
          ELSE IF duplicateRefused[r][tx] \/ closed[r] >= t THEN
              /\ Reply([type |-> "StatusReply", tx |-> tx, targetRange |-> p,
                        from |-> r, to |-> m.from,
                        status |-> "refused", outcome |-> "none", bit |-> Nil], m)
              /\ UNCHANGED <<ownershipVars, txnVars, coordVars>>
          ELSE
              /\ rangeStatus[r] = "serving"
              /\ closed' = [closed EXCEPT ![r] = t]
              /\ Reply([type |-> "StatusReply", tx |-> tx, targetRange |-> p,
                        from |-> r, to |-> m.from,
                        status |-> "refused", outcome |-> "none", bit |-> Nil], m)
              /\ UNCHANGED <<ownershipVars, pending, everAdmitted, duplicateRefused,
                             deferred, decided, firstDecided, applied, appliedWrite,
                             versions, evalSent, closedPromiseViolation,
                             staleAdmitViolation, coordVars>>

RecordDecideEntry(r, tx, outcome) ==
    IF applied[r][tx] # "none" \/ deferred[r][tx] # "none" THEN
        UNCHANGED <<pending, deferred, decided, firstDecided, evalSent>>
    ELSE
        /\ pending' = [pending EXCEPT ![r][tx] = FALSE]
        /\ deferred' = [deferred EXCEPT ![r][tx] = outcome]
        /\ decided' = [decided EXCEPT ![r][tx] = outcome]
        /\ firstDecided' = [firstDecided EXCEPT
              ![r][tx] = IF firstDecided[r][tx] = "none" THEN outcome ELSE firstDecided[r][tx]]
        /\ evalSent' = IF CompareKey(tx) \in SpanKeys(rangeSpan[r])
                       THEN [evalSent EXCEPT ![tx] = FALSE]
                       ELSE evalSent

HandleStatusReply(m) ==
    /\ m \in DOMAIN messages
    /\ m.type = "StatusReply"
    /\ m.to \in RangeIds
    /\ LET r     == m.to
           tx    == m.tx
           t     == txTs[tx]
           parts == txParticipants[tx]
       IN
       /\ rangeStatus[r] = "serving"
       /\ IF m.status = "decided" THEN
              /\ LET next == AddMessages(
                               {[type |-> "Decide", tx |-> tx,
                                 outcome |-> m.outcome, to |-> p] : p \in parts \ {r}},
                               WithoutMessage(m, messages))
                 IN /\ BagSize(next) <= MaxInFlight
                    /\ messages' = next
              /\ RecordDecideEntry(r, tx, m.outcome)
              /\ UNCHANGED <<ownershipVars, closed, everAdmitted, duplicateRefused,
                             applied, appliedWrite, versions, closedPromiseViolation,
                             staleAdmitViolation, coordVars>>
          ELSE IF m.status = "refused" THEN
              /\ LET next == AddMessages(
                               {[type |-> "Decide", tx |-> tx,
                                 outcome |-> "aborted", to |-> p] : p \in parts \ {r}},
                               WithoutMessage(m, messages))
                 IN /\ BagSize(next) <= MaxInFlight
                    /\ messages' = next
              /\ RecordDecideEntry(r, tx, "aborted")
              /\ UNCHANGED <<ownershipVars, closed, everAdmitted, duplicateRefused,
                             applied, appliedWrite, versions, closedPromiseViolation,
                             staleAdmitViolation, coordVars>>
          ELSE
              /\ pending[r][tx]
              /\ closed[r] >= t
              /\ ~BlockedByLowerPending(tx, r, t)
              /\ LET branch == IF EvalCompare(tx, r, t) /\ m.bit
                               THEN "committed_success" ELSE "committed_failure"
                     next   == AddMessages(
                                 {[type |-> "Decide", tx |-> tx,
                                   outcome |-> branch, to |-> p] : p \in parts \ {r}},
                                 WithoutMessage(m, messages))
                 IN /\ BagSize(next) <= MaxInFlight
                    /\ messages' = next
                    /\ RecordDecideEntry(r, tx, branch)
              /\ UNCHANGED <<ownershipVars, closed, everAdmitted, duplicateRefused,
                             applied, appliedWrite, versions, closedPromiseViolation,
                             staleAdmitViolation, coordVars>>

CoordHandleStatusReply(m) ==
    /\ m \in DOMAIN messages
    /\ m.type = "StatusReply"
    /\ m.to = 0
    /\ LET tx    == m.tx
           p     == m.targetRange
           parts == txParticipants[tx]
       IN
       /\ coordPhase[tx] = "resolving"
       /\ IF m.status = "decided" THEN
              /\ LET next == AddMessages(
                               {[type |-> "Decide", tx |-> tx,
                                 outcome |-> m.outcome, to |-> q] :
                                   q \in {x \in parts : rangeStatus[x] = "serving"}},
                               WithoutMessage(m, messages))
                 IN /\ BagSize(next) <= MaxInFlight
                    /\ messages' = next
              /\ coordPhase' = [coordPhase EXCEPT ![tx] = "done"]
              /\ coordAdmitted' = [coordAdmitted EXCEPT ![tx] = EmptyAdmitted]
              /\ coordBit' = [coordBit EXCEPT ![tx] = Nil]
              /\ coordResolved' = [coordResolved EXCEPT ![tx] = m.outcome]
              /\ UNCHANGED <<ownershipVars, txnVars, txTs, txParticipants, txExpectedGen>>
          ELSE IF m.status = "refused" THEN
              /\ LET next == AddMessages(
                               {[type |-> "Decide", tx |-> tx,
                                 outcome |-> "aborted", to |-> q] :
                                   q \in {x \in parts : coordAdmitted[tx][x]}},
                               WithoutMessage(m, messages))
                 IN /\ BagSize(next) <= MaxInFlight
                    /\ messages' = next
              /\ coordPhase' = [coordPhase EXCEPT ![tx] = "done"]
              /\ coordAdmitted' = [coordAdmitted EXCEPT ![tx] = EmptyAdmitted]
              /\ coordBit' = [coordBit EXCEPT ![tx] = Nil]
              /\ coordResolved' = [coordResolved EXCEPT ![tx] = "aborted"]
              /\ UNCHANGED <<ownershipVars, txnVars, txTs, txParticipants, txExpectedGen>>
          ELSE
              /\ coordAdmitted' = [coordAdmitted EXCEPT ![tx][p] = TRUE]
              /\ coordBit' = IF CompareKey(tx) \in SpanKeys(rangeSpan[m.from])
                             THEN [coordBit EXCEPT ![tx] = m.bit]
                             ELSE coordBit
              /\ Discard(m)
              /\ UNCHANGED <<ownershipVars, txnVars, txTs, txParticipants,
                             txExpectedGen, coordPhase, coordResolved>>

\* Participant commits Decide into deferred and applies in timestamp order.
ReceiveDecide(m) ==
    /\ m \in DOMAIN messages
    /\ m.type = "Decide"
    /\ LET r       == m.to
           tx      == m.tx
           outcome == m.outcome
       IN
       /\ rangeStatus[r] = "serving"
       /\ (outcome \in WriteOutcomes => (everAdmitted[r][tx] \/ decided[r][tx] = outcome))
       /\ RecordDecideEntry(r, tx, outcome)
       /\ Discard(m)
       /\ UNCHANGED <<ownershipVars, closed, everAdmitted, duplicateRefused,
                      applied, appliedWrite, versions, closedPromiseViolation,
                      staleAdmitViolation, coordVars>>

ApplyDeferred(r, tx) ==
    /\ rangeStatus[r] = "serving"
    /\ deferred[r][tx] # "none"
    /\ LET outcome == deferred[r][tx]
           t       == txTs[tx]
       IN
       /\ IF outcome = "aborted" THEN
              /\ deferred' = [deferred EXCEPT ![r][tx] = "none"]
              /\ applied' = [applied EXCEPT ![r][tx] = "aborted"]
              /\ UNCHANGED <<ownershipVars, closed, pending, everAdmitted, duplicateRefused,
                             decided, firstDecided, appliedWrite, versions, evalSent,
                             closedPromiseViolation, staleAdmitViolation, coordVars,
                             networkVars>>
          ELSE
              /\ closed[r] >= t
              /\ ~BlockedByLowerPending(tx, r, t)
              /\ deferred' = [deferred EXCEPT ![r][tx] = "none"]
              /\ applied' = [applied EXCEPT ![r][tx] = outcome]
              /\ appliedWrite' = IF WriteKey(tx) \in SpanKeys(rangeSpan[r])
                                 THEN [appliedWrite EXCEPT ![tx] = TRUE]
                                 ELSE appliedWrite
              /\ versions' = IF WriteKey(tx) \in SpanKeys(rangeSpan[r])
                             THEN [versions EXCEPT ![r][WriteKey(tx)][t] = WriteValue(outcome)]
                             ELSE versions
              /\ UNCHANGED <<ownershipVars, closed, pending, everAdmitted, duplicateRefused,
                             decided, firstDecided, evalSent, closedPromiseViolation,
                             staleAdmitViolation, coordVars, networkVars>>

-----------------------------------------------------------------------------
\* Network faults.

DropMessage(m) ==
    /\ m \in DOMAIN messages
    /\ Discard(m)
    /\ UNCHANGED <<ownershipVars, txnVars, coordVars>>

DuplicateMessage(m) ==
    /\ m \in DOMAIN messages
    /\ messages[m] < MaxMsgCopies
    /\ Send(m)
    /\ UNCHANGED <<ownershipVars, txnVars, coordVars>>

Quiescent ==
    /\ topologyChanges = 1
    /\ \A r \in RangeIds : rangeStatus[r] # "fenced"
    /\ \A r \in RangeIds :
        directory[r] = IF rangeStatus[r] = "serving"
                       THEN [span |-> rangeSpan[r], generation |-> rangeGeneration[r]]
                       ELSE Nil
    /\ cachedDirectory = directory
    /\ \A tx \in Txns : coordPhase[tx] \in {"done", "crashed"}
    /\ \A r \in RangeIds : rangeStatus[r] = "serving" => closed[r] >= MaxTimestamp
    /\ \A r \in RangeIds, tx \in Txns : ~pending[r][tx] /\ deferred[r][tx] = "none"
    /\ DOMAIN messages = {}
    /\ UNCHANGED vars

-----------------------------------------------------------------------------
\* Next-state relation.

Next ==
    \/ Split
    \/ \E m \in DOMAIN messages : PublishSplitToDirectory(m)
    \/ Fence
    \/ \E m \in DOMAIN messages : DecideMerge(m)
    \/ \E m \in DOMAIN messages : AbortMerge(m)
    \/ \E m \in DOMAIN messages : Retire(m)
    \/ \E m \in DOMAIN messages : ReleaseFence(m)
    \/ QueryMergeDecision
    \/ \E m \in DOMAIN messages : AnswerMergeDecision(m)
    \/ ResendDirectoryPublish
    \/ \E m \in DOMAIN messages : PublishMergeToDirectory(m)
    \/ RefreshRouteCache
    \/ \E tx \in Txns, t \in Timestamps : StartTxn(tx, t)
    \/ \E tx \in Txns : CoordinatorCrash(tx)
    \/ \E r \in RangeIds : AdvanceClosed(r)
    \/ \E m \in DOMAIN messages : HandleAdmit(m)
    \/ \E m \in DOMAIN messages : HandleAdmitReply(m)
    \/ \E r \in RangeIds, tx \in Txns : EvaluateAtTimestamp(r, tx)
    \/ \E m \in DOMAIN messages : HandleEvalReply(m)
    \/ \E tx \in Txns : CoordinatorDecideCommit(tx)
    \/ \E r \in RangeIds, tx \in Txns : SendStatusQuery(r, tx)
    \/ \E tx \in Txns, p, target \in RangeIds : CoordSendStatusQuery(tx, p, target)
    \/ \E m \in DOMAIN messages : HandleStatusQuery(m)
    \/ \E m \in DOMAIN messages : HandleStatusReply(m)
    \/ \E m \in DOMAIN messages : CoordHandleStatusReply(m)
    \/ \E m \in DOMAIN messages : ReceiveDecide(m)
    \/ \E r \in RangeIds, tx \in Txns : ApplyDeferred(r, tx)
    \/ \E m \in DOMAIN messages : DropMessage(m)
    \/ \E m \in DOMAIN messages : DuplicateMessage(m)
    \/ Quiescent

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
\* Type invariant.

TypeOK ==
    /\ rangeStatus \in [RangeIds -> RangeStatuses]
    /\ rangeSpan \in [RangeIds -> ValidSpans \cup {Nil}]
    /\ rangeGeneration \in [RangeIds -> Generations]
    /\ rangeFence \in [RangeIds -> BOOLEAN]
    /\ rangeMergeDecision \in [RangeIds -> MergeOutcomes]
    /\ topologyChanges \in 0..1
    /\ topologyWhilePending \in BOOLEAN
    /\ closed \in [RangeIds -> ClosedTimes]
    /\ pending \in [RangeIds -> [Txns -> BOOLEAN]]
    /\ everAdmitted \in [RangeIds -> [Txns -> BOOLEAN]]
    /\ duplicateRefused \in [RangeIds -> [Txns -> BOOLEAN]]
    /\ deferred \in [RangeIds -> [Txns -> TxnOutcomes]]
    /\ decided \in [RangeIds -> [Txns -> TxnOutcomes]]
    /\ firstDecided \in [RangeIds -> [Txns -> TxnOutcomes]]
    /\ applied \in [RangeIds -> [Txns -> TxnOutcomes]]
    /\ appliedWrite \in [Txns -> BOOLEAN]
    /\ versions \in [RangeIds -> [Keys -> [AllVersionTimes -> Values \cup {Nil}]]]
    /\ evalSent \in [Txns -> BOOLEAN]
    /\ closedPromiseViolation \in BOOLEAN
    /\ staleAdmitViolation \in BOOLEAN
    /\ txTs \in [Txns -> Timestamps \cup {Nil}]
    /\ txParticipants \in [Txns -> SUBSET RangeIds]
    /\ txExpectedGen \in [Txns -> [RangeIds -> Generations]]
    /\ coordPhase \in [Txns -> CoordPhases]
    /\ coordAdmitted \in [Txns -> [RangeIds -> BOOLEAN]]
    /\ coordBit \in [Txns -> BOOLEAN \cup {Nil}]
    /\ coordResolved \in [Txns -> TxnOutcomes]
    /\ \A m \in DOMAIN messages : messages[m] \in 1..MaxMsgCopies

-----------------------------------------------------------------------------
\* Whole-design safety invariants and temporal properties.

CommittedTxns ==
    {tx \in Txns : \E r \in RangeIds :
        rangeStatus[r] # "unborn" /\ decided[r][tx] \in WriteOutcomes}

SerialBranch(tx) ==
    IF \A other \in CommittedTxns : txTs[tx] <= txTs[other]
    THEN "committed_success"
    ELSE "committed_failure"

DurablyRefused(p, tx) ==
    /\ txTs[tx] # Nil
    /\ p \in txParticipants[tx]
    /\ ~everAdmitted[p][tx]
    /\ \/ closed[p] >= txTs[tx]
       \/ duplicateRefused[p][tx]
       \/ rangeGeneration[p] > txExpectedGen[tx][p]
       \/ rangeStatus[p] = "retired"

\* Invariant 1: Every key has exactly one owning range at every state.
UniqueOwner ==
    \A k \in Keys : Cardinality(OwnersOf(k)) = 1

\* Invariant 2: Range 0 directory partitions the keyspace at every state.
DirectoryPartitionsKeyspace ==
    \A k \in Keys :
        Cardinality({r \in RangeIds :
            directory[r] # Nil /\ k \in SpanKeys(directory[r].span)}) = 1

\* Invariant 3: No split, fence, or merge applies while its range holds a
\* pending transaction or deferred entry.
NoTopologyChangeWhilePending ==
    /\ ~topologyWhilePending
    /\ \A r \in RangeIds : rangeStatus[r] = "fenced" => IsDrained(r)

\* Invariant 4 (Closed promise): No range admits at or below closed.
\* Closed timestamps never decrease.
ClosedPromise ==
    ~closedPromiseViolation

ClosedMonotonic ==
    [][\A r \in RangeIds : rangeStatus[r] # "unborn" => closed'[r] >= closed[r]]_vars

\* A fenced range keeps its closed timestamp unchanged (spec 06: Merges step 2).
FencedClosedFrozen ==
    [][\A r \in RangeIds :
        (rangeStatus[r] = "fenced" /\ rangeStatus'[r] = "fenced") =>
            closed'[r] = closed[r]]_vars

\* Invariant 5: No range admits a transaction from a stale route or while not serving.
StaleRouteNeverAdmitted ==
    ~staleAdmitViolation

\* Invariant 6 (Atomicity): Every participant of tx decides and applies the same outcome.
Atomicity ==
    \A tx \in Txns :
        /\ \A r1, r2 \in RangeIds :
            (rangeStatus[r1] # "unborn" /\ rangeStatus[r2] # "unborn"
             /\ decided[r1][tx] # "none" /\ decided[r2][tx] # "none") =>
                decided[r1][tx] = decided[r2][tx]
        /\ \A r1, r2 \in RangeIds :
            (rangeStatus[r1] # "unborn" /\ rangeStatus[r2] # "unborn"
             /\ applied[r1][tx] # "none" /\ applied[r2][tx] # "none") =>
                applied[r1][tx] = applied[r2][tx]
        /\ \A r \in RangeIds :
            (rangeStatus[r] # "unborn" /\ applied[r][tx] # "none") =>
                applied[r][tx] = decided[r][tx]

\* Invariant 7 (Commit rule, spec 08: Invariant 3): Commit requires every
\* participant's durable admission. Abort requires at least one participant's
\* durable refusal.
CommitRule ==
    \A tx \in Txns :
        /\ \A r \in RangeIds : ~(everAdmitted[r][tx] /\ duplicateRefused[r][tx])
        /\ (\E r \in RangeIds :
                rangeStatus[r] # "unborn" /\ decided[r][tx] \in WriteOutcomes) =>
            (\A p \in txParticipants[tx] : everAdmitted[p][tx])
        /\ (\E r \in RangeIds :
                rangeStatus[r] # "unborn" /\ decided[r][tx] = "aborted") =>
            (\E p \in txParticipants[tx] : DurablyRefused(p, tx))

\* Invariant 8 (Decision immutability): A decided outcome never changes on any
\* range, including across splits and merges.
DecisionNeverChanges ==
    \A r \in RangeIds, tx \in Txns :
        (rangeStatus[r] # "unborn" /\ decided[r][tx] # "none") =>
            decided[r][tx] = firstDecided[r][tx]

\* Invariant 9 (Pending consistency): Every pending transaction has no decided
\* or applied outcome.
PendingConsistent ==
    \A r \in RangeIds, tx \in Txns :
        (rangeStatus[r] # "unborn" /\ pending[r][tx]) =>
            (decided[r][tx] = "none" /\ applied[r][tx] = "none")

\* Invariant 10 (Waits point down): Admitted transactions on a range have unique
\* timestamps. Every wait edge points to a strictly lower timestamp.
WaitsPointDown ==
    /\ \A r \in RangeIds, t1, t2 \in Txns :
        (t1 # t2 /\ everAdmitted[r][t1] /\ everAdmitted[r][t2]) =>
            txTs[t1] # txTs[t2]
    /\ \A r \in RangeIds, w, b \in Txns :
        (rangeStatus[r] # "unborn" /\ w # b
         /\ (pending[r][w] \/ deferred[r][w] \in WriteOutcomes)
         /\ (pending[r][b] \/ deferred[r][b] \in WriteOutcomes)
         /\ WriteKey(b) \in SpanKeys(rangeSpan[r])
         /\ (WriteKey(b) = CompareKey(w) \/ WriteKey(b) = WriteKey(w))
         /\ txTs[b] <= txTs[w]) =>
            txTs[b] < txTs[w]

\* Invariant 11 (Serializability across topology changes):
\* - Committed transactions have distinct timestamps.
\* - Every decided branch equals the serial timestamp-order execution.
\* - Each key's current unique owner preserves every applied write with its
\*   decided outcome and MVCC version, catching lost split or merge data.
SerializabilityAcrossTopologyChanges ==
    /\ \A t1, t2 \in CommittedTxns : t1 # t2 => txTs[t1] # txTs[t2]
    /\ \A tx \in CommittedTxns, r \in RangeIds :
        (rangeStatus[r] # "unborn" /\ decided[r][tx] \in WriteOutcomes) =>
            decided[r][tx] = SerialBranch(tx)
    /\ \A tx \in CommittedTxns :
        LET k == WriteKey(tx)
            o == OwnerOf(k)
        IN appliedWrite[tx] =>
            /\ decided[o][tx] = SerialBranch(tx)
            /\ versions[o][k][txTs[tx]] = WriteValue(SerialBranch(tx))
    /\ \A k \in Keys, t \in Timestamps :
        LET o == OwnerOf(k) IN
        versions[o][k][t] # Nil =>
            \E tx \in CommittedTxns :
                /\ txTs[tx] = t
                /\ WriteKey(tx) = k
                /\ applied[o][tx] = SerialBranch(tx)

\* Invariant 12: Coordinator Status resolution after a stale-route or fence
\* refusal matches the committed outcome or a durable refusal across splits and merges.
StatusResolutionSound ==
    \A tx \in Txns :
        /\ coordResolved[tx] \in WriteOutcomes =>
            /\ tx \in CommittedTxns
            /\ coordResolved[tx] = SerialBranch(tx)
            /\ \A p \in txParticipants[tx] : everAdmitted[p][tx]
        /\ coordResolved[tx] = "aborted" =>
            /\ tx \notin CommittedTxns
            /\ \E p \in txParticipants[tx] : DurablyRefused(p, tx)

=============================================================================

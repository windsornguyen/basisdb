----------------------------- MODULE BasisDB -----------------------------
(*
 * Whole-design BasisDB model composing range ownership (spec/06) and
 * single-round timestamp commit (spec/08).
 *
 * Bounded to 2 keys, 2 ranges, at most one topology change (a Split from 1
 * range to 2, or a Merge from 2 ranges to 1), and 2 compare-and-branch
 * transactions (write-skew pattern). Checks that ownership stays unique,
 * topology changes wait for drained ranges, and transactions stay atomic and
 * serializable with no lost or reordered writes across splits and merges.
 *)

EXTENDS Integers, FiniteSets, TLC

CONSTANTS
    MaxTimestamp,   \* Transaction commit timestamps are 1..MaxTimestamp
    MaxMsgCopies,   \* Upper bound on duplicate copies of one message in flight
    MaxInFlight,    \* Bound on total messages in flight
    Nil             \* Model value representing absence

Keys            == {1, 2}
RangeIds        == {1, 2}
Txns            == {1, 2}
Timestamps      == 1..MaxTimestamp
\* Closed timestamps can advance one step past MaxTimestamp (e.g. merge entry).
ClosedTimes     == 0..(MaxTimestamp + 1)
AllVersionTimes == 0..MaxTimestamp
Generations     == 0..2
Values          == {0, 1, 2}

RangeStatuses == {"unborn", "serving", "fenced", "retired"}
MergeOutcomes == {"undecided", "merged", "aborted"}
TxnOutcomes   == {"none", "committed_success", "committed_failure", "aborted"}
CoordPhases   == {"init", "active", "done", "crashed"}

SpanOne    == [start |-> 1, end |-> 2]
SpanTwo    == [start |-> 2, end |-> 3]
SpanFull   == [start |-> 1, end |-> 3]
ValidSpans == {SpanOne, SpanTwo, SpanFull}

SpanKeys(sp) == {k \in Keys : sp.start <= k /\ k < sp.end}

VARIABLES
    \* Range ownership state (spec 06).
    rangeStatus,          \* [RangeIds -> RangeStatuses]
    rangeSpan,            \* [RangeIds -> ValidSpans \cup {Nil}]
    rangeGeneration,      \* [RangeIds -> Generations]
    rangeFence,           \* [RangeIds -> BOOLEAN] (TRUE when range 2 is fenced for merge)
    rangeMergeDecision,   \* [RangeIds -> MergeOutcomes] (single merge attempt)
    topologyChanges,      \* 0..1: bounds model to at most one split or merge
    directory,            \* [RangeIds -> [span, generation] \cup {Nil}]
    cachedDirectory,      \* Potentially stale client/coordinator snapshot of directory
    topologyWhilePending, \* Latch: TRUE if split/fence/merge ever applied while pending

    \* Range transaction and MVCC storage state (spec 08).
    closed,               \* [RangeIds -> ClosedTimes]
    pending,              \* [RangeIds -> [Txns -> BOOLEAN]]
    everAdmitted,         \* [RangeIds -> [Txns -> BOOLEAN]]
    duplicateRefused,     \* [RangeIds -> [Txns -> BOOLEAN]]
    staleRefused,         \* [RangeIds -> [Txns -> BOOLEAN]]
    decided,              \* [RangeIds -> [Txns -> TxnOutcomes]]
    firstDecided,         \* [RangeIds -> [Txns -> TxnOutcomes]]
    applied,              \* [RangeIds -> [Txns -> TxnOutcomes]]
    versions,             \* [RangeIds -> [Keys -> [AllVersionTimes -> Values \cup {Nil}]]]
    evalSent,             \* [Txns -> BOOLEAN]

    \* Coordinator volatile state (lost on crash, cleared once decided).
    txTs,                 \* [Txns -> Timestamps \cup {Nil}]
    txParticipants,       \* [Txns -> SUBSET RangeIds]
    coordPhase,           \* [Txns -> CoordPhases]
    coordAdmitted,        \* [Txns -> [RangeIds -> BOOLEAN]]
    coordBit,             \* [Txns -> BOOLEAN \cup {Nil}]

    \* Network message bag.
    messages

ownershipVars == <<rangeStatus, rangeSpan, rangeGeneration, rangeFence,
                   rangeMergeDecision, topologyChanges, directory,
                   cachedDirectory, topologyWhilePending>>
txnVars       == <<closed, pending, everAdmitted, duplicateRefused, staleRefused,
                   decided, firstDecided, applied, versions, evalSent>>
coordVars     == <<txTs, txParticipants, coordPhase, coordAdmitted, coordBit>>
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

\* Evaluate tx's compare on range r if r owns CompareKey(tx); else TRUE.
EvalCompare(tx, r, t) ==
    IF rangeSpan[r] # Nil /\ CompareKey(tx) \in SpanKeys(rangeSpan[r])
    THEN ValueBelow(r, CompareKey(tx), t) = 0
    ELSE TRUE

HasPending(r) == \E tx \in Txns : pending[r][tx]

\* Whether tx on range r is blocked by a lower-timestamp pending transaction
\* writing a key that tx compares or writes.
BlockedByLowerPending(tx, r, t) ==
    \E other \in Txns :
        /\ other # tx
        /\ pending[r][other]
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
\* Initial states: either 1 range owning {1, 2} (can Split) or 2 ranges
\* owning {1} and {2} (can Merge).

CommonTxnInit ==
    /\ closed = [r \in RangeIds |-> 0]
    /\ pending = [r \in RangeIds |-> [tx \in Txns |-> FALSE]]
    /\ everAdmitted = [r \in RangeIds |-> [tx \in Txns |-> FALSE]]
    /\ duplicateRefused = [r \in RangeIds |-> [tx \in Txns |-> FALSE]]
    /\ staleRefused = [r \in RangeIds |-> [tx \in Txns |-> FALSE]]
    /\ decided = [r \in RangeIds |-> [tx \in Txns |-> "none"]]
    /\ firstDecided = [r \in RangeIds |-> [tx \in Txns |-> "none"]]
    /\ applied = [r \in RangeIds |-> [tx \in Txns |-> "none"]]
    /\ versions = [r \in RangeIds |-> InitialVersions]
    /\ evalSent = [tx \in Txns |-> FALSE]
    /\ txTs = [tx \in Txns |-> Nil]
    /\ txParticipants = [tx \in Txns |-> {}]
    /\ coordPhase = [tx \in Txns |-> "init"]
    /\ coordAdmitted = [tx \in Txns |-> EmptyAdmitted]
    /\ coordBit = [tx \in Txns |-> Nil]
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
\* Applies only when range 1 holds no pending transaction; child inherits closed,
\* decided outcomes, and MVCC versions for its keys.
Split ==
    /\ topologyChanges = 0
    /\ rangeStatus[1] = "serving"
    /\ rangeSpan[1] = SpanFull
    /\ rangeStatus[2] = "unborn"
    /\ ~HasPending(1)
    /\ rangeStatus' = [rangeStatus EXCEPT ![2] = "serving"]
    /\ rangeSpan' = [rangeSpan EXCEPT ![1] = SpanOne, ![2] = SpanTwo]
    /\ rangeGeneration' = [rangeGeneration EXCEPT ![1] = 2, ![2] = 2]
    /\ topologyChanges' = 1
    /\ topologyWhilePending' = (topologyWhilePending \/ HasPending(1))
    /\ closed' = [closed EXCEPT ![2] = closed[1]]
    /\ everAdmitted' = [everAdmitted EXCEPT ![2] = everAdmitted[1]]
    /\ decided' = [decided EXCEPT ![2] = decided[1]]
    /\ firstDecided' = [firstDecided EXCEPT ![2] = firstDecided[1]]
    /\ applied' = [applied EXCEPT ![2] = applied[1]]
    /\ versions' = [versions EXCEPT ![2] = versions[1]]
    /\ Send([type |-> "PublishSplit"])
    /\ UNCHANGED <<rangeFence, rangeMergeDecision, directory, cachedDirectory,
                   pending, duplicateRefused, staleRefused, evalSent, coordVars>>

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
\* Applies only when range 2 holds no pending transaction.
Fence ==
    /\ topologyChanges = 0
    /\ rangeStatus[2] = "serving"
    /\ rangeSpan[2] = SpanTwo
    /\ ~HasPending(2)
    /\ rangeStatus' = [rangeStatus EXCEPT ![2] = "fenced"]
    /\ rangeFence' = [rangeFence EXCEPT ![2] = TRUE]
    /\ topologyChanges' = 1
    /\ topologyWhilePending' = (topologyWhilePending \/ HasPending(2))
    /\ Send([type |-> "MergeRequest", rightClosed |-> closed[2]])
    /\ UNCHANGED <<rangeSpan, rangeGeneration, rangeMergeDecision,
                   directory, cachedDirectory, txnVars, coordVars>>

\* Left range 1 commits DecideMerge when drained, absorbing range 2's span,
\* MVCC versions for key 2, decided outcomes, and advancing closed above right's
\* closed timestamp at fence.
DecideMerge(m) ==
    /\ m \in DOMAIN messages
    /\ m.type = "MergeRequest"
    /\ rangeStatus[1] = "serving"
    /\ rangeSpan[1] = SpanOne
    /\ rangeMergeDecision[1] = "undecided"
    /\ ~HasPending(1)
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
           mergedAdm == [tx \in Txns |-> everAdmitted[1][tx] \/ everAdmitted[2][tx]]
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
       /\ topologyWhilePending' = (topologyWhilePending \/ HasPending(1))
       /\ closed' = [closed EXCEPT ![1] = newClosed]
       /\ everAdmitted' = [everAdmitted EXCEPT ![1] = mergedAdm]
       /\ decided' = [decided EXCEPT ![1] = mergedDec]
       /\ firstDecided' = [firstDecided EXCEPT ![1] = mergedFirst]
       /\ applied' = [applied EXCEPT ![1] = mergedApp]
       /\ versions' = [versions EXCEPT ![1] = mergedVer]
       /\ messages' = nextMsgs
       /\ UNCHANGED <<rangeStatus, rangeFence, topologyChanges, directory, cachedDirectory,
                      pending, duplicateRefused, staleRefused, evalSent, coordVars>>

\* Left range 1 commits AbortMerge if it holds a pending transaction or rejects merge.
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

\* Range 2 retires after learning DecideMerge committed.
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

\* Range 2 releases its fence and serves again after learning AbortMerge committed.
ReleaseFence(m) ==
    /\ m \in DOMAIN messages
    /\ m.type = "MergeDecisionReply"
    /\ m.outcome = "aborted"
    /\ rangeStatus[2] = "fenced"
    /\ rangeStatus' = [rangeStatus EXCEPT ![2] = "serving"]
    /\ rangeFence' = [rangeFence EXCEPT ![2] = FALSE]
    /\ Discard(m)
    /\ UNCHANGED <<rangeSpan, rangeGeneration, rangeMergeDecision, topologyChanges,
                   directory, cachedDirectory, topologyWhilePending, txnVars, coordVars>>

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

\* Coordinator plans participants from cachedDirectory (possibly stale!), picks
\* timestamp t, and sends Admit carrying the expected generation to each participant.
StartTxn(tx, t) ==
    /\ coordPhase[tx] = "init"
    /\ t \in Timestamps
    /\ LET parts == {r \in RangeIds : cachedDirectory[r] # Nil} IN
       /\ parts # {}
       /\ txTs' = [txTs EXCEPT ![tx] = t]
       /\ txParticipants' = [txParticipants EXCEPT ![tx] = parts]
       /\ coordPhase' = [coordPhase EXCEPT ![tx] = "active"]
       /\ SendSet({[type |-> "Admit", tx |-> tx, ts |-> t, to |-> r,
                    expectedGen |-> cachedDirectory[r].generation] : r \in parts})
       /\ UNCHANGED <<ownershipVars, txnVars, coordAdmitted, coordBit>>

\* Coordinator crashes at any step, losing all volatile state.
CoordinatorCrash(tx) ==
    /\ coordPhase[tx] = "active"
    /\ coordPhase' = [coordPhase EXCEPT ![tx] = "crashed"]
    /\ coordAdmitted' = [coordAdmitted EXCEPT ![tx] = EmptyAdmitted]
    /\ coordBit' = [coordBit EXCEPT ![tx] = Nil]
    /\ UNCHANGED <<ownershipVars, txnVars, txTs, txParticipants, networkVars>>

\* A live serving range advances its closed timestamp.
AdvanceClosed(r) ==
    /\ rangeStatus[r] = "serving"
    /\ closed[r] < MaxTimestamp
    /\ closed' = [closed EXCEPT ![r] = closed[r] + 1]
    /\ UNCHANGED <<ownershipVars, pending, everAdmitted, duplicateRefused, staleRefused,
                   decided, firstDecided, applied, versions, evalSent, coordVars, networkVars>>

\* Participant decides Admit: checks serving status and generation first (spec 06),
\* then closed timestamp and duplicate timestamp (spec 08).
HandleAdmit(m) ==
    /\ m \in DOMAIN messages
    /\ m.type = "Admit"
    /\ LET r  == m.to
           tx == m.tx
           t  == m.ts
       IN
       /\ rangeStatus[r] # "unborn"
       /\ IF everAdmitted[r][tx] THEN
              /\ Reply([type |-> "AdmitReply", tx |-> tx, from |-> r, answer |-> "admitted"], m)
              /\ UNCHANGED <<ownershipVars, txnVars, coordVars>>
          ELSE IF rangeStatus[r] # "serving" \/ rangeGeneration[r] # m.expectedGen THEN
              \* Stale route, fenced, or retired: refused admission.
              /\ staleRefused' = [staleRefused EXCEPT ![r][tx] = TRUE]
              /\ Reply([type |-> "AdmitReply", tx |-> tx, from |-> r, answer |-> "stale_route"], m)
              /\ UNCHANGED <<ownershipVars, closed, pending, everAdmitted, duplicateRefused,
                             decided, firstDecided, applied, versions, evalSent, coordVars>>
          ELSE IF duplicateRefused[r][tx] THEN
              /\ Reply([type |-> "AdmitReply", tx |-> tx, from |-> r, answer |-> "duplicate"], m)
              /\ UNCHANGED <<ownershipVars, txnVars, coordVars>>
          ELSE IF t <= closed[r] THEN
              /\ Reply([type |-> "AdmitReply", tx |-> tx, from |-> r, answer |-> "late"], m)
              /\ UNCHANGED <<ownershipVars, txnVars, coordVars>>
          ELSE IF HasAdmittedAtTimestamp(r, tx, t) THEN
              /\ duplicateRefused' = [duplicateRefused EXCEPT ![r][tx] = TRUE]
              /\ Reply([type |-> "AdmitReply", tx |-> tx, from |-> r, answer |-> "duplicate"], m)
              /\ UNCHANGED <<ownershipVars, closed, pending, everAdmitted, staleRefused,
                             decided, firstDecided, applied, versions, evalSent, coordVars>>
          ELSE
              /\ pending' = [pending EXCEPT ![r][tx] = TRUE]
              /\ everAdmitted' = [everAdmitted EXCEPT ![r][tx] = TRUE]
              /\ Reply([type |-> "AdmitReply", tx |-> tx, from |-> r, answer |-> "admitted"], m)
              /\ UNCHANGED <<ownershipVars, closed, duplicateRefused, staleRefused,
                             decided, firstDecided, applied, versions, evalSent, coordVars>>

\* Coordinator handles AdmitReply and aborts on any refusal (late, duplicate, or stale route).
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
              /\ UNCHANGED <<ownershipVars, txnVars, txTs, txParticipants, coordPhase, coordBit>>
          ELSE
              /\ LET next == AddMessages(
                               {[type |-> "Decide", tx |-> tx,
                                 outcome |-> "aborted", to |-> p] : p \in txParticipants[tx]},
                               WithoutMessage(m, messages))
                 IN /\ BagSize(next) <= MaxInFlight
                    /\ messages' = next
              /\ coordPhase' = [coordPhase EXCEPT ![tx] = "done"]
              /\ coordAdmitted' = [coordAdmitted EXCEPT ![tx] = EmptyAdmitted]
              /\ coordBit' = [coordBit EXCEPT ![tx] = Nil]
              /\ UNCHANGED <<ownershipVars, txnVars, txTs, txParticipants>>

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
                      staleRefused, decided, firstDecided, applied, versions, coordVars>>

HandleEvalReply(m) ==
    /\ m \in DOMAIN messages
    /\ m.type = "EvalReply"
    /\ LET tx == m.tx IN
       /\ coordPhase[tx] = "active"
       /\ coordBit' = [coordBit EXCEPT ![tx] = m.bit]
       /\ Discard(m)
       /\ UNCHANGED <<ownershipVars, txnVars, txTs, txParticipants, coordPhase, coordAdmitted>>

CoordinatorDecideCommit(tx) ==
    /\ coordPhase[tx] = "active"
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
       /\ UNCHANGED <<ownershipVars, txnVars, txTs, txParticipants>>

\* Status query recovery: a participant holding tx pending queries its peer
\* participant (or resolves directly if single-range).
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
          \E p \in txParticipants[tx] \ {r} :
              LET msg == [type |-> "Status", tx |-> tx, ts |-> txTs[tx], from |-> r, to |-> p] IN
              /\ msg \notin DOMAIN messages
              /\ Send(msg)
    /\ UNCHANGED <<ownershipVars, txnVars, coordVars>>

HandleStatusQuery(m) ==
    /\ m \in DOMAIN messages
    /\ m.type = "Status"
    /\ LET r  == m.to
           tx == m.tx
           t  == m.ts
       IN
       /\ rangeStatus[r] # "unborn"
       /\ IF decided[r][tx] # "none" THEN
              /\ Reply([type |-> "StatusReply", tx |-> tx, from |-> r, to |-> m.from,
                        status |-> "decided", outcome |-> decided[r][tx], bit |-> Nil], m)
              /\ UNCHANGED <<ownershipVars, txnVars, coordVars>>
          ELSE IF pending[r][tx] THEN
              /\ rangeStatus[r] = "serving"
              /\ closed[r] >= t
              /\ ~BlockedByLowerPending(tx, r, t)
              /\ Reply([type |-> "StatusReply", tx |-> tx, from |-> r, to |-> m.from,
                        status |-> "admitted", outcome |-> "none",
                        bit |-> EvalCompare(tx, r, t)], m)
              /\ UNCHANGED <<ownershipVars, txnVars, coordVars>>
          ELSE IF staleRefused[r][tx] \/ duplicateRefused[r][tx] \/ closed[r] >= t THEN
              /\ Reply([type |-> "StatusReply", tx |-> tx, from |-> r, to |-> m.from,
                        status |-> "refused", outcome |-> "none", bit |-> Nil], m)
              /\ UNCHANGED <<ownershipVars, txnVars, coordVars>>
          ELSE IF rangeStatus[r] # "serving" THEN
              \* Fenced or retired without admitting tx: cannot ever admit tx (refusal is final).
              /\ staleRefused' = [staleRefused EXCEPT ![r][tx] = TRUE]
              /\ Reply([type |-> "StatusReply", tx |-> tx, from |-> r, to |-> m.from,
                        status |-> "refused", outcome |-> "none", bit |-> Nil], m)
              /\ UNCHANGED <<ownershipVars, closed, pending, everAdmitted, duplicateRefused,
                             decided, firstDecided, applied, versions, evalSent, coordVars>>
          ELSE
              /\ closed' = [closed EXCEPT ![r] = t]
              /\ Reply([type |-> "StatusReply", tx |-> tx, from |-> r, to |-> m.from,
                        status |-> "refused", outcome |-> "none", bit |-> Nil], m)
              /\ UNCHANGED <<ownershipVars, pending, everAdmitted, duplicateRefused, staleRefused,
                             decided, firstDecided, applied, versions, evalSent, coordVars>>

HandleStatusReply(m) ==
    /\ m \in DOMAIN messages
    /\ m.type = "StatusReply"
    /\ LET r     == m.to
           tx    == m.tx
           t     == txTs[tx]
           parts == txParticipants[tx]
       IN
       /\ rangeStatus[r] = "serving"
       /\ IF m.status = "decided" THEN
              /\ LET next == AddMessages(
                               {[type |-> "Decide", tx |-> tx,
                                 outcome |-> m.outcome, to |-> p] : p \in parts},
                               WithoutMessage(m, messages))
                 IN /\ BagSize(next) <= MaxInFlight
                    /\ messages' = next
              /\ UNCHANGED <<ownershipVars, txnVars, coordVars>>
          ELSE IF m.status = "refused" THEN
              /\ LET next == AddMessages(
                               {[type |-> "Decide", tx |-> tx,
                                 outcome |-> "aborted", to |-> p] : p \in parts},
                               WithoutMessage(m, messages))
                 IN /\ BagSize(next) <= MaxInFlight
                    /\ messages' = next
              /\ UNCHANGED <<ownershipVars, txnVars, coordVars>>
          ELSE
              /\ pending[r][tx]
              /\ closed[r] >= t
              /\ ~BlockedByLowerPending(tx, r, t)
              /\ LET branch == IF EvalCompare(tx, r, t) /\ m.bit
                               THEN "committed_success" ELSE "committed_failure"
                     next   == AddMessages(
                                 {[type |-> "Decide", tx |-> tx,
                                   outcome |-> branch, to |-> p] : p \in parts},
                                 WithoutMessage(m, messages))
                 IN /\ BagSize(next) <= MaxInFlight
                    /\ messages' = next
              /\ UNCHANGED <<ownershipVars, txnVars, coordVars>>

\* Participant applies Decide to its committed state and MVCC store.
ApplyDecide(m) ==
    /\ m \in DOMAIN messages
    /\ m.type = "Decide"
    /\ LET r       == m.to
           tx      == m.tx
           outcome == m.outcome
           t       == txTs[tx]
       IN
       /\ rangeStatus[r] = "serving"
       /\ IF applied[r][tx] # "none" THEN
              /\ Discard(m)
              /\ UNCHANGED <<ownershipVars, txnVars, coordVars>>
          ELSE IF outcome = "aborted" THEN
              /\ pending' = [pending EXCEPT ![r][tx] = FALSE]
              /\ decided' = [decided EXCEPT ![r][tx] = "aborted"]
              /\ firstDecided' = [firstDecided EXCEPT
                    ![r][tx] = IF firstDecided[r][tx] = "none" THEN "aborted" ELSE firstDecided[r][tx]]
              /\ applied' = [applied EXCEPT ![r][tx] = "aborted"]
              /\ evalSent' = IF CompareKey(tx) \in SpanKeys(rangeSpan[r])
                             THEN [evalSent EXCEPT ![tx] = FALSE]
                             ELSE evalSent
              /\ Discard(m)
              /\ UNCHANGED <<ownershipVars, closed, everAdmitted, duplicateRefused,
                             staleRefused, versions, coordVars>>
          ELSE
              /\ pending[r][tx]
              /\ closed[r] >= t
              /\ ~BlockedByLowerPending(tx, r, t)
              /\ pending' = [pending EXCEPT ![r][tx] = FALSE]
              /\ decided' = [decided EXCEPT ![r][tx] = outcome]
              /\ firstDecided' = [firstDecided EXCEPT
                    ![r][tx] = IF firstDecided[r][tx] = "none" THEN outcome ELSE firstDecided[r][tx]]
              /\ applied' = [applied EXCEPT ![r][tx] = outcome]
              /\ evalSent' = IF CompareKey(tx) \in SpanKeys(rangeSpan[r])
                             THEN [evalSent EXCEPT ![tx] = FALSE]
                             ELSE evalSent
              /\ versions' = IF WriteKey(tx) \in SpanKeys(rangeSpan[r])
                             THEN [versions EXCEPT ![r][WriteKey(tx)][t] = WriteValue(outcome)]
                             ELSE versions
              /\ Discard(m)
              /\ UNCHANGED <<ownershipVars, closed, everAdmitted, duplicateRefused,
                             staleRefused, coordVars>>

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
    \/ \E m \in DOMAIN messages : HandleStatusQuery(m)
    \/ \E m \in DOMAIN messages : HandleStatusReply(m)
    \/ \E m \in DOMAIN messages : ApplyDecide(m)
    \/ \E m \in DOMAIN messages : DropMessage(m)
    \/ \E m \in DOMAIN messages : DuplicateMessage(m)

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
    /\ staleRefused \in [RangeIds -> [Txns -> BOOLEAN]]
    /\ decided \in [RangeIds -> [Txns -> TxnOutcomes]]
    /\ firstDecided \in [RangeIds -> [Txns -> TxnOutcomes]]
    /\ applied \in [RangeIds -> [Txns -> TxnOutcomes]]
    /\ versions \in [RangeIds -> [Keys -> [AllVersionTimes -> Values \cup {Nil}]]]
    /\ evalSent \in [Txns -> BOOLEAN]
    /\ txTs \in [Txns -> Timestamps \cup {Nil}]
    /\ txParticipants \in [Txns -> SUBSET RangeIds]
    /\ coordPhase \in [Txns -> CoordPhases]
    /\ coordAdmitted \in [Txns -> [RangeIds -> BOOLEAN]]
    /\ coordBit \in [Txns -> BOOLEAN \cup {Nil}]
    /\ \A m \in DOMAIN messages : messages[m] \in 1..MaxMsgCopies

-----------------------------------------------------------------------------
\* Whole-design safety invariants.

CommittedTxns ==
    {tx \in Txns : \E r \in RangeIds :
        rangeStatus[r] # "unborn" /\ decided[r][tx] \in {"committed_success", "committed_failure"}}

SerialBranch(tx) ==
    IF \A other \in CommittedTxns : txTs[tx] <= txTs[other]
    THEN "committed_success"
    ELSE "committed_failure"

\* Invariant 1: Every key has exactly one owning range at every state.
UniqueOwner ==
    \A k \in Keys : Cardinality(OwnersOf(k)) = 1

\* Invariant 2: No split, fence, or merge applies while its range holds a
\* pending transaction.
NoTopologyChangeWhilePending ==
    /\ ~topologyWhilePending
    /\ \A r \in RangeIds : rangeStatus[r] = "fenced" => ~HasPending(r)

\* Invariant 3 (Atomicity): Every participant of tx decides and applies the same
\* outcome, and a committed outcome requires every planned participant to have
\* durably admitted tx.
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
        /\ (\E r \in RangeIds :
                rangeStatus[r] # "unborn"
                /\ decided[r][tx] \in {"committed_success", "committed_failure"}) =>
            (\A p \in txParticipants[tx] : everAdmitted[p][tx])

\* Invariant 4 (Decision Immutability): A decided outcome never changes on any
\* range, including across splits and merges.
DecisionNeverChanges ==
    \A r \in RangeIds, tx \in Txns :
        (rangeStatus[r] # "unborn" /\ decided[r][tx] # "none") =>
            decided[r][tx] = firstDecided[r][tx]

\* Invariant 5 (Serializability across topology changes):
\* - Committed transactions have distinct timestamps.
\* - Every decided branch equals the serial timestamp-order execution.
\* - Every key's current unique owner holds the exact MVCC versions written by
\*   all committed-and-applied transactions, with no write lost or duplicated
\*   across a Split or Merge.
SerializabilityAcrossTopologyChanges ==
    /\ \A t1, t2 \in CommittedTxns : t1 # t2 => txTs[t1] # txTs[t2]
    /\ \A tx \in CommittedTxns, r \in RangeIds :
        (rangeStatus[r] # "unborn"
         /\ decided[r][tx] \in {"committed_success", "committed_failure"}) =>
            decided[r][tx] = SerialBranch(tx)
    /\ \A tx \in CommittedTxns :
        LET k == WriteKey(tx)
            o == OwnerOf(k)
        IN applied[o][tx] \in {"committed_success", "committed_failure"} =>
            versions[o][k][txTs[tx]] = WriteValue(SerialBranch(tx))
    /\ \A k \in Keys, t \in Timestamps :
        LET o == OwnerOf(k) IN
        versions[o][k][t] # Nil =>
            \E tx \in CommittedTxns :
                /\ txTs[tx] = t
                /\ WriteKey(tx) = k
                /\ applied[o][tx] = SerialBranch(tx)

=============================================================================

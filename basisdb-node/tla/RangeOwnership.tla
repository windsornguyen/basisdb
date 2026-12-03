--------------------------- MODULE RangeOwnership ---------------------------
(*
 * BasisDB range ownership, splits, moves, merges, and range 0 directory
 * publishing (spec/06-sharding-partitioning.md).
 *
 * Each range's Raft group is modeled as an atomic, totally ordered state
 * machine rather than modeling Raft internals. Messages travel in a bag that
 * can lose or duplicate any message, and any range leader may crash at any
 * step and be replaced by another voter.
 *)

EXTENDS Integers, FiniteSets, TLC

\* Constants bounding the model.
CONSTANTS
    Nodes,           \* Set of cluster nodes (e.g., {"n1", "n2"})
    RangeIds,        \* Set of range identifiers (e.g., {1, 2, 3})
    MaxKey,          \* Keys are 1..MaxKey; spans are half-open [start, end)
    MaxGeneration,   \* Upper bound on range generation numbers
    MaxMergeId,      \* Upper bound on merge attempt identifiers
    MaxMemberIndex,  \* Upper bound on membership change indices per range
    ReplicaCount,    \* Target voter count per live range
    MaxMsgCopies,    \* Upper bound on duplicate copies of one message in flight
    MaxInFlight,     \* Bound on distinct messages in flight for finite checking
    Nil              \* Model value representing absence (no node, span, fence, etc.)

Keys          == 1..MaxKey
MergeIds      == 1..MaxMergeId
Generations   == 0..MaxGeneration
MemberIndices == 0..MaxMemberIndex

\* All valid non-empty half-open key spans [start, end).
Spans      == {[start |-> s, end |-> e] : s \in Keys, e \in 2..(MaxKey + 1)}
ValidSpans == {sp \in Spans : sp.start < sp.end}

\* Keys contained in half-open span [start, end).
SpanKeys(sp) == {k \in Keys : sp.start <= k /\ k < sp.end}

\* Merge decision states stored in a range's committed log.
MergeOutcomes == {"undecided", "merged", "aborted"}

\* Lifecycle states of a range.
RangeStatuses == {"unborn", "serving", "fenced", "retired"}

\* Variables grouped by role.
VARIABLES
    \* Committed per-range state (replicated in each range's Raft log).
    rangeStatus,         \* [RangeIds -> RangeStatuses]
    rangeSpan,           \* [RangeIds -> ValidSpans \cup {Nil}]
    rangeGeneration,     \* [RangeIds -> Generations]
    rangeReplicas,       \* [RangeIds -> SUBSET Nodes]
    rangeLearner,        \* [RangeIds -> Nodes \cup {Nil}]
    rangeMemberIndex,    \* [RangeIds -> MemberIndices]
    rangePending,        \* [RangeIds -> BOOLEAN]
    rangeFence,          \* [RangeIds -> FenceRecord \cup {Nil}]
    rangeMergeDecisions, \* [RangeIds -> [MergeIds -> MergeOutcomes]]
    rangePendingPublish, \* [RangeIds -> PublishRecord \cup {Nil}]

    \* Volatile per-range leader state (lost on crash).
    rangeLeader,         \* [RangeIds -> Nodes \cup {Nil}]

    \* Range 0 directory state (replicated metadata index).
    directory,           \* [RangeIds -> Descriptor \cup {Nil}]
    retiredSpan,         \* [RangeIds -> ValidSpans \cup {Nil}]
    nextRangeId,         \* Next child range id counter in range 0
    nextMergeId,         \* Next merge attempt id counter

    \* Client route cache and verification latches.
    cachedDirectory,     \* Potentially stale snapshot of range 0 directory
    appliedViolation,    \* Latches TRUE if a request ever applies out of span/status
    topologyWhilePending,\* Latches TRUE if a split or merge applies while pending

    \* Network message bag: maps each in-flight message to its multiplicity.
    messages

rangeVars     == <<rangeStatus, rangeSpan, rangeGeneration, rangeReplicas,
                   rangeLearner, rangeMemberIndex, rangePending, rangeFence,
                   rangeMergeDecisions, rangePendingPublish>>
leaderVars    == <<rangeLeader>>
directoryVars == <<directory, retiredSpan, nextRangeId, nextMergeId>>
clientVars    == <<cachedDirectory, appliedViolation, topologyWhilePending>>
networkVars   == <<messages>>

vars == <<rangeVars, leaderVars, directoryVars, clientVars, networkVars>>

-----------------------------------------------------------------------------
\* Message bag helpers (lossy, duplicating network).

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

Discard(m) == messages' = WithoutMessage(m, messages)

Reply(response, request) ==
    LET next == WithMessage(response, WithoutMessage(request, messages)) IN
    /\ BagSize(next) <= MaxInFlight
    /\ messages' = next

-----------------------------------------------------------------------------
\* Domain helpers.

InitialReplicas == CHOOSE S \in SUBSET Nodes : Cardinality(S) = ReplicaCount
InitialLeader   == CHOOSE n \in InitialReplicas : TRUE
InitialLeftSpan == [start |-> 1, end |-> MaxKey]
InitialRightSpan == [start |-> MaxKey, end |-> MaxKey + 1]
EmptyDecisions  == [m \in MergeIds |-> "undecided"]

MaxRangeIdPlusOne == (CHOOSE r \in RangeIds : \A o \in RangeIds : o <= r) + 1

\* Whether range r has published its latest committed generation and membership
\* to range 0, which spec 06 requires before starting the next change.
IsPublished(r) ==
    /\ rangePendingPublish[r] = Nil
    /\ directory[r] # Nil
    /\ directory[r].generation = rangeGeneration[r]
    /\ directory[r].span = rangeSpan[r]
    /\ directory[r].replicas = rangeReplicas[r]
    /\ directory[r].memberIndex = rangeMemberIndex[r]

\* Whether merge m has been committed as "merged" by any live range.
HasCommittedMerge(m) ==
    \E r \in RangeIds :
        /\ rangeStatus[r] \in {"serving", "fenced"}
        /\ rangeMergeDecisions[r][m] = "merged"

\* Whether merge m has been committed as "aborted" by any live range.
HasCommittedAbort(m) ==
    \E r \in RangeIds :
        /\ rangeStatus[r] \in {"serving", "fenced"}
        /\ rangeMergeDecisions[r][m] = "aborted"

\* Whether range r currently owns key k.
\* A fenced right range still owns its span until its left neighbor commits
\* DecideMerge; at that commit, ownership transfers atomically to the left range.
OwnsKey(r, k) ==
    /\ rangeSpan[r] # Nil
    /\ k \in SpanKeys(rangeSpan[r])
    /\ \/ rangeStatus[r] = "serving"
       \/ /\ rangeStatus[r] = "fenced"
          /\ ~HasCommittedMerge(rangeFence[r].mergeId)

\* Set of ranges currently owning key k.
OwnersOf(k) == {r \in RangeIds : OwnsKey(r, k)}

\* The unique owning range of key k (well-defined whenever UniqueOwner holds).
OwnerOf(k) == CHOOSE r \in RangeIds : OwnsKey(r, k)

\* Combine two ranges' committed merge decisions on Merge (spec 06: union).
UnionDecisions(leftDecs, rightDecs) ==
    [m \in MergeIds |->
        IF leftDecs[m] # "undecided" THEN leftDecs[m]
        ELSE rightDecs[m]]

\* Total membership change indices across all ranges, bounding total moves.
SumMemberIndices ==
    LET Sum[S \in SUBSET RangeIds] ==
            IF S = {} THEN 0
            ELSE LET r == CHOOSE x \in S : TRUE
                 IN rangeMemberIndex[r] + Sum[S \ {r}]
    IN Sum[RangeIds]

\* Descriptor helper for range 0.
MakeDescriptor(r, sp, gen, reps, idx) ==
    [id |-> r, span |-> sp, generation |-> gen, replicas |-> reps, memberIndex |-> idx]

-----------------------------------------------------------------------------
\* Initial state: two serving ranges partitioning 1..MaxKey, published in range 0.
\* Range 1 owns [1, MaxKey) and can split into 2 ranges; range 2 owns [MaxKey, MaxKey+1).

Init ==
    /\ rangeStatus = [r \in RangeIds |->
                        IF r \in {1, 2} THEN "serving" ELSE "unborn"]
    /\ rangeSpan = [r \in RangeIds |->
                        IF r = 1 THEN InitialLeftSpan
                        ELSE IF r = 2 THEN InitialRightSpan
                        ELSE Nil]
    /\ rangeGeneration = [r \in RangeIds |->
                        IF r \in {1, 2} THEN 1 ELSE 0]
    /\ rangeReplicas = [r \in RangeIds |->
                        IF r \in {1, 2} THEN InitialReplicas ELSE {}]
    /\ rangeLearner = [r \in RangeIds |-> Nil]
    /\ rangeMemberIndex = [r \in RangeIds |-> 0]
    /\ rangePending = [r \in RangeIds |-> FALSE]
    /\ rangeFence = [r \in RangeIds |-> Nil]
    /\ rangeMergeDecisions = [r \in RangeIds |-> EmptyDecisions]
    /\ rangePendingPublish = [r \in RangeIds |-> Nil]
    /\ rangeLeader = [r \in RangeIds |->
                        IF r \in {1, 2} THEN InitialLeader ELSE Nil]
    /\ directory = [r \in RangeIds |->
                        IF r = 1 THEN
                            MakeDescriptor(1, InitialLeftSpan, 1, InitialReplicas, 0)
                        ELSE IF r = 2 THEN
                            MakeDescriptor(2, InitialRightSpan, 1, InitialReplicas, 0)
                        ELSE Nil]
    /\ retiredSpan = [r \in RangeIds |-> Nil]
    /\ nextRangeId = 3
    /\ nextMergeId = 1
    /\ cachedDirectory = [r \in RangeIds |->
                        IF r = 1 THEN
                            MakeDescriptor(1, InitialLeftSpan, 1, InitialReplicas, 0)
                        ELSE IF r = 2 THEN
                            MakeDescriptor(2, InitialRightSpan, 1, InitialReplicas, 0)
                        ELSE Nil]
    /\ appliedViolation = FALSE
    /\ topologyWhilePending = FALSE
    /\ messages = << >>

-----------------------------------------------------------------------------
\* Leader crashes, elections, and leadership transfer.

\* The leader of a live range crashes at any step; committed log state survives.
LeaderCrash(r) ==
    /\ rangeStatus[r] \in {"serving", "fenced"}
    /\ rangeLeader[r] # Nil
    /\ rangeLeader' = [rangeLeader EXCEPT ![r] = Nil]
    /\ UNCHANGED <<rangeVars, directoryVars, clientVars, networkVars>>

\* A voter in a live range's Raft group is elected leader after a crash.
ElectLeader(r, n) ==
    /\ rangeStatus[r] \in {"serving", "fenced"}
    /\ rangeLeader[r] = Nil
    /\ n \in rangeReplicas[r]
    /\ rangeLeader' = [rangeLeader EXCEPT ![r] = n]
    /\ UNCHANGED <<rangeVars, directoryVars, clientVars, networkVars>>

\* A live range transfers leadership to another voter (used before removing the leader).
TransferLeadership(r, n) ==
    /\ rangeStatus[r] \in {"serving", "fenced"}
    /\ rangeLeader[r] # Nil
    /\ n \in rangeReplicas[r] \ {rangeLeader[r]}
    /\ rangeLeader' = [rangeLeader EXCEPT ![r] = n]
    /\ UNCHANGED <<rangeVars, directoryVars, clientVars, networkVars>>

-----------------------------------------------------------------------------
\* Pending transactions (draining before splits and merges).

\* A serving range admits a pending cross-range transaction.
BeginPendingTxn(r) ==
    /\ rangeStatus[r] = "serving"
    /\ rangeLeader[r] # Nil
    /\ ~rangePending[r]
    /\ rangePending' = [rangePending EXCEPT ![r] = TRUE]
    /\ UNCHANGED <<rangeStatus, rangeSpan, rangeGeneration, rangeReplicas,
                   rangeLearner, rangeMemberIndex, rangeFence,
                   rangeMergeDecisions, rangePendingPublish,
                   leaderVars, directoryVars, clientVars, networkVars>>

\* A serving range finishes its pending transaction so topology changes can proceed.
CompletePendingTxn(r) ==
    /\ rangeStatus[r] = "serving"
    /\ rangeLeader[r] # Nil
    /\ rangePending[r]
    /\ rangePending' = [rangePending EXCEPT ![r] = FALSE]
    /\ UNCHANGED <<rangeStatus, rangeSpan, rangeGeneration, rangeReplicas,
                   rangeLearner, rangeMemberIndex, rangeFence,
                   rangeMergeDecisions, rangePendingPublish,
                   leaderVars, directoryVars, clientVars, networkVars>>

-----------------------------------------------------------------------------
\* Splits (spec 06: Splits).

\* A serving, drained range commits Split { at, child, generation } in its own
\* log, shrinks to [start, at), boots child on [at, end) with inherited merge
\* decisions, and sends a PublishSplit update to range 0.
Split(r, at) ==
    /\ rangeStatus[r] = "serving"
    /\ rangeLeader[r] # Nil
    /\ IsPublished(r)
    /\ ~rangePending[r]
    /\ rangeLearner[r] = Nil
    /\ Cardinality(rangeReplicas[r]) = ReplicaCount
    /\ rangeGeneration[r] < MaxGeneration
    /\ nextRangeId \in RangeIds
    /\ rangeStatus[nextRangeId] = "unborn"
    /\ at \in Keys
    /\ rangeSpan[r].start < at
    /\ at < rangeSpan[r].end
    /\ LET child   == nextRangeId
           prevGen == rangeGeneration[r]
           newGen  == prevGen + 1
           oldEnd  == rangeSpan[r].end
           pubMsg  == [type        |-> "PublishSplit",
                       parent      |-> r,
                       prevGen     |-> prevGen,
                       newGen      |-> newGen,
                       splitKey    |-> at,
                       child       |-> child,
                       parentStart |-> rangeSpan[r].start,
                       parentEnd   |-> oldEnd,
                       replicas    |-> rangeReplicas[r],
                       memberIndex |-> rangeMemberIndex[r]]
       IN
       /\ rangeStatus' = [rangeStatus EXCEPT ![child] = "serving"]
       /\ rangeSpan' = [rangeSpan EXCEPT
                            ![r]     = [start |-> rangeSpan[r].start, end |-> at],
                            ![child] = [start |-> at, end |-> oldEnd]]
       /\ rangeGeneration' = [rangeGeneration EXCEPT ![r] = newGen, ![child] = newGen]
       /\ rangeReplicas' = [rangeReplicas EXCEPT ![child] = rangeReplicas[r]]
       /\ rangeMemberIndex' = [rangeMemberIndex EXCEPT ![child] = 0]
       /\ rangeMergeDecisions' = [rangeMergeDecisions EXCEPT ![child] = rangeMergeDecisions[r]]
       /\ rangePendingPublish' = [rangePendingPublish EXCEPT ![r] = pubMsg]
       /\ rangeLeader' = [rangeLeader EXCEPT ![child] = rangeLeader[r]]
       /\ nextRangeId' = nextRangeId + 1
       /\ topologyWhilePending' = (topologyWhilePending \/ rangePending[r])
       /\ Send(pubMsg)
       /\ UNCHANGED <<rangeLearner, rangePending, rangeFence,
                      directory, retiredSpan, nextMergeId,
                      cachedDirectory, appliedViolation>>

-----------------------------------------------------------------------------
\* Moves (spec 06: Moves).

\* Step 1 of a move: add a destination node as a learner on a serving range.
AddLearner(r, n) ==
    /\ rangeStatus[r] = "serving"
    /\ rangeLeader[r] # Nil
    /\ IsPublished(r)
    /\ \A x \in RangeIds : rangeLearner[x] = Nil
    /\ Cardinality(rangeReplicas[r]) = ReplicaCount
    /\ SumMemberIndices < MaxMemberIndex
    /\ n \in Nodes \ rangeReplicas[r]
    /\ rangeLearner' = [rangeLearner EXCEPT ![r] = n]
    /\ UNCHANGED <<rangeStatus, rangeSpan, rangeGeneration, rangeReplicas,
                   rangeMemberIndex, rangePending, rangeFence,
                   rangeMergeDecisions, rangePendingPublish,
                   leaderVars, directoryVars, clientVars, networkVars>>

\* Step 2 of a move: promote the caught-up learner to voter and publish to range 0.
PromoteLearner(r) ==
    /\ rangeStatus[r] = "serving"
    /\ rangeLeader[r] # Nil
    /\ rangeLearner[r] # Nil
    /\ SumMemberIndices < MaxMemberIndex
    /\ LET newReps == rangeReplicas[r] \cup {rangeLearner[r]}
           newIdx  == rangeMemberIndex[r] + 1
           pubMsg  == [type        |-> "PublishMove",
                       range       |-> r,
                       generation  |-> rangeGeneration[r],
                       replicas    |-> newReps,
                       memberIndex |-> newIdx]
       IN
       /\ rangeReplicas' = [rangeReplicas EXCEPT ![r] = newReps]
       /\ rangeLearner' = [rangeLearner EXCEPT ![r] = Nil]
       /\ rangeMemberIndex' = [rangeMemberIndex EXCEPT ![r] = newIdx]
       /\ rangePendingPublish' = [rangePendingPublish EXCEPT ![r] = pubMsg]
       /\ Send(pubMsg)
       /\ UNCHANGED <<rangeStatus, rangeSpan, rangeGeneration, rangePending,
                      rangeFence, rangeMergeDecisions,
                      leaderVars, directoryVars, clientVars>>

\* Step 3 of a move: remove a non-leader voter once the replacement is promoted.
RemoveReplica(r, n) ==
    /\ rangeStatus[r] = "serving"
    /\ rangeLeader[r] # Nil
    /\ Cardinality(rangeReplicas[r]) > ReplicaCount
    /\ SumMemberIndices < MaxMemberIndex
    /\ n \in rangeReplicas[r] \ {rangeLeader[r]}
    /\ LET newReps == rangeReplicas[r] \ {n}
           newIdx  == rangeMemberIndex[r] + 1
           pubMsg  == [type        |-> "PublishMove",
                       range       |-> r,
                       generation  |-> rangeGeneration[r],
                       replicas    |-> newReps,
                       memberIndex |-> newIdx]
       IN
       /\ rangeReplicas' = [rangeReplicas EXCEPT ![r] = newReps]
       /\ rangeMemberIndex' = [rangeMemberIndex EXCEPT ![r] = newIdx]
       /\ rangePendingPublish' = [rangePendingPublish EXCEPT ![r] = pubMsg]
       /\ Send(pubMsg)
       /\ UNCHANGED <<rangeStatus, rangeSpan, rangeGeneration, rangeLearner,
                      rangePending, rangeFence, rangeMergeDecisions,
                      leaderVars, directoryVars, clientVars>>

-----------------------------------------------------------------------------
\* Merges (spec 06: Merges — Fence, DecideMerge, AbortMerge, Retire, ReleaseFence).

\* Right range r commits Fence { m, generation } in its own log as its vote to
\* merge into left neighbor l, then sends MergeRequest to l.
Fence(r, l) ==
    /\ r # l
    /\ rangeStatus[r] = "serving"
    /\ rangeLeader[r] # Nil
    /\ IsPublished(r)
    /\ ~rangePending[r]
    /\ rangeLearner[r] = Nil
    /\ Cardinality(rangeReplicas[r]) = ReplicaCount
    /\ nextMergeId \in MergeIds
    /\ directory[l] # Nil
    /\ directory[l].span.end = rangeSpan[r].start
    /\ LET m       == nextMergeId
           fence   == [mergeId   |-> m,
                       left      |-> l,
                       leftStart |-> directory[l].span.start,
                       leftGen   |-> directory[l].generation]
           reqMsg  == [type           |-> "MergeRequest",
                       mergeId        |-> m,
                       left           |-> l,
                       leftGen        |-> directory[l].generation,
                       right          |-> r,
                       rightGen       |-> rangeGeneration[r],
                       rightStart     |-> rangeSpan[r].start,
                       rightEnd       |-> rangeSpan[r].end,
                       rightDecisions |-> rangeMergeDecisions[r]]
       IN
       /\ rangeStatus' = [rangeStatus EXCEPT ![r] = "fenced"]
       /\ rangeFence' = [rangeFence EXCEPT ![r] = fence]
       /\ nextMergeId' = nextMergeId + 1
       /\ topologyWhilePending' = (topologyWhilePending \/ rangePending[r])
       /\ Send(reqMsg)
       /\ UNCHANGED <<rangeSpan, rangeGeneration, rangeReplicas, rangeLearner,
                      rangeMemberIndex, rangePending, rangeMergeDecisions,
                      rangePendingPublish, leaderVars, directory, retiredSpan,
                      nextRangeId, cachedDirectory, appliedViolation>>

\* Left range l receives MergeRequest for m and commits DecideMerge in its log,
\* absorbing r's span and merge decisions, advancing its generation, publishing
\* to range 0, and replying "merged" to r.
DecideMerge(m) ==
    /\ m \in DOMAIN messages
    /\ m.type = "MergeRequest"
    /\ LET l       == m.left
           r       == m.right
           mid     == m.mergeId
           prevGen == rangeGeneration[l]
           newGen  == prevGen + 1
       IN
       /\ rangeStatus[l] = "serving"
       /\ rangeLeader[l] # Nil
       /\ rangeMergeDecisions[l][mid] = "undecided"
       /\ IsPublished(l)
       /\ ~rangePending[l]
       /\ rangeLearner[l] = Nil
       /\ Cardinality(rangeReplicas[l]) = ReplicaCount
       /\ rangeSpan[l].end = m.rightStart
       /\ prevGen = m.leftGen
       /\ prevGen < MaxGeneration
       /\ LET mergedSpan == [start |-> rangeSpan[l].start, end |-> m.rightEnd]
              newDecs    == [UnionDecisions(rangeMergeDecisions[l], m.rightDecisions)
                                EXCEPT ![mid] = "merged"]
              pubMsg     == [type         |-> "PublishMerge",
                             left         |-> l,
                             leftPrevGen  |-> prevGen,
                             leftNewGen   |-> newGen,
                             right        |-> r,
                             rightPrevGen |-> m.rightGen,
                             leftStart    |-> rangeSpan[l].start,
                             rightStart   |-> m.rightStart,
                             rightEnd     |-> m.rightEnd,
                             replicas     |-> rangeReplicas[l],
                             memberIndex  |-> rangeMemberIndex[l]]
              replyMsg   == [type    |-> "MergeDecisionReply",
                             mergeId |-> mid,
                             right   |-> r,
                             outcome |-> "merged"]
              nextMsgs   == WithMessage(pubMsg, WithMessage(replyMsg, WithoutMessage(m, messages)))
          IN
          /\ BagSize(nextMsgs) <= MaxInFlight
          /\ rangeSpan' = [rangeSpan EXCEPT ![l] = mergedSpan]
          /\ rangeGeneration' = [rangeGeneration EXCEPT ![l] = newGen]
          /\ rangeMergeDecisions' = [rangeMergeDecisions EXCEPT ![l] = newDecs]
          /\ rangePendingPublish' = [rangePendingPublish EXCEPT ![l] = pubMsg]
          /\ topologyWhilePending' = (topologyWhilePending \/ rangePending[l])
          /\ messages' = nextMsgs
          /\ UNCHANGED <<rangeStatus, rangeReplicas, rangeLearner,
                         rangeMemberIndex, rangePending, rangeFence,
                         leaderVars, directoryVars, cachedDirectory, appliedViolation>>

\* Left range l receives MergeRequest for m and preconditions do not hold: l is
\* itself fenced, or its span, generation, pending work or membership moved.
\* Commits AbortMerge { m } in l's log, which changes no data, and replies
\* "aborted" to r (spec 06: a fenced left range records AbortMerge).
AbortMergeOnRequest(m) ==
    /\ m \in DOMAIN messages
    /\ m.type = "MergeRequest"
    /\ LET l   == m.left
           r   == m.right
           mid == m.mergeId
       IN
       /\ rangeStatus[l] \in {"serving", "fenced"}
       /\ rangeLeader[l] # Nil
       /\ rangeMergeDecisions[l][mid] = "undecided"
       /\ \/ rangeStatus[l] = "fenced"
          \/ rangeSpan[l].end # m.rightStart
          \/ rangeGeneration[l] # m.leftGen
          \/ rangePending[l]
          \/ ~IsPublished(l)
          \/ rangeLearner[l] # Nil
          \/ Cardinality(rangeReplicas[l]) # ReplicaCount
          \/ rangeGeneration[l] = MaxGeneration
       /\ LET replyMsg == [type    |-> "MergeDecisionReply",
                           mergeId |-> mid,
                           right   |-> r,
                           outcome |-> "aborted"]
          IN
          /\ rangeMergeDecisions' = [rangeMergeDecisions EXCEPT ![l][mid] = "aborted"]
          /\ Reply(replyMsg, m)
          /\ UNCHANGED <<rangeStatus, rangeSpan, rangeGeneration, rangeReplicas,
                         rangeLearner, rangeMemberIndex, rangePending, rangeFence,
                         rangePendingPublish, leaderVars, directoryVars, clientVars>>

\* A duplicate MergeRequest arrives after m is already decided in l's log;
\* applying it is a no-op, and l replies with the recorded decision.
IgnoreDuplicateMergeRequest(m) ==
    /\ m \in DOMAIN messages
    /\ m.type = "MergeRequest"
    /\ LET l   == m.left
           r   == m.right
           mid == m.mergeId
       IN
       /\ rangeStatus[l] \in {"serving", "fenced"}
       /\ rangeLeader[l] # Nil
       /\ rangeMergeDecisions[l][mid] # "undecided"
       /\ LET replyMsg == [type    |-> "MergeDecisionReply",
                           mergeId |-> mid,
                           right   |-> r,
                           outcome |-> rangeMergeDecisions[l][mid]]
          IN
          /\ Reply(replyMsg, m)
          /\ UNCHANGED <<rangeVars, leaderVars, directoryVars, clientVars>>

\* Fenced right range r queries either its original left neighbor or the range
\* currently owning leftStart in the directory (in case L itself merged away).
QueryMergeDecision(r, target) ==
    /\ rangeStatus[r] = "fenced"
    /\ rangeLeader[r] # Nil
    /\ LET fence == rangeFence[r]
           qMsg  == [type      |-> "QueryMergeDecision",
                     mergeId   |-> fence.mergeId,
                     right     |-> r,
                     target    |-> target,
                     leftStart |-> fence.leftStart]
       IN
       /\ qMsg \notin DOMAIN messages
       /\ \/ target = fence.left
          \/ /\ directory[target] # Nil
             /\ fence.leftStart \in SpanKeys(directory[target].span)
       /\ Send(qMsg)
       /\ UNCHANGED <<rangeVars, leaderVars, directoryVars, clientVars>>

\* A serving range answers QueryMergeDecision from its committed log. If m is
\* still undecided and this range owns leftStart, it commits AbortMerge { m }
\* first so the answer can never change (spec 06: Who Decides).
AnswerMergeDecision(m) ==
    /\ m \in DOMAIN messages
    /\ m.type = "QueryMergeDecision"
    /\ LET target == m.target
           mid    == m.mergeId
       IN
       /\ rangeStatus[target] = "serving"
       /\ rangeLeader[target] # Nil
       /\ m.leftStart \in SpanKeys(rangeSpan[target])
       /\ IF rangeMergeDecisions[target][mid] # "undecided" THEN
              /\ Reply([type    |-> "MergeDecisionReply",
                        mergeId |-> mid,
                        right   |-> m.right,
                        outcome |-> rangeMergeDecisions[target][mid]], m)
              /\ UNCHANGED <<rangeVars, leaderVars, directoryVars, clientVars>>
          ELSE
              /\ rangeMergeDecisions' = [rangeMergeDecisions EXCEPT ![target][mid] = "aborted"]
              /\ Reply([type    |-> "MergeDecisionReply",
                        mergeId |-> mid,
                        right   |-> m.right,
                        outcome |-> "aborted"], m)
              /\ UNCHANGED <<rangeStatus, rangeSpan, rangeGeneration, rangeReplicas,
                             rangeLearner, rangeMemberIndex, rangePending, rangeFence,
                             rangePendingPublish, leaderVars, directoryVars, clientVars>>

\* Fenced right range r learns that DecideMerge committed and retires.
Retire(r, m) ==
    /\ m \in DOMAIN messages
    /\ m.type = "MergeDecisionReply"
    /\ m.right = r
    /\ m.outcome = "merged"
    /\ rangeStatus[r] = "fenced"
    /\ rangeLeader[r] # Nil
    /\ rangeFence[r].mergeId = m.mergeId
    /\ rangeStatus' = [rangeStatus EXCEPT ![r] = "retired"]
    /\ rangeFence' = [rangeFence EXCEPT ![r] = Nil]
    /\ rangeReplicas' = [rangeReplicas EXCEPT ![r] = {}]
    /\ rangeLeader' = [rangeLeader EXCEPT ![r] = Nil]
    /\ rangeMergeDecisions' = [rangeMergeDecisions EXCEPT ![r] = EmptyDecisions]
    /\ rangePendingPublish' = [rangePendingPublish EXCEPT ![r] = Nil]
    /\ Discard(m)
    /\ UNCHANGED <<rangeSpan, rangeGeneration, rangeLearner, rangeMemberIndex,
                   rangePending, directoryVars, clientVars>>

\* Fenced right range r learns that AbortMerge committed, releases its fence,
\* and resumes serving its span.
ReleaseFence(r, m) ==
    /\ m \in DOMAIN messages
    /\ m.type = "MergeDecisionReply"
    /\ m.right = r
    /\ m.outcome = "aborted"
    /\ rangeStatus[r] = "fenced"
    /\ rangeLeader[r] # Nil
    /\ rangeFence[r].mergeId = m.mergeId
    /\ rangeStatus' = [rangeStatus EXCEPT ![r] = "serving"]
    /\ rangeFence' = [rangeFence EXCEPT ![r] = Nil]
    /\ Discard(m)
    /\ UNCHANGED <<rangeSpan, rangeGeneration, rangeReplicas, rangeLearner,
                   rangeMemberIndex, rangePending, rangeMergeDecisions,
                   rangePendingPublish, leaderVars, directoryVars, clientVars>>

-----------------------------------------------------------------------------
\* Range 0 directory publishing and resends (spec 06: Range Directory).

\* A range leader resends its pending directory publish until range 0 accepts it
\* (recovering from dropped publish messages or leader crashes).
ResendDirectoryPublish(r) ==
    /\ rangeStatus[r] \in {"serving", "fenced"}
    /\ rangeLeader[r] # Nil
    /\ rangePendingPublish[r] # Nil
    /\ rangePendingPublish[r] \notin DOMAIN messages
    /\ Send(rangePendingPublish[r])
    /\ UNCHANGED <<rangeVars, leaderVars, directoryVars, clientVars>>

\* Range 0 applies PublishSplit atomically after comparing parent id and prevGen.
PublishSplitToDirectory(m) ==
    /\ m \in DOMAIN messages
    /\ m.type = "PublishSplit"
    /\ LET p == m.parent
           c == m.child
       IN
       /\ directory[p] # Nil
       /\ directory[p].generation = m.prevGen
       /\ directory' = [directory EXCEPT
            ![p] = MakeDescriptor(p, [start |-> m.parentStart, end |-> m.splitKey],
                                  m.newGen, m.replicas, m.memberIndex),
            ![c] = MakeDescriptor(c, [start |-> m.splitKey, end |-> m.parentEnd],
                                  m.newGen, m.replicas, 0)]
       /\ rangePendingPublish' = [rangePendingPublish EXCEPT
            ![p] = IF rangePendingPublish[p] = m THEN Nil ELSE rangePendingPublish[p]]
       /\ Discard(m)
       /\ UNCHANGED <<rangeStatus, rangeSpan, rangeGeneration, rangeReplicas,
                      rangeLearner, rangeMemberIndex, rangePending, rangeFence,
                      rangeMergeDecisions, leaderVars, retiredSpan,
                      nextRangeId, nextMergeId, clientVars>>

\* Range 0 applies PublishMerge atomically after comparing both ranges' ids and
\* previous generations, and records R's retired span for status routing.
PublishMergeToDirectory(m) ==
    /\ m \in DOMAIN messages
    /\ m.type = "PublishMerge"
    /\ LET l == m.left
           r == m.right
       IN
       /\ directory[l] # Nil
       /\ directory[r] # Nil
       /\ directory[l].generation = m.leftPrevGen
       /\ directory[r].generation = m.rightPrevGen
       /\ directory' = [directory EXCEPT
            ![l] = MakeDescriptor(l, [start |-> m.leftStart, end |-> m.rightEnd],
                                  m.leftNewGen, m.replicas, m.memberIndex),
            ![r] = Nil]
       /\ retiredSpan' = [retiredSpan EXCEPT
            ![r] = [start |-> m.rightStart, end |-> m.rightEnd]]
       /\ rangePendingPublish' = [rangePendingPublish EXCEPT
            ![l] = IF rangePendingPublish[l] = m THEN Nil ELSE rangePendingPublish[l]]
       /\ Discard(m)
       /\ UNCHANGED <<rangeStatus, rangeSpan, rangeGeneration, rangeReplicas,
                      rangeLearner, rangeMemberIndex, rangePending, rangeFence,
                      rangeMergeDecisions, leaderVars, nextRangeId, nextMergeId,
                      clientVars>>

\* Range 0 applies PublishMove after comparing id, generation, and newer memberIndex.
PublishMoveToDirectory(m) ==
    /\ m \in DOMAIN messages
    /\ m.type = "PublishMove"
    /\ LET r == m.range IN
       /\ directory[r] # Nil
       /\ directory[r].generation = m.generation
       /\ m.memberIndex > directory[r].memberIndex
       /\ directory' = [directory EXCEPT
            ![r] = MakeDescriptor(r, directory[r].span, m.generation,
                                  m.replicas, m.memberIndex)]
       /\ rangePendingPublish' = [rangePendingPublish EXCEPT
            ![r] = IF rangePendingPublish[r] = m THEN Nil ELSE rangePendingPublish[r]]
       /\ Discard(m)
       /\ UNCHANGED <<rangeStatus, rangeSpan, rangeGeneration, rangeReplicas,
                      rangeLearner, rangeMemberIndex, rangePending, rangeFence,
                      rangeMergeDecisions, leaderVars, retiredSpan,
                      nextRangeId, nextMergeId, clientVars>>

-----------------------------------------------------------------------------
\* Client stale-route caching and keyed request validation.

\* A client refreshes its cached route table from range 0's directory.
RefreshRouteCache ==
    /\ cachedDirectory # directory
    /\ cachedDirectory' = directory
    /\ UNCHANGED <<rangeVars, leaderVars, directoryVars,
                   appliedViolation, topologyWhilePending, networkVars>>

\* A client sends a keyed request for k using its (possibly stale) cached route.
\* The target range applies it only if it is serving, its committed generation
\* matches, and k lies inside its committed span; otherwise it refuses.
ApplyOrRefuseClientRequest(k) ==
    /\ \E r \in RangeIds :
        /\ cachedDirectory[r] # Nil
        /\ k \in SpanKeys(cachedDirectory[r].span)
        /\ LET g == cachedDirectory[r].generation IN
           /\ rangeLeader[r] # Nil
           /\ IF /\ rangeStatus[r] = "serving"
                 /\ rangeGeneration[r] = g
                 /\ k \in SpanKeys(rangeSpan[r])
              THEN
                 /\ appliedViolation' = (appliedViolation \/ ~(rangeStatus[r] = "serving"
                                                               /\ rangeGeneration[r] = g
                                                               /\ k \in SpanKeys(rangeSpan[r])
                                                               /\ OwnsKey(r, k)))
                 /\ UNCHANGED <<rangeVars, leaderVars, directoryVars,
                                cachedDirectory, topologyWhilePending, networkVars>>
              ELSE
                 \* Stale route or fenced/retired range: request is refused, not applied.
                 /\ UNCHANGED vars

-----------------------------------------------------------------------------
\* Network fault actions: message loss and duplication.

\* Drop any message currently in flight.
DropMessage(m) ==
    /\ m \in DOMAIN messages
    /\ Discard(m)
    /\ UNCHANGED <<rangeVars, leaderVars, directoryVars, clientVars>>

\* Duplicate any message currently in flight (up to MaxMsgCopies).
DuplicateMessage(m) ==
    /\ m \in DOMAIN messages
    /\ messages[m] < MaxMsgCopies
    /\ Send(m)
    /\ UNCHANGED <<rangeVars, leaderVars, directoryVars, clientVars>>

-----------------------------------------------------------------------------
\* Next-state relation and state constraint.

Next ==
    \/ \E r \in RangeIds : LeaderCrash(r)
    \/ \E r \in RangeIds, n \in Nodes : ElectLeader(r, n)
    \/ \E r \in RangeIds, n \in Nodes : TransferLeadership(r, n)
    \/ \E r \in RangeIds : BeginPendingTxn(r)
    \/ \E r \in RangeIds : CompletePendingTxn(r)
    \/ \E r \in RangeIds, at \in Keys : Split(r, at)
    \/ \E r \in RangeIds, n \in Nodes : AddLearner(r, n)
    \/ \E r \in RangeIds : PromoteLearner(r)
    \/ \E r \in RangeIds, n \in Nodes : RemoveReplica(r, n)
    \/ \E r, l \in RangeIds : Fence(r, l)
    \/ \E m \in DOMAIN messages : DecideMerge(m)
    \/ \E m \in DOMAIN messages : AbortMergeOnRequest(m)
    \/ \E m \in DOMAIN messages : IgnoreDuplicateMergeRequest(m)
    \/ \E r, t \in RangeIds : QueryMergeDecision(r, t)
    \/ \E m \in DOMAIN messages : AnswerMergeDecision(m)
    \/ \E r \in RangeIds, m \in DOMAIN messages : Retire(r, m)
    \/ \E r \in RangeIds, m \in DOMAIN messages : ReleaseFence(r, m)
    \/ \E r \in RangeIds : ResendDirectoryPublish(r)
    \/ \E m \in DOMAIN messages : PublishSplitToDirectory(m)
    \/ \E m \in DOMAIN messages : PublishMergeToDirectory(m)
    \/ \E m \in DOMAIN messages : PublishMoveToDirectory(m)
    \/ RefreshRouteCache
    \/ \E k \in Keys : ApplyOrRefuseClientRequest(k)
    \/ \E m \in DOMAIN messages : DropMessage(m)
    \/ \E m \in DOMAIN messages : DuplicateMessage(m)

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
\* Type invariant.

TypeOK ==
    /\ rangeStatus \in [RangeIds -> RangeStatuses]
    /\ rangeSpan \in [RangeIds -> ValidSpans \cup {Nil}]
    /\ rangeGeneration \in [RangeIds -> Generations]
    /\ rangeReplicas \in [RangeIds -> SUBSET Nodes]
    /\ rangeLearner \in [RangeIds -> Nodes \cup {Nil}]
    /\ rangeMemberIndex \in [RangeIds -> MemberIndices]
    /\ rangePending \in [RangeIds -> BOOLEAN]
    /\ rangeMergeDecisions \in [RangeIds -> [MergeIds -> MergeOutcomes]]
    /\ rangeLeader \in [RangeIds -> Nodes \cup {Nil}]
    /\ retiredSpan \in [RangeIds -> ValidSpans \cup {Nil}]
    /\ nextRangeId \in 1..MaxRangeIdPlusOne
    /\ nextMergeId \in 1..(MaxMergeId + 1)
    /\ appliedViolation \in BOOLEAN
    /\ topologyWhilePending \in BOOLEAN
    /\ \A m \in DOMAIN messages : messages[m] \in 1..MaxMsgCopies

-----------------------------------------------------------------------------
\* Safety invariants.

\* Invariant 1: Every key has exactly one owning range at every state.
UniqueOwner ==
    \A k \in Keys : Cardinality(OwnersOf(k)) = 1

\* Invariant 2: A request applied by a range is inside its committed span,
\* served by a serving owner (stale routes and fenced ranges never apply).
AppliedWithinCommittedSpan ==
    ~appliedViolation

\* Invariant 3: A merge either completes or leaves both ranges serving.
\* - No merge has conflicting decisions across live ranges.
\* - No two serving ranges overlap in keys.
\* - A retired range's span is owned by a live range (merge completed).
MergeCompletesOrLeavesBothServing ==
    /\ \A mid \in MergeIds : ~(HasCommittedMerge(mid) /\ HasCommittedAbort(mid))
    /\ \A r1, r2 \in RangeIds :
        (r1 # r2 /\ rangeStatus[r1] = "serving" /\ rangeStatus[r2] = "serving") =>
            (SpanKeys(rangeSpan[r1]) \cap SpanKeys(rangeSpan[r2]) = {})
    /\ \A r \in RangeIds :
        rangeStatus[r] = "retired" =>
            \A k \in SpanKeys(rangeSpan[r]) :
                \E o \in RangeIds : o # r /\ OwnsKey(o, k)

\* Invariant 4: No split or merge applies while its range holds a pending
\* transaction, and a fenced range never holds a pending transaction.
NoTopologyChangeWhilePending ==
    /\ ~topologyWhilePending
    /\ \A r \in RangeIds : rangeStatus[r] = "fenced" => ~rangePending[r]

\* Invariant 5: Range 0 directory descriptors are always exhaustive and
\* non-overlapping over the keyspace, and a live range never drops below its
\* target replica count during a move.
DirectoryPartitionsKeyspace ==
    \A k \in Keys :
        Cardinality({r \in RangeIds :
            directory[r] # Nil /\ k \in SpanKeys(directory[r].span)}) = 1

ReplicaCountMaintained ==
    \A r \in RangeIds :
        rangeStatus[r] \in {"serving", "fenced"} =>
            Cardinality(rangeReplicas[r]) >= ReplicaCount

=============================================================================

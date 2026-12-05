-------------------------- MODULE CrossRangeCommit --------------------------
(*
 * BasisDB single-round timestamp commit across ranges (spec/08-transactions.md).
 *
 * Models two cross-range compare-and-branch transactions over two ranges
 * (write-skew pattern where both transactions write both ranges, updating
 * each record's version count from state strictly below t), including:
 * - Timestamp selection, parallel Admit, Late and Duplicate refusals
 * - Closed-timestamp advancement and MVCC versioned reads below t
 * - TransactionState.deferred for committed Decide entries awaiting apply
 * - Deferral of evaluation and apply behind lower-timestamp pending or
 *   deferred writes
 * - Compare refusals (outcome "committed_refused" with no writes)
 * - Coordinator crashes (losing all volatile coordinator state)
 * - Asynchronous participant pauses (durable log state preserved)
 * - Status query recovery (including closing t to refuse an unadmitted tx)
 * - Lossy, duplicating message bag
 *
 * Each range's Raft group is modeled as an atomic committed state machine.
 *)

EXTENDS Integers, FiniteSets, TLC

CONSTANTS
    Ranges,         \* Participant ranges, e.g. {"r1", "r2"}
    Txns,           \* Transactions, e.g. {1, 2}
    MaxTimestamp,   \* Upper bound on commit timestamps, e.g. 2
    MaxMsgCopies,   \* Upper bound on duplicate copies of one message in flight
    MaxInFlight,    \* Bound on total messages in flight
    Nil             \* Model value representing absence

Timestamps == 1..MaxTimestamp
AllTimes   == 0..MaxTimestamp

\* Outcomes recorded in deferred, decided, and applied maps.
Outcomes == {"none", "committed_success", "committed_failure", "committed_refused", "aborted"}

\* Compare answers returned by participants (spec 08: Transaction Shapes).
CompareAnswers == {"true", "false", "refused"}

\* Value domain for keys (0 is initial value, 1 = success write, 2 = failure write).
Values         == {0, 1, 2}
VersionRecords == [val : Values, verCount : 0..2]

VARIABLES
    \* Scenario flag: whether tx 2's compare deterministically refuses (spec 08: Invariant 4).
    tx2CompareRefuses, \* BOOLEAN, fixed in Init

    \* Durable per-range state (spec 08: TransactionState + MVCC store).
    closed,                 \* [Ranges -> AllTimes]: closed timestamp, never decreases
    pending,                \* [Ranges -> [Txns -> BOOLEAN]]: admitted, awaiting Decide
    everAdmitted,           \* [Ranges -> [Txns -> BOOLEAN]]: admitted in committed log
    duplicateRefused,       \* [Ranges -> [Txns -> BOOLEAN]]: Duplicate refusal recorded by id
    deferred,               \* [Ranges -> [Txns -> Outcomes]]: committed Decide entries awaiting apply
    decided,                \* [Ranges -> [Txns -> Outcomes]]: durable outcome by tx id
    firstDecided,           \* [Ranges -> [Txns -> Outcomes]]: first non-"none" outcome
    applied,                \* [Ranges -> [Txns -> Outcomes]]: applied outcome on this range
    versions,               \* [Ranges -> [AllTimes -> VersionRecords \cup {Nil}]]
    evalSent,               \* [Txns -> BOOLEAN]: whether tx's compare range sent EvalReply
    closedPromiseViolation, \* BOOLEAN latch: TRUE if Admit ever admits with t <= closed[r]

    \* Volatile coordinator state (lost on CoordinatorCrash, cleared once decided).
    txTs,                   \* [Txns -> Timestamps \cup {Nil}]: timestamp chosen for tx
    coordPhase,             \* [Txns -> {"init", "active", "done", "crashed"}]
    coordAdmitted,          \* [Txns -> [Ranges -> BOOLEAN]]: admissions observed by coordinator
    coordBit,               \* [Txns -> CompareAnswers \cup {Nil}]: compare answer from CompareRange(tx)

    \* Network message bag: maps each in-flight message to its multiplicity.
    messages

scenarioVars == <<tx2CompareRefuses>>
rangeVars    == <<closed, pending, everAdmitted, duplicateRefused, deferred,
                  decided, firstDecided, applied, versions, evalSent,
                  closedPromiseViolation>>
coordVars    == <<txTs, coordPhase, coordAdmitted, coordBit>>
networkVars  == <<messages>>

vars == <<scenarioVars, rangeVars, coordVars, networkVars>>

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

-----------------------------------------------------------------------------
\* Transaction workload definition (cross-range write-skew and write-write test).
\* r1 owns key k1, r2 owns key k2.
\* tx 1 compares k1 = 0 on r1 and writes k1 and k2 (1 on success, 2 on failure).
\* tx 2 compares k2 = 0 on r2 (or refuses when tx2CompareRefuses) and writes
\* k1 and k2 (1 on success, 2 on failure, no write on refusal).

CompareRange(tx) == IF tx = 1 THEN "r1" ELSE "r2"
WriteRange(tx)   == IF tx = 1 THEN "r2" ELSE "r1"

WritesOn(tx, r)   == (tx \in Txns /\ r \in Ranges)
ComparesOn(tx, r) == (CompareRange(tx) = r)

WriteValue(outcome) ==
    IF outcome = "committed_success" THEN 1 ELSE 2

\* Outcomes that write a new MVCC version.
WriteOutcomes == {"committed_success", "committed_failure"}

\* Outcomes representing a committed decision (including compare refusal).
CommitOutcomes == {"committed_success", "committed_failure", "committed_refused"}

\* Combine two compare answers (spec 08: One branch).
CombineCompareAnswers(a, b) ==
    IF a = "refused" \/ b = "refused" THEN "committed_refused"
    ELSE IF a = "true" /\ b = "true" THEN "committed_success"
    ELSE "committed_failure"

\* Newest MVCC version record of range r's key at or below s (or strictly below t).
VersionAtOrBelow(r, s) ==
    LET writtenTimes == {u \in AllTimes : u <= s /\ versions[r][u] # Nil}
        latest       == CHOOSE u \in writtenTimes : \A v \in writtenTimes : v <= u
    IN versions[r][latest]

VersionBelow(r, t) ==
    LET writtenTimes == {s \in AllTimes : s < t /\ versions[r][s] # Nil}
        latest       == CHOOSE s \in writtenTimes : \A u \in writtenTimes : u <= s
    IN versions[r][latest]

ValueBelow(r, t) == VersionBelow(r, t).val

\* Evaluate tx's local compare on range r against state strictly below t.
EvalCompare(tx, r, t) ==
    IF ~ComparesOn(tx, r) THEN "true"
    ELSE IF tx = 2 /\ tx2CompareRefuses THEN "refused"
    ELSE IF ValueBelow(r, t) = 0 THEN "true" ELSE "false"

\* Whether any other pending transaction or deferred Decide entry at a strictly
\* lower timestamp on r writes r's key (spec 08: Deferral and Evaluation).
BlockedByLowerPending(tx, r, t) ==
    \E other \in Txns :
        /\ other # tx
        /\ (pending[r][other] \/ deferred[r][other] \in WriteOutcomes)
        /\ txTs[other] < t
        /\ WritesOn(other, r)

\* Whether r has already admitted some other transaction at timestamp t.
HasAdmittedAtTimestamp(r, tx, t) ==
    \E other \in Txns :
        /\ other # tx
        /\ everAdmitted[r][other]
        /\ txTs[other] = t

\* Whether r's durable state implies or records a refusal of tx (spec 08: Commit rule).
DurablyRefused(r, tx) ==
    /\ txTs[tx] # Nil
    /\ ~everAdmitted[r][tx]
    /\ \/ closed[r] >= txTs[tx]
       \/ duplicateRefused[r][tx]

EmptyAdmitted == [r \in Ranges |-> FALSE]

-----------------------------------------------------------------------------
\* Initial state.

Init ==
    /\ tx2CompareRefuses \in BOOLEAN
    /\ closed = [r \in Ranges |-> 0]
    /\ pending = [r \in Ranges |-> [tx \in Txns |-> FALSE]]
    /\ everAdmitted = [r \in Ranges |-> [tx \in Txns |-> FALSE]]
    /\ duplicateRefused = [r \in Ranges |-> [tx \in Txns |-> FALSE]]
    /\ deferred = [r \in Ranges |-> [tx \in Txns |-> "none"]]
    /\ decided = [r \in Ranges |-> [tx \in Txns |-> "none"]]
    /\ firstDecided = [r \in Ranges |-> [tx \in Txns |-> "none"]]
    /\ applied = [r \in Ranges |-> [tx \in Txns |-> "none"]]
    /\ versions = [r \in Ranges |-> [t \in AllTimes |->
                        IF t = 0 THEN [val |-> 0, verCount |-> 0] ELSE Nil]]
    /\ evalSent = [tx \in Txns |-> FALSE]
    /\ closedPromiseViolation = FALSE
    /\ txTs = [tx \in Txns |-> Nil]
    /\ coordPhase = [tx \in Txns |-> "init"]
    /\ coordAdmitted = [tx \in Txns |-> EmptyAdmitted]
    /\ coordBit = [tx \in Txns |-> Nil]
    /\ messages = << >>

-----------------------------------------------------------------------------
\* Step 1-3: Coordinator picks timestamp t and sends Admit to all participants.
\* When tx2CompareRefuses is FALSE, tx 1 and tx 2 are isomorphic under swapping
\* (1, r1) <-> (2, r2), so tx 1 starts first. tx 2 may still take a lower timestamp.

StartTxn(tx, t) ==
    /\ coordPhase[tx] = "init"
    /\ (tx = 2 => coordPhase[1] # "init")
    /\ t \in Timestamps
    /\ txTs' = [txTs EXCEPT ![tx] = t]
    /\ coordPhase' = [coordPhase EXCEPT ![tx] = "active"]
    /\ SendSet({[type |-> "Admit", tx |-> tx, ts |-> t, to |-> r] : r \in Ranges})
    /\ UNCHANGED <<scenarioVars, rangeVars, coordAdmitted, coordBit>>

\* Coordinator crashes at any step, losing all volatile state.
CoordinatorCrash(tx) ==
    /\ coordPhase[tx] = "active"
    /\ coordPhase' = [coordPhase EXCEPT ![tx] = "crashed"]
    /\ coordAdmitted' = [coordAdmitted EXCEPT ![tx] = EmptyAdmitted]
    /\ coordBit' = [coordBit EXCEPT ![tx] = Nil]
    /\ UNCHANGED <<scenarioVars, rangeVars, txTs, networkVars>>

-----------------------------------------------------------------------------
\* Closed-timestamp advancement.

\* A live participant advances its closed timestamp (e.g. via a local or empty entry).
AdvanceClosed(r) ==
    /\ closed[r] < MaxTimestamp
    /\ closed' = [closed EXCEPT ![r] = closed[r] + 1]
    /\ UNCHANGED <<scenarioVars, pending, everAdmitted, duplicateRefused, deferred,
                   decided, firstDecided, applied, versions, evalSent,
                   closedPromiseViolation, coordVars, networkVars>>

-----------------------------------------------------------------------------
\* Step 4: Participant decides admission in its committed log (spec 08: Admission).

HandleAdmit(m) ==
    /\ m \in DOMAIN messages
    /\ m.type = "Admit"
    /\ LET r  == m.to
           tx == m.tx
           t  == m.ts
       IN
       /\ IF decided[r][tx] # "none" THEN
              /\ Reply([type |-> "AdmitReply", tx |-> tx, from |-> r,
                        answer |-> IF decided[r][tx] = "aborted" THEN "late" ELSE "admitted"], m)
              /\ UNCHANGED <<scenarioVars, rangeVars, coordVars>>
          ELSE IF everAdmitted[r][tx] THEN
              /\ Reply([type |-> "AdmitReply", tx |-> tx, from |-> r, answer |-> "admitted"], m)
              /\ UNCHANGED <<scenarioVars, rangeVars, coordVars>>
          ELSE IF duplicateRefused[r][tx] THEN
              /\ Reply([type |-> "AdmitReply", tx |-> tx, from |-> r, answer |-> "duplicate"], m)
              /\ UNCHANGED <<scenarioVars, rangeVars, coordVars>>
          ELSE IF t <= closed[r] THEN
              /\ Reply([type |-> "AdmitReply", tx |-> tx, from |-> r, answer |-> "late"], m)
              /\ UNCHANGED <<scenarioVars, rangeVars, coordVars>>
          ELSE IF HasAdmittedAtTimestamp(r, tx, t) THEN
              /\ duplicateRefused' = [duplicateRefused EXCEPT ![r][tx] = TRUE]
              /\ Reply([type |-> "AdmitReply", tx |-> tx, from |-> r, answer |-> "duplicate"], m)
              /\ UNCHANGED <<scenarioVars, closed, pending, everAdmitted, deferred,
                             decided, firstDecided, applied, versions, evalSent,
                             closedPromiseViolation, coordVars>>
          ELSE
              /\ pending' = [pending EXCEPT ![r][tx] = TRUE]
              /\ everAdmitted' = [everAdmitted EXCEPT ![r][tx] = TRUE]
              /\ closedPromiseViolation' = (closedPromiseViolation \/ t <= closed[r])
              /\ Reply([type |-> "AdmitReply", tx |-> tx, from |-> r, answer |-> "admitted"], m)
              /\ UNCHANGED <<scenarioVars, closed, duplicateRefused, deferred,
                             decided, firstDecided, applied, versions, evalSent,
                             coordVars>>

-----------------------------------------------------------------------------
\* Step 5: Coordinator handles AdmitReply and aborts on any refusal.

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
              /\ UNCHANGED <<scenarioVars, rangeVars, txTs, coordPhase, coordBit>>
          ELSE
              /\ LET next == AddMessages(
                               {[type |-> "Decide", tx |-> tx,
                                 outcome |-> "aborted", to |-> p] :
                                   p \in {q \in Ranges : coordAdmitted[tx][q]}},
                               WithoutMessage(m, messages))
                 IN
                 /\ BagSize(next) <= MaxInFlight
                 /\ messages' = next
              /\ coordPhase' = [coordPhase EXCEPT ![tx] = "done"]
              /\ coordAdmitted' = [coordAdmitted EXCEPT ![tx] = EmptyAdmitted]
              /\ coordBit' = [coordBit EXCEPT ![tx] = Nil]
              /\ UNCHANGED <<scenarioVars, rangeVars, txTs>>

-----------------------------------------------------------------------------
\* Step 6: Compare participant evaluates its compare at t once t is closed and
\* no lower-timestamp pending or deferred write blocks it (spec 08: Evaluate at t).

EvaluateAtTimestamp(tx) ==
    /\ txTs[tx] # Nil
    /\ LET r == CompareRange(tx)
           t == txTs[tx]
       IN
       /\ pending[r][tx]
       /\ ~evalSent[tx]
       /\ closed[r] >= t
       /\ ~BlockedByLowerPending(tx, r, t)
       /\ evalSent' = [evalSent EXCEPT ![tx] = TRUE]
       /\ Send([type |-> "EvalReply", tx |-> tx, from |-> r, bit |-> EvalCompare(tx, r, t)])
       /\ UNCHANGED <<scenarioVars, closed, pending, everAdmitted, duplicateRefused,
                      deferred, decided, firstDecided, applied, versions,
                      closedPromiseViolation, coordVars>>

-----------------------------------------------------------------------------
\* Step 7: Coordinator collects compare answer and chooses the branch.

HandleEvalReply(m) ==
    /\ m \in DOMAIN messages
    /\ m.type = "EvalReply"
    /\ LET tx == m.tx IN
       /\ coordPhase[tx] = "active"
       /\ coordBit' = [coordBit EXCEPT ![tx] = m.bit]
       /\ Discard(m)
       /\ UNCHANGED <<scenarioVars, rangeVars, txTs, coordPhase, coordAdmitted>>

CoordinatorDecideCommit(tx) ==
    /\ coordPhase[tx] = "active"
    /\ coordBit[tx] # Nil
    /\ \A r \in Ranges : coordAdmitted[tx][r]
    /\ LET branch == CombineCompareAnswers(coordBit[tx], "true") IN
       /\ coordPhase' = [coordPhase EXCEPT ![tx] = "done"]
       /\ coordAdmitted' = [coordAdmitted EXCEPT ![tx] = EmptyAdmitted]
       /\ coordBit' = [coordBit EXCEPT ![tx] = Nil]
       /\ SendSet({[type |-> "Decide", tx |-> tx, outcome |-> branch, to |-> p] : p \in Ranges})
       /\ UNCHANGED <<scenarioVars, rangeVars, txTs>>

-----------------------------------------------------------------------------
\* Status query and participant recovery (spec 08: Failure Cases -> Coordinator crash).

\* A live participant holding tx pending once it has closed t queries its peer
\* participant for tx's durable status.
SendStatusQuery(r, tx) ==
    /\ pending[r][tx]
    /\ closed[r] >= txTs[tx]
    /\ \E p \in Ranges \ {r} :
        LET msg == [type |-> "Status", tx |-> tx, ts |-> txTs[tx], from |-> r, to |-> p] IN
        /\ msg \notin DOMAIN messages
        /\ Send(msg)
    /\ UNCHANGED <<scenarioVars, rangeVars, coordVars>>

\* Participant answers Status from durable committed state:
\* 1. decided outcome if already known
\* 2. admitted + local compare answer once t is closed and unblocked
\* 3. refused if duplicateRefused or closed >= t without admitting
\* 4. if not admitted and closed < t: close t first, then answer refused
HandleStatusQuery(m) ==
    /\ m \in DOMAIN messages
    /\ m.type = "Status"
    /\ LET r  == m.to
           tx == m.tx
           t  == m.ts
       IN
       /\ IF decided[r][tx] # "none" THEN
              /\ Reply([type |-> "StatusReply", tx |-> tx, from |-> r, to |-> m.from,
                        status |-> "decided", outcome |-> decided[r][tx], bit |-> Nil], m)
              /\ UNCHANGED <<scenarioVars, rangeVars, coordVars>>
          ELSE IF pending[r][tx] THEN
              /\ closed[r] >= t
              /\ ~BlockedByLowerPending(tx, r, t)
              /\ Reply([type |-> "StatusReply", tx |-> tx, from |-> r, to |-> m.from,
                        status |-> "admitted", outcome |-> "none",
                        bit |-> EvalCompare(tx, r, t)], m)
              /\ UNCHANGED <<scenarioVars, rangeVars, coordVars>>
          ELSE IF duplicateRefused[r][tx] \/ closed[r] >= t THEN
              /\ Reply([type |-> "StatusReply", tx |-> tx, from |-> r, to |-> m.from,
                        status |-> "refused", outcome |-> "none", bit |-> Nil], m)
              /\ UNCHANGED <<scenarioVars, rangeVars, coordVars>>
          ELSE
              \* Not admitted and closed < t: append empty entry to close t, turning
              \* the missing admission into a durable refusal (spec 08: Status step 3).
              /\ closed' = [closed EXCEPT ![r] = t]
              /\ Reply([type |-> "StatusReply", tx |-> tx, from |-> r, to |-> m.from,
                        status |-> "refused", outcome |-> "none", bit |-> Nil], m)
              /\ UNCHANGED <<scenarioVars, pending, everAdmitted, duplicateRefused,
                             deferred, decided, firstDecided, applied, versions,
                             evalSent, closedPromiseViolation, coordVars>>

RecordDecideEntry(r, tx, outcome) ==
    IF applied[r][tx] # "none" \/ deferred[r][tx] # "none" THEN
        UNCHANGED <<pending, deferred, decided, firstDecided, evalSent>>
    ELSE
        /\ pending' = [pending EXCEPT ![r][tx] = FALSE]
        /\ deferred' = [deferred EXCEPT ![r][tx] = outcome]
        /\ decided' = [decided EXCEPT ![r][tx] = outcome]
        /\ firstDecided' = [firstDecided EXCEPT
              ![r][tx] = IF firstDecided[r][tx] = "none" THEN outcome ELSE firstDecided[r][tx]]
        /\ evalSent' = IF CompareRange(tx) = r
                       THEN [evalSent EXCEPT ![tx] = FALSE]
                       ELSE evalSent

\* Resolver participant receives StatusReply from its peer, records Decide in its
\* own log, and sends Decide to its peer participant.
HandleStatusReply(m) ==
    /\ m \in DOMAIN messages
    /\ m.type = "StatusReply"
    /\ LET r  == m.to
           tx == m.tx
           t  == txTs[tx]
       IN
       /\ IF m.status = "decided" THEN
              /\ LET next == AddMessages(
                               {[type |-> "Decide", tx |-> tx,
                                 outcome |-> m.outcome, to |-> p] : p \in Ranges \ {r}},
                               WithoutMessage(m, messages))
                 IN /\ BagSize(next) <= MaxInFlight
                    /\ messages' = next
              /\ RecordDecideEntry(r, tx, m.outcome)
              /\ UNCHANGED <<scenarioVars, closed, everAdmitted, duplicateRefused,
                             applied, versions, closedPromiseViolation,
                             coordVars>>
          ELSE IF m.status = "refused" THEN
              /\ LET next == AddMessages(
                               {[type |-> "Decide", tx |-> tx,
                                 outcome |-> "aborted", to |-> p] : p \in Ranges \ {r}},
                               WithoutMessage(m, messages))
                 IN /\ BagSize(next) <= MaxInFlight
                    /\ messages' = next
              /\ RecordDecideEntry(r, tx, "aborted")
              /\ UNCHANGED <<scenarioVars, closed, everAdmitted, duplicateRefused,
                             applied, versions, closedPromiseViolation,
                             coordVars>>
          ELSE
              \* Peer admitted with answer m.bit: combine with local pending admission and answer.
              /\ pending[r][tx]
              /\ closed[r] >= t
              /\ ~BlockedByLowerPending(tx, r, t)
              /\ LET branch == CombineCompareAnswers(EvalCompare(tx, r, t), m.bit)
                     next   == AddMessages(
                                 {[type |-> "Decide", tx |-> tx,
                                   outcome |-> branch, to |-> p] : p \in Ranges \ {r}},
                                 WithoutMessage(m, messages))
                 IN /\ BagSize(next) <= MaxInFlight
                    /\ messages' = next
                    /\ RecordDecideEntry(r, tx, branch)
              /\ UNCHANGED <<scenarioVars, closed, everAdmitted, duplicateRefused,
                             applied, versions, closedPromiseViolation,
                             coordVars>>

-----------------------------------------------------------------------------
\* Step 8: Participant commits Decide into deferred and applies in timestamp order.

ReceiveDecide(m) ==
    /\ m \in DOMAIN messages
    /\ m.type = "Decide"
    /\ LET r       == m.to
           tx      == m.tx
           outcome == m.outcome
       IN
       /\ (outcome \in CommitOutcomes => (everAdmitted[r][tx] \/ decided[r][tx] = outcome))
       /\ RecordDecideEntry(r, tx, outcome)
       /\ Discard(m)
       /\ UNCHANGED <<scenarioVars, closed, everAdmitted, duplicateRefused,
                      applied, versions, closedPromiseViolation,
                      coordVars>>

ApplyDeferred(r, tx) ==
    /\ deferred[r][tx] # "none"
    /\ LET outcome == deferred[r][tx]
           t       == txTs[tx]
       IN
       /\ IF outcome \in {"aborted", "committed_refused"} THEN
              /\ deferred' = [deferred EXCEPT ![r][tx] = "none"]
              /\ applied' = [applied EXCEPT ![r][tx] = outcome]
              /\ UNCHANGED <<scenarioVars, closed, pending, everAdmitted, duplicateRefused,
                             decided, firstDecided, versions, evalSent,
                             closedPromiseViolation, coordVars, networkVars>>
          ELSE
              /\ closed[r] >= t
              /\ ~BlockedByLowerPending(tx, r, t)
              /\ deferred' = [deferred EXCEPT ![r][tx] = "none"]
              /\ applied' = [applied EXCEPT ![r][tx] = outcome]
              /\ versions' = IF WritesOn(tx, r)
                             THEN [versions EXCEPT ![r][t] =
                                     [val      |-> WriteValue(outcome),
                                      verCount |-> VersionBelow(r, t).verCount + 1]]
                             ELSE versions
              /\ UNCHANGED <<scenarioVars, closed, pending, everAdmitted, duplicateRefused,
                             decided, firstDecided, evalSent, closedPromiseViolation,
                             coordVars, networkVars>>

-----------------------------------------------------------------------------
\* Network fault actions: message loss and duplication.

DropMessage(m) ==
    /\ m \in DOMAIN messages
    /\ Discard(m)
    /\ UNCHANGED <<scenarioVars, rangeVars, coordVars>>

DuplicateMessage(m) ==
    /\ m \in DOMAIN messages
    /\ messages[m] < MaxMsgCopies
    /\ Send(m)
    /\ UNCHANGED <<scenarioVars, rangeVars, coordVars>>

\* Explicit terminal stutter once all transactions resolved and ranges drained.
Quiescent ==
    /\ \A tx \in Txns : coordPhase[tx] \in {"done", "crashed"}
    /\ \A r \in Ranges : closed[r] = MaxTimestamp
    /\ \A r \in Ranges, tx \in Txns : ~pending[r][tx] /\ deferred[r][tx] = "none"
    /\ DOMAIN messages = {}
    /\ UNCHANGED vars

-----------------------------------------------------------------------------
\* Next-state relation.

Next ==
    \/ \E tx \in Txns, t \in Timestamps : StartTxn(tx, t)
    \/ \E tx \in Txns : CoordinatorCrash(tx)
    \/ \E r \in Ranges : AdvanceClosed(r)
    \/ \E m \in DOMAIN messages : HandleAdmit(m)
    \/ \E m \in DOMAIN messages : HandleAdmitReply(m)
    \/ \E tx \in Txns : EvaluateAtTimestamp(tx)
    \/ \E m \in DOMAIN messages : HandleEvalReply(m)
    \/ \E tx \in Txns : CoordinatorDecideCommit(tx)
    \/ \E r \in Ranges, tx \in Txns : SendStatusQuery(r, tx)
    \/ \E m \in DOMAIN messages : HandleStatusQuery(m)
    \/ \E m \in DOMAIN messages : HandleStatusReply(m)
    \/ \E m \in DOMAIN messages : ReceiveDecide(m)
    \/ \E r \in Ranges, tx \in Txns : ApplyDeferred(r, tx)
    \/ \E m \in DOMAIN messages : DropMessage(m)
    \/ \E m \in DOMAIN messages : DuplicateMessage(m)
    \/ Quiescent

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
\* Type invariant.

TypeOK ==
    /\ tx2CompareRefuses \in BOOLEAN
    /\ closed \in [Ranges -> AllTimes]
    /\ pending \in [Ranges -> [Txns -> BOOLEAN]]
    /\ everAdmitted \in [Ranges -> [Txns -> BOOLEAN]]
    /\ duplicateRefused \in [Ranges -> [Txns -> BOOLEAN]]
    /\ deferred \in [Ranges -> [Txns -> Outcomes]]
    /\ decided \in [Ranges -> [Txns -> Outcomes]]
    /\ firstDecided \in [Ranges -> [Txns -> Outcomes]]
    /\ applied \in [Ranges -> [Txns -> Outcomes]]
    /\ versions \in [Ranges -> [AllTimes -> VersionRecords \cup {Nil}]]
    /\ evalSent \in [Txns -> BOOLEAN]
    /\ closedPromiseViolation \in BOOLEAN
    /\ txTs \in [Txns -> Timestamps \cup {Nil}]
    /\ coordPhase \in [Txns -> {"init", "active", "done", "crashed"}]
    /\ coordAdmitted \in [Txns -> [Ranges -> BOOLEAN]]
    /\ coordBit \in [Txns -> CompareAnswers \cup {Nil}]
    /\ \A m \in DOMAIN messages : messages[m] \in 1..MaxMsgCopies

-----------------------------------------------------------------------------
\* Safety invariants and temporal properties (spec 08: Invariants and Guarantees).

CommittedTxns ==
    {tx \in Txns : \E r \in Ranges : decided[r][tx] \in CommitOutcomes}

WritingCommittedTxns ==
    {tx \in Txns : \E r \in Ranges : decided[r][tx] \in WriteOutcomes}

SerialBranch(tx) ==
    IF tx = 2 /\ tx2CompareRefuses THEN "committed_refused"
    ELSE IF \A other \in WritingCommittedTxns : txTs[tx] <= txTs[other]
    THEN "committed_success"
    ELSE "committed_failure"

SerialVerCount(tx) ==
    Cardinality({other \in WritingCommittedTxns : txTs[other] <= txTs[tx]})

ResolvedAt(r, s) ==
    /\ closed[r] >= s
    /\ ~\E tx \in Txns :
        (pending[r][tx] \/ deferred[r][tx] \in WriteOutcomes)
        /\ txTs[tx] <= s /\ WritesOn(tx, r)

\* Invariant 1 (Closed promise): never admit at or below closed, and closed never decreases.
ClosedPromise ==
    ~closedPromiseViolation

ClosedMonotonic ==
    [][\A r \in Ranges : closed'[r] >= closed[r]]_vars

\* Invariant 2 (Atomicity and One branch): every participant decides and applies
\* the exact same outcome and branch.
Atomicity ==
    \A tx \in Txns :
        /\ \A r1, r2 \in Ranges :
            (decided[r1][tx] # "none" /\ decided[r2][tx] # "none") =>
                decided[r1][tx] = decided[r2][tx]
        /\ \A r1, r2 \in Ranges :
            (applied[r1][tx] # "none" /\ applied[r2][tx] # "none") =>
                applied[r1][tx] = applied[r2][tx]
        /\ \A r \in Ranges :
            applied[r][tx] # "none" => applied[r][tx] = decided[r][tx]

\* Invariant 3 (Commit rule): commit implies every participant durably admitted tx,
\* abort implies some participant durably refused tx, and no participant both
\* admits and refuses the same tx.
CommitRule ==
    \A tx \in Txns :
        /\ \A r \in Ranges : ~(everAdmitted[r][tx] /\ duplicateRefused[r][tx])
        /\ (\E r \in Ranges : decided[r][tx] \in CommitOutcomes) =>
            (\A p \in Ranges : everAdmitted[p][tx])
        /\ (\E r \in Ranges : decided[r][tx] = "aborted") =>
            (\E p \in Ranges : DurablyRefused(p, tx))

\* Invariant 4 (Decision immutability): once decided, a transaction's outcome never changes.
DecisionNeverChanges ==
    \A r \in Ranges, tx \in Txns :
        decided[r][tx] # "none" => decided[r][tx] = firstDecided[r][tx]

\* Invariant 5 (Pending consistency): pending holds only transactions without a decided
\* or applied outcome (rules out zombie pending entries from delayed Admit).
PendingConsistent ==
    \A r \in Ranges, tx \in Txns :
        pending[r][tx] => (decided[r][tx] = "none" /\ applied[r][tx] = "none")

\* Invariant 6 (Waits point down): admitted transactions on a range have unique
\* timestamps, so every wait edge points to a strictly lower timestamp.
WaitsPointDown ==
    /\ \A r \in Ranges, t1, t2 \in Txns :
        (t1 # t2 /\ everAdmitted[r][t1] /\ everAdmitted[r][t2]) =>
            txTs[t1] # txTs[t2]
    /\ \A r \in Ranges, w, b \in Txns :
        (w # b
         /\ (pending[r][w] \/ deferred[r][w] \in WriteOutcomes)
         /\ (pending[r][b] \/ deferred[r][b] \in WriteOutcomes)
         /\ WritesOn(b, r) /\ txTs[b] <= txTs[w]) =>
            txTs[b] < txTs[w]

\* Invariant 7 (Serializability): committed transactions have distinct timestamps,
\* compare refusals write nothing, and every applied write matches serial execution
\* in timestamp order (including version count metadata).
Serializability ==
    /\ \A t1, t2 \in CommittedTxns : t1 # t2 => txTs[t1] # txTs[t2]
    /\ \A tx \in CommittedTxns, r \in Ranges :
        /\ decided[r][tx] \in CommitOutcomes =>
            decided[r][tx] = SerialBranch(tx)
        /\ applied[r][tx] \in WriteOutcomes =>
            (WritesOn(tx, r) =>
                versions[r][txTs[tx]] = [val      |-> WriteValue(SerialBranch(tx)),
                                         verCount |-> SerialVerCount(tx)])
        /\ applied[r][tx] = "committed_refused" =>
            versions[r][txTs[tx]] = Nil
    /\ \A r \in Ranges, t \in Timestamps :
        versions[r][t] # Nil =>
            \E tx \in WritingCommittedTxns :
                /\ txTs[tx] = t
                /\ WritesOn(tx, r)
                /\ applied[r][tx] = SerialBranch(tx)

\* Invariant 8 (Whole transactions): at every timestamp resolved across all ranges,
\* every range exposes the exact same committed snapshot.
WholeTransactions ==
    \A s \in AllTimes :
        (\A r \in Ranges : ResolvedAt(r, s)) =>
            /\ \A r1, r2 \in Ranges : VersionAtOrBelow(r1, s) = VersionAtOrBelow(r2, s)
            /\ \A tx \in WritingCommittedTxns :
                txTs[tx] <= s => \A r \in Ranges : applied[r][tx] = SerialBranch(tx)

=============================================================================

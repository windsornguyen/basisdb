-------------------------- MODULE CrossRangeCommit --------------------------
(*
 * BasisDB single-round timestamp commit across ranges (spec/08-transactions.md).
 *
 * Models two cross-range compare-and-branch transactions over two ranges
 * (write-skew pattern: tx 1 compares k1 = 0 on r1 and writes k2 on r2;
 * tx 2 compares k2 = 0 on r2 and writes k1 on r1), including:
 * - Timestamp selection, parallel Admit, Late and Duplicate refusals
 * - Closed-timestamp advancement and MVCC versioned reads below t
 * - Deferral of evaluation and apply behind lower-timestamp pending writes
 * - Coordinator crashes (losing all volatile coordinator state)
 * - Participant crashes and recovery (preserving durable log state)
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

\* Outcomes recorded in decided and applied maps.
Outcomes == {"none", "committed_success", "committed_failure", "aborted"}

\* Value domain for keys (0 is initial value; 1 = success write; 2 = failure write).
Values == {0, 1, 2}

VARIABLES
    \* Durable per-range state (spec 08: TransactionState + MVCC store).
    closed,          \* [Ranges -> AllTimes]: closed timestamp, never decreases
    pending,         \* [Ranges -> [Txns -> BOOLEAN]]: admitted, awaiting outcome apply
    everAdmitted,    \* [Ranges -> [Txns -> BOOLEAN]]: admitted in committed log
    duplicateRefused,\* [Ranges -> [Txns -> BOOLEAN]]: Duplicate refusal recorded by id
    decided,         \* [Ranges -> [Txns -> Outcomes]]: durable outcome by tx id
    firstDecided,    \* [Ranges -> [Txns -> Outcomes]]: first non-"none" outcome (immutability check)
    applied,         \* [Ranges -> [Txns -> Outcomes]]: applied outcome on this range
    versions,        \* [Ranges -> [AllTimes -> Values \cup {Nil}]]: MVCC versions of each range's key
    evalSent,        \* [Txns -> BOOLEAN]: whether tx's compare range sent EvalReply

    \* Volatile per-range availability (participant crash / quorum loss).
    crashed,         \* [Ranges -> BOOLEAN]

    \* Volatile coordinator state (lost on CoordinatorCrash, cleared once decided).
    txTs,            \* [Txns -> Timestamps \cup {Nil}]: timestamp chosen for tx
    coordPhase,      \* [Txns -> {"init", "active", "done", "crashed"}]
    coordAdmitted,   \* [Txns -> [Ranges -> BOOLEAN]]: admissions observed by coordinator
    coordBit,        \* [Txns -> BOOLEAN \cup {Nil}]: compare bit received from CompareRange(tx)

    \* Network message bag: maps each in-flight message to its multiplicity.
    messages

rangeVars   == <<closed, pending, everAdmitted, duplicateRefused,
                 decided, firstDecided, applied, versions, evalSent>>
faultVars   == <<crashed>>
coordVars   == <<txTs, coordPhase, coordAdmitted, coordBit>>
networkVars == <<messages>>

vars == <<rangeVars, faultVars, coordVars, networkVars>>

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
\* Transaction workload definition (cross-range write-skew test).
\* r1 owns key k1, r2 owns key k2.
\* tx 1 compares k1 = 0 (on r1) and writes k2 (on r2): 1 on success, 2 on failure.
\* tx 2 compares k2 = 0 (on r2) and writes k1 (on r1): 1 on success, 2 on failure.

CompareRange(tx) == IF tx = 1 THEN "r1" ELSE "r2"
WriteRange(tx)   == IF tx = 1 THEN "r2" ELSE "r1"

WritesOn(tx, r)   == (WriteRange(tx) = r)
ComparesOn(tx, r) == (CompareRange(tx) = r)

WriteValue(outcome) ==
    IF outcome = "committed_success" THEN 1 ELSE 2

\* MVCC read of range r's key strictly below timestamp t.
ValueBelow(r, t) ==
    LET writtenTimes == {s \in AllTimes : s < t /\ versions[r][s] # Nil}
        latest       == CHOOSE s \in writtenTimes : \A u \in writtenTimes : u <= s
    IN versions[r][latest]

\* Evaluate tx's local compare on range r against state strictly below t.
EvalCompare(tx, r, t) ==
    IF ComparesOn(tx, r) THEN ValueBelow(r, t) = 0 ELSE TRUE

\* Whether any other pending transaction at a strictly lower timestamp on r
\* writes r's key (spec 08: Deferral / Evaluation).
BlockedByLowerPending(tx, r, t) ==
    \E other \in Txns :
        /\ other # tx
        /\ pending[r][other]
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
    /\ closed = [r \in Ranges |-> 0]
    /\ pending = [r \in Ranges |-> [tx \in Txns |-> FALSE]]
    /\ everAdmitted = [r \in Ranges |-> [tx \in Txns |-> FALSE]]
    /\ duplicateRefused = [r \in Ranges |-> [tx \in Txns |-> FALSE]]
    /\ decided = [r \in Ranges |-> [tx \in Txns |-> "none"]]
    /\ firstDecided = [r \in Ranges |-> [tx \in Txns |-> "none"]]
    /\ applied = [r \in Ranges |-> [tx \in Txns |-> "none"]]
    /\ versions = [r \in Ranges |-> [t \in AllTimes |-> IF t = 0 THEN 0 ELSE Nil]]
    /\ evalSent = [tx \in Txns |-> FALSE]
    /\ crashed = [r \in Ranges |-> FALSE]
    /\ txTs = [tx \in Txns |-> Nil]
    /\ coordPhase = [tx \in Txns |-> "init"]
    /\ coordAdmitted = [tx \in Txns |-> EmptyAdmitted]
    /\ coordBit = [tx \in Txns |-> Nil]
    /\ messages = << >>

-----------------------------------------------------------------------------
\* Step 1-3: Coordinator picks timestamp t and sends Admit to all participants.
\* Symmetry breaking: tx 1 starts before or concurrently with tx 2 (tx 1 and tx 2
\* are isomorphic under swapping (1, r1) <-> (2, r2)); tx 2 may still take a lower
\* timestamp and have its messages delivered first.

StartTxn(tx, t) ==
    /\ coordPhase[tx] = "init"
    /\ (tx = 2 => coordPhase[1] # "init")
    /\ t \in Timestamps
    /\ txTs' = [txTs EXCEPT ![tx] = t]
    /\ coordPhase' = [coordPhase EXCEPT ![tx] = "active"]
    /\ SendSet({[type |-> "Admit", tx |-> tx, ts |-> t, to |-> r] : r \in Ranges})
    /\ UNCHANGED <<rangeVars, faultVars, coordAdmitted, coordBit>>

\* Coordinator crashes at any step, losing all volatile state.
CoordinatorCrash(tx) ==
    /\ coordPhase[tx] = "active"
    /\ coordPhase' = [coordPhase EXCEPT ![tx] = "crashed"]
    /\ coordAdmitted' = [coordAdmitted EXCEPT ![tx] = EmptyAdmitted]
    /\ coordBit' = [coordBit EXCEPT ![tx] = Nil]
    /\ UNCHANGED <<rangeVars, faultVars, txTs, networkVars>>

-----------------------------------------------------------------------------
\* Participant crashes, recovery, and closed-timestamp advancement.

\* A participant range loses quorum and stops responding; its durable state stays.
ParticipantCrash(r) ==
    /\ ~crashed[r]
    /\ \E tx \in Txns : coordPhase[tx] # "init" /\ applied[r][tx] = "none"
    /\ crashed' = [crashed EXCEPT ![r] = TRUE]
    /\ UNCHANGED <<rangeVars, coordVars, networkVars>>

\* A crashed participant regains quorum with its durable log state intact.
ParticipantRecover(r) ==
    /\ crashed[r]
    /\ crashed' = [crashed EXCEPT ![r] = FALSE]
    /\ UNCHANGED <<rangeVars, coordVars, networkVars>>

\* A live participant advances its closed timestamp (e.g., via a local or empty entry).
AdvanceClosed(r) ==
    /\ ~crashed[r]
    /\ closed[r] < MaxTimestamp
    /\ closed' = [closed EXCEPT ![r] = closed[r] + 1]
    /\ UNCHANGED <<pending, everAdmitted, duplicateRefused, decided, firstDecided,
                   applied, versions, evalSent, faultVars, coordVars, networkVars>>

-----------------------------------------------------------------------------
\* Step 4: Participant decides admission in its committed log (spec 08: Admission).

HandleAdmit(m) ==
    /\ m \in DOMAIN messages
    /\ m.type = "Admit"
    /\ LET r  == m.to
           tx == m.tx
           t  == m.ts
       IN
       /\ ~crashed[r]
       /\ IF everAdmitted[r][tx] THEN
              /\ Reply([type |-> "AdmitReply", tx |-> tx, from |-> r, answer |-> "admitted"], m)
              /\ UNCHANGED <<rangeVars, faultVars, coordVars>>
          ELSE IF duplicateRefused[r][tx] THEN
              /\ Reply([type |-> "AdmitReply", tx |-> tx, from |-> r, answer |-> "duplicate"], m)
              /\ UNCHANGED <<rangeVars, faultVars, coordVars>>
          ELSE IF t <= closed[r] THEN
              /\ Reply([type |-> "AdmitReply", tx |-> tx, from |-> r, answer |-> "late"], m)
              /\ UNCHANGED <<rangeVars, faultVars, coordVars>>
          ELSE IF HasAdmittedAtTimestamp(r, tx, t) THEN
              /\ duplicateRefused' = [duplicateRefused EXCEPT ![r][tx] = TRUE]
              /\ Reply([type |-> "AdmitReply", tx |-> tx, from |-> r, answer |-> "duplicate"], m)
              /\ UNCHANGED <<closed, pending, everAdmitted, decided, firstDecided,
                             applied, versions, evalSent, faultVars, coordVars>>
          ELSE
              /\ pending' = [pending EXCEPT ![r][tx] = TRUE]
              /\ everAdmitted' = [everAdmitted EXCEPT ![r][tx] = TRUE]
              /\ Reply([type |-> "AdmitReply", tx |-> tx, from |-> r, answer |-> "admitted"], m)
              /\ UNCHANGED <<closed, duplicateRefused, decided, firstDecided,
                             applied, versions, evalSent, faultVars, coordVars>>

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
              /\ UNCHANGED <<rangeVars, faultVars, txTs, coordPhase, coordBit>>
          ELSE
              /\ LET next == AddMessages(
                               {[type |-> "Decide", tx |-> tx,
                                 outcome |-> "aborted", to |-> p] : p \in Ranges},
                               WithoutMessage(m, messages))
                 IN
                 /\ BagSize(next) <= MaxInFlight
                 /\ messages' = next
              /\ coordPhase' = [coordPhase EXCEPT ![tx] = "done"]
              /\ coordAdmitted' = [coordAdmitted EXCEPT ![tx] = EmptyAdmitted]
              /\ coordBit' = [coordBit EXCEPT ![tx] = Nil]
              /\ UNCHANGED <<rangeVars, faultVars, txTs>>

-----------------------------------------------------------------------------
\* Step 6: Compare participant evaluates its compare at t once t is closed and
\* no lower-timestamp pending write blocks it (spec 08: Evaluate at t).

EvaluateAtTimestamp(tx) ==
    /\ txTs[tx] # Nil
    /\ LET r == CompareRange(tx)
           t == txTs[tx]
       IN
       /\ ~crashed[r]
       /\ pending[r][tx]
       /\ ~evalSent[tx]
       /\ closed[r] >= t
       /\ ~BlockedByLowerPending(tx, r, t)
       /\ evalSent' = [evalSent EXCEPT ![tx] = TRUE]
       /\ Send([type |-> "EvalReply", tx |-> tx, from |-> r, bit |-> EvalCompare(tx, r, t)])
       /\ UNCHANGED <<closed, pending, everAdmitted, duplicateRefused, decided,
                      firstDecided, applied, versions, faultVars, coordVars>>

-----------------------------------------------------------------------------
\* Step 7: Coordinator collects compare bit and chooses the branch.

HandleEvalReply(m) ==
    /\ m \in DOMAIN messages
    /\ m.type = "EvalReply"
    /\ LET tx == m.tx IN
       /\ coordPhase[tx] = "active"
       /\ coordBit' = [coordBit EXCEPT ![tx] = m.bit]
       /\ Discard(m)
       /\ UNCHANGED <<rangeVars, faultVars, txTs, coordPhase, coordAdmitted>>

CoordinatorDecideCommit(tx) ==
    /\ coordPhase[tx] = "active"
    /\ coordBit[tx] # Nil
    /\ \A r \in Ranges : coordAdmitted[tx][r]
    /\ LET branch == IF coordBit[tx] = TRUE
                     THEN "committed_success"
                     ELSE "committed_failure"
       IN
       /\ coordPhase' = [coordPhase EXCEPT ![tx] = "done"]
       /\ coordAdmitted' = [coordAdmitted EXCEPT ![tx] = EmptyAdmitted]
       /\ coordBit' = [coordBit EXCEPT ![tx] = Nil]
       /\ SendSet({[type |-> "Decide", tx |-> tx, outcome |-> branch, to |-> p] : p \in Ranges})
       /\ UNCHANGED <<rangeVars, faultVars, txTs>>

-----------------------------------------------------------------------------
\* Status query and participant recovery (spec 08: Failure Cases -> Coordinator crash).

\* A live participant holding tx pending once it has closed t queries its peer
\* participant for tx's durable status.
SendStatusQuery(r, tx) ==
    /\ ~crashed[r]
    /\ pending[r][tx]
    /\ closed[r] >= txTs[tx]
    /\ \E p \in Ranges \ {r} :
        LET msg == [type |-> "Status", tx |-> tx, ts |-> txTs[tx], from |-> r, to |-> p] IN
        /\ msg \notin DOMAIN messages
        /\ Send(msg)
    /\ UNCHANGED <<rangeVars, faultVars, coordVars>>

\* Participant answers Status from durable committed state:
\* 1. decided outcome if already known
\* 2. admitted + local compare bit once t is closed and unblocked
\* 3. refused if duplicateRefused or closed >= t without admitting
\* 4. if not admitted and closed < t: close t first, then answer refused
HandleStatusQuery(m) ==
    /\ m \in DOMAIN messages
    /\ m.type = "Status"
    /\ LET r  == m.to
           tx == m.tx
           t  == m.ts
       IN
       /\ ~crashed[r]
       /\ IF decided[r][tx] # "none" THEN
              /\ Reply([type |-> "StatusReply", tx |-> tx, from |-> r, to |-> m.from,
                        status |-> "decided", outcome |-> decided[r][tx], bit |-> Nil], m)
              /\ UNCHANGED <<rangeVars, faultVars, coordVars>>
          ELSE IF pending[r][tx] THEN
              /\ closed[r] >= t
              /\ ~BlockedByLowerPending(tx, r, t)
              /\ Reply([type |-> "StatusReply", tx |-> tx, from |-> r, to |-> m.from,
                        status |-> "admitted", outcome |-> "none",
                        bit |-> EvalCompare(tx, r, t)], m)
              /\ UNCHANGED <<rangeVars, faultVars, coordVars>>
          ELSE IF duplicateRefused[r][tx] \/ closed[r] >= t THEN
              /\ Reply([type |-> "StatusReply", tx |-> tx, from |-> r, to |-> m.from,
                        status |-> "refused", outcome |-> "none", bit |-> Nil], m)
              /\ UNCHANGED <<rangeVars, faultVars, coordVars>>
          ELSE
              \* Not admitted and closed < t: append empty entry to close t, turning
              \* the missing admission into a durable refusal (spec 08: Status step 3).
              /\ closed' = [closed EXCEPT ![r] = t]
              /\ Reply([type |-> "StatusReply", tx |-> tx, from |-> r, to |-> m.from,
                        status |-> "refused", outcome |-> "none", bit |-> Nil], m)
              /\ UNCHANGED <<pending, everAdmitted, duplicateRefused, decided,
                             firstDecided, applied, versions, evalSent, faultVars, coordVars>>

\* Resolver participant receives StatusReply from its peer, combines with its
\* own durable state, and broadcasts Decide to both participants.
HandleStatusReply(m) ==
    /\ m \in DOMAIN messages
    /\ m.type = "StatusReply"
    /\ LET r  == m.to
           tx == m.tx
           t  == txTs[tx]
       IN
       /\ ~crashed[r]
       /\ IF m.status = "decided" THEN
              /\ LET next == AddMessages(
                               {[type |-> "Decide", tx |-> tx,
                                 outcome |-> m.outcome, to |-> p] : p \in Ranges},
                               WithoutMessage(m, messages))
                 IN /\ BagSize(next) <= MaxInFlight
                    /\ messages' = next
              /\ UNCHANGED <<rangeVars, faultVars, coordVars>>
          ELSE IF m.status = "refused" THEN
              /\ LET next == AddMessages(
                               {[type |-> "Decide", tx |-> tx,
                                 outcome |-> "aborted", to |-> p] : p \in Ranges},
                               WithoutMessage(m, messages))
                 IN /\ BagSize(next) <= MaxInFlight
                    /\ messages' = next
              /\ UNCHANGED <<rangeVars, faultVars, coordVars>>
          ELSE
              \* Peer admitted with bit m.bit; combine with local pending admission and bit.
              /\ pending[r][tx]
              /\ closed[r] >= t
              /\ ~BlockedByLowerPending(tx, r, t)
              /\ LET localBit == EvalCompare(tx, r, t)
                     branch   == IF localBit /\ m.bit THEN "committed_success"
                                 ELSE "committed_failure"
                     next     == AddMessages(
                                   {[type |-> "Decide", tx |-> tx,
                                     outcome |-> branch, to |-> p] : p \in Ranges},
                                   WithoutMessage(m, messages))
                 IN /\ BagSize(next) <= MaxInFlight
                    /\ messages' = next
              /\ UNCHANGED <<rangeVars, faultVars, coordVars>>

-----------------------------------------------------------------------------
\* Step 8: Participant applies Decide to its committed state (spec 08: Apply).

ApplyDecide(m) ==
    /\ m \in DOMAIN messages
    /\ m.type = "Decide"
    /\ LET r       == m.to
           tx      == m.tx
           outcome == m.outcome
           t       == txTs[tx]
       IN
       /\ ~crashed[r]
       /\ IF applied[r][tx] # "none" THEN
              \* Idempotent: already applied.
              /\ Discard(m)
              /\ UNCHANGED <<rangeVars, faultVars, coordVars>>
          ELSE IF outcome = "aborted" THEN
              /\ pending' = [pending EXCEPT ![r][tx] = FALSE]
              /\ decided' = [decided EXCEPT ![r][tx] = "aborted"]
              /\ firstDecided' = [firstDecided EXCEPT
                    ![r][tx] = IF firstDecided[r][tx] = "none" THEN "aborted" ELSE firstDecided[r][tx]]
              /\ applied' = [applied EXCEPT ![r][tx] = "aborted"]
              /\ evalSent' = IF CompareRange(tx) = r
                             THEN [evalSent EXCEPT ![tx] = FALSE]
                             ELSE evalSent
              /\ Discard(m)
              /\ UNCHANGED <<closed, everAdmitted, duplicateRefused, versions,
                             faultVars, coordVars>>
          ELSE
              \* Committed outcome: must be admitted, closed >= t, and unblocked by lower pending writes.
              /\ pending[r][tx]
              /\ closed[r] >= t
              /\ ~BlockedByLowerPending(tx, r, t)
              /\ pending' = [pending EXCEPT ![r][tx] = FALSE]
              /\ decided' = [decided EXCEPT ![r][tx] = outcome]
              /\ firstDecided' = [firstDecided EXCEPT
                    ![r][tx] = IF firstDecided[r][tx] = "none" THEN outcome ELSE firstDecided[r][tx]]
              /\ applied' = [applied EXCEPT ![r][tx] = outcome]
              /\ evalSent' = IF CompareRange(tx) = r
                             THEN [evalSent EXCEPT ![tx] = FALSE]
                             ELSE evalSent
              /\ versions' = IF WritesOn(tx, r)
                             THEN [versions EXCEPT ![r][t] = WriteValue(outcome)]
                             ELSE versions
              /\ Discard(m)
              /\ UNCHANGED <<closed, everAdmitted, duplicateRefused,
                             faultVars, coordVars>>

-----------------------------------------------------------------------------
\* Network fault actions: message loss and duplication.

DropMessage(m) ==
    /\ m \in DOMAIN messages
    /\ Discard(m)
    /\ UNCHANGED <<rangeVars, faultVars, coordVars>>

DuplicateMessage(m) ==
    /\ m \in DOMAIN messages
    /\ messages[m] < MaxMsgCopies
    /\ Send(m)
    /\ UNCHANGED <<rangeVars, faultVars, coordVars>>

-----------------------------------------------------------------------------
\* Next-state relation.

Next ==
    \/ \E tx \in Txns, t \in Timestamps : StartTxn(tx, t)
    \/ \E tx \in Txns : CoordinatorCrash(tx)
    \/ \E r \in Ranges : ParticipantCrash(r)
    \/ \E r \in Ranges : ParticipantRecover(r)
    \/ \E r \in Ranges : AdvanceClosed(r)
    \/ \E m \in DOMAIN messages : HandleAdmit(m)
    \/ \E m \in DOMAIN messages : HandleAdmitReply(m)
    \/ \E tx \in Txns : EvaluateAtTimestamp(tx)
    \/ \E m \in DOMAIN messages : HandleEvalReply(m)
    \/ \E tx \in Txns : CoordinatorDecideCommit(tx)
    \/ \E r \in Ranges, tx \in Txns : SendStatusQuery(r, tx)
    \/ \E m \in DOMAIN messages : HandleStatusQuery(m)
    \/ \E m \in DOMAIN messages : HandleStatusReply(m)
    \/ \E m \in DOMAIN messages : ApplyDecide(m)
    \/ \E m \in DOMAIN messages : DropMessage(m)
    \/ \E m \in DOMAIN messages : DuplicateMessage(m)

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
\* Type invariant.

TypeOK ==
    /\ closed \in [Ranges -> AllTimes]
    /\ pending \in [Ranges -> [Txns -> BOOLEAN]]
    /\ everAdmitted \in [Ranges -> [Txns -> BOOLEAN]]
    /\ duplicateRefused \in [Ranges -> [Txns -> BOOLEAN]]
    /\ decided \in [Ranges -> [Txns -> Outcomes]]
    /\ firstDecided \in [Ranges -> [Txns -> Outcomes]]
    /\ applied \in [Ranges -> [Txns -> Outcomes]]
    /\ versions \in [Ranges -> [AllTimes -> Values \cup {Nil}]]
    /\ evalSent \in [Txns -> BOOLEAN]
    /\ crashed \in [Ranges -> BOOLEAN]
    /\ txTs \in [Txns -> Timestamps \cup {Nil}]
    /\ coordPhase \in [Txns -> {"init", "active", "done", "crashed"}]
    /\ coordAdmitted \in [Txns -> [Ranges -> BOOLEAN]]
    /\ coordBit \in [Txns -> BOOLEAN \cup {Nil}]
    /\ \A m \in DOMAIN messages : messages[m] \in 1..MaxMsgCopies

-----------------------------------------------------------------------------
\* Safety invariants (spec 08: Invariants and Guarantees).

\* Set of transactions that have been decided as committed on at least one range.
CommittedTxns ==
    {tx \in Txns : \E r \in Ranges :
        decided[r][tx] \in {"committed_success", "committed_failure"}}

\* Expected branch of a committed transaction under serial execution in timestamp order:
\* - The earliest committed transaction sees (k1 = 0, k2 = 0) and succeeds.
\* - Any later committed transaction sees the earlier transaction's write on the key
\*   it compares (non-zero), so its compare fails and it takes the failure branch.
SerialBranch(tx) ==
    IF \A other \in CommittedTxns : txTs[tx] <= txTs[other]
    THEN "committed_success"
    ELSE "committed_failure"

\* Invariant 1 (Atomicity / One Branch): Every participant that decides or applies
\* a transaction decides and applies the exact same outcome and branch.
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

\* Invariant 2 (Commit Rule): A committed outcome implies every participant
\* durably admitted tx; an aborted outcome implies some participant durably
\* refused tx (closed >= t without admitting, or Duplicate); no participant
\* both admits and refuses the same tx.
CommitRule ==
    \A tx \in Txns :
        /\ \A r \in Ranges : ~(everAdmitted[r][tx] /\ duplicateRefused[r][tx])
        /\ (\E r \in Ranges : decided[r][tx] \in {"committed_success", "committed_failure"}) =>
            (\A p \in Ranges : everAdmitted[p][tx])
        /\ (\E r \in Ranges : decided[r][tx] = "aborted") =>
            (\E p \in Ranges : DurablyRefused(p, tx))

\* Invariant 3 (Decision Immutability): Once a participant records a decided
\* outcome for a transaction, that outcome never changes.
DecisionNeverChanges ==
    \A r \in Ranges, tx \in Txns :
        decided[r][tx] # "none" => decided[r][tx] = firstDecided[r][tx]

\* Invariant 4 (Serializability): Committed transactions have distinct timestamps
\* and every applied branch and MVCC write matches serial execution in timestamp
\* order (ruling out write skew, aborted reads, and out-of-order application).
Serializability ==
    /\ \A t1, t2 \in CommittedTxns : t1 # t2 => txTs[t1] # txTs[t2]
    /\ \A tx \in CommittedTxns, r \in Ranges :
        /\ decided[r][tx] \in {"committed_success", "committed_failure"} =>
            decided[r][tx] = SerialBranch(tx)
        /\ applied[r][tx] \in {"committed_success", "committed_failure"} =>
            (WritesOn(tx, r) => versions[r][txTs[tx]] = WriteValue(SerialBranch(tx)))
    /\ \A r \in Ranges, t \in Timestamps :
        versions[r][t] # Nil =>
            \E tx \in CommittedTxns :
                /\ txTs[tx] = t
                /\ WritesOn(tx, r)
                /\ applied[r][tx] = SerialBranch(tx)

=============================================================================

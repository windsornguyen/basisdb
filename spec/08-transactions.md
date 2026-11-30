# Transaction Protocol

A transaction that BasisDB knows in full when it starts commits through
single-round timestamp commit, an atomic commit protocol. Each participant
range durably admits the transaction at a timestamp `t`, which is its vote,
or refuses it as late. The transaction commits exactly when every participant
admitted it before closing `t`, and each range applies it at `t` once `t` is
closed. An admitted transaction that is still pending makes later
transactions on the key spans it writes wait until its outcome is known.
Interactive transactions read at a snapshot and commit through the same path,
validated so that nothing they read changed. Intents are an opt-in mode for
later.

Status: single-range compare-and-branch transactions are implemented, decided
at apply time on one range with log indexes as versions. Cross-range calls are
refused with a typed error. Everything else here is a target.

## Guarantees

A committed transaction provides:

- atomicity across every participant range
- serializability, with timestamp order as the serial order
- one snapshot across every range and dialect it touches
- idempotent retry by transaction identity
- external consistency in bounded-time mode

Local mode provides serializability without bounded-time hardware. It does
not claim cross-machine external consistency.

## Invariants

1. **Closed promise.** A range never admits a transaction at or below its
   closed timestamp, and its closed timestamp never decreases across leaders.
2. **Durable answers.** A range reports an admission or a refusal only after
   the entry that decided it is applied from the committed log. An admission
   names the full participant set.
3. **Commit rule.** A transaction `T` at `t` commits if and only if, for
   every participant `p`, `p`'s committed log holds an admission of `T` at a
   position where `p`'s closed timestamp is below `t`. Once `p`'s closed
   timestamp reaches or passes `t` without such an admission, `p` can never
   admit `T`, so its refusal is implied and needs no record. The outcome is
   therefore a function of durable participant state alone.
4. **One branch.** Every participant applies the same branch, chosen by the
   conjunction of every participant's compares evaluated at `t`.
5. **Determinism.** Applying a transaction is a pure function of the range's
   state below `t`, the transaction, and the branch, on identical code.
6. **Timestamp order.** Each range's state equals applying its writes one at a
   time in timestamp order ([01-mvcc.md](01-mvcc.md#invariants)).
7. **Acknowledgment.** The coordinator acknowledges a commit only after every
   participant admitted it, the branch is known, and `now().earliest > t`.
8. **Waits point down.** An entry waits only for a transaction at a strictly
   lower timestamp, so waits never form a cycle.

## Transaction Shapes

A **compare-and-branch transaction** holds compares, a success branch and a
failure branch. If every compare holds, the success branch runs, otherwise the
failure branch. A compare tests every live key in a key range against a
target: a value, a create timestamp, a mod timestamp, a version count, or
"unchanged since `s`", which holds when no version of any key in the range has
a timestamp in `(s, t]`. Only this transaction can write at `t` in the range,
so the compare sees the writes of every other transaction. An operation is a put, a range delete, an atomic
mutation, or a range read that sees the branch's earlier operations. A branch
writes each key at most once.

Writes depend on reads only through compares, so a range needs one bit from
every other participant, never their values.

- A **one-shot** transaction arrives whole. It is single-range when every key
  it compares, reads or writes lies in one range, otherwise cross-range.
- An **interactive** transaction reads at a snapshot, then commits its
  buffered writes as one one-shot transaction
  ([Interactive Transactions](#interactive-transactions)).
- A **read-only** transaction reads every range at one snapshot and never
  commits anything ([01-mvcc.md](01-mvcc.md#reads)).

## Identity and Retries

Every attempt has a 128-bit transaction identity chosen by its coordinator.
Ranges record admissions and outcomes by identity, so a repeated `Admit` or
`Decide` returns the recorded answer and writes nothing twice.

A definite refusal ends an attempt. The retry is a new attempt with a new
identity and a new timestamp. A client session deduplicates retries of one
logical request across attempts.

A client that loses its connection after submitting gets an ambiguous result
carrying the attempt's identity. It resolves the identity through the status
query below. It never resubmits the same mutation under a new identity before
the old one is resolved.

## Single-Range Transactions

1. The client's request reaches the leader of the range.
2. The leader checks the limits in [14-storage.md](14-storage.md#limits) and
   refuses a request past them.
3. The leader assigns the entry timestamp `ts`
   ([02-timestamps.md](02-timestamps.md#assigning-timestamps-in-a-range)) and
   proposes the entry.
4. Each replica applies the committed entry in log order. If it overlaps a
   pending transaction at a lower timestamp, it waits
   ([Apply Order Inside a Range](#apply-order-inside-a-range)). It evaluates
   the compares against the state below `ts` and applies the chosen branch at
   `ts`.
5. The leader acknowledges after the entry applies and `now().earliest > ts`.

The entry carries every value needed to apply it, and applying it closes `ts`,
so a single-range transaction never waits for a closed timestamp.

## Cross-Range Transactions

### Range state

Each range's replicated state holds, beside its data:

```rust
struct TransactionState {
    /// Every write at or below it is in the committed log.
    closed: CommitTimestamp,
    /// Admitted transactions without an applied outcome, by timestamp.
    pending: BTreeMap<CommitTimestamp, Admitted>,
    /// Entries waiting for a pending transaction at a lower timestamp.
    deferred: BTreeMap<CommitTimestamp, Entry>,
    /// Outcomes kept until every participant has applied theirs.
    decided: BTreeMap<TransactionId, Outcome>,
}

struct Admitted {
    id: TransactionId,
    participants: Vec<(RangeId, Generation)>,
    /// The interactive snapshot, if any. It bounds garbage collection.
    snapshot: Option<CommitTimestamp>,
    compares: Vec<Compare>,
    success: Vec<Op>,
    failure: Vec<Op>,
}
```

This state lives in the log and in every manifest
([14-storage.md](14-storage.md#the-manifest)), so it survives restarts,
leader changes and snapshot installs.

### Protocol

1. **Plan.** The node that receives the request is its coordinator. It holds
   no durable state. It maps every key to a range through the range
   directory. Every range the transaction compares, reads or writes is a
   participant.
2. **Pick `t`.** It reads a valid interval and takes `t = now().latest +
   headroom` ([02-timestamps.md](02-timestamps.md#coordinator-timestamps)).
3. **Admit.** It sends `Admit { id, t, participants, part }` to every
   participant leader in parallel. `part` holds the compares and both
   branches' operations for that range.
4. **Decide admission.** Each leader proposes an admission entry, and every
   replica decides it at apply ([Admission](#admission)). The leader replies
   `Admitted`, `Late { closed }`, `Duplicate` or `Future`.
5. **Abort on a refusal.** If any participant refused, the attempt aborted.
   The coordinator sends `Decide { id, aborted }` to the participants that
   admitted it and retries as a new attempt above every reported `closed`.
6. **Evaluate at `t`.** Each participant, once it has closed `t` and no other
   pending transaction below `t` writes the keys its compares and reads
   cover, evaluates its compares against the state below `t`. It replies
   with its bit, and with the responses of its range reads under each
   branch.
7. **Choose the branch.** The coordinator ANDs the bits. It sends `Decide {
   id, committed, branch }` to every participant.
8. **Apply.** Each participant proposes a decide entry. Applying it writes the
   chosen branch at `t`, computing atomic mutations and record metadata from
   the state below `t`, then removes the transaction from `pending` and
   releases the entries deferred behind it.
9. **Acknowledge.** The coordinator acknowledges once every participant
   admitted the transaction, it knows the branch, and `now().earliest > t`. It
   does not wait for step 8.
10. **Forget.** Once every participant has applied its decide entry, each one
    drops the transaction from `decided`.

A transaction without compares skips step 6, and its branch is known when the
last admission arrives.

**Cost.** The critical path holds one consensus round on every participant,
run in parallel, plus waiting for every participant to close `t`, which takes
about the headroom. A transaction with compares adds one message exchange for
the bits. Commit-wait overlaps all of these. While the transaction is
pending, later entries on the key spans it writes wait for its outcome
([Apply Order Inside a Range](#apply-order-inside-a-range)), so a slow or
unavailable participant delays writers and readers of those spans on every
other participant.

### Admission

A replica applying the admission entry of `id` at `t` records exactly one
answer:

| Condition, in order | Answer |
|---|---|
| `id` already has an answer | The recorded answer, unchanged |
| `t <= closed` before this entry | `Late { closed }` |
| `t` names an admitted transaction | `Duplicate` |
| `t` exceeds the entry's timestamp plus the maximum headroom | `Future` |
| otherwise | `Admitted`, and the transaction joins `pending` |

The entry then closes its own timestamp as every entry does. The answer
depends only on the log prefix, so every replica records the same one.

A leader whose committed closed timestamp is already at or above `t` may reply
`Late` without proposing, since that refusal is already durable. It never
replies `Late` from a closed timestamp that is proposed but not committed.

`Future` keeps a coordinator with a bad clock from pinning a range far ahead.

`Duplicate` and `Future` are recorded by identity, so the range never admits
that attempt, and by the commit rule the attempt aborts. `Late` needs no
record, since `closed` already implies it.

### Outcome

The outcome is a function of durable facts:

- committed if every participant admitted the transaction before closing
  `t`, aborted once any participant has closed `t` without admitting it or
  has recorded a refusal for its identity
- the branch is the AND of every participant's bit, and each bit is a read at
  `t` that is final once the participant resolved `t`

The coordinator only relays these facts. It can crash at any step, and any
participant can recompute the same outcome.

A participant holding a pending transaction keeps its garbage-collection
watermark below the transaction's snapshot, or `t` without one
([01-mvcc.md](01-mvcc.md#garbage-collection)), so every bit stays
recomputable until the outcome is applied.

## Apply Order Inside a Range

Replicas apply entries in log order, but a range's state must equal applying
its writes in timestamp order. One rule connects the two.

**Deferral.** An entry `e` at timestamp `ts` waits behind a pending
transaction `T` at `t` when `t < ts` and `T` writes a key that `e` compares,
reads or writes. Writes count because a put reads the previous record for its
metadata. `e` may be a local transaction or the decide entry of another
cross-range transaction. Admission and empty entries never wait.

**Release.** When `T`'s outcome applies, the entries deferred behind it apply
in timestamp order, each once nothing else blocks it.

**Evaluation.** A participant evaluates `T`'s compares only once no other
pending transaction below `t` writes the keys those compares read.

Every wait points to a strictly lower timestamp, and timestamps within a range
are unique, so no cycle forms and no deadlock is possible. A pending
transaction delays only entries that overlap its writes. The rest of the
range proceeds.

**Parallel apply.** A replica may execute the entries of one committed batch
speculatively in parallel and retire them in order, provided the result
equals serial application under the rules above. One worker is the reference
implementation. Speculation changes no answer, so replicas that differ in
worker count still agree. Code that changes how an entry applies is gated on a
version recorded in the log, so every replica switches at the same entry.

## Failure Cases

**Late arrival.** A participant closed `t` before the admission arrived. The
attempt aborts and the coordinator retries above the reported `closed`. This
is the common abort the protocol itself causes. The headroom sets its rate.

**Duplicate timestamp.** Another coordinator took `t` on a shared range. The
attempt aborts and retries at a new timestamp.

**Participant down.** A participant whose Raft group lost its quorum cannot
answer. The transaction stays pending at the others, and only entries
overlapping its writes wait. No participant may abort it alone, because the
unreachable range may have admitted it. Requests that wait past their
deadline fail with a typed error naming the transaction and the unavailable
range. This is the blocking any atomic commit across a partition has, narrowed
to the keys the transaction writes.

**Coordinator crash.** There is no coordinator decision record, so nothing
waits for a coordinator to recover. A participant holding `T` pending, or a
recovery task, resolves `T` once the participant has closed `t` and holds no
outcome after a configured recovery delay:

1. It sends `Status { id, t }` to every participant in the admission's set.
2. Each participant answers from its committed log: `Admitted`, with its bit
   once it can evaluate at `t`, or `NotAdmitted { closed }`.
3. `NotAdmitted` with `closed >= t` is a final refusal, by the commit rule.
   `NotAdmitted` with `closed < t` is not yet an answer. That participant
   closes `t`, appending an empty entry when its clock has passed `t`, and
   answers again. If the admission reaches its log first, it answers
   `Admitted` instead.
4. With every answer final, the resolver computes the outcome and sends
   `Decide` to every participant.

Two resolvers compute the same outcome, because each answer is final once
given, and decide entries are idempotent by identity. A resolver waits only
for each participant to close `t`.

Edge cases:

- **A participant that never received `Admit`.** It answers `NotAdmitted`,
  closes `t`, and so refuses. A late `Admit` then finds `t <= closed`.
- **A participant that is down.** Its closed timestamp cannot move without
  its log, so its refusal is never implied. Everyone waits for it, and nobody
  treats its silence as a refusal.
- **Duplicate admissions on retry.** A repeated `Admit` with the same identity
  returns the recorded answer and writes nothing. A new attempt has a new
  identity and a new timestamp.

**Participant leader change.** `closed`, `pending`, `deferred` and `decided`
are in the log, so the new leader resumes them. An admission the old leader
proposed and never committed is lost. The coordinator resends `Admit` with
the same identity and accepts whatever the new leader records. A missing
reply is never a refusal.

**Clock uncertainty.** Atomicity and serializability use no clock. `t` is only
a number, and admission, deferral and the commit rule are pure functions of
the logs. The uncertainty bound sets the headroom and the commit-wait, and
real-time containment is what external consistency needs. When the provider is
unhealthy, coordinators cannot pick `t`, leaders cannot assign timestamps or
close, and both fail with the typed time-source error
([02-timestamps.md](02-timestamps.md#failure-rules)).

**Splits.** A split is an entry. Each child inherits `closed`, the watermark,
and the pending, deferred and decided records whose keys it owns. A
transaction pending across the split key is pending in both children with
the same answer. A message addressed to the parent returns the children's
descriptors, and the sender re-sends to each child that holds the transaction.
A status query counts the children's common answer as the parent's.

**Merges.** The merged range takes the greater closed timestamp, the greater
watermark, and the union of both ranges' records.

**Client disconnect.** The client receives an ambiguous result with the
identity and resolves it through `Status` at any participant.

## Interactive Transactions

1. **Begin.** The coordinator takes a snapshot `s`, by default a current read
   timestamp ([01-mvcc.md](01-mvcc.md#reads)).
2. **Read.** Every read runs at `s`, overlaid with the transaction's own
   buffered writes. The coordinator records each key read and each key range
   scanned, including the ranges an index lookup covers.
3. **Write.** Writes stay buffered at the coordinator. Nothing reaches a range
   before commit.
4. **Commit.** The coordinator builds one one-shot transaction. Its compares
   are "unchanged since `s`" over every key and range it read. Its success
   branch holds the buffered writes, and its failure branch is empty. It
   commits through the single-range or the cross-range path, and the compares
   are evaluated at the commit timestamp.
5. **Conflict.** If the failure branch ran, the commit reports a typed
   conflict, and the client retries from a new snapshot.

A write by another transaction in `(s, t]` to a key or range this one read
fails its compare, so the committed transaction read exactly what it would
have read at `t`. Range compares include inserted keys, so phantoms fail
validation too. The transaction serializes at `t`, and commit-wait on `t` makes
it externally consistent whatever `s` was.

A transaction whose snapshot falls below a participant's watermark before
commit fails with `Compacted`. A transaction expected to outlive the retention
registers a protected timestamp ([01-mvcc.md](01-mvcc.md#garbage-collection)).

## Intents

Validation at commit retries a long transaction that keeps losing to short
writers of the same keys. The opt-in intent mode will let such a transaction
write intents, provisional versions naming it, before it commits.

Status: target, specified in a later revision. Its requirements are fixed
now:

- An intent never reads as a committed value
  ([01-mvcc.md](01-mvcc.md#invariants)).
- A reader at or above an intent's timestamp waits for its outcome or pushes
  it by one deterministic priority rule that cannot deadlock.
- A durable transaction record decides the outcome, and a committed record
  never becomes aborted.
- An unresolved intent holds the watermark below its timestamp.
- Transactions without intents keep the protocol above unchanged.

## Cross-Dialect Transactions

Source dialects lower into one Transaction IR. A transaction may span dialects
only when every lowering supports the requested atomicity and consistency.

Object bytes, columnar projections and metadata may use different physical
engines of one range. They materialize the same log entry, so one admission
and one timestamp cover them all. A projection that materializes
asynchronously declares its freshness and never becomes authoritative by
accident.

## Why It Is Safe

**Atomicity.** The commit rule depends only on admissions, which are durable
and final. Every participant applies the outcome those admissions imply, and
an aborted transaction writes nothing.

**Serializability.** Every participant writes the transaction at `t`. Each
range's state equals applying its writes in timestamp order (invariant 6), so
every compare and read of a transaction at `t` sees exactly the writes below
`t`. Within a range timestamps are unique, and two transactions at one
timestamp share no range and commute. The history therefore equals a serial
execution in timestamp order.

**External consistency.** Every acknowledgment waits until `now().earliest >
t`, and every later transaction takes a timestamp at or above a later
`now().latest` ([02-timestamps.md](02-timestamps.md#commit-wait)).

**Progress.** Waits point to lower timestamps only. A transaction blocks
indefinitely only while one of its participants has no quorum, and then only
the keys it writes.

## Rationale and Rejected Alternatives

**Prepare, then a separate decision.** The classic atomic commit protocol
logs a prepare at every participant, then logs a decision and sends it out,
which is two serial consensus rounds, with conflicting keys held across both.
Single-round timestamp commit is the same kind of protocol: admission is the
vote, and a pending transaction still blocks the key spans it writes. It
removes the second round because the vote fixes the timestamp and the closed
timestamp turns a missing vote into a durable refusal, so the votes alone
determine the outcome.

**A coordinator transaction record.** A durable record at the coordinator
makes recovery read one place, at the cost of a third consensus write on the
critical path. Under the commit rule the participants' admissions already
determine the outcome, so the record adds nothing to safety.

**A global watermark across coordinators.** Each coordinator could append
transactions to its own replicated log and publish the lowest timestamp it
has not yet delivered, and ranges could apply everything below the minimum.
That is correct and cheap in messages, but every range then advances at the
speed of the slowest coordinator, and one stalled coordinator stalls the
cluster. Per-range admission gets completeness locally.

**Global sequencing in epochs.** A sequencer layer that batches all
transactions into numbered epochs makes every execution deterministic. Every
transaction then waits for an epoch boundary, and every range waits for every
sequencer's batch, even ranges the batch never touches.

**Ordering by dependency graphs.** Recording each transaction's conflicting
predecessors lets disjoint transactions skip waiting for one another. It needs
key sets before ordering and a graph exchange per transaction. Timestamp
order gives the same independence through deferral by key, with one number.

**Intents by default.** Intents make every interactive write a consensus round
before commit and make every reader resolve them. Most transactions are short,
so validation at commit is cheaper. Intents stay available for the
transactions that need them.

**Read values forwarded between participants.** Forwarding values would let
writes depend on reads from other ranges, which needs a second round and
large messages. Compares choose a branch with one bit per participant.

## Tests

| Invariant | Model test | Fault injection | History check |
|---|---|---|---|
| Closed promise | Random admissions against a model of `closed` across leader changes. A mutant that checks `t > closed` at proposal instead of apply must admit below `closed`. | Partition and replace leaders during admission. `always("admitted t > closed")` and `sometimes("late refusal")`. | Elle list-append across ranges finds no G2 cycle. |
| Durable answers | A mutant that replies `Late` from a proposed but uncommitted close must produce a transaction that both aborts and commits. | Kill the leader after it replies. `always("a reported answer survives leader change")`. | None. |
| Commit rule | A model checks, for random interleavings of `Admit`, `Status`, empty closing entries and crashes, that every applied outcome equals "every participant admitted before closing `t`". Mutants that treat an unreachable participant as a refusal, or answer `NotAdmitted` as final while `closed < t`, must apply `T` on one range and abort it on another. | Crash the coordinator at every step and drop `Admit` to one participant. `always("applied anywhere implies admitted everywhere")`, `always("no participant is counted as refusing before it closes t")` and `sometimes("a resolver closed t to refuse")`. | Elle finds no G1a aborted read. |
| One branch | Cross-range compares on random keys. Every participant applies the branch a serial reference picks. | Drop and delay bit messages. `always("participants agree on the branch")`. | Elle finds no G1b intermediate read. |
| Determinism | Random batches at 1, 2 and 8 workers give identical digests that match a serial reference. | `always("digests match at equal applied index")` and `sometimes("an entry re-executed")`. | None. |
| Timestamp order | Admissions arrive out of order, with local writes above them on overlapping and disjoint keys. Deferred entries apply in timestamp order. A mutant that skips deferral must fail. | Pause one participant while others take writes on the same keys. `sometimes("an entry waited for a pending transaction")`. | Elle finds no G-single anomaly. |
| Acknowledgment | Boundary tests on `earliest == t`. A mutant that acknowledges on admission alone must fail the history check. | Clock skew within the uncertainty bound. `always("ack only after earliest > t")`. | Elle with real-time edges finds no strict-serializability anomaly. |
| Waits point down | Random workloads under a model that records every wait edge. The wait graph stays acyclic. | Contend on one key from many ranges. `always("no wait points up")`. | None. |
| Interactive validation | Writes into read keys and read ranges in `(s, t]`, including inserts, fail the commit. A mutant that validates keys but not ranges must admit a phantom. | Delay commits past the retention. `sometimes("Compacted at commit")`. | Elle list-append with interactive transactions finds no G2 cycle. |
| Splits | A split while transactions are pending across the split key keeps every outcome. | Split and merge under load. `always("a split keeps every pending transaction")`. | Elle across splits finds no anomaly. |

## References

- J. C. Corbett et al., "Spanner: Google's Globally-Distributed Database",
  OSDI 2012.
- J. Cowling and B. Liskov, "Granola: Low-Overhead Distributed Transaction
  Coordination", USENIX ATC 2012.
- A. Thomson et al., "Calvin: Fast Distributed Transactions for Partitioned
  Database Systems", SIGMOD 2012.
- H. Fan and W. Golab, "Ocean Vista: Gossip-Based Visibility Control for
  Speedy Geo-Distributed Transactions", PVLDB 12(11), 2019.
- Y. Lu, X. Yu, L. Cao and S. Madden, "Aria: A Fast and Practical
  Deterministic OLTP Database", PVLDB 13(11), 2020.
- R. Gelashvili et al., "Block-STM: Scaling Blockchain Execution by Turning
  Ordering Curse to a Performance Blessing", PPoPP 2023.
- H. T. Kung and J. T. Robinson, "On Optimistic Methods for Concurrency
  Control", ACM TODS 6(2), 1981.
- J. Gray and L. Lamport, "Consensus on Transaction Commit", ACM TODS 31(1),
  2006.

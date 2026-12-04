# Transaction Protocol

A transaction that BasisDB knows in full when it starts commits through
single-round timestamp commit, an atomic commit protocol. Each participant
range durably admits the transaction at a timestamp `t`, which is its vote,
or refuses it as late. The transaction commits exactly when every participant
admitted it before closing `t`, and each range applies it at `t` once `t` is
closed. An admitted transaction that is still pending makes later
transactions on the key spans it writes wait until its outcome is known.
Interactive transactions read at a snapshot and commit through the same path,
validated so that nothing they read changed. Intents are an opt-in mode.

## Guarantees

A committed transaction provides:

- atomicity across every participant range
- serializability, with timestamp order as the serial order
- one snapshot across every range and dialect it touches
- idempotent retry by transaction identity
- external consistency under interval time

Local mode provides serializability without bounded-time hardware. It does
not claim cross-machine external consistency.

Serializable is the only isolation level. An application written for a weaker
level, such as Postgres's default read committed, sees more serialization
failures under contention and must retry them. A weaker level is added only
when such applications need it.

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
   conjunction of every participant's compares evaluated at `t`. A compare
   that refuses makes the outcome a refusal, and no participant writes
   anything.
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
failure branch. A point compare tests one key against a target: a value, a
create timestamp, a mod timestamp or a version count. An absent key has
create and mod timestamp 0 and version count 0, and fails every value
compare. A range compare tests every live key in a range against a target and
holds when the range has none. The compare "unchanged since `s`" covers every
version in a range instead, deletes and range deletes included, refuses with
`Compacted` when `s` lies below the range's watermark, and otherwise holds
when none has a timestamp in `(s, t]`. A delete of a key that had no live
version is not a change. Only this transaction can write at `t` in the range,
so the compare sees the writes of every other transaction. An operation is a put, a range delete, an atomic
mutation, or a range read that sees the branch's earlier operations. A branch
writes each key at most once.

Writes depend on reads only through compares, so a range needs one answer
from every other participant, never their values. An answer is a bit, or a
typed refusal when a compare cannot be evaluated
([07-sql-kv-unification.md](07-sql-kv-unification.md#compare-semantics)). Any
such refusal makes the outcome a refusal: no participant writes anything, and
the client receives it.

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

The node that receives a request owns its retries, until the request's
deadline, so a client never sees them. After a leader moves, or after a
retryable refusal from a fenced or draining range, it resends the same attempt,
which the identity deduplicates, or resolves a cross-range attempt through the
status query once the fence or drain ends. After a generation mismatch on a
write or an admission, or a durable admission refusal other than `Compacted`,
which returns to the caller at once, it resolves the attempt through the status
query when the refusal is not already durable. If `Status` reports a committed
outcome, it waits until `now().earliest` passes the commit timestamp and
returns the outcome. If `Status` answers `Compacted`, it returns an ambiguous
result without retrying. Only once the old attempt has a final refusal does it
start a new attempt, with a new identity and timestamp, so a request never
applies twice. A client session deduplicates retries of one logical request
across attempts. A failed compare is an answer, never a retry: it chooses the
failure branch. Each dialect decides what reaches its client, as SQL does in
[16-sql.md](16-sql.md#transactions).

A client that loses its connection after submitting gets an ambiguous result
carrying the attempt's identity. It resolves the identity through the status
query below. It never resubmits the same mutation under a new identity before
the old one is resolved.

## Single-Range Transactions

1. The receiving node records `now().earliest`, to bound the attempt's
   timestamp if a later generation mismatch requires a status query, and sends
   the request to the leader of the range.
2. The leader checks the limits in [14-storage.md](14-storage.md#limits) and
   refuses a request past them.
3. The leader assigns the entry timestamp `ts`
   ([02-timestamps.md](02-timestamps.md#assigning-timestamps-in-a-range)) and
   proposes the entry.
4. Each replica applies the committed entry in log order. If the range is
   fenced for a merge, or the request's span or generation mismatches, the
   entry is a no-op that refuses with a retryable error. If `decided` already
   holds the identity, it returns the recorded outcome without writing again.
   If the entry overlaps a pending transaction at a lower timestamp, it waits
   ([Apply Order Inside a Range](#apply-order-inside-a-range)). It evaluates
   the compares against the state below `ts` and applies the chosen branch at
   `ts`, or nothing when a compare refuses. It records the outcome by
   identity.
5. The leader acknowledges after the entry applies and `now().earliest > ts`.

The entry carries every value needed to apply it, and applying it closes `ts`,
so a single-range transaction never waits for a closed timestamp.

## Cross-Range Transactions

### Range state

Each range's replicated state holds, beside its data:

```rust
struct TransactionState {
    /// Every write at or below it is in the committed log.
    closed: Revision,
    /// Admitted transactions without an applied outcome, by timestamp.
    pending: BTreeMap<Revision, Admitted>,
    /// Entries waiting for a pending transaction at a lower timestamp.
    deferred: BTreeMap<Revision, Entry>,
    /// Outcomes kept until every participant has applied theirs.
    decided: BTreeMap<TransactionId, Outcome>,
}

struct Admitted {
    id: TransactionId,
    participants: Vec<(RangeId, Generation)>,
    /// The interactive snapshot, if any. It bounds garbage collection.
    snapshot: Option<Revision>,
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
   lead`, where `lead` is the [admission lead](#admission-lead).
3. **Admit.** It sends `Admit { id, t, participants, part }` to every
   participant leader in parallel. `part` holds the compares and both
   branches' operations for that range.
4. **Decide admission.** Each leader proposes an admission entry, and every
   replica decides it at apply ([Admission](#admission)), or refuses with a
   retryable refusal when draining, fenced or mismatched in span or generation.
   A decided admission replies `Admitted`, or a durable refusal:
   `Late { closed }`, `Duplicate`, `Future` or `Compacted`.
5. **Abort on a durable refusal.** If any participant returned a durable
   refusal, the attempt aborted. The coordinator sends `Decide { id, aborted }`
   to the participants that admitted it and, unless a participant answered
   `Compacted`, retries as a new attempt ([Admission Lead](#admission-lead)). A
   retryable refusal records nothing and does not abort the attempt, so the
   coordinator never sends `Decide { id, aborted }` or starts a new attempt on
   one alone. After a retryable refusal from a fenced or draining range, it
   either resends the same `Admit` once the fence or drain clears or resolves
   the attempt through `Status` ([Coordinator crash](#failure-cases)). After a
   span or generation mismatch, it resolves the attempt through `Status` at the
   participant's current range, split child or merged successor. If `Status`
   establishes that the attempt committed or that every participant admitted
   it, the coordinator finishes from step 6 or step 9. If `Status` answers `Compacted`, it returns
   an ambiguous result without retrying. Only once `Status` establishes a final
   refusal does it send `Decide { id, aborted }` to the admitting participants
   and retry as a new attempt.
6. **Evaluate at `t`.** Each participant, once it has closed `t` and no other
   pending transaction or deferred entry below `t` writes the keys its
   compares and reads cover, evaluates its compares against the state below
   `t`. It replies
   with its bit or its refusal, and with the responses of its range reads
   under each branch.
7. **Choose the branch.** The coordinator ANDs the bits, or chooses the
   refusal if any participant refused. It sends `Decide {
   id, committed, branch }` to every participant.
8. **Apply.** Each participant proposes a decide entry. Applying it writes the
   chosen branch at `t`, computing atomic mutations and record metadata from
   the state below `t`, then removes the transaction from `pending` and
   releases the entries deferred behind it.
9. **Acknowledge.** The coordinator acknowledges once every participant
   admitted the transaction, it knows the branch, and `now().earliest > t`. It
   does not wait for step 8.
10. **Forget.** Once every participant has applied its decide entry and `t`
    lies below the range's watermark, each one drops the transaction from
    `decided`, as a single-range transaction does once `ts` lies below it.
    Until then the status query answers from `decided`.

A transaction without compares skips step 6, and its branch is known when the
last admission arrives.

**Cost.** The critical path holds one consensus round on every participant,
run in parallel, plus waiting for every participant to close `t`, which takes
about the admission lead. A transaction with compares adds one message exchange for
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
| the range is fenced for a merge, or the request's span or generation mismatches | Retryable refusal, with no answer recorded and `pending` unchanged |
| `id` already has an answer | The recorded answer, unchanged |
| `t <= closed` before this entry | `Late { closed }` |
| `t` names an admitted transaction | `Duplicate { closed }` |
| `t` exceeds the entry's timestamp plus the maximum admission lead | `Future { closed }` |
| `snapshot` lies below `watermark` | `Compacted { closed }` |
| otherwise | `Admitted`, and the transaction joins `pending` |

The entry then closes its own timestamp as every entry does, except when the
range is fenced for a merge
([02-timestamps.md](02-timestamps.md#closed-timestamps)). The answer depends
only on the log prefix, so every replica records the same one.

A leader whose committed closed timestamp is already at or above `t` may reply
`Late` without proposing, since that refusal is already durable. It never
replies `Late` from a closed timestamp that is proposed but not committed.

`Future` keeps a coordinator with a bad clock from pinning a range far ahead.

`Duplicate`, `Future` and `Compacted` are recorded by identity, so the range
never admits that attempt, and by the commit rule the attempt aborts. `Late`
needs no record, since `closed` already implies it. Every durable refusal
carries the range's closed timestamp. A retryable refusal records nothing and
does not abort the attempt.

### Admission Lead

The coordinator picks `t = now().latest + lead`. The admission lead `lead`
separates safety from liveness.

**Safety never depends on the lead.** A participant refuses every `t` at or
below its closed timestamp, by one deterministic comparison against durable
state at apply time, and external consistency comes from commit-wait,
`now().earliest > t` before acknowledgment. No argument in
[Why It Is Safe](#why-it-is-safe) mentions `lead`, so any lead, zero
included, is safe.

**Liveness depends only on the lead.** A participant `p` admits `T` when `t`
exceeds its closed timestamp at the admission entry. Let the coordinator read
its interval at real time `r`. Then:

- `t >= r + lead`, because `latest >= r`.
- The admission reaches `p`'s leader by `r + d_p`, where `d_p` is the one-way
  delay to `p`.
- It is proposed by `r + d_p + c_p`, where `c_p` is the longest an admission
  waits for `p`'s next proposal, its close interval.
- `p`'s closed timestamp there is at most `p`'s `latest` at that moment,
  which is at most real time plus `w_p`, the width of `p`'s interval. A range
  that closes ahead of its clock for readers adds its maximum skew to `w_p`.

So `p` admits whenever `r + lead > r + d_p + c_p + w_p`, and every
participant admits when:

```text
lead > max over participants p of (d_p + c_p + w_p)
```

That is the one-way delay to the farthest participant plus its close
interval, with the interval width as margin.

**Too small** costs a refusal: the attempt aborts and retries, one more
admission round. **Too large** costs latency: participants wait for their
clocks to reach `t` before applying, commit-wait holds the acknowledgment
until `now().earliest > t`, and writers of the transaction's spans wait as
long behind it.

**Retry.** Every durable refusal and `NotAdmitted` answer carries the
participant's closed timestamp `c`. The retry is a new attempt at:

```text
t' = max(c over every refusal, now().latest) + lead
```

`t'` exceeds every reported closed timestamp, so a participant that refused
refuses the retry only if it closed further meanwhile, which the bound above
limits.

### Outcome

The outcome is a function of durable facts:

- committed if every participant admitted the transaction before closing
  `t`, aborted once any participant has closed `t` without admitting it or
  has recorded a refusal for its identity
- the branch is the AND of every participant's bit, or a refusal when any
  participant's compares refused, and each answer is a read at `t` that is
  final once the participant resolved `t`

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
transaction or deferred entry `T` at `t` when `t < ts` and `T` writes a key
that `e` compares, reads or writes. Writes count because a put reads the previous record for its
metadata. `e` may be a local transaction or the decide entry of another
cross-range transaction. Admission and empty entries never wait.

**Release.** When `T`'s outcome applies, the entries deferred behind it apply
in timestamp order, each once nothing else blocks it.

**Evaluation.** A participant evaluates `T`'s compares and reads only once no
other pending transaction or deferred entry below `t` writes the keys they
cover.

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
is the common abort the protocol itself causes. The admission lead sets its
rate ([Admission Lead](#admission-lead)).

**Duplicate timestamp.** Another coordinator took `t` on a shared range. The
attempt aborts and retries at a new timestamp.

**Participant down.** A participant without quorum cannot answer, and its
closed timestamp cannot move, so its refusal is never implied and nobody may
abort the transaction alone. It stays pending elsewhere, entries overlapping
its writes wait, and requests past their deadline fail with a typed error
naming the transaction and the unavailable range.

**Coordinator crash.** There is no coordinator decision record, so nothing
waits for a coordinator to recover. A participant holding `T` pending, or a
recovery task, resolves `T` once the participant has closed `t` and holds no
outcome after a configured recovery delay:

1. It sends `Status { id, t }` to every participant in the admission's set.
2. Each participant answers from its committed state: the outcome in
   `decided`, `Admitted` with its bit or its refusal from `pending` once it
   can evaluate at `t`, `Compacted` when `t` lies below its watermark, or
   `NotAdmitted { closed }`.
3. `NotAdmitted` with `closed >= t` is a final refusal, by the commit rule.
   `Compacted` is also a final refusal to a resolver that still holds `T` in
   `pending`, since no participant can have forgotten `T` yet, and remains
   ambiguous to a coordinator or client.
   `NotAdmitted` with `closed < t` is not yet an answer. An unfenced
   participant closes `t`, appending an empty entry when its clock has passed
   `t`, and answers again. If the admission reaches its log first, it answers
   `Admitted` instead. A participant fenced for a merge refuses with a
   retryable error until its fence ends, when either its merged successor
   answers for its retired generation or the released range closes `t`.
4. With every answer final, the resolver computes the outcome and sends
   `Decide` to every participant.

Two resolvers compute the same outcome, because each answer is final once
given, and decide entries are idempotent by identity. A resolver waits only
for each participant to close `t`.

Edge cases:

- **A participant that never received `Admit`.** It answers `NotAdmitted`,
  closes `t`, and so refuses. A late `Admit` then finds `t <= closed`.
- **A participant that is down.** Everyone waits for it, as above. Its
  silence is never a refusal.
- **Duplicate admissions on retry.** A repeated `Admit` with the same identity
  returns the recorded answer and writes nothing. A new attempt has a new
  identity and a new timestamp.

**Participant leader change.** `closed`, `pending`, `deferred` and `decided`
are in the log, so the new leader resumes them. An admission the old leader
proposed and never committed is lost. The coordinator resends `Admit` with
the same identity and accepts whatever the new leader records. A missing
reply is never a refusal.

**Clock uncertainty.** Atomicity and serializability use no clock, since
admission, deferral and the commit rule are pure functions of the logs. The
uncertainty enters only the admission lead and commit-wait. An unhealthy
provider makes coordinators and leaders fail with the typed time-source
error ([02-timestamps.md](02-timestamps.md#failure-rules)).

**Splits.** A split applies only when the range holds no pending transaction
and no deferred entry ([06-sharding-partitioning.md](06-sharding-partitioning.md#splits)).
Each child inherits `closed`, the watermark, protected timestamps, sessions
and decided outcomes. A split drains first, so no transaction is pending across
it. A message addressed to the parent's old generation is refused with both
children's descriptors. A single-range write or `Admit` refused on a generation
mismatch resolves its attempt through `Status` at either child before a new
attempt ([Identity and Retries](#identity-and-retries)). For any attempt
targeting an older generation of the range, a pre-split generation of its
parent, or any generation of a retired range it succeeded, a range, split child
or merged successor answers from `decided`, `Compacted` when the attempt's `t`
(or the coordinator's pre-send `now().earliest` for a single-range attempt)
lies below `watermark`, or a final `NotAdmitted`, since that generation drained
and no later entry for it can apply.

**Merges.** A merge applies only when both ranges hold no pending transaction
or deferred entry and share one watermark
([06-sharding-partitioning.md](06-sharding-partitioning.md#merges)). The
merged range advances `closed` to the merge entry's timestamp, above the
right range's closed timestamp at its fence, takes the union of both ranges'
protected timestamps and decided outcomes, and for each session keeps the
higher sequence and its reply. A range owning any part of the retired right
range's span answers `Status` for any of its generations by the same rule as a
split child.

**Client disconnect.** The client receives an ambiguous result with the
identity and resolves it through `Status` at any participant.

## Interactive Transactions

1. **Begin.** The coordinator takes a snapshot `s`, by default a current read
   timestamp ([01-mvcc.md](01-mvcc.md#reads)).
2. **Read and write.** Reads run at `s`, overlaid with the transaction's
   buffered writes, and the coordinator records every key and key range read,
   index lookups included. Writes stay at the coordinator until commit.
3. **Commit.** The coordinator builds one one-shot transaction. Its compares
   are "unchanged since `s`" over every key and range it read. Its success
   branch holds the buffered writes, and its failure branch is empty. It
   commits through the single-range or the cross-range path, and the compares
   are evaluated at the commit timestamp.
4. **Conflict.** If the failure branch ran, the commit reports a typed
   conflict, and the client retries from a new snapshot.

Another transaction's write in `(s, t]` to a key or range this one read,
inserts included, fails a compare, so a committed transaction read exactly
what it would have read at `t`. It serializes at `t`, and commit-wait makes it
externally consistent whatever `s` was.

A transaction whose snapshot falls below a participant's watermark before
commit fails with `Compacted`. A transaction expected to outlive the retention
registers a protected timestamp ([01-mvcc.md](01-mvcc.md#garbage-collection)).

## Intents

In the opt-in intent mode, a long transaction that keeps losing validation to
short writers writes intents, provisional versions naming it, before it
commits. The mode meets these requirements:

- An intent never reads as a committed value
  ([01-mvcc.md](01-mvcc.md#invariants)).
- A reader at or above an intent's timestamp waits for its outcome or pushes
  it by one deterministic priority rule that cannot deadlock.
- A durable transaction record decides the outcome, and a committed record
  never becomes aborted.
- An unresolved intent holds the watermark below its timestamp.
- Transactions without intents use the protocol above.

## Cross-Dialect Transactions

Source dialects lower into one Transaction IR, and a transaction may span
dialects only when every lowering supports its atomicity and consistency. The
physical engines of a range materialize the same log entry, so one admission
and one timestamp cover them all. An asynchronous projection declares its
freshness and never becomes authoritative by accident.

## Why It Is Safe

**Atomicity.** The commit rule depends only on durable, final admissions,
and every participant applies the outcome they imply.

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
takes two serial consensus rounds, with conflicting keys held across both.
Single-round timestamp commit is the same kind of protocol, since admission
is the vote and a pending transaction still blocks its spans. The vote fixes
the timestamp, and closing turns a missing vote into a durable refusal, so
the votes alone decide and the second round goes.

**A coordinator transaction record.** One place for recovery to read, at the
cost of a third consensus write. The admissions already decide the outcome.

**A global watermark across coordinators.** Coordinators log transactions and
publish their lowest undelivered timestamp, and ranges apply below the
minimum. Correct and cheap in messages, but the cluster then runs at the
speed of its slowest coordinator.

**Global sequencing in epochs.** Deterministic, but every transaction waits
for an epoch boundary, and every range waits for every sequencer's batch.

**Ordering by dependency graphs.** Needs key sets first and a graph exchange
per transaction. Deferral by key gives the same independence with one number.

**Intents by default.** Every interactive write becomes a consensus round
before commit, and every reader must resolve intents. Validation at commit is
cheaper for short transactions.

**Read values forwarded between participants.** Writes could then depend on
remote reads, which needs a second round and large messages. One bit per
participant chooses the branch.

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
| Splits | Splits and merges apply only on drained ranges and keep every decided outcome. | Split and merge under load. `always("no split or merge applies while a transaction is pending")`. | Elle across splits and merges finds no anomaly. |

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

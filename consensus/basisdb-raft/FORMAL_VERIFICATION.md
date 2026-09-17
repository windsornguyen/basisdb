# Raft Formal Correspondence

This document maps the standalone Raft core to Diego Ongaro's basic TLA+
specification before any correctness proof is attempted. BasisDB database code
is outside this boundary.

## Sources

- TLA+: [`ongardie/raft.tla@6ecbdbcf`](https://github.com/ongardie/raft.tla/blob/6ecbdbcf1bcde2910367cdfd67f31b0bae447ddd/raft.tla)
- Dissertation TeX: [`ongardie/dissertation@0c10ea1`](https://github.com/ongardie/dissertation/tree/0c10ea1b53d73bf6d163bdde8e4141a1cbd8f36a)
- Rust: `consensus/basisdb-raft`
- Aeneas: [`AeneasVerif/aeneas@8f5c80b9`](https://github.com/AeneasVerif/aeneas/tree/8f5c80b9152b1cc5bf4242408ebc59255f7f9ec1)
- Charon: [`AeneasVerif/charon@89ac1181`](https://github.com/AeneasVerif/charon/tree/89ac118194b978d8cf753222c19f313521377aa0)

The TLA+ repository is slightly newer than the dissertation's rendered
`proof/rafttla.tex`. The standalone `.tla` file is authoritative for formal
matching; the dissertation remains authoritative for prose requirements.

## State

| TLA+ | Rust | Match |
| --- | --- | --- |
| `messages` | `Effects.messages` plus the caller's network queue | Environment-owned |
| `elections` | none | Proof-only ghost state |
| `allLogs` | none | Proof-only ghost state |
| `currentTerm[i]` | `Core.persistent.term` | Exact after term-offset mapping |
| `state[i]` | `RoleState` | Exact for follower, candidate, and leader |
| `votedFor[i]` | `Core.persistent.voted_for` | Exact |
| `log[i]` | `Core.persistent.log` | Exact when snapshots and membership entries are excluded |
| `commitIndex[i]` | `Core.commit_index` | Exact |
| `votesResponded[i]` | none | Rust tracks granted votes only |
| `votesGranted[i]` | `Candidate.votes` | Exact after self-vote batching |
| `voterLog[i]` | none | Proof-only ghost state |
| `nextIndex[i][j]` | `Leader.next_index[j]` | Exact |
| `matchIndex[i][j]` | `Leader.match_index[j]` | Exact |

TLA+ initializes `currentTerm` to 1 at
[`raft.tla:L143`](https://github.com/ongardie/raft.tla/blob/6ecbdbcf1bcde2910367cdfd67f31b0bae447ddd/raft.tla#L143).
Rust initializes it to 0 through `Persistent::default`. The correspondence uses
`tlaTerm = rustTerm + 1`; no safety property depends on the absolute origin.

## Actions

| TLA+ action | Rust transition | Match |
| --- | --- | --- |
| [`Init`](https://github.com/ongardie/raft.tla/blob/6ecbdbcf1bcde2910367cdfd67f31b0bae447ddd/raft.tla#L140-L160) | `RaftNode::new`, `Core::new` | Term offset; Rust also stores bootstrap membership |
| [`Restart`](https://github.com/ongardie/raft.tla/blob/6ecbdbcf1bcde2910367cdfd67f31b0bae447ddd/raft.tla#L165-L175) | `RaftNode::restore`, `Core::restore` | Same hard state; volatile role state is reset |
| [`Timeout`](https://github.com/ongardie/raft.tla/blob/6ecbdbcf1bcde2910367cdfd67f31b0bae447ddd/raft.tla#L177-L187) | follower/candidate `handle_tick`, `Candidate::new` | Rust combines timeout, term increment, and self-vote |
| [`RequestVote`](https://github.com/ongardie/raft.tla/blob/6ecbdbcf1bcde2910367cdfd67f31b0bae447ddd/raft.tla#L189-L199) | `Candidate::new` effects | Rust emits all peer requests in one step |
| [`BecomeLeader`](https://github.com/ongardie/raft.tla/blob/6ecbdbcf1bcde2910367cdfd67f31b0bae447ddd/raft.tla#L228-L243) | `Transition::ToLeader`, `Leader::new` | Rust also emits initial heartbeats |
| [`ClientRequest`](https://github.com/ongardie/raft.tla/blob/6ecbdbcf1bcde2910367cdfd67f31b0bae447ddd/raft.tla#L245-L253) | `RaftNode::propose`, `Leader::propose` | Rust appends and emits replication effects together |
| [`AdvanceCommitIndex`](https://github.com/ongardie/raft.tla/blob/6ecbdbcf1bcde2910367cdfd67f31b0bae447ddd/raft.tla#L255-L276) | `Leader::advance_commit_index` | Rust combines it with response/disk-completion handling |
| [`AppendEntries`](https://github.com/ongardie/raft.tla/blob/6ecbdbcf1bcde2910367cdfd67f31b0bae447ddd/raft.tla#L201-L226) | `Leader::send_append_to` | TLA+ sends at most one entry; Rust permits bounded batches |
| `Receive` handlers | `RaftNode::step`, role-specific `step` | Rust processes one received message to completion |
| [`DuplicateMessage`](https://github.com/ongardie/raft.tla/blob/6ecbdbcf1bcde2910367cdfd67f31b0bae447ddd/raft.tla#L442-L445) | caller network | Outside the pure core |
| [`DropMessage`](https://github.com/ongardie/raft.tla/blob/6ecbdbcf1bcde2910367cdfd67f31b0bae447ddd/raft.tla#L447-L450) | caller network | Outside the pure core |

One Rust call may therefore refine several TLA+ steps. The future refinement
relation must allow finite TLA+ stuttering sequences, not require one-to-one
action equality.

## Basic Profile

The first correspondence target is basic, fixed-membership Raft:

- `prevote = false`
- no configuration entries
- no snapshots
- no read-index messages
- no `TimeoutNow`
- no parallel-disk or pipelining proof obligations

Those extensions receive separate models after the basic transition relation
matches.

## First Proof: Election Log Freshness

The first proof covers the election restriction at
[`consensus.tex:L497-L512`](https://github.com/ongardie/dissertation/blob/0c10ea1b53d73bf6d163bdde8e4141a1cbd8f36a/basicraft/consensus.tex#L497-L512):

> If the logs have last entries with different terms, then the log with the
> later term is more up-to-date.

When terms match, the thesis selects the longer log. The Rust method states
that rule directly:

```rust
last_term > our_term || (last_term == our_term && last_index >= our_index)
```

The proof chain contains no second implementation:

| Layer | Artifact |
| --- | --- |
| Production Rust | `src/raft/core.rs::Core::log_is_up_to_date` |
| Charon IR | generated from the marked Rust method |
| Aeneas translation | `formal/lean/BasisdbRaft/Generated` |
| Thesis predicate | `formal/lean/BasisdbRaft/Thesis.lean` |
| Equivalence proof | `formal/lean/BasisdbRaft/Proofs/LogFreshness.lean` |

The only handwritten external models are constructive definitions for
`BTreeSet` and slice `last`; neither is an axiom. The theorem covers every
translated `Core`, including an empty log whose last term and index come from
the snapshot boundary.

Lean reports the theorem's complete axiom closure:

```text
'BasisdbRaft.extractedLogFreshnessMatchesThesis' depends on axioms:
[propext, Quot.sound]
```

There is no `sorryAx` or project-defined axiom. CI builds the package, runs an
independent Lean environment checker, and audits all declarations under the
`BasisdbRaft` namespace. Aeneas contains unrelated admitted support lemmas, so
the transitive axiom audit is required; searching only these files for `sorry`
would be insufficient.

### Reproduce

Build and audit the tracked proof:

```sh
cd consensus/basisdb-raft/formal/lean
lake build
```

Regenerate the checked-in Lean from the Rust method and compare it byte for
byte:

```sh
consensus/basisdb-raft/formal/check-log-freshness-extraction.sh
```

The extraction check requires the ignored `references/aeneas` checkout at the
pinned Aeneas and Charon revisions listed above, with both tools built. Missing
tools or revision drift fail the check; there is no alternate translation path.

This theorem proves one local correspondence, not Raft safety as a whole. The
next proof target is the RequestVote transition that consumes this predicate.

## Whole-Transition Blocker

Charon extracted `RaftNode::step_event` to LLBC. Aeneas then failed while
translating higher-ranked standard-library iterator and slice-iterator
signatures. The failure occurs before Raft functions are translated.

Using Charon's default opaque sysroot also failed while compiling transitive
Serde metadata. Removing unused BasisDB and tracing dependencies narrowed the
crate boundary but did not remove that Serde toolchain failure. The current
practical choices are:

1. model the required iterator signatures in Aeneas;
2. replace iterator-returning internal APIs with small explicit loops or
   collection operations that Aeneas already models; or
3. extract and match one thesis action at a time before composing `step_event`.

Option 3 is the smallest next step. It preserves one Rust implementation and
turns each TLA+-to-Rust row above into an independently reviewable extraction
target.

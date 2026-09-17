# Raft Dissertation Audit

This ledger maps BasisDB to Diego Ongaro's dissertation. It pins the TeX source
at [`ongardie/dissertation@0c10ea1`](https://github.com/ongardie/dissertation/tree/0c10ea1b53d73bf6d163bdde8e4141a1cbd8f36a).
Line ranges below refer to that commit and remain stable.

Clone the source locally for side-by-side review:

```sh
git clone https://github.com/ongardie/dissertation.git references/ongaro-dissertation
git -C references/ongaro-dissertation checkout --detach 0c10ea1b53d73bf6d163bdde8e4141a1cbd8f36a
```

`/references` is ignored. The GitHub URLs are the durable audit record.

## Contract

Every tracked section has a delimited marker:

```text
RAFT-AUDIT-BEGIN[id][status][TeX path:lines][commits][PRs]
...
RAFT-AUDIT-END[id]
```

- `DONE`: the stated scope is implemented, has focused tests, and has landing provenance.
- `PARTIAL`: useful code exists, but a named thesis requirement or end-to-end test is absent.
- `TODO`: no implementation satisfies the cited requirement.
- `NA`: research, background, or an unselected alternative. A reason is mandatory.

`DONE` is local to the section and scope. It is not a proof that the full Raft
implementation is correct. `tests/dissertation_audit.rs` rejects incomplete or
unanchored markers.

An optional `Proof` anchor names a kernel-checked theorem for a narrower claim.
Anything not named by that theorem remains unproved even when the implementation
status is `DONE`.

| Status | Sections |
| --- | ---: |
| `DONE` | 7 |
| `PARTIAL` | 13 |
| `TODO` | 7 |
| `NA` | 9 |

## Chapter 1: Introduction

<!-- RAFT-AUDIT-BEGIN[1][NA][intro/intro.tex:L1-L190][none][PR:none]
- Source: https://github.com/ongardie/dissertation/blob/0c10ea1b53d73bf6d163bdde8e4141a1cbd8f36a/intro/intro.tex#L1-L190
- Reason: Problem framing and thesis contributions; no algorithm contract.
RAFT-AUDIT-END[1] -->

## Chapter 2: Motivation

<!-- RAFT-AUDIT-BEGIN[2][NA][motivation/motivation.tex:L1-L18][none][PR:none]
- Source: https://github.com/ongardie/dissertation/blob/0c10ea1b53d73bf6d163bdde8e4141a1cbd8f36a/motivation/motivation.tex#L1-L18
- Reason: Replicated-state-machine and Paxos background; no Raft implementation requirement.
RAFT-AUDIT-END[2] -->

## Chapter 3: Basic Raft Algorithm

<!-- RAFT-AUDIT-BEGIN[3.3][DONE][basicraft/consensus.tex:L69-L156][0de164c299a2cb41cdce846ee56c54bec4955d6a][PR:none]
- Source: https://github.com/ongardie/dissertation/blob/0c10ea1b53d73bf6d163bdde8e4141a1cbd8f36a/basicraft/consensus.tex#L69-L156
- Scope: Terms, roles, messages, persistent state, volatile state, and state transitions in the pure core.
- Code: src/raft/core.rs::Core, src/raft/mod.rs::RaftNode
- Tests: src/raft/mod.rs::starts_as_follower, tests/property.rs::term_never_decreases
RAFT-AUDIT-END[3.3] -->

<!-- RAFT-AUDIT-BEGIN[3.4][DONE][basicraft/consensus.tex:L157-L243][0de164c299a2cb41cdce846ee56c54bec4955d6a,c64e06b2059cfda7394146b17fc0ca1903713bf4][PR:none,#2]
- Source: https://github.com/ongardie/dissertation/blob/0c10ea1b53d73bf6d163bdde8e4141a1cbd8f36a/basicraft/consensus.tex#L157-L243
- Scope: Randomized elections, one vote per term, log freshness, majority election, and leader recognition.
- Code: src/raft/candidate.rs::Candidate, src/raft/follower.rs::handle_vote_request
- Tests: src/raft/mod.rs::election_safety, tests/efficiency.rs::simultaneous_elections_converge
RAFT-AUDIT-END[3.4] -->

<!-- RAFT-AUDIT-BEGIN[3.5][DONE][basicraft/consensus.tex:L244-L437][0de164c299a2cb41cdce846ee56c54bec4955d6a][PR:none]
- Source: https://github.com/ongardie/dissertation/blob/0c10ea1b53d73bf6d163bdde8e4141a1cbd8f36a/basicraft/consensus.tex#L244-L437
- Scope: AppendEntries consistency, conflict truncation, follower progress, majority commitment, and ordered application.
- Code: src/raft/follower.rs::handle_append_request, src/raft/leader.rs::advance_commit_index
- Tests: src/raft/leader.rs::commits_on_majority_ack, src/raft/log.rs::log_matching_invariant
RAFT-AUDIT-END[3.5] -->

<!-- RAFT-AUDIT-BEGIN[3.6][DONE][basicraft/consensus.tex:L438-L649][0de164c299a2cb41cdce846ee56c54bec4955d6a,c64e06b2059cfda7394146b17fc0ca1903713bf4][PR:none,#2]
- Source: https://github.com/ongardie/dissertation/blob/0c10ea1b53d73bf6d163bdde8e4141a1cbd8f36a/basicraft/consensus.tex#L438-L649
- Scope: Election restriction and the current-term-only commitment rule in the core.
- Code: src/raft/core.rs::log_is_up_to_date, src/raft/leader.rs::advance_commit_index
- Tests: src/raft/mod.rs::election_restriction_rejects_stale_candidates, src/raft/mod.rs::only_commit_current_term
- Proof: formal/lean/BasisdbRaft/Proofs/LogFreshness.lean::extractedLogFreshnessMatchesThesis
- Proof scope: Log freshness only; RequestVote integration and current-term commitment remain unproved.
RAFT-AUDIT-END[3.6] -->

<!-- RAFT-AUDIT-BEGIN[3.7][PARTIAL][basicraft/consensus.tex:L650-L666][0de164c299a2cb41cdce846ee56c54bec4955d6a,9773f47ac6877c2fb2d5e47bbafb4ba0b47b5810][PR:none,#7]
- Source: https://github.com/ongardie/dissertation/blob/0c10ea1b53d73bf6d163bdde8e4141a1cbd8f36a/basicraft/consensus.tex#L650-L666
- Scope: Idempotent RPC handling and eventual retransmission after follower or candidate crashes.
- Code: src/raft/follower.rs::handle_append_request, ../../basisdb-node/src/transport.rs::PeerTransport
- Tests: src/raft/mod.rs::idempotent_append_entries
- Gap: The transport drops saturated and failed sends; retries are indirect heartbeat retries and lack a fault-injected liveness test.
RAFT-AUDIT-END[3.7] -->

<!-- RAFT-AUDIT-BEGIN[3.8][PARTIAL][basicraft/consensus.tex:L667-L702][9773f47ac6877c2fb2d5e47bbafb4ba0b47b5810,811177956460ca7cdda91ddd50cb791bb4c5dc7a][PR:#7]
- Source: https://github.com/ongardie/dissertation/blob/0c10ea1b53d73bf6d163bdde8e4141a1cbd8f36a/basicraft/consensus.tex#L667-L702
- Scope: Durable term, vote, and log state; persistence before messages; replay after restart.
- Code: ../../basisdb-node/src/store.rs::RaftStore, ../../basisdb-node/src/runtime.rs::handle_effects
- Tests: ../../basisdb-node/src/tests.rs::invariant_restart_recovers_committed_state
- Gap: No crash-at-every-write-boundary test or multi-node restart/overwrite campaign exists.
RAFT-AUDIT-END[3.8] -->

<!-- RAFT-AUDIT-BEGIN[3.9][PARTIAL][basicraft/consensus.tex:L703-L752][0de164c299a2cb41cdce846ee56c54bec4955d6a][PR:none]
- Source: https://github.com/ongardie/dissertation/blob/0c10ea1b53d73bf6d163bdde8e4141a1cbd8f36a/basicraft/consensus.tex#L703-L752
- Scope: Randomized election deadlines and heartbeat timing controls.
- Code: src/raft/core.rs::Config, src/raft/core.rs::random_election_timeout
- Tests: src/raft/mod.rs::randomized_timeouts_differ_across_nodes
- Gap: Configuration does not validate broadcastTime much less than electionTimeout, and no measured MTBF or latency evidence exists.
RAFT-AUDIT-END[3.9] -->

<!-- RAFT-AUDIT-BEGIN[3.10][PARTIAL][basicraft/consensus.tex:L753-L826][0de164c299a2cb41cdce846ee56c54bec4955d6a][PR:none]
- Source: https://github.com/ongardie/dissertation/blob/0c10ea1b53d73bf6d163bdde8e4141a1cbd8f36a/basicraft/consensus.tex#L753-L826
- Scope: Transfer only to a caught-up voter using TimeoutNow.
- Code: src/raft/mod.rs::transfer_leadership, src/raft/leader.rs::transfer_leadership
- Tests: src/raft/mod.rs::leadership_transfer_full_flow
- Gap: Transfer does not fence new proposals or wait for the target election before returning control.
RAFT-AUDIT-END[3.10] -->

## Chapter 4: Cluster Membership Changes

<!-- RAFT-AUDIT-BEGIN[4.safety][DONE][membership/safety.tex:L1-L193][0de164c299a2cb41cdce846ee56c54bec4955d6a][PR:none]
- Source: https://github.com/ongardie/dissertation/blob/0c10ea1b53d73bf6d163bdde8e4141a1cbd8f36a/membership/safety.tex#L1-L193
- Scope: One-at-a-time voter changes, immediate configuration effect, and one pending change in the pure core.
- Code: src/raft/membership.rs::MembershipMode, src/raft/leader.rs::propose_config_change
- Tests: src/raft/mod.rs::single_server_add_voter, src/raft/mod.rs::rejects_concurrent_config_changes
RAFT-AUDIT-END[4.safety] -->

<!-- RAFT-AUDIT-BEGIN[4.catchup][PARTIAL][membership/availability.tex:L22-L171][0de164c299a2cb41cdce846ee56c54bec4955d6a][PR:none]
- Source: https://github.com/ongardie/dissertation/blob/0c10ea1b53d73bf6d163bdde8e4141a1cbd8f36a/membership/availability.tex#L22-L171
- Scope: Learners replicate without voting and must precede voter promotion.
- Code: src/raft/membership.rs::AddLearner, src/raft/membership.rs::PromoteRequiresLearner
- Tests: src/raft/membership.rs::learners_can_be_added_and_promoted
- Gap: Promotion does not enforce the dissertation's catch-up rounds, election-timeout bound, or slow-server abort.
RAFT-AUDIT-END[4.catchup] -->

<!-- RAFT-AUDIT-BEGIN[4.availability][PARTIAL][membership/availability.tex:L172-L417][0de164c299a2cb41cdce846ee56c54bec4955d6a,c64e06b2059cfda7394146b17fc0ca1903713bf4][PR:none,#2]
- Source: https://github.com/ongardie/dissertation/blob/0c10ea1b53d73bf6d163bdde8e4141a1cbd8f36a/membership/availability.tex#L172-L417
- Scope: Removed-leader step-down, nonmember voting rules, and disruptive-server PreVote guards in the core.
- Code: src/raft/leader.rs::process_committed_configs, src/raft/follower.rs::recently_heard_from_leader
- Tests: src/raft/mod.rs::leader_steps_down_when_removed, tests/prevote.rs::follower_denies_prevote_if_recently_heard_from_leader
- Gap: These paths have no runtime membership API or partitioned membership-change test.
RAFT-AUDIT-END[4.availability] -->

<!-- RAFT-AUDIT-BEGIN[4.joint][DONE][membership/arbitrary.tex:L1-L103][0de164c299a2cb41cdce846ee56c54bec4955d6a][PR:none]
- Source: https://github.com/ongardie/dissertation/blob/0c10ea1b53d73bf6d163bdde8e4141a1cbd8f36a/membership/arbitrary.tex#L1-L103
- Scope: Joint old/new quorums and automatic transition to the final configuration in the pure core.
- Code: src/raft/membership.rs::Configuration, src/raft/leader.rs::append_transition_target
- Tests: src/raft/mod.rs::joint_consensus_requires_dual_majorities, src/raft/mod.rs::joint_consensus_auto_completes
RAFT-AUDIT-END[4.joint] -->

<!-- RAFT-AUDIT-BEGIN[4.system][TODO][membership/membership.tex:L53-L98][none][PR:none]
- Source: https://github.com/ongardie/dissertation/blob/0c10ea1b53d73bf6d163bdde8e4141a1cbd8f36a/membership/membership.tex#L53-L98
- Gap: BasisDB has static peer configuration, no membership administration API, no one-node logged bootstrap, and no dynamic client discovery.
RAFT-AUDIT-END[4.system] -->

## Chapter 5: Log Compaction

<!-- RAFT-AUDIT-BEGIN[5.memory][PARTIAL][compaction/memsnapshot.tex:L1-L287][0de164c299a2cb41cdce846ee56c54bec4955d6a,941e9039c57538eb829242c7644a68f0ecd6df80][PR:none,#3]
- Source: https://github.com/ongardie/dissertation/blob/0c10ea1b53d73bf6d163bdde8e4141a1cbd8f36a/compaction/memsnapshot.tex#L1-L287
- Scope: Snapshot index, term, configuration, suffix retention, and slow-follower detection in the pure core.
- Code: src/raft/log.rs::install_snapshot, src/raft/leader.rs::send_append_to
- Tests: src/raft/log.rs::install_snapshot_retains_matching_suffix, src/raft/leader.rs::detects_slow_follower_needing_snapshot
- Gap: Snapshot bytes, state-machine/session serialization, transport, atomic installation, durable metadata, and restart are absent.
RAFT-AUDIT-END[5.memory] -->

<!-- RAFT-AUDIT-BEGIN[5.disk][TODO][compaction/disksnapshot.tex:L1-L77][none][PR:none]
- Source: https://github.com/ongardie/dissertation/blob/0c10ea1b53d73bf6d163bdde8e4141a1cbd8f36a/compaction/disksnapshot.tex#L1-L77
- Gap: The durable state machine and its snapshot consistency mechanism have not been designed.
RAFT-AUDIT-END[5.disk] -->

<!-- RAFT-AUDIT-BEGIN[5.incremental][TODO][compaction/incremental.tex:L1-L208][none][PR:none]
- Source: https://github.com/ongardie/dissertation/blob/0c10ea1b53d73bf6d163bdde8e4141a1cbd8f36a/compaction/incremental.tex#L1-L208
- Gap: BasisDB has no selected or implemented incremental cleaning strategy.
RAFT-AUDIT-END[5.incremental] -->

<!-- RAFT-AUDIT-BEGIN[5.leader-alternative][NA][compaction/leader.tex:L1-L106][none][PR:none]
- Source: https://github.com/ongardie/dissertation/blob/0c10ea1b53d73bf6d163bdde8e4141a1cbd8f36a/compaction/leader.tex#L1-L106
- Reason: Alternative design; BasisDB selected follower-local snapshot coordination.
RAFT-AUDIT-END[5.leader-alternative] -->

## Chapter 6: Client Interaction

<!-- RAFT-AUDIT-BEGIN[6.find][TODO][clients/clients.tex:L50-L87][none][PR:none]
- Source: https://github.com/ongardie/dissertation/blob/0c10ea1b53d73bf6d163bdde8e4141a1cbd8f36a/clients/clients.tex#L50-L87
- Gap: No client library maintains an inclusive, dynamically discoverable server set.
RAFT-AUDIT-END[6.find] -->

<!-- RAFT-AUDIT-BEGIN[6.route][PARTIAL][clients/clients.tex:L88-L161][b5666358c845a24a3f7a46ffa698a1634c4938c1,9773f47ac6877c2fb2d5e47bbafb4ba0b47b5810][PR:#7]
- Source: https://github.com/ongardie/dissertation/blob/0c10ea1b53d73bf6d163bdde8e4141a1cbd8f36a/clients/clients.tex#L88-L161
- Scope: Followers reject writes with an optional leader ID; the Jepsen client rediscovers leaders.
- Code: src/raft/mod.rs::ProposeError, ../../jepsen/src/basisdb/jepsen.clj::with-leader-retry!
- Tests: ../../basisdb-node/src/tests.rs::invariant_three_nodes_replicate_and_fail_over
- Gap: The public API returns an ID rather than a routable address, and no general client SDK implements randomized retry.
RAFT-AUDIT-END[6.route] -->

<!-- RAFT-AUDIT-BEGIN[6.sessions][PARTIAL][clients/clients.tex:L162-L287][9773f47ac6877c2fb2d5e47bbafb4ba0b47b5810,49d76bc8d46aa5271bc871647e704eb4b4b454bf][PR:#7]
- Source: https://github.com/ongardie/dissertation/blob/0c10ea1b53d73bf6d163bdde8e4141a1cbd8f36a/clients/clients.tex#L162-L287
- Scope: Replicated registration, sequential request IDs, exact duplicate results, and unknown-session rejection in the KV state machine.
- Code: ../../basisdb-node/src/command.rs::SessionState, ../../basisdb-node/src/command.rs::cached_mutation
- Tests: ../../basisdb-node/src/tests.rs::invariant_mutation_sequence_identifies_exact_request, ../../basisdb-node/src/tests.rs::invariant_committed_failure_is_idempotent
- Gap: Concurrent requests per client and deterministic bounded session expiry are absent; basisdb-raft-io's generic helper still accepts unknown sessions.
RAFT-AUDIT-END[6.sessions] -->

<!-- RAFT-AUDIT-BEGIN[6.read][PARTIAL][clients/clients.tex:L288-L378][094b8bbc98e8a5b1d078d1aa7ea06cb6a2a3d656,9773f47ac6877c2fb2d5e47bbafb4ba0b47b5810][PR:#4,#7]
- Source: https://github.com/ongardie/dissertation/blob/0c10ea1b53d73bf6d163bdde8e4141a1cbd8f36a/clients/clients.tex#L288-L378
- Scope: The core fences read indexes by current-term commit, quorum confirmation, and state-machine application; the service uses a safe logged barrier.
- Code: src/raft/leader.rs::request_read_index, ../../basisdb-node/src/runtime.rs::read_barrier
- Tests: src/raft/leader.rs::read_index_waits_for_heartbeat_quorum, ../../basisdb-node/src/tests.rs::invariant_three_nodes_replicate_and_fail_over
- Gap: The node does not wire the optimized read-index path or append an automatic no-op on leadership.
RAFT-AUDIT-END[6.read] -->

<!-- RAFT-AUDIT-BEGIN[6.lease][TODO][clients/clients.tex:L379-L444][none][PR:none]
- Source: https://github.com/ongardie/dissertation/blob/0c10ea1b53d73bf6d163bdde8e4141a1cbd8f36a/clients/clients.tex#L379-L444
- Gap: Clock-backed read leases and client-observed-index fencing are not implemented.
RAFT-AUDIT-END[6.lease] -->

## Chapter 7: Raft User Study

<!-- RAFT-AUDIT-BEGIN[7][NA][userstudy/userstudy.tex:L1-L1592][none][PR:none]
- Source: https://github.com/ongardie/dissertation/blob/0c10ea1b53d73bf6d163bdde8e4141a1cbd8f36a/userstudy/userstudy.tex#L1-L1592
- Reason: Human-subject evaluation of understandability; no algorithm contract.
RAFT-AUDIT-END[7] -->

## Chapter 8: Correctness

<!-- RAFT-AUDIT-BEGIN[8.formal][TODO][correctness/correctness.tex:L32-L140][none][PR:none]
- Source: https://github.com/ongardie/dissertation/blob/0c10ea1b53d73bf6d163bdde8e4141a1cbd8f36a/correctness/correctness.tex#L32-L140
- Gap: No checked refinement maps the Rust state and transitions to the dissertation's TLA+ specification.
RAFT-AUDIT-END[8.formal] -->

<!-- RAFT-AUDIT-BEGIN[8.testing][PARTIAL][correctness/correctness.tex:L201-L287][0de164c299a2cb41cdce846ee56c54bec4955d6a,4b0f4e88a992dab1ad49a95641f29bf4310be527,f4855fef117919f89a20cca6f8c4ea0a22582b02][PR:none,#7]
- Source: https://github.com/ongardie/dissertation/blob/0c10ea1b53d73bf6d163bdde8e4141a1cbd8f36a/correctness/correctness.tex#L201-L287
- Scope: Pure transitions, focused invariant tests, bounded randomized tests, and a fail-closed Jepsen harness.
- Code: tests/state_machine.rs::RaftClusterSUT, ../../jepsen/src/basisdb/jepsen.clj::kv-workload
- Tests: tests/state_machine.rs::raft_state_machine_test, ../../jepsen/test/basisdb/jepsen_test.clj::failure-only-history-is-not-green
- Gap: The randomized reference model does not generate network delivery or proposals, and CI does not execute Jepsen against a live cluster.
RAFT-AUDIT-END[8.testing] -->

## Chapter 9: Leader Election Evaluation

<!-- RAFT-AUDIT-BEGIN[9.evaluation][NA][leaderelection/leaderelection.tex:L1-L86][none][PR:none]
- Source: https://github.com/ongardie/dissertation/blob/0c10ea1b53d73bf6d163bdde8e4141a1cbd8f36a/leaderelection/leaderelection.tex#L1-L86
- Reason: Experimental evaluation; BasisDB tracks mechanism coverage separately from reproducing LogCabin's benchmark results.
RAFT-AUDIT-END[9.evaluation] -->

<!-- RAFT-AUDIT-BEGIN[9.prevote][DONE][leaderelection/prevote.tex:L1-L42][0de164c299a2cb41cdce846ee56c54bec4955d6a,c64e06b2059cfda7394146b17fc0ca1903713bf4][PR:none,#2]
- Source: https://github.com/ongardie/dissertation/blob/0c10ea1b53d73bf6d163bdde8e4141a1cbd8f36a/leaderelection/prevote.tex#L1-L42
- Scope: PreVote without term inflation, leader-contact rejection, log freshness, and direct election after TimeoutNow.
- Code: src/raft/precandidate.rs::PreCandidate, src/raft/follower.rs::handle_prevote_request
- Tests: tests/efficiency.rs::prevote_prevents_term_inflation_during_partition, tests/prevote.rs::follower_denies_prevote_if_recently_heard_from_leader
RAFT-AUDIT-END[9.prevote] -->

## Chapter 10: Implementation and Performance

<!-- RAFT-AUDIT-BEGIN[10.architecture][NA][performance/implementation.tex:L1-L96][none][PR:none]
- Source: https://github.com/ongardie/dissertation/blob/0c10ea1b53d73bf6d163bdde8e4141a1cbd8f36a/performance/implementation.tex#L1-L96
- Reason: LogCabin-specific thread and RPC architecture; BasisDB intentionally uses a pure state machine.
RAFT-AUDIT-END[10.architecture] -->

<!-- RAFT-AUDIT-BEGIN[10.parallel-disk][PARTIAL][performance/performance.tex:L36-L96][0de164c299a2cb41cdce846ee56c54bec4955d6a][PR:none]
- Source: https://github.com/ongardie/dissertation/blob/0c10ea1b53d73bf6d163bdde8e4141a1cbd8f36a/performance/performance.tex#L36-L96
- Scope: The core delays its own match index until DiskWriteComplete.
- Code: src/raft/event.rs::DiskWriteComplete, src/raft/leader.rs::handle_disk_write_complete
- Tests: tests/optimizations.rs::parallel_disk_write_correctness
- Gap: basisdb-node disables this mode and persists synchronously before network effects.
RAFT-AUDIT-END[10.parallel-disk] -->

<!-- RAFT-AUDIT-BEGIN[10.batch-pipeline][PARTIAL][performance/performance.tex:L97-L185][0de164c299a2cb41cdce846ee56c54bec4955d6a,9773f47ac6877c2fb2d5e47bbafb4ba0b47b5810][PR:none,#7]
- Source: https://github.com/ongardie/dissertation/blob/0c10ea1b53d73bf6d163bdde8e4141a1cbd8f36a/performance/performance.tex#L97-L185
- Scope: AppendEntries supports batches and optimistic next indexes; the transport permits multiple in-flight requests.
- Code: src/raft/leader.rs::send_append_to, ../../basisdb-node/src/transport.rs::MAX_IN_FLIGHT_PER_PEER
- Tests: tests/optimizations.rs::pipelining_sends_without_waiting, tests/optimizations.rs::pipelining_handles_rejection
- Gap: The runtime forces one entry per message, has no adaptive batching, and does not report transport timeouts to the core.
RAFT-AUDIT-END[10.batch-pipeline] -->

<!-- RAFT-AUDIT-BEGIN[10.results][NA][performance/performance.tex:L186-L273][none][PR:none]
- Source: https://github.com/ongardie/dissertation/blob/0c10ea1b53d73bf6d163bdde8e4141a1cbd8f36a/performance/performance.tex#L186-L273
- Reason: LogCabin benchmark results, not an algorithm requirement.
RAFT-AUDIT-END[10.results] -->

## Chapter 11: Related Work

<!-- RAFT-AUDIT-BEGIN[11][NA][related/related.tex:L1-L23][none][PR:none]
- Source: https://github.com/ongardie/dissertation/blob/0c10ea1b53d73bf6d163bdde8e4141a1cbd8f36a/related/related.tex#L1-L23
- Reason: Survey and comparison material; alternatives are not cumulative implementation requirements.
RAFT-AUDIT-END[11] -->

## Chapter 12: Conclusion

<!-- RAFT-AUDIT-BEGIN[12][NA][conclusion/conclusion.tex:L1-L207][none][PR:none]
- Source: https://github.com/ongardie/dissertation/blob/0c10ea1b53d73bf6d163bdde8e4141a1cbd8f36a/conclusion/conclusion.tex#L1-L207
- Reason: Conclusions and lessons learned; no additional algorithm contract.
RAFT-AUDIT-END[12] -->

## Appendix: Safety Proof and Formal Specification

<!-- RAFT-AUDIT-BEGIN[A][TODO][proof/proof.tex:L1-L834][none][PR:none]
- Source: https://github.com/ongardie/dissertation/blob/0c10ea1b53d73bf6d163bdde8e4141a1cbd8f36a/proof/proof.tex#L1-L834
- Gap: BasisDB has not checked a refinement from Rust transitions to the TLA+ variables or mechanically proved State Machine Safety.
RAFT-AUDIT-END[A] -->

# Raft Dissertation Checklist

This file maps each rule of Diego Ongaro's dissertation, *Consensus: Bridging
Theory and Practice* (Stanford, 2014), to the function that implements it and
the test that proves it. Section and figure numbers follow the dissertation
text. One correction comes from outside it: Ongaro's raft-dev post "bug in
single-server membership changes" (July 10, 2015).

The code cites the same section at each rule site, as `// §3.6.2: ...` or
`// Figure 3.1, ...`. Paths below are relative to the repository root. Library
paths start at `consensus/basisdb-raft/src/`, and node paths at
`basisdb-node/src/`.

The test column names one of four kinds of check:

- A simulator invariant. `raft_safety` and `raft_lease_safety` in
  `tests/raft/simulation.rs` drive four nodes through message loss,
  duplication, reordering, partitions, crashes, restarts, snapshots,
  membership changes and leadership transfers. After every step,
  `tests/raft/simulation/checks.rs` checks Election Safety, Leader
  Append-Only, Log Matching, Leader Completeness, State Machine Safety, the
  commit bound, Snapshot Safety, Read Index Safety and Lease Safety.
- A scenario test, named by function, in `tests/raft/*.rs`, in a library
  module's `tests`, or in `basisdb-node/src/tests/`.
- The Jepsen `linearizable` checker, a Knossos compare-and-set register per
  key under the `kill-leader` nemesis (`tests/jepsen/src/basisdb/jepsen.clj`).
- An Antithesis property, quoted, from `tests/cluster/driver/workload.py`.

"Untested" means no test asserts the rule, even if tests run the code.

## Chapter 3: Basic Raft algorithm

### Figure 3.2 safety properties

| Rule | Section | Implementing function | Test |
|---|---|---|---|
| Election Safety: "At most one leader can be elected in a given term." | §3.4 | `raft/candidate.rs::Candidate::has_quorum`, `raft/core.rs::Core::can_vote_for` | `raft_safety` Election Safety; `cluster_election_safety` |
| Leader Append-Only: "A leader never overwrites or deletes entries in its log." | §3.5 | `raft/leader.rs::Leader::propose`; the leader never calls `Log::truncate_after` | `raft_safety` Leader Append-Only |
| Log Matching: same index and term means identical logs through that index | §3.5 | `raft/follower.rs::Follower::handle_append_request` | `raft_safety` Log Matching |
| Leader Completeness: a committed entry is in every later leader's log | §3.6 | `raft/core.rs::Core::log_is_up_to_date`, `raft/leader.rs::Leader::advance_commit_index` | `raft_safety` Leader Completeness |
| State Machine Safety: no two servers apply different entries at one index | §3.6.3 | the properties above | `raft_safety` State Machine Safety; Jepsen `linearizable`; "Acknowledged immutable key returns the written value" |

### Figure 3.1 state, RPCs and rules for servers

| Rule | Section | Implementing function | Test |
|---|---|---|---|
| State: `currentTerm`, `votedFor` and `log[]` are "Updated on stable storage before responding to RPCs" | Fig. 3.1, §3.8 | `raft/core.rs::Persistent`; `runtime.rs::RaftRuntime::handle_effects` saves before sending unless the leader overlaps its own write; `store.rs::RaftStore::append_delta` syncs | `persistence_only_on_state_change`, `stale_messages_no_persistence`; `raft_safety` with `crash` and `restart` from the last saved disk; `invariant_restart_recovers_committed_state` |
| State: `commitIndex` and `lastApplied` are volatile | Fig. 3.1, §3.8 | `raft/core.rs::Core::restore` starts both at the snapshot index | `raft_safety` commit bound after `restart` |
| Leader state: `nextIndex` = last log index + 1 and `matchIndex` = 0 after election | Fig. 3.1, §3.5 | `raft/leader.rs::Leader::new`, `raft/progress.rs::Progress::new` | untested |
| RequestVote receiver 1: reply false if term < currentTerm | Fig. 3.1, §3.3 | `Follower::step`, `Candidate::step`, `Leader::step` via `reject_stale` | `stale_messages_no_persistence` |
| RequestVote receiver 2: grant only if `votedFor` is null or the candidate | Fig. 3.1, §3.4 | `raft/core.rs::Core::can_vote_for`, `raft/follower.rs::Follower::handle_vote_request` | `vote_once_per_term`; `raft_safety` Election Safety |
| RequestVote receiver 2: grant only if the candidate's log is at least as up-to-date | Fig. 3.1, §3.6.1 | `raft/core.rs::Core::log_is_up_to_date` | `raft_safety` Leader Completeness |
| A granted vote is persisted before the reply | §3.8 | `Follower::handle_vote_request` (`with_persist`), `runtime.rs::RaftRuntime::handle_effects` | `persistence_only_on_state_change`; `raft_safety` with `reboot` |
| AppendEntries receiver 1: reply false if term < currentTerm | Fig. 3.1, §3.3 | `Follower::step` via `reject_stale` | `stale_messages_no_persistence` |
| AppendEntries receiver 2: reply false if no entry at `prevLogIndex` matches `prevLogTerm` | Fig. 3.1, §3.5 | `raft/follower.rs::Follower::handle_append_request` | `raft_safety` Log Matching |
| AppendEntries receiver 3: delete a conflicting entry and all that follow it | Fig. 3.1, §3.5 | `Follower::handle_append_request`, `raft/log.rs::Log::truncate_after` | `raft_safety` Log Matching, State Machine Safety |
| AppendEntries receiver 4: append any new entries not already in the log | Fig. 3.1, §3.5, §3.7 | `Follower::handle_append_request` | `redundant_append_entries_idempotent` |
| AppendEntries receiver 5: `commitIndex = min(leaderCommit, index of last new entry)` | Fig. 3.1, §3.5 | `Follower::handle_append_request` | `raft_safety` commit bound, State Machine Safety |
| All servers: apply `log[lastApplied]` while `commitIndex > lastApplied` | Fig. 3.1, §3.5 | `raft/mod.rs::RaftNode::committed`, `RaftNode::advance`; `runtime.rs::RaftRuntime::apply_committed` | `invariant_three_nodes_replicate_and_fail_over`, `invariant_cancelled_delivery_does_not_reapply_a_command` |
| All servers: a term T > currentTerm sets currentTerm = T and converts to follower | Fig. 3.1, §3.3 | `raft/core.rs::Core::maybe_update_term`; `step` of every role | `term_never_decreases`; `raft_safety` Election Safety |
| Followers: an election timeout with no leader contact and no vote granted converts to candidate | Fig. 3.1, §3.4 | `raft/follower.rs::Follower::handle_tick` | `cluster_elects_leader`, `election_bounded_messages` |
| Candidates: increment currentTerm, vote for self, reset the timer, send RequestVote | Fig. 3.1, §3.4 | `raft/candidate.rs::Candidate::new`, `raft/core.rs::Core::start_election` | `election_bounded_messages`, `non_voter_candidate_does_not_vote_for_self` |
| Candidates: votes from a majority make the candidate leader | Fig. 3.1, §3.4 | `Candidate::handle_vote_response`, `Candidate::has_quorum` | `duplicate_votes_ignored`, `cluster_election_safety` |
| Candidates: AppendEntries from the new leader converts to follower | Fig. 3.1, §3.4 | `Candidate::handle_leader_contact`, the replay in `RaftNode::step` | `candidate_steps_down_on_leader_heartbeat` |
| Candidates: an election timeout starts a new election | Fig. 3.1, §3.4 | `raft/candidate.rs::Candidate::handle_tick` | `split_vote_resolves_with_randomization` |
| Leaders: send heartbeats upon election and during idle periods | Fig. 3.1, §3.4 | `raft/leader.rs::Leader::new`, `Leader::handle_tick` | untested |
| Leaders: append a client command to the local log | Fig. 3.1, §3.5 | `raft/leader.rs::Leader::propose` | "A Put is acknowledged"; Jepsen `linearizable` |
| Leaders: send entries from `nextIndex`; on success update `nextIndex` and `matchIndex` | Fig. 3.1, §3.5 | `raft/leader/replication.rs::Leader::send_append_to`, `Leader::handle_append_response`, `raft/progress.rs::Progress::acknowledge` | `parallel_disk_write_correctness`, `naive_waits_for_ack` |
| Leaders: on a consistency failure, decrement `nextIndex` and retry | Fig. 3.1, §3.5 | `raft/progress.rs::Progress::reject`, using the follower's log length (§4.2.1) | `pipelining_handles_rejection` |
| Leaders: commit N when a majority of `matchIndex` ≥ N and `log[N].term == currentTerm` | Fig. 3.1, §3.6.2 | `raft/leader.rs::Leader::advance_commit_index` | `raft_safety` Leader Completeness, State Machine Safety |

### Sections 3.4 to 3.10

| Rule | Section | Implementing function | Test |
|---|---|---|---|
| Election timeouts are chosen randomly from a fixed interval | §3.4 | `raft/core.rs::Core::random_election_timeout`, `Follower::new`, `Candidate::new` | `split_vote_resolves_with_randomization`, `simultaneous_elections_converge` |
| "Up-to-date": the later last term wins; with equal terms, the longer log | §3.6.1 | `raft/core.rs::Core::log_is_up_to_date` | `prevote_denied_if_log_not_up_to_date`; `raft_safety` Leader Completeness |
| Only current-term entries commit by counting replicas; earlier ones commit with them | §3.6.2 | `raft/leader.rs::Leader::advance_commit_index` | `raft_safety` Leader Completeness |
| A repeated RPC has the same effect | §3.7 | `Follower::handle_append_request`, `Follower::handle_install_snapshot` | `redundant_append_entries_idempotent`, `rejects_stale_snapshot`; the simulator's `duplicate` rule |
| Each server persists new log entries before they count toward commitment | §3.8 | `Follower::handle_append_request` (`with_persist`), `runtime.rs::RaftRuntime::handle_effects` | `raft_safety` with `crash`, `restart` and `reboot` |
| `broadcastTime ≪ electionTimeout ≪ MTBF`; election timeout 10–500 ms | §3.9 | `raft/core.rs::Config::new` (150–300 ms, heartbeat 75 ms) | untested |
| Transfer step 1: the prior leader stops accepting client requests | §3.10 | `raft/leader/transfer.rs::Leader::transferring`, `RaftNode::propose_batch` | untested |
| Transfer step 2: the prior leader brings the target's log up to date | §3.10 | `Leader::transfer_leadership`, `Leader::timeout_now_if_caught_up` | `leadership_transfer_waits_for_lagging_target` |
| Transfer step 3: `TimeoutNow` has the effect of the target's election timer firing | §3.10 | `Follower::step`, `PreCandidate::step` (`ToTransferCandidate`) | `timeout_now`, `timeout_now_triggers_election`, `timeout_now_skips_to_candidate`, `leadership_transfer_full_flow`; "A leadership transfer completes" |
| A transfer that does not complete in about an election timeout aborts | §3.10 | `raft/leader/transfer.rs::Leader::expire_transfer` | `delayed_timeout_now_after_abort_finds_no_lease` |

## Chapter 4: Cluster membership changes

| Rule | Section | Implementing function | Test |
|---|---|---|---|
| Add or remove one server at a time; majorities of consecutive configurations overlap | §4.1, Fig. 4.3 | `raft/membership.rs::ConfigChange::apply` | `single_server_add_voter`, `single_server_remove_voter`; "A membership change commits" |
| Each server uses the latest configuration in its log, committed or not | §4.1 | `raft/core.rs::Core::effective_config`, `raft/log.rs::Log::config_at` | `config_at_finds_latest`; `raft_safety` with `reconfigure` |
| A new change waits until the previous configuration entry commits | §4.1, Fig. 4.1 AddServer 3 and RemoveServer 2 | `raft/leader.rs::Leader::propose_config_change` (`has_pending_config`), refused rather than delayed | `rejects_concurrent_config_changes`, `pending_config_index` |
| A leader appends a configuration only after committing an entry in its current term | raft-dev, July 2015 | `Leader::propose_config_change` (`current_term_commit_index`) | `raft_safety`, whose four nodes reach the post's counterexamples, by State Machine Safety |
| A server accepts AppendEntries from a leader outside its configuration | §4.1 | `raft/follower.rs::Follower::handle_append_request` checks no membership | untested |
| A server grants votes to a candidate outside its configuration | §4.1 | `raft/follower.rs::Follower::handle_vote_request` consults no configuration | `grants_vote_to_candidate_outside_config`, `voter_elects_a_server_it_has_not_seen_added` |
| AddServer and RemoveServer step 1: reply `NOT_LEADER` | Fig. 4.1, §6.2 | `raft/mod.rs::RaftNode::propose_config_change` | untested |
| A new server joins as a non-voting member and is promoted once caught up | §4.2.1 | `raft/membership.rs::Configuration::is_learner`, `Leader::propose_config_change` (`LearnerNotCaughtUp`), `runtime/identity.rs::RaftRuntime::wait_until_caught_up` | `learners_can_be_added_and_promoted`; "A node joins at a new address"; `LearnerNotCaughtUp` is untested |
| AddServer step 2: catch up in rounds; abort if the last round exceeds an election timeout | Fig. 4.1, §4.2.1 | not implemented: promotion requires the whole log, and the node waits up to `CATCH_UP_TIMEOUT` | untested |
| A follower's log length in a rejection caps `nextIndex` | §4.2.1 | `Follower::handle_append_request` (hint), `raft/progress.rs::Progress::reject` | `pipelining_handles_rejection` |
| A removed leader steps down once C_new commits, not before | §4.2.2, Fig. 4.1 RemoveServer 4 | `raft/leader.rs::Leader::process_committed_configs` | `leader_steps_down_when_removed` |
| A removed leader may first transfer leadership | §4.2.2, §3.10 | `raft/leader/transfer.rs::Leader::try_auto_transfer` | `auto_transfer_on_removal` |
| A server outside its configuration still campaigns but does not count its own vote | §4.2.2 | `raft/core.rs::Core::start_election`, `Candidate::new`, `PreCandidate::new` | `non_voter_candidate_does_not_vote_for_self`, `non_voter_precandidate_does_not_prevote_for_self` |
| Within the minimum election timeout of leader contact, neither update the term nor grant a vote | §4.2.3 | `Follower::step`, `Candidate::step`, `PreCandidate::step` (`recently_heard_from_leader`) | `follower_denies_prevote_if_recently_heard_from_leader`, `partitioned_server_rejoin_no_disruption` |
| A transfer election carries permission to disrupt the leader | §4.2.3 | `raft/event.rs::VoteRequest::transfer` | `leadership_transfer_full_flow` |
| A leader that heartbeats its configuration ignores higher-term RequestVote | §4.2.3 | `raft/leader.rs::Leader::step` drops a non-transfer higher-term VoteRequest while it holds a quorum | `removed_server_does_not_depose_the_leader` |
| Joint consensus: elections and commitment need separate majorities of C_old and C_new | §4.3 | `raft/membership.rs::Configuration::has_quorum` | `joint_config_quorum`, `joint_consensus_requires_both_majorities`, `joint_consensus_requires_dual_majorities`; "A joint membership change commits" |
| Once C_old,new commits, the leader appends C_new | §4.3 | `raft/leader.rs::Leader::append_transition_target` | `joint_consensus_auto_completes` |
| A leader rejects a change while one is in progress | §4.3 | `raft/membership.rs::ConfigChange::validate` | `rejects_change_during_joint` |
| Bootstrap one server with a configuration entry; add the rest through membership changes | §4.4 | not implemented: every server starts from `Persistent::bootstrap_config` | untested |

## Chapter 5: Log compaction

| Rule | Section | Implementing function | Test |
|---|---|---|---|
| The leader sends a snapshot when the next entry a follower needs is discarded | Ch. 5, Fig. 5.3 | `raft/leader/replication.rs::Leader::send_append_to` | `detects_slow_follower_needing_snapshot`; `invariant_slow_snapshot_transfer_still_installs` |
| A snapshot covers only applied, committed entries | §5.1 | `raft/mod.rs::RaftNode::compact` | `raft_safety` Snapshot Safety |
| Save the last included index, term and configuration, then discard the prefix | §5.1 | `raft/log.rs::Log::truncate_prefix`, `runtime/snapshot.rs::RaftRuntime::take_snapshot_if_due` | `truncate_prefix_preserves_snapshot_configuration`; `raft_safety` Snapshot Safety |
| Write snapshots concurrently with normal operation | §5.1.1 | not implemented: the node writes under the state lock | untested |
| Snapshot when the log reaches a fixed size | §5.1.2 | `runtime/snapshot.rs::RaftRuntime::take_snapshot_if_due` (`snapshot_entries`) | `invariant_slow_snapshot_transfer_still_installs`, `invariant_ingested_rows_replicate_and_survive_snapshots` |
| Write a snapshot to a temporary file, flush, then rename | §5.1.3 | `snapshot.rs::write` | untested |
| InstallSnapshot 1: reply immediately if term < currentTerm | Fig. 5.3 | `Follower::step`; the node checks only after receiving the whole file | untested |
| InstallSnapshot 2 to 4: create the file, write chunks at offsets, wait for `done` | Fig. 5.3 | `transport/snapshot.rs::stream_incoming`, one stream instead of chunks | `invariant_slow_snapshot_transfer_still_installs` |
| InstallSnapshot 5: save a snapshot only if `lastIndex` is past the latest one | Fig. 5.3 | `raft/follower.rs::Follower::handle_install_snapshot` | `rejects_stale_snapshot` |
| InstallSnapshot 6: a matching entry at `lastIndex` keeps the entries after it | Fig. 5.3 | `raft/log.rs::Log::install_snapshot` | `install_snapshot_retains_matching_suffix` |
| InstallSnapshot 7: otherwise discard the entire log | Fig. 5.3 | `Log::install_snapshot` | `install_snapshot_discards_conflicting_suffix`, `accepts_install_snapshot` |
| InstallSnapshot 8: reset the state machine and load `lastConfig` | Fig. 5.3 | `runtime/snapshot.rs::RaftRuntime::install_snapshot`, `Log::install_snapshot` | `invariant_slow_snapshot_transfer_still_installs` |
| Each chunk gives the follower a sign of life to reset its election timer | Fig. 5.3 | only once per transfer: `Follower::handle_install_snapshot` | `install_snapshot_resets_deadline` |
| The leader treats an answered snapshot as replicated through its last index | Fig. 5.3 | `raft/progress.rs::Progress::snapshot_answered`, `Progress::snapshot_reported` | `install_snapshot_response_advances_follower_progress`, `stale_install_snapshot_response_does_not_regress_progress` |

## Chapter 6: Client interaction

| Rule | Section | Implementing function | Test |
|---|---|---|---|
| A non-leader rejects a request and returns the leader's address if known | §6.2, Fig. 6.1 | `raft/mod.rs::RaftNode::propose_batch`, `RaftNode::leader`; `runtime/read.rs::RaftRuntime::read_index` | untested |
| A leader steps down if an election timeout passes without a successful round of heartbeats to a majority | §6.2, Fig. 6.1 | `raft/leader.rs::Leader::handle_tick` (`check_quorum`) | `isolated_leader_steps_down` |
| Followers discard the leader's identity on a new election or term | §6.2 | `raft/mod.rs::RaftNode::leader`, `RaftNode::apply_transition` | untested |
| Each client gets a unique identifier through RegisterClient | §6.3, Fig. 6.1 | `command.rs::KvState::apply` (`RegisterSession`), `KvState::next_client_id` | `invariant_mutation_sequence_identifies_exact_request` |
| An executed serial number returns its stored response without re-execution | §6.3, Fig. 6.1 ClientRequest 4 | `command.rs::cached_mutation` | `invariant_mutation_sequence_identifies_exact_request`, `invariant_committed_failure_is_idempotent`; Jepsen `linearizable` with retries under one sequence |
| Save the output with the serial number and discard the prior response | §6.3, Fig. 6.1 ClientRequest 6 | `command.rs::KvState::record` | `invariant_committed_failure_is_idempotent` |
| A discarded response or unknown session is refused, not re-executed | §6.3, Fig. 6.1 ClientRequest 3 | `command.rs::KvState::session`, `cached_mutation` | "An abandoned session is refused as unknown" |
| Session expiry is deterministic, by the leader's time committed with each entry | §6.3 | `runtime/propose.rs::unix_time_ms`, `command.rs::KvState::expire_sessions` | "An abandoned session expires" |
| A session keeps a set of serial numbers for concurrent requests | §6.3 | not implemented: one outstanding serial number per session | untested |
| Read index 1: the leader has committed an entry from its term; a no-op at term start provides it | §6.4, Fig. 6.1 Rules for Leaders | `raft/leader.rs::Leader::new` (no-op), `raft/leader/read.rs::Leader::request_read_index` refuses, `runtime/read.rs::RaftRuntime::read_index` waits | `cannot_serve_reads_without_current_term_commit` |
| Read index 2: save the commit index as `readIndex` | §6.4 | `Leader::request_read_index` | `read_index_returns_confirmed_index`; `raft_safety` Read Index Safety |
| Read index 3: a new round of heartbeats acknowledged by a majority | §6.4 | `Leader::start_read_index`, `Leader::handle_read_index_response`, `Follower::handle_read_index_request` | `read_index_waits_for_heartbeat_quorum`, `earlier_round_does_not_confirm_a_later_read`, `read_waits_for_its_own_round`; `raft_safety` Read Index Safety |
| Read index 4: wait until the state machine applies through `readIndex` | §6.4 | `raft/leader/read.rs::Leader::read_index_ready` | `raft_safety` Read Index Safety; "Acknowledged key is read from another leader" |
| Read index 5: process the query and reply | §6.4 | the node's read handlers after `RaftRuntime::read_index` | Jepsen `linearizable` |
| Followers serve reads with a readIndex from the leader | §6.4 | not implemented | untested |
| A lease lasts start + election timeout / clock drift bound | §6.4.1, Fig. 6.3 | `raft/leader/read.rs::Leader::confirm` (`LEASE_DRIFT_FACTOR`) | `raft_lease_safety` Lease Safety |
| A leader expires its lease before transferring leadership | §6.4.1 | `raft/leader/transfer.rs::Leader::timeout_now` (`lease_fenced`) | `round_sent_before_timeout_now_grants_no_lease`, `delayed_timeout_now_after_abort_finds_no_lease` |
| A restarted follower has forgotten the lease it acknowledged | §6.4.1 | `raft/follower.rs::Follower::restored` | `restarted_follower_votes_for_no_one_inside_the_lease`, `full_cluster_restart_elects_a_leader` |
| Clients pass their latest seen index for sequential consistency | §6.4.1 | not implemented | untested |

## Chapter 9: Leader election evaluation

| Rule | Section | Implementing function | Test |
|---|---|---|---|
| Use a conservative election timeout such as 150–300 ms | §9.4 | `raft/core.rs::Config::new` | untested |
| A candidate counts its own vote only once it is durable | §9.3 | `Candidate::new` returns its vote with `with_persist`, saved before any send | `raft_safety` with `reboot` |
| Pre-Vote: increment the term only after a majority would grant a vote | §9.6 | `raft/precandidate.rs::PreCandidate::new`, `PreCandidate::handle_prevote_response` | `prevote_prevents_term_inflation_during_partition`, `duplicate_prevote_responses_ignored` |
| Pre-Vote: grant if the log is up-to-date and no leader was heard from for a baseline election timeout | §9.6 | `Follower::handle_prevote_request` with the `step` guard | `prevote_granted_if_log_up_to_date`, `prevote_denied_if_log_not_up_to_date`, `follower_grants_prevote_after_leader_timeout`, `prevote_requires_higher_next_term` |
| A leader denies pre-votes | §9.6 | `raft/leader.rs::Leader::deny_prevote` | `leader_denies_all_prevotes` |
| A heartbeat returns a pre-candidate to follower in the same term | §9.6 | `raft/precandidate.rs::PreCandidate::handle_leader_contact` | `candidate_steps_down_on_leader_heartbeat` |

## Chapter 10: Implementation and performance

| Rule | Section | Implementing function | Test |
|---|---|---|---|
| The leader writes its disk in parallel with replication; its match index marks what is durable | §10.2.1 | `runtime.rs::RaftRuntime::handle_effects`, `raft/leader.rs::Leader::handle_disk_write_complete`, `Leader::record_own_append` | `parallel_disk_write_correctness`, `naive_disk_write_blocks_until_self_written`, `single_node_parallel_disk_write`; `raft_safety` with `complete_disk_write` |
| The leader may commit before its own write if a majority of followers wrote the entry | §10.2.1 | `raft/leader.rs::Leader::advance_commit_index` | `parallel_disk_write_correctness` |
| Batching: send many entries in one AppendEntries, up to a byte cap | §10.2.2 | `raft/leader/replication.rs::Leader::batch`, `runtime/propose.rs::RaftRuntime::flush_proposals` | `optimized_commit_efficiency`, `optimization_provides_benefit` |
| Pipelining: advance `nextIndex` optimistically, before the acknowledgment | §10.2.2 | `Leader::send_append_to`, `raft/progress.rs::ProgressState::Replicate` | `pipelining_sends_without_waiting`, `naive_waits_for_ack` |
| On a failed pipelined append, fall back and retry | §10.2.2 | `raft/progress.rs::Progress::reject` | `pipelining_handles_rejection` |

## Known gaps

- Followers in snapshot state get no heartbeats. `Leader::send_append_to`
  sends nothing to a follower in `ProgressState::Snapshot`, and the node
  steps one `InstallSnapshot` request per transfer, so a long transfer can
  let the follower's election timer expire.
- The simulator does not reach the restarted-follower lease gap. Only the
  scenario test `restarted_follower_votes_for_no_one_inside_the_lease`
  covers `Follower::restored`.
- There is no formal proof. No TLA+ or other model of this code is checked.
- There is one Raft group. Every node replicates the whole state machine.
- Recovery after an unclean restart of a majority is not implemented. §3.8
  leaves this to an administrator who accepts possible data loss.
- The rows marked "not implemented" above: the catch-up rounds (§4.2.1),
  single-server bootstrap (§4.4), concurrent snapshots (§5.1.1),
  per-chunk timer resets and the early term check (Figure 5.3), concurrent
  requests per session (§6.3), follower reads (§6.4) and client-tracked
  indexes (§6.4.1).

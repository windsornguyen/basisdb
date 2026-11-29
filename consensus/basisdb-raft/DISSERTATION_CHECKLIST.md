# Raft Dissertation Implementation Checklist

Tracking implementation against Diego Ongaro's dissertation verbatim.
Each section maps to specific tests.

Tests named below run in `cargo test`. `raft_safety` in `tests/raft/simulation.rs`
drives three nodes through randomized message loss, duplication, reordering,
partitions and crash-restarts, and checks Figure 3.2's safety properties after
every step. The Antithesis cluster in `tests/cluster` checks the same
guarantees end to end.

## Wired into the node

Chapters 3 to 6 and §10.2 run in `bdb`, not only in the library. Each row
names the simulator rule in `tests/raft/simulation.rs` that drives the
library feature, and what checks the node end to end. The Compose cluster
boots three voters and a fourth node outside the voter set, and snapshots
every 64 entries. Jepsen timelines run the register workload against all
four nodes, and the Antithesis driver (`tests/cluster/driver/workload.py`)
runs the group rules. Both run under Antithesis faults.

| Dissertation | Node | Simulator rule | Jepsen | Antithesis property |
|---|---|---|---|---|
| Ch. 3 election and replication | `RaftRuntime` in `basisdb-node/src/runtime.rs` | `tick`, `elapse`, `deliver`, `propose`, `crash`, `restart`, `partition` | linearizable register history | `Acknowledged immutable key returns the written value` |
| §3.10 leadership transfer | `AdminService.TransferLeadership` | `transfer` | not exercised | `A leadership transfer completes` |
| §4.1 single-server changes, with the 2015 guard | `AdminService.ChangeMembership` | `reconfigure` | not exercised | `A membership change commits` |
| §4.2.1 a server at a new address | `raftAddr` on `ADD_LEARNER`, `KvCommand::SetPeer`, `cluster.join` | `reconfigure` adding a learner | not exercised | `A node joins at a new address` |
| §4.3 joint consensus | `AdminService.SetMembers` | `reconfigure` drawing `SetMembers` | not exercised | `A joint membership change commits` |
| Ch. 5 snapshots, sent and installed | `basisdb-node/src/runtime/snapshot.rs`, `snapshot.rs`, `store.rs` | `compact`, Snapshot Safety | every history crosses `snapshot_entries = 64` | `Acknowledged immutable key returns the written value` after compaction and install |
| §6.2 check-quorum | `raft_config` keeps `check_quorum` | `partition` | linearizable register history | `Acknowledged immutable key returns the written value` |
| §6.3 sessions and their expiry | `KvState` sessions in `basisdb-node/src/command.rs`, expired by log time | none; the node owns sessions | retries with the same sequence stay exactly-once | `An abandoned session is refused as unknown`, `An abandoned session expires` |
| §6.4 read index | `RaftRuntime::read_index` | `read`, Read Index Safety | linearizable reads | `Acknowledged key is read from another leader` |
| §6.4.1 leases | `[consensus] read = "lease"`, off by default | `raft_lease_safety` | not exercised | not exercised |
| §10.2.1 parallel disk write | `handle_effects` sends before the leader's own fsync | none; the simulation sets `with_parallel_disk_write(false)` | linearizable register history | `Acknowledged immutable key returns the written value` |
| §10.2.2 pipelining and batched proposals | library pipelining defaults, `flush_proposals` in `basisdb-node/src/runtime/propose.rs` | `deliver` of in-flight appends | linearizable register history | `Acknowledged immutable key returns the written value` |

## Chapter 3: Basic Raft Algorithm

### §3.2 Safety Properties (Figure 3.2)

- [x] **Election Safety**: At most one leader can be elected in a given term
  - Test: `election_safety`, `cluster_election_safety` ✓

- [x] **Leader Append-Only**: A leader never overwrites or deletes entries in its log; it only appends new entries
  - Test: `raft_safety` in `tests/raft/simulation.rs` ✓

- [x] **Log Matching**: If two logs contain an entry with the same index and term, then the logs are identical in all entries up through the given index
  - Test: `raft_safety` in `tests/raft/simulation.rs` ✓

- [x] **Leader Completeness**: If a log entry is committed in a given term, then that entry will be present in the logs of the leaders for all higher-numbered terms
  - Test: `raft_safety` in `tests/raft/simulation.rs` ✓

- [x] **State Machine Safety**: If a server has applied a log entry at a given index to its state machine, no other server will ever apply a different log entry for the same index
  - Guaranteed by: Log Matching + Leader Completeness + commit rules ✓

### §3.3 Raft Basics

- [x] Server states: follower, candidate, leader
  - Test: `raft_safety` in `tests/raft/simulation.rs` ✓

- [x] Terms are numbered with consecutive integers, increase monotonically
  - Test: `term_never_decreases` ✓

- [x] Each term begins with an election
  - Structural: Candidate increments term when starting election ✓
  - Test: `raft_safety` in `tests/raft/simulation.rs` ✓

- [x] At most one leader per term (some terms have no leader due to split vote)
  - Test: `election_safety`, `cluster_election_safety` ✓

- [x] Terms act as logical clock; servers exchange current term on every RPC
  - Structural: All `Message` structs contain `term` field ✓

- [x] If one server's term < other's, it updates to larger value
  - Test: `raft_safety` in `tests/raft/simulation.rs` ✓

- [x] If candidate/leader discovers term is out of date, immediately reverts to follower
  - Test: `raft_safety` in `tests/raft/simulation.rs` ✓

- [x] Server rejects request with stale term number
  - Test: `stale_messages_no_persistence` ✓

### §3.4 Leader Election

- [x] Servers start as followers
  - Test: `raft_safety` in `tests/raft/simulation.rs` ✓

- [x] Follower remains follower while receiving valid RPCs from leader/candidate
  - Test: `raft_safety` in `tests/raft/simulation.rs` ✓

- [x] Leaders send periodic heartbeats (empty AppendEntries)
  - Test: `raft_safety` in `tests/raft/simulation.rs` ✓

- [x] Election timeout triggers candidacy
  - Test: `raft_safety` in `tests/raft/simulation.rs` ✓

- [x] To begin election: increment term, vote for self, send RequestVote to all
  - Test: `raft_safety` in `tests/raft/simulation.rs` ✓

- [x] Candidate wins with majority votes for same term
  - Test: `raft_safety` in `tests/raft/simulation.rs` ✓

- [x] Each server votes for at most one candidate per term (first-come-first-served)
  - Test: `vote_once_per_term` ✓

- [x] Candidate receiving AppendEntries from leader with term >= current: recognize leader, become follower
  - Test: `candidate_steps_down_on_leader_heartbeat` ✓

- [x] Split vote: no winner, new election after timeout
  - Test: `split_vote_resolves_with_randomization` ✓

- [x] Randomized election timeouts prevent repeated split votes
  - Test: `simultaneous_elections_converge` ✓

### §3.5 Log Replication

- [x] Leader appends command to log, issues AppendEntries to all
  - Test: `raft_safety` in `tests/raft/simulation.rs` ✓

- [x] Entry committed once replicated on majority
  - Test: `raft_safety` in `tests/raft/simulation.rs` ✓

- [x] Commit also commits all preceding entries
  - Structural: `commit_index` is monotonic; advancing it commits all prior entries ✓

- [x] Leader tracks commitIndex, includes in AppendEntries
  - Structural: `AppendRequest.leader_commit` field ✓
  - Test: `raft_safety` in `tests/raft/simulation.rs` ✓

- [x] Follower applies committed entries in log order
  - Test: `raft_safety` in `tests/raft/simulation.rs` ✓

- [x] Log Matching Property part 1: Same index+term → same command
  - Structural: `Entry` contains `(term, index, payload)` - uniquely identified ✓

- [x] Log Matching Property part 2: Same index+term → identical prefix
  - Test: `raft_safety` in `tests/raft/simulation.rs` ✓

- [x] AppendEntries consistency check: prevLogIndex + prevLogTerm
  - Test: `raft_safety` in `tests/raft/simulation.rs` ✓

- [x] Leader maintains nextIndex per follower
  - Test: `raft_safety` in `tests/raft/simulation.rs` ✓

- [x] On rejection, leader decrements nextIndex and retries
  - Test: `raft_safety` in `tests/raft/simulation.rs` ✓

- [x] Leader never overwrites/deletes own log entries
  - Structural: Leader only appends; `log_entries_extended_not_conflicted` verifies ✓

### §3.6 Safety

#### §3.6.1 Election Restriction

- [x] Voter denies vote if own log is more up-to-date than candidate's
  - Test: `raft_safety` in `tests/raft/simulation.rs` ✓

- [x] "More up-to-date" = higher last term, or same term + longer
  - Test: `raft_safety` in `tests/raft/simulation.rs` ✓

#### §3.6.2 Committing Entries from Previous Terms

- [x] Leader cannot conclude old entry committed just by counting replicas
  - Test: `raft_safety` in `tests/raft/simulation.rs` ✓

- [x] Only commit current-term entries by counting; prior entries commit indirectly
  - Test: `raft_safety` in `tests/raft/simulation.rs` ✓

### §3.7 Follower and Candidate Crashes

- [ ] RPCs retried indefinitely on failure
  - (Implementation detail, not directly testable in pure state machine)

- [x] RPCs are idempotent (repeated RPC causes no harm)
  - Test: `raft_safety` in `tests/raft/simulation.rs` ✓

### §3.8 Persisted State and Server Restarts

- [x] Must persist: currentTerm, votedFor, log[]
  - Impl: `Effects.persist` flag signals when persistence required ✓
  - Test: `persistence_only_on_state_change`, `no_persist_for_readonly_operations` ✓

- [x] commitIndex can be reinitialized to zero on restart
  - Impl: `commit_index` is volatile; recovered from log scan after restart ✓

### §3.9 Timing and Availability

- [x] broadcastTime << electionTimeout << MTBF
  - Impl: Configurable via `Config::with_election_timeout()`, `with_heartbeat_interval()` ✓
  - Default: heartbeat=75ms, election=150-300ms (2:1 ratio minimum) ✓

### §3.10 Leadership Transfer (Extension)

- [x] TimeoutNow causes target to start election immediately
  - Test: `raft_safety` in `tests/raft/simulation.rs` ✓

---

## Chapter 4: Cluster Membership Changes

### §4.1-4.2 Single-Server Changes

- [x] Add one server at a time, guaranteeing overlapping majorities
  - Impl: `MembershipMode::SingleServer` in `membership.rs`
  - Test: `single_server_add_voter`, `single_server_remove_voter`

- [x] Configuration takes effect when appended (not committed)
  - Impl: `effective_config()` returns latest config from log

- [x] Only one configuration change pending at a time
  - Impl: `has_pending_config()` check in `propose_config_change()`
  - Test: `rejects_change_during_joint`

- [x] A leader proposes a change only after committing an entry in its term
  (Ongaro's 2015 raft-dev correction to single-server changes)
  - Impl: `current_term_commit_index()` guard in `propose_config_change()`
  - Test: `raft_safety` in `tests/raft/simulation.rs` (four nodes, membership
    changes under faults); `tests/tla/RaftReconfig.tla` with TLC, which finds
    the violation with the guard off and none with it on

- [x] Membership changes in the running node
  - Impl: `AdminService.ChangeMembership`, `SetMembers` and `Membership` in
    `basisdb-node/src/admin.rs`. `ADD_LEARNER` with `raft_addr` adds a node
    the cluster has no address for
  - Test: the `reconfigure`, `add_server` and `set_members` rules of the
    Antithesis driver in `tests/cluster/driver/workload.py`

### §4.3 Joint Consensus (Arbitrary Changes)

- [x] C_{old,new} requires majorities from both old and new configs
  - Impl: `Configuration::Joint` variant, `has_quorum()` checks both
  - Test: `joint_config_quorum`

- [x] Automatically append C_new when C_{old,new} commits
  - Impl: `process_committed_configs()` → `append_transition_target()`

- [x] Leader not in new config steps down after committing change
  - Impl: `try_auto_transfer()` sends TimeoutNow before stepping down

### §4.2.2 Learner Replicas

- [x] Non-voting learners receive log but don't count in quorum
  - Impl: `Configuration::learners`, `is_learner()`, `replication_peers()`
  - Test: `learners_can_be_added_and_promoted`

- [x] Must be learner before becoming voter (catch-up requirement)
  - Impl: `ConfigChangeError::PromoteRequiresLearner`
  - Test: `raft_safety` in `tests/raft/simulation.rs`

---

## Chapter 5: Log Compaction

### §5 Snapshotting

- [x] Snapshot includes last included index and term
  - Impl: `Log::snapshot_index`, `Log::snapshot_term`

- [x] Log entries before snapshot can be discarded
  - Impl: `Log::truncate_prefix()`
  - Test: `raft_safety` in `tests/raft/simulation.rs`

- [x] InstallSnapshot RPC for slow followers (Figure 5.3)
  - Impl: `InstallSnapshotRequest`, `InstallSnapshotResponse` in `event.rs`
  - Impl: `Follower::handle_install_snapshot()`

- [x] Leader detects follower needing snapshot (next_index <= snapshot_index)
  - Impl: `Leader::send_append_to()` emits `SendSnapshot` effect
  - Test: `detects_slow_follower_needing_snapshot`

- [x] Follower accepts snapshot if more recent than current state
  - Impl: `Log::install_snapshot()`
  - Test: `raft_safety` in `tests/raft/simulation.rs`

---

## Chapter 6: Client Interaction

### §6.3 Implementing Linearizable Semantics (Client Sessions)

- [x] Clients assigned unique identifiers
  - Impl: `KvState::next_client_id` in `basisdb-node/src/command.rs`

- [x] Requests carry client_id and sequence number
  - Impl: `SessionRequest<T>` struct
  - Test: `session_request_creation`

- [x] Track last completed sequence per client
  - Impl: `SessionTracker`, `ClientSession`
  - Test: `record_completion_ignores_lower_sequence`

- [x] Duplicate requests return cached response
  - Impl: `SessionTracker::check_duplicate()` → `DuplicateCheck::Duplicate`
  - Test: `duplicate_request_returns_cached_response`

- [x] Session state serializable for replication
  - Impl: `SessionTracker` derives `Serialize, Deserialize`
  - Test: `tracker_serialization`

### §6.2 Leader Step-Down Without a Quorum

- [x] A leader steps down when an election timeout passes without hearing
  from a quorum (check-quorum)
  - Impl: `Leader::handle_tick()` and `Config::check_quorum`
  - Test: `isolated_leader_steps_down` in `tests/raft/efficiency.rs`; the
    `StepDown` action in `tests/tla/RaftReconfig.tla`

### §6.4 Processing Read-Only Queries

- [x] A new leader commits a no-op entry at the start of its term
  - Impl: `EntryPayload::Noop` appended in `Leader::new()`

- [x] The node serves reads by read index instead of a log entry per read
  - Impl: `RaftRuntime::read_index()` in `basisdb-node/src/runtime.rs`
  - Test: Read Index Safety in `raft_safety`; the node's integration tests
    and the Antithesis cluster read through it

- [x] Leader must have committed entry from current term before serving reads
  - Impl: `Leader::can_serve_reads()` in `basisdb-raft/leader.rs`
  - Test: `cannot_serve_reads_without_current_term_commit`

- [x] Read index = commit index at time of request
  - Impl: `Leader::read_index()`
  - Test: `raft_safety` in `tests/raft/simulation.rs`

- [x] Heartbeat round confirms leadership before serving read
  - Impl: `Leader::request_read_index` in `src/raft/leader.rs`

- [x] Read completes when majority acknowledges heartbeat
  - Impl: `ReadIndexCoordinator::record_ack()`, `check_quorum()`
  - Test: `five_node_cluster_requires_three_acks`

---

## Chapter 9: Leader Election Evaluation

### §9.4 PreVote (Extension)

Core PreVote mechanics tested in `src/raft/precandidate.rs` and `src/raft/mod.rs`:
- [x] PreCandidate does NOT increment term until majority grants prevote
- [x] PreCandidate sends PreVoteRequest (not VoteRequest)
- [x] PreCandidate proceeds to Candidate on majority prevotes
- [x] PreCandidate steps down on receiving heartbeat from leader
- [x] Partitioned node term stays constant (no inflation)

Additional §9.4 behaviors tested in [the pre-vote suite](../../tests/raft/prevote.rs):
- [x] Voters deny prevote if they've recently heard from a leader
  - Test: `follower_denies_prevote_if_recently_heard_from_leader` ✓

- [x] Voters grant prevote after leader contact timeout expires
  - Test: `follower_grants_prevote_after_leader_timeout` ✓

- [x] Voters deny prevote if candidate's log is not up-to-date
  - Test: `prevote_denied_if_log_not_up_to_date` ✓

- [x] Voters grant prevote if candidate's log is up-to-date
  - Test: `prevote_granted_if_log_up_to_date` ✓

- [x] Leaders deny all prevotes (they are valid leaders)
  - Test: `leader_denies_all_prevotes` ✓

- [x] PreVote next_term must be greater than voter's term
  - Test: `prevote_requires_higher_next_term` ✓

---

## Chapter 10: Performance Optimizations

### §10.2.1 Parallel Disk Write

- [x] Leader writes to disk while simultaneously sending AppendEntries
  - Impl: `Config::parallel_disk_write` toggle (default: true)
  - Impl: `RaftNode::disk_write_complete()` for IO layer callback
  - Test: `parallel_disk_write_correctness` ✓
  - Test: `single_node_parallel_disk_write` ✓

- [x] Leader's match_index updates on disk completion (not on append)
  - Impl: `Leader::propose()` conditionally updates match_index
  - Impl: `Event::DiskWriteComplete` handler updates leader's match_index
  - Test: `naive_disk_write_blocks_until_self_written` (control) ✓

### §10.2.2 Pipelining

- [x] Leader updates next_index optimistically after sending
  - Impl: `Config::pipelining` toggle (default: true)
  - Impl: `Leader::send_append_to()` advances next_index without ACK
  - Test: `pipelining_sends_without_waiting` ✓

- [x] Multiple in-flight AppendEntries per follower
  - Test: `pipelining_sends_without_waiting` (5 entries sent in parallel) ✓

- [x] Rejection handling with pipelining
  - Impl: `Leader::handle_append_response()` uses hint for next_index
  - Test: `pipelining_handles_rejection` ✓

### §10.2 Performance Comparison

- [x] Optimized vs naive round-trip efficiency
  - Test: `optimized_commit_efficiency` ✓
  - Test: `naive_commit_efficiency` ✓
  - Test: `optimization_provides_benefit` ✓

---

## Test Status

Run: `cargo test --package basisdb-raft --package basisdb-tests`

Legend:
- [ ] Not implemented
- [x] Implemented and passing

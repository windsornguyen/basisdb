//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The Ready loop: the one thread that owns a range's Raft state machine. Each turn steps every
//! queued input, then closes the persist, send and apply gaps in that order
//! (`spec/15-range-runtime.md`).

use std::collections::VecDeque;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

use tokio::time::Instant;

use dedalus_raft::raft::{Effects, EntryPayload, Message, Persistent};
use dedalus_raft::{Command, Configuration, LogIndex, NodeId, RaftNode, SnapshotMeta, Term};

use super::RuntimeError;
use super::inputs::{Input, ProposalTicket, ProposalVerdict, Received, Refusal, Reply};
use crate::command::KvState;
use crate::store::{Record, Staged};

/// How often the loop ticks the Raft clock.
const TICK_INTERVAL: Duration = Duration::from_millis(1);

/// What the Ready loop publishes after every turn, for queries and waits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Status {
    pub(crate) leader: Option<NodeId>,
    pub(crate) role: &'static str,
    pub(crate) term: Term,
    pub(crate) commit: LogIndex,
    pub(crate) applied: LogIndex,
    pub(crate) last_index: LogIndex,
    pub(crate) snapshot_index: LogIndex,
    pub(crate) snapshot_term: Term,
    pub(crate) configuration: Configuration,
}

impl Status {
    pub(super) fn of(node: &RaftNode) -> Self {
        let role = match (node.is_leader(), node.is_candidate(), node.is_precandidate()) {
            (true, _, _) => "leader",
            (_, true, _) => "candidate",
            (_, _, true) => "precandidate",
            _ => "follower",
        };
        let (leader, term, commit) = (node.leader(), node.term(), node.commit_index());
        let log = &node.persistent().log;
        let (applied, last_index) = (node.last_applied(), log.last_index());
        let (snapshot_index, snapshot_term) = (log.snapshot_index(), log.snapshot_term());
        Self {
            leader,
            role,
            term,
            commit,
            applied,
            last_index,
            snapshot_index,
            snapshot_term,
            configuration: node.configuration(),
        }
    }
}

/// What the Ready loop hands the applier, in log order.
pub(crate) enum Applying {
    /// A proposal's caller, which only the entry at `index` with `term` completes.
    Wait(LogIndex, Term, Reply<crate::command::KvApplyResult>),
    Apply(Batch),
    Install(SnapshotMeta, Box<KvState>),
    /// Leadership was lost with the commit index here, so waiters past it fail now.
    Fail(LogIndex),
    /// The image writer finished, so the applier may image the state again.
    Imaged,
    RunsCompacted(SnapshotMeta, Box<Result<basisdb_storage::Compacted, basisdb_storage::Error>>),
    RunWritten(SnapshotMeta, Box<Result<basisdb_storage::WrittenFlush, basisdb_storage::Error>>),
    Stop,
}

/// Committed entries, the index they reach and the snapshot metadata at that index.
pub(crate) struct Batch {
    pub(crate) entries: Vec<(LogIndex, Term, Command)>,
    pub(crate) through: LogIndex,
    pub(crate) meta: SnapshotMeta,
    pub(crate) leading: bool,
}

/// The loop's effects on the world, so a simulator can stand in for disk and network.
pub(crate) trait Io {
    fn send(&mut self, message: Message);
    fn send_snapshot(&mut self, to: NodeId, term: Term);
    /// Queue record `seq` to be written and synced. `durable` is the Raft state the WAL holds
    /// once it lands, and `Input::Written` with `seq` reports that it did.
    fn write(&mut self, seq: u64, record: Record, durable: &Persistent);
    /// Put the received, synced snapshot `file` in place and sync its directory.
    fn land(&mut self, meta: &SnapshotMeta, file: &std::path::Path) -> Result<(), RuntimeError>;
    fn hand(&mut self, applying: Applying);
    fn publish(&mut self, status: Status);
}

/// Messages and snapshot transfers waiting for their turn's step.
#[derive(Default)]
struct Outbox {
    messages: Vec<Message>,
    snapshots: Vec<NodeId>,
}

enum ReadWaiter {
    Barrier(Reply<()>),
    ProposalStatus { term: Term, index: LogIndex, reply: Reply<ProposalVerdict> },
}

impl ReadWaiter {
    fn is_closed(&self) -> bool {
        match self {
            Self::Barrier(reply) => reply.is_closed(),
            Self::ProposalStatus { reply, .. } => reply.is_closed(),
        }
    }

    fn complete(&mut self, node: &RaftNode) {
        match self {
            Self::Barrier(reply) => {
                let _ = std::mem::replace(reply, closed()).send(Ok(()));
            }
            Self::ProposalStatus { term, index, reply } => {
                let verdict = proposal_verdict(node, *term, *index);
                let _ = std::mem::replace(reply, closed()).send(Ok(verdict));
            }
        }
    }

    fn refuse(&mut self, leader: Option<NodeId>) {
        match self {
            Self::Barrier(reply) => {
                let _ = std::mem::replace(reply, closed()).send(Err(Refusal::NotLeader(leader)));
            }
            Self::ProposalStatus { reply, .. } => {
                let _ = std::mem::replace(reply, closed()).send(Err(Refusal::NotLeader(leader)));
            }
        }
    }
}

#[derive(Default)]
struct Waiting {
    proposals: Vec<(Command, Reply<crate::command::KvApplyResult>, Option<ProposalTicket>)>,
    reads: Vec<ReadWaiter>,
    rounds: Vec<(dedalus_raft::ReadIndex, ReadWaiter)>,
    commits: Vec<(LogIndex, Reply<LogIndex>)>,
    transfers: Vec<Reply<Option<NodeId>>>,
    catch_ups: Vec<(NodeId, LogIndex, Reply<()>)>,
}

pub(crate) struct Ready<I: Io> {
    pub(crate) node: RaftNode,
    pub(crate) staged: Staged,
    pub(crate) io: I,
    early: Outbox,
    /// Messages that need the node's state from after the last staged record.
    late: Outbox,
    /// Messages that wait for a staged record, by its sequence number.
    held: VecDeque<(u64, Outbox)>,
    /// The node's state is ahead of `staged`.
    dirty: bool,
    /// The sequence numbers of the last record staged and the last one synced.
    staged_seq: u64,
    written_seq: u64,
    /// The last index the WAL holds.
    durable: LogIndex,
    /// The last index handed to the applier.
    handed: LogIndex,
    install: Option<(SnapshotMeta, Box<Received>)>,
    waits: Vec<(LogIndex, Term, Reply<crate::command::KvApplyResult>)>,
    lost: Option<LogIndex>,
    waiting: Waiting,
    stopping: bool,
}

/// Why the loop returned.
pub(crate) enum Ended {
    Stopped,
    Crashed,
}

impl<I: Io> Ready<I> {
    pub(crate) fn new(node: RaftNode, staged: Staged, io: I) -> Self {
        let handed = node.last_applied();
        let durable = staged.persistent().log.last_index();
        Self {
            node,
            staged,
            io,
            early: Outbox::default(),
            late: Outbox::default(),
            held: VecDeque::new(),
            dirty: false,
            staged_seq: 0,
            written_seq: 0,
            durable,
            handed,
            install: None,
            waits: Vec::new(),
            lost: None,
            waiting: Waiting::default(),
            stopping: false,
        }
    }

    /// Turn until `Stop` or a crash. Ticks come from the loop's own deadline.
    pub(crate) fn run(
        &mut self,
        inputs: &Receiver<Input>,
        crashed: &dyn Fn() -> bool,
    ) -> Result<Ended, RuntimeError> {
        let mut next_tick = Instant::now() + TICK_INTERVAL;
        loop {
            let wait = if self.dirty {
                Duration::ZERO
            } else {
                next_tick.saturating_duration_since(Instant::now())
            };
            let first = match inputs.recv_timeout(wait) {
                Ok(input) => Some(input),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return Ok(Ended::Stopped),
            };
            if crashed() {
                return Ok(Ended::Crashed);
            }
            for input in first.into_iter().chain(inputs.try_iter()) {
                self.input(input);
            }
            let now = Instant::now();
            while next_tick <= now {
                next_tick += TICK_INTERVAL;
                self.tick();
            }
            self.turn()?;
            // A stop waits for every record to land, so it drops nothing a peer was promised.
            if self.stopping && self.idle() {
                self.io.hand(Applying::Stop);
                return Ok(Ended::Stopped);
            }
        }
    }

    /// Step one input. Effects join the outboxes, and requests join the waiters.
    pub(crate) fn input(&mut self, input: Input) {
        match input {
            Input::Propose(command, reply, ticket) => {
                self.waiting.proposals.push((command, reply, ticket));
            }
            Input::Message(message) => self.step(message),
            Input::Install(received) => self.install(received),
            Input::SnapshotReport(to, outcome) => self.node.report_snapshot(to, outcome),
            Input::ReadIndex(reply) => self.waiting.reads.push(ReadWaiter::Barrier(reply)),
            Input::ProposalStatus(term, index, reply) => {
                self.waiting.reads.push(ReadWaiter::ProposalStatus { term, index, reply });
            }
            Input::Configure(change, reply) => self.configure(&change, reply),
            Input::Transfer(target, reply) => self.transfer(target, reply),
            Input::CaughtUp(learner, reply) => {
                let commit = self.node.commit_index();
                self.waiting.catch_ups.push((learner, commit, reply));
            }
            Input::Applied(index) => self.node.advance(index),
            Input::Compacted(index) => self.compact(index),
            Input::RunWritten(meta, result) => self.io.hand(Applying::RunWritten(meta, result)),
            Input::RunsCompacted(meta, result) => {
                self.io.hand(Applying::RunsCompacted(meta, result));
            }
            Input::Written(seq, index) => self.written(seq, index),
            Input::Stop => self.stopping = true,
        }
    }

    pub(crate) fn tick(&mut self) {
        let was_leader = self.node.is_leader();
        let effects = self.node.tick();
        self.route(effects, was_leader);
    }

    /// Whether the WAL holds the node's state, with every staged record synced.
    pub(crate) fn idle(&self) -> bool {
        !self.dirty && self.staged_seq == self.written_seq
    }

    pub(crate) fn step(&mut self, message: Message) {
        let was_leader = self.node.is_leader();
        let effects = self.node.step(message);
        self.route(effects, was_leader);
    }

    /// File a step's effects. Only a leader that led before the step sends before the sync
    /// (§10.2.1); everything else waits for it (Figure 3.1, State; §3.8).
    fn route(&mut self, effects: Effects, was_leader: bool) {
        let leading = self.node.is_leader();
        self.dirty |= effects.persist;
        let outbox = if was_leader && leading { &mut self.early } else { &mut self.late };
        outbox.messages.extend(effects.messages);
        outbox.snapshots.extend(effects.send_snapshots.into_iter().map(|snapshot| snapshot.to));
        if was_leader && !leading {
            self.lost = Some(self.node.commit_index());
        }
    }

    fn install(&mut self, received: Box<Received>) {
        let was_leader = self.node.is_leader();
        let mut effects = self.node.step(received.message.clone());
        if let Some(meta) = effects.install_snapshot.take() {
            self.install = Some((meta, received));
        }
        self.route(effects, was_leader);
    }

    fn configure(&mut self, change: &dedalus_raft::ConfigChange, reply: Reply<LogIndex>) {
        match self.node.propose_config_change(change) {
            Ok((index, effects)) => {
                self.route(effects, true);
                self.waiting.commits.push((index, reply));
            }
            Err(dedalus_raft::ConfigChangeError::NotLeader) => {
                let _ = reply.send(Err(Refusal::NotLeader(self.node.leader())));
            }
            Err(error) => {
                let _ = reply.send(Err(Refusal::ConfigChange(error)));
            }
        }
    }

    fn transfer(&mut self, target: NodeId, reply: Reply<Option<NodeId>>) {
        match self.node.transfer_leadership(target) {
            Ok(effects) => {
                self.route(effects, true);
                self.waiting.transfers.push(reply);
            }
            Err(dedalus_raft::TransferError::NotLeader) => {
                let _ = reply.send(Err(Refusal::NotLeader(self.node.leader())));
            }
            Err(error) => {
                let _ = reply.send(Err(Refusal::Transfer(error)));
            }
        }
    }

    /// A synced snapshot covers `index`, so the log may drop entries through it and the applier
    /// may image again.
    fn compact(&mut self, index: LogIndex) {
        if let Ok(effects) = self.node.compact(index) {
            self.route(effects, self.node.is_leader());
        }
        self.io.hand(Applying::Imaged);
    }

    /// Records through `seq`, ending at `index`, are synced: release what waited for them, and
    /// let a leader count its own copy toward commit (§10.2.1).
    fn written(&mut self, seq: u64, index: LogIndex) {
        self.written_seq = seq;
        self.durable = index;
        while let Some((_, held)) = self.held.pop_front_if(|(waits, _)| *waits <= seq) {
            self.send(held);
        }
        if self.node.is_leader() {
            let effects = self.node.disk_write_complete(index);
            self.route(effects, true);
        }
    }

    /// Close every gap once: propose, send early, persist, send late, hand, answer, publish.
    pub(crate) fn turn(&mut self) -> Result<(), RuntimeError> {
        self.propose();
        self.start_reads();
        let early = Outbox::take(&mut self.early);
        self.send(early);
        self.persist()?;
        self.hand();
        self.answer();
        self.io.publish(Status::of(&self.node));
        Ok(())
    }

    fn propose(&mut self) {
        if self.waiting.proposals.is_empty() {
            return;
        }
        let mut commands = Vec::new();
        let mut replies = Vec::new();
        for (command, reply, ticket) in std::mem::take(&mut self.waiting.proposals) {
            if ticket.as_ref().is_some_and(|ticket| !ticket.claim()) {
                continue;
            }
            commands.push(command);
            replies.push((reply, ticket));
        }
        if commands.is_empty() {
            return;
        }
        let was_leader = self.node.is_leader();
        match self.node.propose_batch(commands) {
            Ok((first, effects)) => {
                let term = self.node.term();
                for (index, (reply, ticket)) in (first..).zip(replies) {
                    if let Some(ticket) = ticket {
                        ticket.record_appended(term, index);
                    }
                    self.waits.push((index, term, reply));
                }
                self.route(effects, was_leader);
            }
            Err(error) => {
                for (reply, ticket) in replies {
                    if let Some(ticket) = ticket {
                        ticket.record_refused();
                    }
                    let _ = reply.send(Err(Refusal::Propose(error.clone())));
                }
            }
        }
    }

    fn send(&mut self, outbox: Outbox) {
        let term = self.node.term();
        for to in outbox.snapshots {
            self.io.send_snapshot(to, term);
        }
        for message in outbox.messages {
            self.io.send(message);
        }
    }

    /// Close the persist gap: stage a record and queue it for the WAL writer, which syncs every
    /// record queued behind the one it is writing together. A received snapshot lands before the
    /// record that drops the log (Figure 5.3, step 5). Late messages leave once the record holding
    /// what they promise lands (Figure 3.1, "Updated on stable storage before responding to RPCs").
    fn persist(&mut self) -> Result<(), RuntimeError> {
        if let Some((meta, received)) = &self.install {
            self.io.land(meta, received.file.path())?;
        }
        if self.dirty {
            self.dirty = false;
            let record = self.staged.stage(self.node.persistent())?;
            self.staged_seq += 1;
            self.io.write(self.staged_seq, record, self.staged.persistent());
        }
        let late = Outbox::take(&mut self.late);
        if self.staged_seq == self.written_seq {
            self.send(late);
        } else {
            self.held.push_back((self.staged_seq, late));
        }
        Ok(())
    }

    /// Close the apply gap up to what the WAL holds, waiters first.
    fn hand(&mut self) {
        for (index, term, reply) in self.waits.drain(..) {
            self.io.hand(Applying::Wait(index, term, reply));
        }
        if let Some(above) = self.lost.take() {
            self.io.hand(Applying::Fail(above));
        }
        if let Some((meta, received)) = self.install.take() {
            self.handed = self.handed.max(meta.index);
            self.io.hand(Applying::Install(meta, Box::new(received.state)));
        }
        let through = self.node.commit_index().min(self.durable);
        if through <= self.handed {
            return;
        }
        let entries = self
            .node
            .persistent()
            .log
            .slice(self.handed + 1, through)
            .iter()
            .filter_map(|entry| match &entry.payload {
                EntryPayload::Command(command) => Some((entry.index, entry.term, command.clone())),
                EntryPayload::Config(_) | EntryPayload::Noop => None,
            })
            .collect();
        self.handed = through;
        let meta = self.node.snapshot_meta_at(through);
        let leading = self.node.is_leader();
        self.io.hand(Applying::Apply(Batch { entries, through, meta, leading }));
    }

    fn start_reads(&mut self) {
        for mut waiter in std::mem::take(&mut self.waiting.reads) {
            match self.node.request_read_index() {
                Ok((read, effects)) => {
                    self.route(effects, true);
                    self.waiting.rounds.push((read, waiter));
                }
                // A round in flight began before this read, and a new leader waits for its no-op
                // (§6.4 step 1). Either way the read starts a round of its own on a later turn.
                Err(
                    dedalus_raft::ReadIndexError::ReadInProgress { .. }
                    | dedalus_raft::ReadIndexError::CurrentTermNotCommitted,
                ) => self.waiting.reads.push(waiter),
                Err(dedalus_raft::ReadIndexError::NotLeader { leader_hint }) => {
                    waiter.refuse(leader_hint);
                }
            }
        }
    }

    /// Answer every waiter whose condition now holds. A caller that gave up is dropped.
    fn answer(&mut self) {
        let node = &self.node;
        let leader = node.leader();
        let refused = !node.is_leader();
        let waiting = &mut self.waiting;
        waiting.reads.retain(|waiter| !waiter.is_closed());
        waiting.rounds.retain_mut(|(read, waiter)| {
            if waiter.is_closed() {
                return false;
            }
            if node.read_index_ready(*read) {
                waiter.complete(node);
                return false;
            }
            if refused {
                waiter.refuse(leader);
                return false;
            }
            true
        });
        waiting.commits.retain_mut(|(index, reply)| {
            settle(reply, refused, leader, (node.commit_index() >= *index).then_some(*index))
        });
        waiting.transfers.retain_mut(|reply| {
            settle(reply, false, leader, (!node.is_leader()).then_some(leader))
        });
        waiting.catch_ups.retain_mut(|(learner, commit, reply)| {
            let matched = node.match_index(*learner);
            settle(
                reply,
                matched.is_none(),
                leader,
                matched.is_some_and(|m| m >= *commit).then_some(()),
            )
        });
    }
}

/// Decide a proposal's fate from the leader's confirmed state after `ReadIndex`.
fn proposal_verdict(node: &RaftNode, term: Term, index: LogIndex) -> ProposalVerdict {
    let commit = node.commit_index();
    let log = &node.persistent().log;
    let leader_term = node.term();
    if index > commit {
        // Under ReadIndex the leader has committed an entry of its own term, so every future
        // committed entry past commit has term at least leader_term.
        if term < leader_term {
            return ProposalVerdict::Superseded;
        }
        return ProposalVerdict::Pending;
    }
    let snapshot_index = log.snapshot_index();
    let snapshot_term = log.snapshot_term();
    if index > snapshot_index {
        return if log.term_at(index) == term {
            ProposalVerdict::Committed
        } else {
            ProposalVerdict::Superseded
        };
    }
    if index == snapshot_index {
        return if snapshot_term == term {
            ProposalVerdict::Committed
        } else {
            ProposalVerdict::Superseded
        };
    }
    // Past entries are gone, so only term monotonicity bounds can decide without guessing.
    if term > snapshot_term {
        ProposalVerdict::Superseded
    } else if snapshot_term == 1 && term == 1 {
        ProposalVerdict::Committed
    } else {
        ProposalVerdict::Compacted { snapshot_index, snapshot_term }
    }
}

/// Answer a waiter that is done or refused. Returns whether it still waits.
fn settle<T>(reply: &mut Reply<T>, refused: bool, leader: Option<NodeId>, done: Option<T>) -> bool {
    if reply.is_closed() {
        return false;
    }
    let answer = match (done, refused) {
        (Some(value), _) => Ok(value),
        (None, true) => Err(Refusal::NotLeader(leader)),
        (None, false) => return true,
    };
    let _ = std::mem::replace(reply, closed()).send(answer);
    false
}

/// A reply whose receiver is gone, left behind when a waiter's sender is taken.
fn closed<T>() -> Reply<T> {
    tokio::sync::oneshot::channel().0
}

impl Outbox {
    fn take(outbox: &mut Self) -> Self {
        std::mem::take(outbox)
    }
}

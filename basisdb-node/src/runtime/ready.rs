//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The Ready loop: the one thread that owns a range's Raft state machine and its WAL. Each turn
//! steps every queued input, then closes the persist, send and apply gaps in that order
//! (`spec/15-range-runtime.md`).

use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

use tokio::time::Instant;

use dedalus_raft::raft::{Effects, EntryPayload, Message, Persistent};
use dedalus_raft::{Command, LogIndex, NodeId, RaftNode, SnapshotMeta, Term};

use super::inputs::{Input, Refusal, Reply};
use super::{RuntimeError, Status, TICK_INTERVAL};
use crate::command::KvState;
use crate::store::{Record, Staged};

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
    /// Write one record and sync it. `durable` is the Raft state the WAL holds once it lands.
    fn write(&mut self, record: &Record, durable: &Persistent) -> Result<(), RuntimeError>;
    /// Make `state` the snapshot file and sync it.
    fn land(&mut self, meta: &SnapshotMeta, state: &KvState) -> Result<(), RuntimeError>;
    fn hand(&mut self, applying: Applying);
    fn publish(&mut self, status: Status);
}

/// Messages and snapshot transfers waiting for their turn's step.
#[derive(Default)]
struct Outbox {
    messages: Vec<Message>,
    snapshots: Vec<NodeId>,
}

#[derive(Default)]
struct Waiting {
    proposals: Vec<(Command, Reply<crate::command::KvApplyResult>)>,
    reads: Vec<Reply<()>>,
    rounds: Vec<(dedalus_raft::ReadIndex, Reply<()>)>,
    commits: Vec<(LogIndex, Reply<LogIndex>)>,
    transfers: Vec<Reply<Option<NodeId>>>,
    catch_ups: Vec<(NodeId, LogIndex, Reply<()>)>,
}

pub(crate) struct Ready<I: Io> {
    pub(crate) node: RaftNode,
    pub(crate) staged: Staged,
    pub(crate) io: I,
    early: Outbox,
    late: Outbox,
    /// The node's state is ahead of `staged`.
    dirty: bool,
    /// The last index handed to the applier.
    handed: LogIndex,
    install: Option<(SnapshotMeta, KvState)>,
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
        Self {
            node,
            staged,
            io,
            early: Outbox::default(),
            late: Outbox::default(),
            dirty: false,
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
            if self.stopping {
                self.io.hand(Applying::Stop);
                return Ok(Ended::Stopped);
            }
        }
    }

    /// Step one input. Effects join the outboxes, and requests join the waiters.
    pub(crate) fn input(&mut self, input: Input) {
        match input {
            Input::Propose(command, reply) => self.waiting.proposals.push((command, reply)),
            Input::Message(message) => self.step(message),
            Input::Install(message, state, reply) => self.install(message, *state, reply),
            Input::SnapshotReport(to, outcome) => self.node.report_snapshot(to, outcome),
            Input::ReadIndex(reply) => self.waiting.reads.push(reply),
            Input::Configure(change, reply) => self.configure(&change, reply),
            Input::Transfer(target, reply) => self.transfer(target, reply),
            Input::CaughtUp(learner, reply) => {
                let commit = self.node.commit_index();
                self.waiting.catch_ups.push((learner, commit, reply));
            }
            Input::Applied(index) => self.node.advance(index),
            Input::Compacted(index) => self.compact(index),
            Input::Stop => self.stopping = true,
        }
    }

    pub(crate) fn tick(&mut self) {
        let was_leader = self.node.is_leader();
        let effects = self.node.tick();
        self.route(effects, was_leader);
    }

    /// Whether the node's state is ahead of what the WAL holds.
    #[cfg(test)]
    pub(crate) fn dirty(&self) -> bool {
        self.dirty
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

    fn install(&mut self, message: Message, state: KvState, reply: Reply<()>) {
        let was_leader = self.node.is_leader();
        let mut effects = self.node.step(message);
        if let Some(meta) = effects.install_snapshot.take() {
            self.install = Some((meta, state));
        }
        self.route(effects, was_leader);
        let _ = reply.send(Ok(()));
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

    /// The image writer synced a snapshot through `index`, so the log may drop what it covers
    /// and the applier may image again.
    fn compact(&mut self, index: LogIndex) {
        if let Ok(effects) = self.node.compact(index) {
            self.route(effects, self.node.is_leader());
        }
        self.io.hand(Applying::Imaged);
    }

    /// Close every gap once: propose, send early, persist, send late, hand, answer, publish.
    pub(crate) fn turn(&mut self) -> Result<(), RuntimeError> {
        self.propose();
        self.start_reads();
        let early = Outbox::take(&mut self.early);
        self.send(early);
        self.persist()?;
        let late = Outbox::take(&mut self.late);
        self.send(late);
        self.hand();
        self.answer();
        self.io.publish(Status::of(&self.node));
        Ok(())
    }

    fn propose(&mut self) {
        if self.waiting.proposals.is_empty() {
            return;
        }
        let (commands, replies): (Vec<_>, Vec<_>) =
            std::mem::take(&mut self.waiting.proposals).into_iter().unzip();
        let was_leader = self.node.is_leader();
        match self.node.propose_batch(commands) {
            Ok((first, effects)) => {
                let term = self.node.term();
                self.waits
                    .extend((first..).zip(replies).map(|(index, reply)| (index, term, reply)));
                self.route(effects, was_leader);
            }
            Err(error) => {
                for reply in replies {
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

    /// Close the persist gap. A received snapshot lands before the record that drops the log
    /// (Figure 5.3, step 5), and the leader counts its own copy only once it is written.
    fn persist(&mut self) -> Result<(), RuntimeError> {
        if let Some((meta, state)) = &self.install {
            self.io.land(meta, state)?;
        }
        if !self.dirty {
            return Ok(());
        }
        self.dirty = false;
        let record = self.staged.stage(self.node.persistent())?;
        self.io.write(&record, self.staged.persistent())?;
        if self.node.is_leader() {
            let written = self.node.persistent().log.last_index();
            let effects = self.node.disk_write_complete(written);
            self.route(effects, true);
            let early = Outbox::take(&mut self.early);
            self.send(early);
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
        if let Some((meta, state)) = self.install.take() {
            self.handed = self.handed.max(meta.index);
            self.io.hand(Applying::Install(meta, Box::new(state)));
        }
        let through = self.node.commit_index();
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
        for reply in std::mem::take(&mut self.waiting.reads) {
            match self.node.request_read_index() {
                Ok((read, effects)) => {
                    self.route(effects, true);
                    self.waiting.rounds.push((read, reply));
                }
                // A round in flight began before this read, and a new leader waits for its no-op
                // (§6.4 step 1). Either way the read starts a round of its own on a later turn.
                Err(
                    dedalus_raft::ReadIndexError::ReadInProgress { .. }
                    | dedalus_raft::ReadIndexError::CurrentTermNotCommitted,
                ) => self.waiting.reads.push(reply),
                Err(dedalus_raft::ReadIndexError::NotLeader { leader_hint }) => {
                    let _ = reply.send(Err(Refusal::NotLeader(leader_hint)));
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
        waiting.reads.retain(|reply| !reply.is_closed());
        waiting.rounds.retain_mut(|(read, reply)| {
            settle(reply, refused, leader, node.read_index_ready(*read).then_some(()))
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

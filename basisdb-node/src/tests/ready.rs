//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The Ready loop of three replicas over a simulated disk, network, snapshot transfer and applier.
//! A seeded scheduler delivers, drops, duplicates and reorders messages, lands writes late, ticks,
//! stalls clocks, proposes, reads, compacts and crashes replicas, losing their unwritten records,
//! and every effect a loop has on the world is checked as it happens.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::mpsc;

use anyhow::{Result, bail, ensure};
use dedalus_raft::raft::{InstallSnapshotRequest, Message, Payload, Persistent};
use dedalus_raft::{Command, LogIndex, NodeId, RaftNode, SnapshotMeta, SnapshotOutcome, Term};

use crate::command::KvState;
use crate::config::raft_config;
use crate::incarnation::{MemberId, Slot};
use crate::runtime::{Applying, Input, Io, Ready, Received, Refusal, RuntimeError};
use crate::store::{RaftStore, Record};

const REPLICAS: usize = 3;
const STEPS: usize = 4_000;
const SEEDS: u64 = 24;
/// Ticks in one stall, past the simulated election timeout.
const STALL_TICKS: usize = 25;
/// Entries applied past the last snapshot before a replica snapshots.
const SNAPSHOT_EVERY: LogIndex = 20;

/// A small deterministic generator, so a failing seed replays exactly.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, bound: usize) -> usize {
        usize::try_from(self.next() % bound as u64).unwrap_or(0)
    }
}

/// One effect a replica's loop had, in the order it had it.
#[derive(Debug, Clone)]
enum Effect {
    Writing(Box<Persistent>),
    Sent(Message),
    SnapshotSent(NodeId, Term),
    Landed(LogIndex),
    Waited(LogIndex, Term),
    Failed,
    Applied(Vec<(LogIndex, Term)>, LogIndex),
    Installed(LogIndex),
}

struct SimIo {
    effects: Rc<RefCell<Vec<Effect>>>,
    /// Where each write reports itself synced at once, while the loop runs on its own.
    instant: Option<mpsc::Sender<Input>>,
}

impl Io for SimIo {
    fn send(&mut self, message: Message) {
        self.effects.borrow_mut().push(Effect::Sent(message));
    }

    fn send_snapshot(&mut self, to: NodeId, term: Term) {
        self.effects.borrow_mut().push(Effect::SnapshotSent(to, term));
    }

    fn write(&mut self, _record: Record, durable: &Persistent) {
        self.effects.borrow_mut().push(Effect::Writing(Box::new(durable.clone())));
        if let Some(written) = &self.instant {
            let _ = written.send(Input::Written(durable.log.last_index()));
        }
    }

    fn land(&mut self, meta: &SnapshotMeta, _file: &std::path::Path) -> Result<(), RuntimeError> {
        self.effects.borrow_mut().push(Effect::Landed(meta.index));
        Ok(())
    }

    fn hand(&mut self, applying: Applying) {
        let effect = match applying {
            Applying::Wait(index, term, _) => Effect::Waited(index, term),
            Applying::Fail(_) => Effect::Failed,
            Applying::Apply(batch) => Effect::Applied(
                batch.entries.iter().map(|(index, term, _)| (*index, *term)).collect(),
                batch.through,
            ),
            Applying::Install(meta, _) => Effect::Installed(meta.index),
            Applying::Imaged | Applying::Stop => return,
        };
        self.effects.borrow_mut().push(effect);
    }

    fn publish(&mut self, _status: crate::runtime::Status) {}
}

/// What the checks know of one replica.
#[derive(Default)]
struct Seen {
    durable: Option<Persistent>,
    /// Every vote a landed record held, by term.
    votes: BTreeMap<Term, NodeId>,
    /// The record being written, durable once it lands.
    pending: Option<Persistent>,
    /// The index the snapshot file covers.
    file: LogIndex,
    applied: LogIndex,
    waits: Vec<LogIndex>,
}

impl Seen {
    /// A record is on disk: it is what a restart reads, and its vote stays cast.
    fn land(&mut self, durable: Persistent) {
        if let Some(voted) = durable.voted_for {
            self.votes.insert(durable.term, voted);
        }
        self.durable = Some(durable);
    }
}

struct Replica {
    ready: Ready<SimIo>,
    effects: Rc<RefCell<Vec<Effect>>>,
    seen: Seen,
    /// Whether the replica led when its last turn ended.
    led: bool,
    /// Reads asked of this replica, with the term it was asked in.
    reads: Vec<Read>,
    dir: tempfile::TempDir,
}

type Read = tokio::sync::oneshot::Receiver<Result<(), Refusal>>;

fn node_id(slot: usize) -> NodeId {
    MemberId::first(Slot(u32::try_from(slot).unwrap_or(0))).node()
}

fn slot_of(id: NodeId) -> usize {
    MemberId::from(id).slot().0 as usize
}

fn boot(slot: usize, durable: Option<Persistent>, file: LogIndex) -> Result<Replica> {
    let voters: Vec<NodeId> = (0..REPLICAS).map(node_id).collect();
    let config = raft_config(Slot(u32::try_from(slot)?))
        .with_election_timeout(10, 20)
        .with_heartbeat_interval(3);
    let initial = durable
        .clone()
        .unwrap_or_else(|| RaftNode::new(config.clone(), &voters).persistent().clone());
    let dir = tempfile::tempdir()?;
    let (staged, _wal) = RaftStore::open(dir.path(), initial.clone())?.split();
    let mut node = RaftNode::restore(config, initial);
    node.advance(file);
    let effects = Rc::new(RefCell::new(Vec::new()));
    let ready = Ready::new(node, staged, SimIo { effects: effects.clone(), instant: None });
    let mut seen = Seen { votes: BTreeMap::new(), file, applied: file, ..Seen::default() };
    if let Some(durable) = durable {
        seen.land(durable);
    }
    Ok(Replica { ready, effects, seen, led: false, reads: Vec::new(), dir })
}

/// Check one effect of `slot` against what it has written, landed and applied so far.
fn check(
    slot: usize,
    seen: &mut Seen,
    effect: &Effect,
    log: &mut BTreeMap<LogIndex, Term>,
) -> Result<()> {
    match effect {
        Effect::Writing(durable) => {
            ensure!(
                durable.log.snapshot_index() <= seen.file,
                "replica {slot} dropped log past its snapshot file"
            );
            ensure!(seen.pending.is_none(), "replica {slot} wrote two records at once");
            seen.pending = Some((**durable).clone());
        }
        Effect::Sent(message) => check_ack(slot, seen, message)?,
        Effect::Landed(index) => {
            ensure!(
                *index >= seen.file,
                "replica {slot} landed snapshot {index} over a newer file"
            );
            seen.file = *index;
        }
        Effect::Failed | Effect::SnapshotSent(..) => {}
        Effect::Waited(index, _) => {
            ensure!(
                *index > seen.applied,
                "replica {slot} registered a waiter for applied index {index}"
            );
            seen.waits.push(*index);
        }
        Effect::Applied(entries, through) => {
            let durable = seen.durable.as_ref().map_or(0, |durable| durable.log.last_index());
            ensure!(
                *through <= durable,
                "replica {slot} applied {through} past its WAL's {durable}"
            );
            for (index, term) in entries {
                ensure!(
                    *index > seen.applied,
                    "replica {slot} applied index {index} twice or out of order"
                );
                seen.applied = *index;
                seen.waits.retain(|waited| waited != index);
                if let Some(other) = log.insert(*index, *term).filter(|other| other != term) {
                    bail!("replicas applied terms {other} and {term} at index {index}");
                }
            }
            seen.applied = seen.applied.max(*through);
        }
        Effect::Installed(index) => {
            ensure!(seen.file >= *index, "replica {slot} installed {index} before its file landed");
            seen.applied = seen.applied.max(*index);
        }
    }
    Ok(())
}

/// A follower's ack or vote leaves only once its WAL or snapshot file holds what it acknowledges.
fn check_ack(slot: usize, seen: &Seen, message: &Message) -> Result<()> {
    let durable = seen.durable.as_ref();
    match &message.payload {
        Payload::AppendResponse(response) if response.success => {
            let written = durable.map_or(0, |durable| durable.log.last_index());
            ensure!(
                written >= response.last_log_index,
                "replica {slot} acked index {} with {written} written",
                response.last_log_index
            );
        }
        Payload::VoteResponse(response) if response.granted => {
            // A later term on disk also keeps the vote: the node can never vote again in this one.
            let later = durable.is_some_and(|durable| durable.term > message.term);
            let voted = later || seen.votes.get(&message.term) == Some(&message.to);
            ensure!(
                voted,
                "replica {slot} granted a vote in term {} before writing it",
                message.term
            );
        }
        Payload::InstallSnapshotResponse(response) if response.success => {
            let index = response.last_included_index;
            let written = durable.map_or(0, |durable| durable.log.last_index());
            ensure!(
                seen.file.max(written) >= index,
                "replica {slot} acked snapshot {index} before its file or WAL held it"
            );
        }
        _ => {}
    }
    Ok(())
}

/// Check what a whole turn did against the replica's state once it ended.
fn check_turn(slot: usize, replica: &mut Replica, effects: &[Effect]) -> Result<()> {
    let node = &replica.ready.node;
    for effect in effects {
        if let Effect::Waited(index, term) = effect {
            let logged = node.persistent().log.term_at(*index);
            ensure!(
                logged == *term,
                "replica {slot} waits on ({index}, {term}) for an entry of term {logged}"
            );
        }
    }
    let deposed = replica.led && !node.is_leader();
    let failed = effects.iter().any(|effect| matches!(effect, Effect::Failed));
    ensure!(!deposed || failed, "replica {slot} lost leadership and kept its proposals waiting");
    replica.led = node.is_leader();
    let committed_now = node.persistent().log.term_at(node.commit_index()) == node.term();
    let mut kept = Vec::new();
    for mut read in replica.reads.drain(..) {
        match read.try_recv() {
            Ok(Ok(())) => ensure!(
                node.is_leader() && committed_now,
                "replica {slot} served a read before committing an entry of its term"
            ),
            Ok(Err(_)) => {
                ensure!(!node.is_leader(), "replica {slot} refused a read while it leads");
            }
            Err(_) => kept.push(read),
        }
    }
    replica.reads = kept;
    Ok(())
}

struct Cluster {
    replicas: Vec<Option<Replica>>,
    network: Vec<Message>,
    /// Every applied `(index, term)`, which all replicas must agree on.
    log: BTreeMap<LogIndex, Term>,
    rng: Rng,
    proposals: u64,
    installs: usize,
}

impl Cluster {
    fn new(seed: u64) -> Result<Self> {
        let replicas =
            (0..REPLICAS).map(|slot| boot(slot, None, 0).map(Some)).collect::<Result<_>>()?;
        Ok(Self {
            replicas,
            network: Vec::new(),
            log: BTreeMap::new(),
            rng: Rng(seed | 1),
            proposals: 0,
            installs: 0,
        })
    }

    /// Run a turn on `slot`, then check and route what it did.
    fn turn(&mut self, slot: usize) -> Result<()> {
        let Some(replica) = self.replicas[slot].as_mut() else { return Ok(()) };
        replica.ready.turn()?;
        self.observe(slot)
    }

    /// Check and route what `slot` did since it was last observed.
    fn observe(&mut self, slot: usize) -> Result<()> {
        let Some(replica) = self.replicas[slot].as_mut() else { return Ok(()) };
        let effects: Vec<Effect> = replica.effects.borrow_mut().drain(..).collect();
        check_turn(slot, replica, &effects)?;
        let mut applied = None;
        for effect in &effects {
            check(slot, &mut replica.seen, effect, &mut self.log)?;
            if replica.ready.io.instant.is_some()
                && let Some(durable) = replica.seen.pending.take()
            {
                replica.seen.land(durable);
            }
            match effect {
                Effect::Sent(message) => self.network.push(message.clone()),
                Effect::SnapshotSent(to, term) => {
                    let meta = replica.ready.node.snapshot_meta_at(replica.seen.file);
                    let payload = Payload::InstallSnapshotRequest(InstallSnapshotRequest { meta });
                    self.network.push(Message {
                        from: node_id(slot),
                        to: *to,
                        term: *term,
                        payload,
                    });
                }
                Effect::Installed(_) => self.installs += 1,
                Effect::Applied(_, through) => applied = Some(*through),
                _ => {}
            }
        }
        if let Some(through) = applied {
            replica.ready.input(Input::Applied(through));
        }
        Ok(())
    }

    fn step(&mut self) -> Result<()> {
        // Per mille: a crash every few hundred steps leaves room for elections to finish.
        match self.rng.below(1000) {
            0..=349 => self.deliver(),
            350..=499 => self.land(),
            500..=699 => {
                let slot = self.rng.below(REPLICAS);
                if let Some(replica) = self.replicas[slot].as_mut() {
                    replica.ready.tick();
                }
                self.turn(slot)
            }
            700..=799 => self.propose(),
            800..=849 => self.read(),
            850..=899 => self.compact(),
            900..=949 => {
                let at = self.rng.below(self.network.len().max(1));
                if at >= self.network.len() {
                    return Ok(());
                }
                let lost = self.network.swap_remove(at);
                self.report(&lost, SnapshotOutcome::Failed)
            }
            950..=989 => {
                if let Some(message) = self.network.last().cloned() {
                    self.network.push(message);
                }
                Ok(())
            }
            990..=994 => self.stall(),
            _ => self.crash(),
        }
    }

    fn deliver(&mut self) -> Result<()> {
        if self.network.is_empty() {
            return Ok(());
        }
        let message = self.network.swap_remove(self.rng.below(self.network.len()));
        let slot = slot_of(message.to);
        let Some(replica) = self.replicas[slot].as_mut() else { return Ok(()) };
        if !matches!(message.payload, Payload::InstallSnapshotRequest(_)) {
            replica.ready.input(Input::Message(message));
            return self.turn(slot);
        }
        let (reply, _answer) = tokio::sync::oneshot::channel();
        let file = crate::snapshot::Incoming::new(replica.dir.path(), self.proposals);
        let received = Received { message: message.clone(), state: KvState::new(), file };
        replica.ready.input(Input::Install(Box::new(received), reply));
        self.turn(slot)?;
        self.report(&message, SnapshotOutcome::Delivered)
    }

    /// Tell a snapshot's sender how its transfer ended, as the transport does.
    fn report(&mut self, message: &Message, outcome: SnapshotOutcome) -> Result<()> {
        if !matches!(message.payload, Payload::InstallSnapshotRequest(_)) {
            return Ok(());
        }
        let slot = slot_of(message.from);
        let Some(replica) = self.replicas[slot].as_mut() else { return Ok(()) };
        replica.ready.input(Input::SnapshotReport(message.to, outcome));
        self.turn(slot)
    }

    /// Tick a replica through a whole election timeout at once, as a clock that stalled and
    /// resumed does, so leaders lose leadership without crashing.
    fn stall(&mut self) -> Result<()> {
        let slot = self.rng.below(REPLICAS);
        let Some(replica) = self.replicas[slot].as_mut() else { return Ok(()) };
        for _ in 0..STALL_TICKS {
            replica.ready.tick();
        }
        self.turn(slot)
    }

    /// Finish one replica's write: the record is durable, and the loop hears so.
    fn land(&mut self) -> Result<()> {
        let slot = self.rng.below(REPLICAS);
        let Some(replica) = self.replicas[slot].as_mut() else { return Ok(()) };
        let Some(durable) = replica.seen.pending.take() else { return Ok(()) };
        replica.ready.input(Input::Written(durable.log.last_index()));
        replica.seen.land(durable);
        self.turn(slot)
    }

    fn propose(&mut self) -> Result<()> {
        let leader = self.replicas.iter().position(|replica| {
            replica.as_ref().is_some_and(|replica| replica.ready.node.is_leader())
        });
        let Some(slot) = leader else { return Ok(()) };
        self.proposals += 1;
        let command = Command(self.proposals.to_le_bytes().to_vec());
        let (reply, _answer) = tokio::sync::oneshot::channel();
        if let Some(replica) = self.replicas[slot].as_mut() {
            replica.ready.input(Input::Propose(command, reply));
        }
        self.turn(slot)
    }

    fn read(&mut self) -> Result<()> {
        let slot = self.rng.below(REPLICAS);
        let Some(replica) = self.replicas[slot].as_mut() else { return Ok(()) };
        let (reply, answer) = tokio::sync::oneshot::channel();
        replica.reads.push(answer);
        replica.ready.input(Input::ReadIndex(reply));
        self.turn(slot)
    }

    /// Snapshot a replica far enough past its last one: the file lands, then the log may drop it.
    fn compact(&mut self) -> Result<()> {
        let slot = self.rng.below(REPLICAS);
        let Some(replica) = self.replicas[slot].as_mut() else { return Ok(()) };
        let applied = replica.seen.applied;
        if applied < replica.seen.file + SNAPSHOT_EVERY {
            return Ok(());
        }
        replica.seen.file = applied;
        replica.ready.input(Input::Compacted(applied));
        self.turn(slot)
    }

    /// Restart a replica from what its WAL and snapshot file hold, losing everything else.
    fn crash(&mut self) -> Result<()> {
        let slot = self.rng.below(REPLICAS);
        let Some(replica) = self.replicas[slot].take() else { return Ok(()) };
        let file = replica.seen.file;
        let durable = replica.seen.durable;
        let (lost, kept) = std::mem::take(&mut self.network)
            .into_iter()
            .partition(|message| slot_of(message.to) == slot);
        self.network = kept;
        self.replicas[slot] = Some(boot(slot, durable, file)?);
        lost.iter().try_for_each(|message: &Message| self.report(message, SnapshotOutcome::Failed))
    }

    /// Stop every replica through its loop: the turn finishes, so nothing staged is left unwritten.
    fn stop(&mut self) -> Result<()> {
        for slot in 0..REPLICAS {
            let Some(replica) = self.replicas[slot].as_mut() else { continue };
            let (inputs, stop) = mpsc::channel();
            let (pending, kept) = std::mem::take(&mut self.network)
                .into_iter()
                .partition(|message| slot_of(message.to) == slot);
            self.network = kept;
            // A snapshot transfer arrives only through `Install`, never as a plain message.
            let messages = pending
                .into_iter()
                .filter(|message| !matches!(message.payload, Payload::InstallSnapshotRequest(_)));
            for message in messages {
                inputs.send(Input::Message(message))?;
            }
            if let Some(durable) = replica.seen.pending.take() {
                inputs.send(Input::Written(durable.log.last_index()))?;
                replica.seen.land(durable);
            }
            inputs.send(Input::Stop)?;
            replica.ready.io.instant = Some(inputs);
            replica.ready.run(&stop, &|| false)?;
            self.observe(slot)?;
            let Some(replica) = self.replicas[slot].as_ref() else { continue };
            ensure!(replica.ready.idle(), "replica {slot} stopped with state it never wrote");
            let durable =
                replica.seen.durable.as_ref().map_or(0, |durable| durable.log.last_index());
            let staged = replica.ready.node.persistent().log.last_index();
            ensure!(
                durable == staged,
                "replica {slot} stopped at {durable} with {staged} in its log"
            );
        }
        Ok(())
    }
}

/// The invariant: under any order of delivery, loss, duplication, late writes, ticks, stalls,
/// proposals, reads, snapshots and crashes, a follower acks or votes only for what its WAL or
/// snapshot file holds while the leader may send first, one record is written at a time, every replica applies in log order, each index once and never past its WAL,
/// all replicas apply the same term at each index, a waiter is registered before its entry
/// applies and names that entry's own (index, term), a deposed leader fails its waiters in the
/// turn it loses leadership, a read is served only once the leader commits an entry of its term
/// and is refused only by a non-leader, the WAL never drops entries the snapshot file lacks, a
/// snapshot file never goes backwards, and a stop through the loop leaves nothing unwritten.
/// The witness is 24 seeds of 4,000 scheduled steps on three replicas, each effect checked as it
/// happens, with entries committing in every seed and snapshots installed in some.
#[test]
fn invariant_ready_loop_keeps_persist_send_apply_order() -> Result<()> {
    let mut installs = 0;
    for seed in 1..=SEEDS {
        let mut cluster = Cluster::new(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15))?;
        for step in 0..STEPS {
            cluster.step().map_err(|error| anyhow::anyhow!("seed {seed}, step {step}: {error}"))?;
        }
        cluster.stop()?;
        ensure!(!cluster.log.is_empty(), "seed {seed} committed no entry");
        installs += cluster.installs;
    }
    ensure!(installs > 0, "no seed installed a snapshot");
    Ok(())
}

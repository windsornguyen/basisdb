//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The Ready loop of three replicas over a simulated disk, network, snapshot transfer and applier.
//! A seeded scheduler delivers, drops, duplicates and reorders messages, lands writes late, ticks,
//! stalls clocks, proposes, reads, compacts and crashes replicas, losing their unwritten records,
//! and every effect a loop has on the world is checked as it happens.

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::rc::Rc;
use std::sync::mpsc;

use anyhow::{Result, ensure};
use dedalus_raft::raft::{InstallSnapshotRequest, Message, Payload, Persistent};
use dedalus_raft::{Command, LogIndex, NodeId, RaftNode, SnapshotMeta, SnapshotOutcome, Term};

use crate::command::KvState;
use crate::config::raft_config;
use crate::incarnation::{MemberId, Slot};
use crate::runtime::{Applying, Input, Io, Ready, Received, Refusal, RuntimeError};
use basisdb_wal::WalOptions;

use crate::store::{RaftStore, RaftWal, Record};

mod rules;

use rules::{Seen, check, check_recovery, check_turn};

const REPLICAS: usize = 3;
const STEPS: usize = 4_000;
const SEEDS: u64 = 24;
/// Ticks in one stall, past the simulated election timeout.
const STALL_TICKS: usize = 25;
/// Entries applied past the last snapshot before a replica snapshots.
const SNAPSHOT_EVERY: LogIndex = 20;
/// How far behind what it applied a snapshot may be, at most.
const IMAGE_LAG: usize = 10;
/// WAL segments small enough that compactions delete some in every seed.
const SEGMENT_BYTES: u64 = 8 * 1024;
/// Entries one append carries at most, and the bytes of each command, so the entries a snapshot
/// leaves behind often straddle a segment boundary.
const MAX_ENTRIES_PER_APPEND: u64 = 8;
const COMMAND_BYTES: usize = 96;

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
    Writing(u64, Box<Persistent>),
    Sent(Message),
    SnapshotSent(NodeId, Term),
    Landed(LogIndex),
    Waited(LogIndex, Term),
    Failed,
    Applied(Vec<(LogIndex, Term)>, LogIndex),
    Installed(LogIndex),
    /// The WAL refused a write.
    Broken(String),
}

struct SimIo {
    effects: Rc<RefCell<Vec<Effect>>>,
    /// Where each write reports itself synced at once, while the loop runs on its own.
    instant: Option<mpsc::Sender<Input>>,
    /// The replica's real WAL, which queued records reach only when the scheduler lands them.
    wal: RaftWal,
    queue: VecDeque<Record>,
}

impl SimIo {
    /// Write and sync the oldest `count` queued records as one group commit.
    fn sync(&mut self, count: usize) -> Result<()> {
        let records: Vec<Record> = self.queue.drain(..count.min(self.queue.len())).collect();
        Ok(self.wal.write_all(&records)?)
    }
}

impl Io for SimIo {
    fn send(&mut self, message: Message) {
        self.effects.borrow_mut().push(Effect::Sent(message));
    }

    fn send_snapshot(&mut self, to: NodeId, term: Term) {
        self.effects.borrow_mut().push(Effect::SnapshotSent(to, term));
    }

    fn write(&mut self, seq: u64, record: Record, durable: &Persistent) {
        self.effects.borrow_mut().push(Effect::Writing(seq, Box::new(durable.clone())));
        self.queue.push_back(record);
        if let Some(written) = self.instant.clone() {
            let queued = self.queue.len();
            if let Err(error) = self.sync(queued) {
                self.effects.borrow_mut().push(Effect::Broken(error.to_string()));
            }
            let _ = written.send(Input::Written(seq, durable.log.last_index()));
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
            Applying::Imaged
            | Applying::RunWritten(..)
            | Applying::RunsCompacted(..)
            | Applying::Stop => return,
        };
        self.effects.borrow_mut().push(effect);
    }

    fn publish(&mut self, _status: crate::runtime::Status) {}
}

struct Replica {
    ready: Ready<SimIo>,
    effects: Rc<RefCell<Vec<Effect>>>,
    seen: Seen,
    /// Whether the replica led when its last turn ended.
    led: bool,
    /// Reads asked of this replica, with the term it was asked in.
    reads: Vec<Read>,
}

type Read = tokio::sync::oneshot::Receiver<Result<(), Refusal>>;

fn node_id(slot: usize) -> NodeId {
    MemberId::first(Slot(u32::try_from(slot).unwrap_or(0))).node()
}

fn slot_of(id: NodeId) -> usize {
    MemberId::from(id).slot().0 as usize
}

/// Start a replica from what its WAL and snapshot file hold. After a crash, what the WAL
/// recovers must be what its last landed record left.
fn boot(slot: usize, dir: &Path, file: LogIndex, landed: Option<&Persistent>) -> Result<Replica> {
    let voters: Vec<NodeId> = (0..REPLICAS).map(node_id).collect();
    let mut config = raft_config(Slot(u32::try_from(slot)?))
        .with_election_timeout(10, 20)
        .with_heartbeat_interval(3);
    // Short appends keep each WAL record far smaller than a segment.
    config.max_entries_per_msg = MAX_ENTRIES_PER_APPEND;
    let initial = RaftNode::new(config.clone(), &voters).persistent().clone();
    let options = WalOptions { segment_size: SEGMENT_BYTES, ..WalOptions::default() };
    let (staged, wal) = RaftStore::open_with(&dir.join("raft"), initial, options)?.split();
    let recovered = staged.persistent().clone();
    if let Some(landed) = landed {
        check_recovery(slot, &recovered, landed)?;
    }
    let mut node = RaftNode::restore(config, recovered.clone());
    node.advance(file);
    let effects = Rc::new(RefCell::new(Vec::new()));
    let io = SimIo { effects: effects.clone(), instant: None, wal, queue: VecDeque::new() };
    let ready = Ready::new(node, staged, io);
    let mut seen = Seen { votes: BTreeMap::new(), file, applied: file, ..Seen::default() };
    seen.land(recovered);
    Ok(Replica { ready, effects, seen, led: false, reads: Vec::new() })
}

struct Cluster {
    replicas: Vec<Option<Replica>>,
    /// Each replica's data directory, which outlives its crashes.
    dirs: Vec<tempfile::TempDir>,
    network: Vec<Message>,
    /// Every applied `(index, term)`, which all replicas must agree on.
    log: BTreeMap<LogIndex, Term>,
    rng: Rng,
    proposals: u64,
    installs: usize,
}

impl Cluster {
    fn new(seed: u64) -> Result<Self> {
        let dirs = (0..REPLICAS).map(|_| tempfile::tempdir()).collect::<Result<Vec<_>, _>>()?;
        let replicas = (0..REPLICAS)
            .map(|slot| boot(slot, dirs[slot].path(), 0, None).map(Some))
            .collect::<Result<_>>()?;
        Ok(Self {
            replicas,
            dirs,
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
            if replica.ready.io.instant.is_some() {
                replica.seen.land_all();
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
        let file = crate::snapshot::Incoming::new(self.dirs[slot].path(), self.proposals);
        let received = Received { message: message.clone(), state: KvState::new(), file };
        replica.ready.input(Input::Install(Box::new(received)));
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

    /// Finish some of one replica's queued writes, oldest first, as one sync: those records are
    /// durable, and the loop hears so.
    fn land(&mut self) -> Result<()> {
        let slot = self.rng.below(REPLICAS);
        let queued = self.replicas[slot].as_ref().map_or(0, |replica| replica.seen.pending.len());
        if queued == 0 {
            return Ok(());
        }
        let synced = 1 + self.rng.below(queued);
        let restart = self.rng.below(2) == 0;
        let Some(replica) = self.replicas[slot].as_mut() else { return Ok(()) };
        replica.ready.io.sync(synced)?;
        let before =
            replica.seen.durable.as_ref().map_or(0, |durable| durable.log.snapshot_index());
        for _ in 0..synced {
            replica.seen.land_next();
        }
        let after = replica.seen.durable.as_ref().map_or(0, |durable| durable.log.snapshot_index());
        // A compaction just deleted segments, so read back what the WAL kept half the time.
        if after > before && restart {
            return self.restart(slot);
        }
        if let Some(durable) = &replica.seen.durable {
            replica.ready.input(Input::Written(replica.seen.landed, durable.log.last_index()));
        }
        self.turn(slot)
    }

    fn propose(&mut self) -> Result<()> {
        let leader = self.replicas.iter().position(|replica| {
            replica.as_ref().is_some_and(|replica| replica.ready.node.is_leader())
        });
        let Some(slot) = leader else { return Ok(()) };
        self.proposals += 1;
        let mut command = self.proposals.to_le_bytes().to_vec();
        command.resize(COMMAND_BYTES, 0);
        let command = Command(command);
        let (reply, _answer) = tokio::sync::oneshot::channel();
        if let Some(replica) = self.replicas[slot].as_mut() {
            replica.ready.input(Input::Propose(command, reply, None));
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

    /// Snapshot a replica far enough past its last one. The image covers an index a little
    /// behind what it applied, as one taken while later entries kept applying, so the WAL holds
    /// entries past the snapshot that were written before the compaction. The file lands, then
    /// the log may drop what it covers.
    fn compact(&mut self) -> Result<()> {
        let slot = self.rng.below(REPLICAS);
        let lag = LogIndex::try_from(self.rng.below(IMAGE_LAG))?;
        let Some(replica) = self.replicas[slot].as_mut() else { return Ok(()) };
        let applied = replica.seen.applied;
        if applied < replica.seen.file + SNAPSHOT_EVERY {
            return Ok(());
        }
        let index = applied - lag;
        replica.seen.file = index;
        replica.ready.input(Input::Compacted(index));
        self.turn(slot)
    }

    /// Restart a replica from what its WAL and snapshot file hold, losing everything else.
    fn crash(&mut self) -> Result<()> {
        let slot = self.rng.below(REPLICAS);
        self.restart(slot)
    }

    fn restart(&mut self, slot: usize) -> Result<()> {
        let Some(replica) = self.replicas[slot].take() else { return Ok(()) };
        let file = replica.seen.file;
        let landed = replica.seen.durable.clone();
        drop(replica);
        let (lost, kept) = std::mem::take(&mut self.network)
            .into_iter()
            .partition(|message| slot_of(message.to) == slot);
        self.network = kept;
        self.replicas[slot] = Some(boot(slot, self.dirs[slot].path(), file, landed.as_ref())?);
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
            if !replica.seen.pending.is_empty() {
                let queued = replica.ready.io.queue.len();
                replica.ready.io.sync(queued)?;
                replica.seen.land_all();
                let index =
                    replica.seen.durable.as_ref().map_or(0, |durable| durable.log.last_index());
                inputs.send(Input::Written(replica.seen.landed, index))?;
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
/// snapshot file holds while the leader may send first, records are queued in order, every
/// replica applies in log order, each index once and never past its WAL, all replicas apply the
/// same term at each index, a waiter is registered before its entry applies and names that
/// entry's own (index, term), a deposed leader fails its waiters in the turn it loses leadership,
/// a read is served only once the leader commits an entry of its term and is refused only by a
/// non-leader, the WAL never drops entries the snapshot file lacks, a snapshot file never goes
/// backwards, and a stop through the loop leaves nothing unwritten. The witness is 24 seeds of
/// 4,000 scheduled steps on three replicas, each effect checked as it happens, with entries
/// committing in every seed and snapshots installed in some.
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

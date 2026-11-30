//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! The rules every simulated effect is checked against, each the invariant a mutant breaks.

use std::collections::{BTreeMap, VecDeque};

use anyhow::{Result, bail, ensure};
use dedalus_raft::raft::{Message, Payload, Persistent};
use dedalus_raft::{LogIndex, NodeId, Term};

use super::{Effect, Replica};

/// What the checks know of one replica.
#[derive(Default)]
pub(super) struct Seen {
    pub(super) durable: Option<Persistent>,
    /// Every vote a landed record held, by term.
    pub(super) votes: BTreeMap<Term, NodeId>,
    /// Records queued for the WAL writer by sequence number, each durable once it lands.
    pub(super) pending: VecDeque<(u64, Persistent)>,
    /// The sequence numbers of the last record queued and the last one landed.
    pub(super) queued: u64,
    pub(super) landed: u64,
    /// The index the snapshot file covers.
    pub(super) file: LogIndex,
    pub(super) applied: LogIndex,
    pub(super) waits: Vec<LogIndex>,
}

impl Seen {
    /// A record is on disk: it is what a restart reads, and its vote stays cast.
    pub(super) fn land(&mut self, durable: Persistent) {
        if let Some(voted) = durable.voted_for {
            self.votes.insert(durable.term, voted);
        }
        self.durable = Some(durable);
    }

    /// The oldest queued record lands.
    pub(super) fn land_next(&mut self) {
        if let Some((seq, durable)) = self.pending.pop_front() {
            self.landed = seq;
            self.land(durable);
        }
    }

    pub(super) fn land_all(&mut self) {
        while !self.pending.is_empty() {
            self.land_next();
        }
    }
}

/// Check one effect of `slot` against what it has written, landed and applied so far.
pub(super) fn check(
    slot: usize,
    seen: &mut Seen,
    effect: &Effect,
    log: &mut BTreeMap<LogIndex, Term>,
) -> Result<()> {
    match effect {
        Effect::Writing(seq, durable) => {
            ensure!(
                durable.log.snapshot_index() <= seen.file,
                "replica {slot} dropped log past its snapshot file"
            );
            ensure!(*seq == seen.queued + 1, "replica {slot} queued record {seq} out of order");
            seen.queued = *seq;
            seen.pending.push_back((*seq, (**durable).clone()));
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
        Effect::Broken(error) => bail!("replica {slot}'s WAL refused a write: {error}"),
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
pub(super) fn check_turn(slot: usize, replica: &mut Replica, effects: &[Effect]) -> Result<()> {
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

/// What a restarted replica's WAL recovers is what its last landed record left: the same hard
/// state, the same snapshot and the same entries after it, however many segments compactions
/// deleted.
pub(super) fn check_recovery(
    slot: usize,
    recovered: &Persistent,
    landed: &Persistent,
) -> Result<()> {
    let shape = |state: &Persistent| {
        let (log, after) = (&state.log, state.log.snapshot_index() + 1);
        let entries: Vec<(LogIndex, Term)> = log
            .slice(after, log.last_index())
            .iter()
            .map(|entry| (entry.index, entry.term))
            .collect();
        (state.term, state.voted_for, log.snapshot_index(), log.snapshot_term(), entries)
    };
    ensure!(
        shape(recovered) == shape(landed),
        "replica {slot} recovered {:?} from a WAL whose last record left {:?}",
        shape(recovered),
        shape(landed)
    );
    Ok(())
}

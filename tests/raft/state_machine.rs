//! Generated network schedules for a three-voter Raft group.

use std::collections::BTreeMap;

use proptest::prelude::*;
use proptest::strategy::ValueTree;
use proptest::test_runner::{TestCaseError, TestCaseResult, TestRunner};

use basisdb_raft::raft::{Config, Entry, EntryPayload, Message, RaftNode};
use basisdb_raft::{Command, LogIndex, NodeId, ProposeError, Term};

const VOTERS: [NodeId; 3] = [NodeId(0), NodeId(1), NodeId(2)];

#[derive(Debug, Clone, Copy)]
enum Action {
    Tick(usize),
    Deliver(usize),
    Drop(usize),
    Propose(usize),
}

fn schedules() -> impl Strategy<Value = Vec<Action>> {
    let action = prop_oneof![
        4 => (0..VOTERS.len()).prop_map(Action::Tick),
        9 => any::<u16>().prop_map(|slot| Action::Deliver(usize::from(slot))),
        1 => any::<u16>().prop_map(|slot| Action::Drop(usize::from(slot))),
        3 => (0..VOTERS.len()).prop_map(Action::Propose),
    ];
    prop::collection::vec(action, 100..200)
}

struct RaftCluster {
    nodes: [RaftNode; VOTERS.len()],
    pending: Vec<Message>,
    elected: BTreeMap<Term, NodeId>,
    committed: BTreeMap<LogIndex, (Term, Vec<u8>)>,
}

impl RaftCluster {
    fn new() -> Self {
        let nodes = VOTERS.map(|id| {
            let config = Config::new(id)
                .with_prevote(false)
                .with_parallel_disk_write(false)
                .with_election_timeout(5, 10)
                .with_heartbeat_interval(3);
            RaftNode::new(config, &VOTERS)
        });
        Self { nodes, pending: Vec::new(), elected: BTreeMap::new(), committed: BTreeMap::new() }
    }

    fn tick(&mut self, replica: usize) {
        self.pending.extend(self.nodes[replica].tick().messages);
    }

    fn deliver(&mut self, message: Message) -> TestCaseResult {
        let node = self.nodes.iter_mut().find(|node| node.id() == message.to).ok_or_else(|| {
            TestCaseError::fail(format!("message sent to unknown node {}", message.to))
        })?;
        self.pending.extend(node.step(message).messages);
        Ok(())
    }

    fn step(&mut self, action: Action, sequence: usize) -> TestCaseResult {
        match action {
            Action::Tick(replica) => self.tick(replica),
            Action::Deliver(slot) if !self.pending.is_empty() => {
                // Resolve the slot against the live queue so every shrunk schedule remains valid.
                let message = self.pending.swap_remove(slot % self.pending.len());
                self.deliver(message)?;
            }
            Action::Drop(slot) if !self.pending.is_empty() => {
                self.pending.swap_remove(slot % self.pending.len());
            }
            Action::Propose(replica) => {
                let command = Command(sequence.to_le_bytes().to_vec());
                match self.nodes[replica].propose(command) {
                    Ok((_, effects)) => self.pending.extend(effects.messages),
                    Err(ProposeError::NotLeader { .. }) => {}
                    Err(error) => return Err(TestCaseError::fail(error.to_string())),
                }
            }
            Action::Deliver(_) | Action::Drop(_) => {}
        }
        self.check_safety()
    }

    fn check_safety(&mut self) -> TestCaseResult {
        for node in &self.nodes {
            let id = node.id();
            if node.is_leader() {
                let elected = self.elected.entry(node.term()).or_insert(id);
                prop_assert_eq!(*elected, id, "election safety in term {}", node.term());
            }

            let commit_index = node.commit_index();
            prop_assert!(commit_index <= node.persistent().log.last_index());
            for entry in node.committed() {
                let value = (entry.term, entry.command.0);
                let committed = self.committed.entry(entry.index).or_insert_with(|| value.clone());
                prop_assert_eq!(committed, &value, "state machine safety at index {}", entry.index);
            }
        }

        for (replica, left) in self.nodes.iter().enumerate() {
            let left = &left.persistent().log;
            for right in &self.nodes[replica + 1..] {
                let right = &right.persistent().log;
                let end = left.last_index().min(right.last_index());
                let left_prefix = left.slice(1, end);
                let right_prefix = right.slice(1, end);
                for (index, (left, right)) in left_prefix.iter().zip(right_prefix).enumerate().rev()
                {
                    if left.term == right.term {
                        prop_assert!(
                            left_prefix[..=index]
                                .iter()
                                .zip(&right_prefix[..=index])
                                .all(|(left, right)| same_command_entry(left, right)),
                            "log matching at index {} in term {}",
                            left.index,
                            left.term
                        );
                        break;
                    }
                }
            }
        }
        Ok(())
    }
}

fn same_command_entry(left: &Entry, right: &Entry) -> bool {
    match (&left.payload, &right.payload) {
        (EntryPayload::Command(left_command), EntryPayload::Command(right_command)) => {
            left.index == right.index
                && left.term == right.term
                && left_command.0 == right_command.0
        }
        _ => false,
    }
}

proptest! {
    #[test]
    fn invariant_raft_safety_under_network_schedules(schedule in schedules()) {
        let mut cluster = RaftCluster::new();
        for (sequence, action) in schedule.into_iter().enumerate() {
            cluster.step(action, sequence)?;
        }
    }
}

#[test]
fn generated_schedules_reach_replication() -> TestCaseResult {
    let strategy = schedules();
    let mut runner = TestRunner::deterministic();
    for _ in 0..64 {
        let mut cluster = RaftCluster::new();
        for (sequence, action) in strategy
            .new_tree(&mut runner)
            .map_err(TestCaseError::fail)?
            .current()
            .into_iter()
            .enumerate()
        {
            cluster.step(action, sequence)?;
        }
        if cluster.nodes.iter().filter(|node| node.committed().next().is_some()).count() >= 2 {
            return Ok(());
        }
    }
    Err(TestCaseError::fail("generated schedules never committed a command on multiple nodes"))
}

#[test]
fn cluster_elects_leader() -> TestCaseResult {
    let mut cluster = RaftCluster::new();
    for _ in 0..100 {
        for replica in 0..VOTERS.len() {
            cluster.tick(replica);
        }
        while let Some(message) = cluster.pending.pop() {
            cluster.deliver(message)?;
        }
    }
    prop_assert!(cluster.nodes.iter().any(RaftNode::is_leader));
    Ok(())
}

#[test]
fn rapid_ticks_maintain_election_safety() -> TestCaseResult {
    let mut cluster = RaftCluster::new();
    for _ in 0..500 {
        for replica in 0..VOTERS.len() {
            cluster.tick(replica);
        }
        for _ in 0..cluster.pending.len() / 2 {
            let message = cluster.pending.remove(0);
            cluster.deliver(message)?;
        }
        cluster.check_safety()?;
    }
    Ok(())
}

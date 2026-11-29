//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//
//! Restarts inside a lease, and the lone campaign that follows them.

use hegel::TestCase;
use hegel::generators as gs;

use basisdb_raft::NodeId;
use basisdb_raft::raft::{Message, Payload, RaftNode};

use super::{Cluster, NODES, config, node_id};

impl Cluster {
    /// Crash followers that acknowledged a lease round and restore them
    /// before a minimum election timeout passes, then let another node whose
    /// log is as current campaign at once, its campaign reaching them before
    /// the leader's next contact does. In four voters a candidate needs two
    /// such votes. The campaigner's clock runs ahead alone, so it restarts
    /// afterwards, which leaves it no skewed clock to vote by.
    pub(super) fn restart_acked_and_campaign(&mut self, tc: &TestCase) {
        let window = config(node_id(0), self.read_only).election_timeout;
        let clock = self.clock;
        let restarted: Vec<usize> = (0..NODES)
            .filter(|&at| self.nodes[at].as_ref().is_some_and(RaftNode::is_follower))
            .filter(|&at| self.lease_acks[at].is_some_and(|tick| clock - tick < window.0))
            .filter(|_| tc.draw(gs::booleans()))
            .collect();
        tc.assume(!restarted.is_empty());
        let current = |node: &RaftNode| {
            let log = &node.persistent().log;
            (log.last_term(), log.last_index())
        };
        let floor = restarted.iter().filter_map(|&at| self.nodes[at].as_ref().map(current)).max();
        let campaigners: Vec<usize> = (0..NODES)
            .filter(|at| !restarted.contains(at))
            .filter(|&at| {
                self.nodes[at]
                    .as_ref()
                    .is_some_and(|node| !node.is_leader() && Some(current(node)) >= floor)
            })
            .collect();
        let candidate = Self::draw_from(tc, &campaigners);

        for &at in &restarted {
            self.crash_node(at);
            self.restart_node(at);
        }
        self.check();
        self.campaign(candidate, window.1);
        self.crash_node(candidate);
        self.restart_node(candidate);
        self.check();
    }

    /// Tick one node alone until it asks for votes, at most `ticks` times,
    /// then deliver its vote requests and their answers ahead of other
    /// traffic. Requests to it stay in flight, since its clock is skewed.
    fn campaign(&mut self, index: usize, ticks: u64) {
        let id = node_id(index);
        for _ in 0..=ticks {
            let Some(node) = self.nodes[index].as_mut() else { return };
            let effects = node.tick();
            let asked = effects.messages.iter().any(|message| Self::campaigns(id, message));
            self.absorb(index, effects);
            if asked {
                break;
            }
        }
        while let Some(at) = self.network.iter().position(|message| Self::campaigns(id, message)) {
            let message = self.network.swap_remove(at);
            let to = (message.to.0 - 1) as usize;
            let Some(node) = self.nodes[to].as_mut() else { continue };
            let effects = node.step(message);
            self.absorb(to, effects);
        }
    }

    /// Whether the message is a vote request from `id` or an answer to one.
    fn campaigns(id: NodeId, message: &Message) -> bool {
        match message.payload {
            Payload::PreVoteRequest(_) | Payload::VoteRequest(_) => message.from == id,
            Payload::PreVoteResponse(_) | Payload::VoteResponse(_) => message.to == id,
            _ => false,
        }
    }
}

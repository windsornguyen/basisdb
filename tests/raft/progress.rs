//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//
//! Follower progress under reordered responses (§3.5, §10.2.2).
//!
//! A network that reorders messages can hand the leader a rejection after a
//! later acknowledgment from the same follower. The rejection's hint names
//! the follower's log as it was, so the leader must not move `nextIndex`
//! back past what the follower has since acknowledged: matchIndex never
//! falls, and nextIndex stays above it. The simulation cannot see this,
//! because resending matched entries is safe, only wasted work.
#![allow(clippy::expect_used, clippy::cast_possible_truncation)]

use basisdb_raft::raft::{AppendResponse, Config, Message, Payload, RaftNode};
use basisdb_raft::{Command, NodeId};

const IDS: [NodeId; 3] = [NodeId(1), NodeId(2), NodeId(3)];

fn config(id: NodeId) -> Config {
    Config::new(id).with_election_timeout(10, 20).with_heartbeat_interval(3).with_prevote(false)
}

/// Step every message, and those they cause, until none is left.
fn deliver_all(nodes: &mut [RaftNode], mut network: Vec<Message>) {
    while !network.is_empty() {
        for message in std::mem::take(&mut network) {
            let to = (message.to.0 - 1) as usize;
            network.extend(nodes[to].step(message).messages);
        }
    }
}

/// A follower acknowledges through index 10, then a rejection it sent
/// earlier, hinting a log that ended at 5, arrives. The leader's next append
/// to it must follow index 10, not resend from 6.
#[test]
fn stale_rejection_keeps_next_index_past_match() {
    let mut nodes: Vec<RaftNode> = IDS.iter().map(|&id| RaftNode::new(config(id), &IDS)).collect();
    for _ in 0..100 {
        if nodes.iter().any(RaftNode::is_leader) {
            break;
        }
        let sent = nodes.iter_mut().flat_map(|node| node.tick().messages).collect();
        deliver_all(&mut nodes, sent);
    }
    let leader = nodes.iter().position(RaftNode::is_leader).expect("a leader within 100 ticks");
    let follower = IDS.iter().copied().find(|&id| id != nodes[leader].id()).expect("a peer");

    // The leader's no-op is index 1, so nine commands end the log at 10.
    for n in 0..9u8 {
        let (_, effects) = nodes[leader].propose(Command(vec![n])).expect("the leader proposes");
        deliver_all(&mut nodes, effects.messages);
    }
    assert_eq!(nodes[leader].match_index(follower), Some(10));

    let stale = Message {
        from: follower,
        to: nodes[leader].id(),
        term: nodes[leader].term(),
        payload: Payload::AppendResponse(AppendResponse { success: false, last_log_index: 5 }),
    };
    let resent = nodes[leader].step(stale).messages;
    let prev_log_index = resent.iter().find_map(|message| match &message.payload {
        Payload::AppendRequest(append) if message.to == follower => Some(append.prev_log_index),
        _ => None,
    });
    assert_eq!(
        prev_log_index,
        Some(10),
        "after an acknowledgment through 10, a stale rejection moved nextIndex below 11"
    );
}

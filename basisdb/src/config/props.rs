//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Property tests for node configuration parsing and peer uniqueness checks.

#![allow(clippy::needless_pass_by_value)]

use std::collections::HashSet;
use std::fmt::Write as _;

use hegel::TestCase;
use hegel::generators as gs;

use super::parse_node_config;

/// Invariant: `parse_node_config` accepts a peer table if and only if every peer has a
/// unique node ID, a unique `host:raft_port` address, the node's own ID appears with its
/// own ports, `[durability]` is declared, and `raft_key` is 64 hex characters. Witness:
/// Hegel draws random peer tables (including duplicate IDs, duplicate Raft addresses,
/// missing durability, and malformed keys) and compares `parse_node_config` against the
/// exact validity predicate.
#[hegel::test]
fn config_parser_enforces_unique_peer_ids_and_addresses(tc: TestCase) {
    let peer_count = tc.draw(gs::integers::<usize>().min_value(1).max_value(5));
    let mut peers = Vec::with_capacity(peer_count);
    for i in 0..peer_count {
        let id = if i == 0 { 0 } else { tc.draw(gs::integers::<u32>().min_value(0).max_value(4)) };
        let raft_port = if i == 0 {
            19_091
        } else {
            tc.draw(gs::integers::<u16>().min_value(19_091).max_value(19_096))
        };
        let client_port = if i == 0 {
            19_090
        } else {
            tc.draw(gs::integers::<u16>().min_value(19_080).max_value(19_090))
        };
        peers.push((id, client_port, raft_port));
    }
    let has_durability = tc.draw(gs::booleans());
    let valid_key = tc.draw(gs::booleans());

    let mut peer_lines = String::new();
    for (id, client_port, raft_port) in &peers {
        let _ = writeln!(
            peer_lines,
            "  {{ id = {id}, host = \"127.0.0.1\", client_port = {client_port}, raft_port = {raft_port} }},"
        );
    }
    let durability = if has_durability { "[durability]\ndisk = \"stable\"\n" } else { "" };
    let key = if valid_key {
        "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f"
    } else {
        "short"
    };
    let toml = format!(
        r#"[node]
id = 0
host = "127.0.0.1"
client_port = 19090
raft_port = 19091

[storage]
data_dir = "./data"

{durability}
[cluster]
raft_key = "{key}"
peers = [
{peer_lines}]

[auth]
mode = "none"
"#
    );

    let mut seen_ids = HashSet::new();
    let mut seen_raft = HashSet::new();
    let dup_id = peers.iter().any(|(id, _, _)| !seen_ids.insert(*id));
    let dup_raft = peers.iter().any(|(_, _, raft)| !seen_raft.insert(*raft));
    let should_accept = has_durability && valid_key && !dup_id && !dup_raft;

    let parsed = parse_node_config(&toml);
    if should_accept {
        assert!(parsed.is_ok(), "valid config was rejected: {parsed:?}\n{toml}");
    } else {
        assert!(
            parsed.is_err(),
            "invalid config was accepted (durability={has_durability}, key={valid_key}, dup_id={dup_id}, dup_raft={dup_raft}):\n{toml}"
        );
    }
}

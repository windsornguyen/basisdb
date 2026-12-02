#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

"""Draw each node's storage limits at their extremes: the node runs its one
code path, configured so snapshots, compaction and a full store happen within
minutes.

The nodes wait for these files (start-node.sh), so the driver writes them
after the timeline branches and each timeline runs its own limits. Run as a
script, it draws from the harness's randomness for the Jepsen template and the
local scripts, which have no Hegel test case."""

import os
from collections.abc import Callable
from pathlib import Path
from typing import NamedTuple

import encryption
import properties
from certificates import generate
from kv import replicas

KNOBS = Path("/knobs")
MIB = 1 << 20

# Draws an integer in [low, high].
Draw = Callable[[int, int], int]


class Knobs(NamedTuple):
    snapshot_entries: int
    snapshot_catch_up_entries: int
    retain_versions: int
    max_store_bytes: int
    watch_buffer: int


def draw(integer: Draw) -> Knobs:
    return Knobs(
        snapshot_entries=integer(4, 64),
        # A short tail still sends lagging followers through snapshot installs.
        snapshot_catch_up_entries=integer(16, 8192),
        retain_versions=integer(8, 1000),
        # A power of two, so a 1 MiB store is drawn as often as a 64 MiB one.
        max_store_bytes=MIB << integer(0, 6),
        # A small feed sends most watchers through their catch-up from the store.
        watch_buffer=integer(4, 4096),
    )


def write(node: int, knobs: Knobs) -> None:
    """Write the node's file whole, so a node never starts from half of it."""
    retention = 'run_store_dir = "/runs"\n' if os.environ.get("BASISDB_ENCRYPTION") == "1" else ""
    if os.environ.get("BASISDB_RETENTION") == "1":
        retention = (
            'run_store_dir = "/runs"\n'
            '[[storage.prefix_retention]]\nprefix = "retention/"\n'
            'retention = "7d"\nperiod = "1s"\n'
        )
    lines = (
        f"snapshot_entries = {knobs.snapshot_entries}\n"
        f"snapshot_catch_up_entries = {knobs.snapshot_catch_up_entries}\n"
        f"retain_versions = {knobs.retain_versions}\n"
        f"max_store_bytes = {knobs.max_store_bytes}\n"
        f"{retention}"
        f"[testing]\nwatch_buffer = {knobs.watch_buffer}\n"
    )
    if os.environ.get("BASISDB_ENCRYPTION") == "1":
        lines += '\n[encryption]\nkey_file = "/keys/cluster.key"\n'
    if os.environ.get("BASISDB_TLS") == "1":
        lines += (
            f'\n[tls]\ncertificate = "/certs/node-{node}.crt"\n'
            f'private_key = "/certs/node-{node}.key"\n'
            'peer_ca = "/certs/peer-ca.crt"\nclient_ca = "/certs/client-ca.crt"\n'
        )
    partial = KNOBS / f"node-{node}.toml.partial"
    partial.write_text(lines)
    os.replace(partial, KNOBS / f"node-{node}.toml")


def draw_nodes(integer: Draw) -> None:
    generate(replicas())
    encryption.generate()
    drawn = {node: draw(integer) for node in range(1, len(replicas()) + 1)}
    for node, knobs in drawn.items():
        write(node, knobs)
    details = {f"node-{node}": knobs._asdict() for node, knobs in drawn.items()}
    print(f"Storage knobs: {details}", flush=True)
    properties.reachable("Storage knobs drawn", details)


def harness_integer(low: int, high: int) -> int:
    return low + properties.get_random() % (high - low + 1)


if __name__ == "__main__":
    draw_nodes(harness_integer)

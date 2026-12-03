#!/usr/bin/env python3
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors                   #
# SPDX-License-Identifier: MIT                                               #
#===----------------------------------------------------------------------===#

"""Run one deterministic stress case on a freshly prepared cluster."""

import argparse
import sys
from contextlib import closing
from pathlib import Path

# The harness runs these commands from its test directory.
if Path(__file__).name != "stress.py":
    sys.path.insert(0, "/driver")

import properties
from cycle import (
    DEEP_RETRY,
    PREFIX,
    create_request,
    is_ring,
    link,
    report_deep_retry,
    swap_request,
)
from knobs import MIB, Knobs, configure_nodes
from kv import leader, replicas, rpc
from probes import DEEP_LAG, report_deep_catchup
from versioned import b64, prefix_end, progress, range_at, txn, unb64, watch

WATCH_KEY = b"s/stress-watch"
WATCH_BUFFER = 4
# Leave enough room for the backlog, live write, and Raft housekeeping.
KEEP_REVISIONS = 2 * DEEP_LAG + 48
QUIET_SECONDS = 60


def ring(url: str) -> list[dict[str, str]]:
    return range_at(url, PREFIX, prefix_end(PREFIX)).get("kvs", [])


def cycle_contention(url: str) -> None:
    if not txn(url, create_request()).get("succeeded"):
        raise RuntimeError("cycle stress requires a fresh ring")
    sessions = [rpc(url, "RegisterSession", {"key": b64(PREFIX)})["clientId"] for _ in range(2)]
    losses = 0
    for attempt in range(1, DEEP_RETRY + 2):
        kvs = {link(kv)[0]: kv for kv in ring(url)}
        first = kvs[0]
        second = kvs[link(first)[1]]
        third = kvs[link(second)[1]]
        request = swap_request([first, second, third])
        if request is None:
            raise RuntimeError("cycle stress could not plan a swap")
        if attempt <= DEEP_RETRY:
            competitor = txn(url, {**request, "clientId": sessions[1], "sequence": str(attempt)})
            if not competitor.get("succeeded"):
                raise RuntimeError("the competing swap did not commit")
        result = txn(url, {**request, "clientId": sessions[0], "sequence": str(attempt)})
        if not int(result.get("revision", 0)):
            raise RuntimeError("the swap returned no applied revision")
        if attempt <= DEEP_RETRY:
            if result.get("succeeded"):
                raise RuntimeError("the swap committed with stale compares")
            losses += 1
        elif not result.get("succeeded"):
            raise RuntimeError("the swap did not commit after reading fresh links")
    if not is_ring(dict(map(link, ring(url)))):
        raise RuntimeError("the swaps broke the ring")
    report_deep_retry({"losses": losses})


def write_watch_value(url: str, sequence: int) -> tuple[int, bytes]:
    value = str(sequence).encode()
    result = txn(url, {"success": [{"requestPut": {"key": b64(WATCH_KEY), "value": b64(value)}}]})
    if not result.get("succeeded"):
        raise RuntimeError(f"watch stress write {sequence} did not commit")
    return int(result["revision"]), value


def watch_catchup(url: str) -> None:
    expected = [write_watch_value(url, sequence) for sequence in range(DEEP_LAG + 1)]
    start = expected[0][0]
    before = progress(url, WATCH_KEY)
    lag = before.applied - start
    if lag < DEEP_LAG or before.watermark > start:
        raise RuntimeError(f"watch backlog is unavailable: start={start}, status={before}")

    observed: list[tuple[int, bytes]] = []
    live_revision = None
    with closing(watch(url, WATCH_KEY, b"", start, quiet=10)) as messages:
        for message in messages:
            if "error" in message:
                raise RuntimeError(f"watch ended during catch-up: {message['error']}")
            for event in message.get("events", []):
                kv = event["kv"]
                if unb64(kv["key"]) != WATCH_KEY:
                    raise RuntimeError("watch returned an event for another key")
                observed.append((int(kv["modRevision"]), unb64(kv["value"])))
            if observed and live_revision is None:
                # The watch has delivered history. Now commit an event it can
                # receive only by following the feed past its replay boundary.
                expected.append(write_watch_value(url, DEEP_LAG + 1))
                live_revision = expected[-1][0]
                if live_revision <= before.applied:
                    raise RuntimeError("the live write did not advance past the replay boundary")
            if live_revision is not None and observed[-1][0] >= live_revision:
                break

    caught_up = observed == expected and live_revision is not None
    details = {"start": start, "lag": lag, "events": len(observed), "live_revision": live_revision}
    report_deep_catchup(caught_up, lag, details)
    if not caught_up:
        raise RuntimeError(f"watch did not deliver the exact committed sequence: {details}")


def prepare() -> None:
    from workload import wait_for_cluster

    config = Knobs(
        snapshot_entries=64,
        snapshot_catch_up_entries=256,
        retain_versions=KEEP_REVISIONS,
        max_store_bytes=16 * MIB,
        watch_buffer=WATCH_BUFFER,
    )
    configure_nodes({node: config for node in range(1, len(replicas()) + 1)})
    wait_for_cluster()


def main() -> None:
    program = Path(__file__).name
    if program == "stress.py":
        parser = argparse.ArgumentParser(description=__doc__)
        parser.add_argument("command", choices=("prepare", "cycle_contention", "watch_catchup"))
        command = parser.parse_args().command
    else:
        command = program.removeprefix("singleton_driver_")
    if command in ("prepare", "first_prepare_stress"):
        prepare()
        return
    properties.stop_faults(QUIET_SECONDS)
    if command == "cycle_contention":
        cycle_contention(leader(key=PREFIX).url)
    elif command == "watch_catchup":
        watch_catchup(leader(key=WATCH_KEY).url)
    else:
        raise SystemExit(f"unknown stress command: {command}")


if __name__ == "__main__":
    main()

#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

"""The cycle workload over Txn.

Thirty-two keys cycle/<i> each hold the index of the next, forming one ring.
A swap reads three consecutive links a->b->c->d, then in one Txn, compared
on each key's mod revision, rewires them to a->c->b->d. Every swap that
commits keeps one ring of 32, so a check of any revision on any replica
finds it whole. A Txn that applied without its compares, or applied half
its puts, breaks it."""

import time
from functools import partial

import hegel
import properties
from hegel import generators
from kv import Refused, Unavailable, leader, replicas
from versioned import (
    Progress,
    b64,
    prefix_end,
    progress,
    range_at,
    run,
    txn,
    unb64,
)

NODES = 32
PREFIX = b"cycle/"
# A swap retries at most this many times after losing its compares.
MAX_ATTEMPTS = 16
# A swap may stall this long between its reads and its Txn, so others overlap it.
MAX_STALL_MS = 100
# A swap that commits only after losing this many times is deep in contention.
DEEP_RETRY = 10
# How many nodes a swap may start from.
HOT_NODES = [1, 2, NODES]


def key(node: int) -> bytes:
    return PREFIX + f"{node:02}".encode()


def link(kv: dict[str, str]) -> tuple[int, int]:
    """The node a cycle key names and the node it points to."""
    return int(unb64(kv["key"])[len(PREFIX) :]), int(unb64(kv["value"]))


def is_ring(links: dict[int, int]) -> bool:
    """Whether following the links from 0 visits all 32 nodes and returns."""
    seen = set()
    node = 0
    for _ in range(NODES):
        if node in seen or node not in links:
            return False
        seen.add(node)
        node = links[node]
    return node == 0 and len(seen) == NODES == len(links)


def create_request() -> dict[str, object]:
    """Create the ring 0->1->...->31->0 in one Txn, only if no swap has run."""
    puts = [
        {"requestPut": {"key": b64(key(node)), "value": b64(str((node + 1) % NODES).encode())}}
        for node in range(NODES)
    ]
    return {
        "compare": [{"target": "TARGET_CREATE", "key": b64(key(0)), "createRevision": "0"}],
        "success": puts,
    }


def read_link(url: str, node: int) -> dict[str, str]:
    return range_at(url, key(node), b"")["kvs"][0]


def swap_request(kvs: list[dict[str, str]]) -> dict[str, object] | None:
    """Rewire a->b->c->d, read as the links of a, b and c, to a->c->b->d,
    or None when reads that raced a swap name one node twice."""
    (a, b), (_, c), (_, d) = (link(kv) for kv in kvs)
    if len({a, b, c, d}) < 4:
        return None
    rewired = {a: c, c: b, b: d}
    return {
        "compare": [
            {"target": "TARGET_MOD", "key": kv["key"], "modRevision": kv["modRevision"]}
            for kv in kvs
        ],
        "success": [
            {"requestPut": {"key": b64(key(node)), "value": b64(str(to).encode())}}
            for node, to in rewired.items()
        ],
    }


def report_deep_retry(details: dict[str, object]) -> None:
    properties.sometimes(
        int(details["losses"]) >= DEEP_RETRY,
        "A cycle swap commits after ten compare losses",
        details,
    )


class CycleRules:
    """The Cycle rules, mixed into the driver's state machine."""

    def __init__(self) -> None:
        super().__init__()
        self.ring_created = False

    def create_ring(self, url: str) -> None:
        if self.ring_created:
            return
        txn(url, create_request())
        # Created now or before: the compare fails only once cycle/00 exists.
        self.ring_created = True

    def swap(self, url: str, first: int, stall_ms: int, details: dict[str, object]) -> bool | None:
        """Whether the swap commits, or None when its reads raced another swap."""
        self.create_ring(url)
        kvs = []
        node = first
        for _ in range(3):
            kvs.append(read_link(url, node))
            node = link(kvs[-1])[1]
        request = swap_request(kvs)
        if request is None:
            return None
        time.sleep(stall_ms / 1000)
        details["txn_url"] = url
        return bool(txn(url, request).get("succeeded"))

    @hegel.rule(weight=4)
    def cycle_swap(self, case: hegel.TestCase) -> None:
        start = case.draw(generators.integers(0, len(replicas()) - 1))
        attempts = case.draw(generators.integers(1, MAX_ATTEMPTS))
        # Swaps that start among a few nodes contend on the same keys.
        hot = case.draw(generators.sampled_from(HOT_NODES))
        details: dict[str, object] = {"losses": 0, "hot": hot}
        for _ in range(attempts):
            first = case.draw(generators.integers(0, hot - 1))
            stall_ms = case.draw(generators.integers(0, MAX_STALL_MS))
            try:
                details.pop("txn_url", None)
                swap = partial(self.swap, first=first, stall_ms=stall_ms, details=details)
                committed = run(start, swap, PREFIX)
            except Unavailable as error:
                self.note_lost_outcome(start, error, details)
                return
            if committed:
                properties.sometimes(True, "A cycle swap commits", details)
                report_deep_retry(details)
                return
            if committed is False:
                details["losses"] += 1
                properties.sometimes(True, "A cycle swap loses its compare", details)

    @staticmethod
    def note_lost_outcome(start: int, error: Unavailable, details: dict[str, object]) -> None:
        """Mark a Txn whose outcome the client lost while leadership moved.
        The next swap reads the links again, so nothing assumes either outcome."""
        sent_to = details.pop("txn_url", None)
        if sent_to is None or error.code not in ("unavailable", "aborted"):
            return
        try:
            now = leader(start, PREFIX)
        except Unavailable:
            return
        details |= {"code": error.code, "error": str(error), "sent_to": sent_to, "leader": now.url}
        if now.url == sent_to:
            return
        properties.reachable("A leader changes while a Txn is in flight", details)
        properties.sometimes(
            error.code == "unavailable", "A Txn outcome is unknown after a leader change", details
        )

    @hegel.rule(weight=2)
    def cycle_check(self, case: hegel.TestCase) -> None:
        """Check the ring at a drawn revision on a drawn replica, which
        serves any revision it applied, or linearizably on the leader."""
        node = case.draw(generators.integers(0, len(replicas()) - 1))
        url = replicas()[node]
        try:
            if case.draw(generators.weighted_booleans(0.25)):
                self.check_ring(
                    run(node, lambda leader_url: self.read_ring(leader_url, 0), PREFIX)
                )
                return
            at = progress(url, PREFIX)
            if at.applied == 0:
                return
            if at.watermark > 1 and case.draw(generators.weighted_booleans(0.2)):
                self.check_compacted(url, case.draw(generators.integers(1, at.watermark - 1)), at)
                return
            revision = case.draw(generators.integers(max(at.watermark, 1), at.applied))
            ring = self.read_ring(url, revision)
        except (Unavailable, Refused):
            return
        self.check_ring(ring)
        if at.mode != "leader":
            properties.reachable("A cycle check reads a past revision on a follower", ring)

    @staticmethod
    def read_ring(url: str, revision: int) -> dict[str, object]:
        response = range_at(url, PREFIX, prefix_end(PREFIX), revision)
        links = dict(link(kv) for kv in response.get("kvs", []))
        return {"url": url, "revision": response.get("revision"), "links": links}

    @staticmethod
    def check_ring(ring: dict[str, object]) -> None:
        if not ring["links"]:
            return
        properties.always(is_ring(ring["links"]), "The cycle is one ring of 32", ring)

    @staticmethod
    def check_compacted(url: str, revision: int, at: Progress) -> None:
        """A revision below the watermark must be refused as out of range."""
        details = {"url": url, "revision": revision, "status": at._asdict()}
        try:
            range_at(url, PREFIX, prefix_end(PREFIX), revision)
        except Refused as refusal:
            details["refusal"] = str(refusal)
            refused = refusal.code == "out_of_range"
            properties.always(refused, "A read below the compaction watermark is refused", details)
            properties.reachable("A cycle check below the compaction watermark is refused", details)
            return
        properties.always(False, "A read below the compaction watermark is refused", details)

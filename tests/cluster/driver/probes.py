#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

"""Rules that push the store and its watchers to their limits, after
SQLite's anomaly testing: fill the store until it refuses puts, and read a
watch slowly from far behind while compaction and snapshots run under it."""

import time
from itertools import pairwise
from threading import Lock, Thread

import hegel
from antithesis import assertions
from hegel import generators
from kv import Unavailable, replicas
from versioned import b64, on_leader, prefix_end, progress, txn, watch

FILL = b"fill/"
FILL_SLOTS = 32
MAX_FILL_PUTS = 8
# The largest value a put admits.
MAX_VALUE_BYTES = 65_536
FULL = "database is full"
# What a slow watch follows: the cycle, the fill keys, the stream, or every key.
WATCH_PREFIXES = [b"cycle/", FILL, b"s/"]
MAX_WATCHERS = 2
MAX_WATCH_BEHIND = 2_000
MAX_WATCH_SECONDS = 10
# Short enough that a watch replays 1,000 revisions within its seconds.
MAX_PAUSE_MS = 5
DEEP_LAG = 1_000
# Only compaction past the next revision a watch needs ends it.
EXPECTED_ENDS = {"out_of_range"}


def fill_request(slot: int, size: int) -> dict[str, object]:
    fill_key = FILL + f"{slot:02}".encode()
    return {"success": [{"requestPut": {"key": b64(fill_key), "value": b64(b"x" * size)}}]}


def empty_request() -> dict[str, object]:
    """Delete every fill key, which a full store still admits."""
    deletion = {"key": b64(FILL), "rangeEnd": b64(prefix_end(FILL))}
    return {"success": [{"requestDeleteRange": deletion}]}


class ProbeRules:
    """The fill and slow-watch rules, mixed into the driver's state machine."""

    def __init__(self) -> None:
        super().__init__()
        self.watch_lock = Lock()
        self.watchers = 0

    @hegel.rule(weight=1)
    def fill_store(self, case: hegel.TestCase) -> None:
        """Put large values until the store refuses one, then sometimes
        delete them all."""
        start = case.draw(generators.integers(0, len(replicas()) - 1))
        for _ in range(case.draw(generators.integers(1, MAX_FILL_PUTS))):
            slot = case.draw(generators.integers(0, FILL_SLOTS - 1))
            size = case.draw(generators.integers(1, MAX_VALUE_BYTES))
            try:
                on_leader(
                    start,
                    lambda url, slot=slot, size=size: txn(url, fill_request(slot, size)),
                    FILL,
                )
            except Unavailable as error:
                if error.code == "resource_exhausted" and FULL in str(error):
                    assertions.reachable(
                        "A put is refused because the store is full", {"error": str(error)}
                    )
                break
        if case.draw(generators.weighted_booleans(0.25)):
            try:
                on_leader(start, lambda url: txn(url, empty_request()))
            except Unavailable:
                return

    @hegel.rule(weight=1)
    def slow_watch(self, case: hegel.TestCase) -> None:
        """Watch a drawn range on a drawn replica from up to 2,000 revisions
        back, pausing between messages, on a thread of its own."""
        node = case.draw(generators.integers(0, len(replicas()) - 1))
        prefix = case.draw(generators.sampled_from(WATCH_PREFIXES))
        behind = case.draw(generators.integers(0, MAX_WATCH_BEHIND))
        pause_ms = case.draw(generators.integers(0, MAX_PAUSE_MS))
        seconds = case.draw(generators.integers(1, MAX_WATCH_SECONDS))
        with self.watch_lock:
            if self.watchers >= MAX_WATCHERS:
                return
            self.watchers += 1
        url = replicas()[node]
        Thread(
            target=self.follow_slowly, args=(url, prefix, behind, pause_ms, seconds), daemon=True
        ).start()

    def follow_slowly(
        self, url: str, prefix: bytes, behind: int, pause_ms: int, seconds: int
    ) -> None:
        try:
            self.read_slowly(url, prefix, behind, pause_ms, seconds)
        except Unavailable:
            pass
        finally:
            with self.watch_lock:
                self.watchers -= 1

    @staticmethod
    def read_slowly(url: str, prefix: bytes, behind: int, pause_ms: int, seconds: int) -> None:
        before = progress(url, prefix)
        start = max(before.applied - behind, 1)
        revisions: list[int] = []
        ended = None
        deadline = time.monotonic() + seconds
        for message in watch(url, prefix, prefix_end(prefix), start):
            if "error" in message:
                ended = message["error"]
                break
            revisions.append(int(message["revision"]))
            if time.monotonic() > deadline:
                break
            time.sleep(pause_ms / 1000)
        after = progress(url, prefix)
        details = {
            "url": url,
            "prefix": prefix.decode(),
            "start": start,
            "applied_before": before.applied,
            "first": revisions[:1],
            "last": revisions[-1:],
            "messages": len(revisions),
            "ended": ended,
            "installs": [before.installs, after.installs],
            "mode": after.mode,
        }
        ordered = all(earlier < later for earlier, later in pairwise(revisions))
        assertions.always(ordered, "Watch events arrive in revision order", details)
        if ended is not None:
            expected = ended.get("code") in EXPECTED_ENDS
            assertions.always(expected, "A watch ends only for expected reasons", details)
            if ended.get("code") == "out_of_range" and revisions:
                assertions.reachable("A compaction passes a live watch", details)
        caught_up = ended is None and bool(revisions) and revisions[-1] > before.applied
        assertions.sometimes(
            caught_up and before.applied - start >= DEEP_LAG,
            "A watcher lags 1,000 revisions and catches up",
            details,
        )
        if after.installs > before.installs and after.mode != "leader":
            assertions.reachable(
                "A follower installs a snapshot while a watch is open on it", details
            )

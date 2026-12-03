#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

"""The driver's eventually: stop faults for good, let the cluster recover,
check that it serves again within bounds, then end the timeline.

The rule has a group of its own, so no other rule runs while it checks.
BASISDB_EVENTUALLY=off turns it off, and BASISDB_EVENTUALLY_AFTER=<seconds>
runs it once that much workload has run, whatever the draw says."""

import os
import time
from collections.abc import Callable
from itertools import count
from threading import Lock, Thread
from typing import NamedTuple

import hegel
import properties
from checks import agree, check_agreement
from hegel import generators
from kv import ADMIN, Refused, Unavailable, replicas, rpc, slot, spans
from probes import FILL, FULL, empty_request
from versioned import Progress, b64, progress, run, txn, watch, watch_directory_refusal

EVENTUALLY_PROBABILITY = 0.001
# Far longer than the rest of any timeline.
STOP_FAULTS_SECONDS = 3600
# Restarted containers take a while to serve again.
RECOVERY_SECONDS = 60
# How long each guarantee may take once every replica answers.
BOUND_SECONDS = 10
LIVENESS = b"liveness/"
# The node the cluster boots without, which the driver adds and removes.
JOINING_NODE = 4


def until(seconds: float, done: Callable[[], bool]) -> bool:
    """Whether done() holds within seconds, asked every 100 ms."""
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if done():
            return True
        time.sleep(0.1)
    return done()


def answers(url: str, key: bytes = b"") -> Progress | None:
    """The node's progress in the range holding key, or None if it does not answer."""
    try:
        return progress(url, key)
    except Unavailable:
        return None


def described(at: Progress | None) -> dict[str, object] | None:
    return at._asdict() if at else None


class Members(NamedTuple):
    """One range's voters and learners as its leader follows them, and the
    index its leader applied. Each range has its own members and log."""

    range_id: int
    voters: list[int]
    learners: list[int]
    leader: int


def members(range_id: int, start: bytes) -> Members:
    """The members of the range that starts at start, asked of its leader."""
    request = {"rangeId": str(range_id)}
    response = run(0, lambda url: rpc(url, "Membership", request, service=ADMIN), start)
    return Members(
        range_id,
        [slot(node) for node in response.get("voters", [])],
        [slot(node) for node in response.get("learners", [])],
        run(0, lambda url: progress(url, start), start).applied,
    )


def lagging(group: Members, start: bytes) -> dict[str, object]:
    """The group's members that campaign and that apply less than its leader."""
    nodes = {node: answers(url, start) for node, url in enumerate(replicas(), 1)}
    serving = group.voters + group.learners
    campaigning = [
        node
        for node in serving
        if nodes[node] is None or nodes[node].mode not in ("leader", "follower")
    ]
    behind = [node for node in serving if nodes[node] is None or nodes[node].applied < group.leader]
    described_nodes = {node: described(at) for node, at in nodes.items()}
    return {"campaigning": campaigning, "behind": behind, "nodes": described_nodes}


class Delivery:
    """Watch from the committed revision until it arrives or the bound passes."""

    def __init__(self, url: str, key: bytes, revision: int) -> None:
        self.revisions: list[int] = []
        self.ended: dict[str, str] | None = None
        self.generation_at_open: int | None = None
        self.directory_refusals = 0
        self.thread = Thread(target=self.follow, args=(url, key, revision), daemon=True)
        self.thread.start()

    def follow(self, url: str, key: bytes, revision: int) -> None:
        deadline = time.monotonic() + 2 * BOUND_SECONDS
        while time.monotonic() < deadline:
            at = answers(url, key)
            self.generation_at_open = at.generation if at else None
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                break
            try:
                self.ended = None
                for message in watch(url, key, b"", revision, quiet=remaining):
                    self.ended = message.get("error")
                    self.revisions.extend(
                        int(event["kv"]["modRevision"]) for event in message.get("events", [])
                    )
                    if revision in self.revisions or time.monotonic() > deadline:
                        return
            except Unavailable as error:
                self.ended = {"code": error.code, "message": str(error)}
                return
            if self.revisions or not watch_directory_refusal(self.ended):
                return
            self.directory_refusals += 1
            time.sleep(min(0.1, max(0.0, deadline - time.monotonic())))

    def diagnostics(self) -> dict[str, object]:
        return {
            "generation_at_open": self.generation_at_open,
            "directory_refusals": self.directory_refusals,
            "ended": self.ended,
            "revisions": self.revisions,
        }


class LivenessRules:
    """The eventually rule, mixed into the driver's state machine."""

    def __init__(self) -> None:
        super().__init__()
        self.eventually_lock = Lock()
        self.workload_started = time.monotonic()
        self.writes = count()

    @hegel.rule(groups=["eventually"])
    def eventually(self, case: hegel.TestCase) -> None:
        if os.environ.get("BASISDB_EVENTUALLY") == "off":
            return
        after = os.environ.get("BASISDB_EVENTUALLY_AFTER")
        if after is not None:
            if time.monotonic() - self.workload_started < float(after):
                return
        elif not case.draw(generators.weighted_booleans(EVENTUALLY_PROBABILITY)):
            return
        if not self.eventually_lock.acquire(blocking=False):
            return
        self.recover_and_check()
        print("Liveness: ending the timeline", flush=True)
        properties.end_timeline()

    def recover_and_check(self) -> None:
        properties.stop_faults(STOP_FAULTS_SECONDS)
        print("Liveness: waiting for every replica to answer", flush=True)
        recovered = until(RECOVERY_SECONDS, lambda: all(answers(url) for url in replicas()))
        details = {"replicas": {url: described(answers(url)) for url in replicas()}}
        properties.always(recovered, "Every replica answers after faults stop", details)
        properties.reachable("The liveness check ran", details)
        print("Liveness: checking", flush=True)
        key = LIVENESS + str(next(self.writes)).encode()
        revision = self.write_within_bound(key)
        if revision is None:
            return
        # Freeing space may compact older cursors before the probe write commits.
        deliveries = {
            node: Delivery(url, key, revision) for node, url in enumerate(replicas(), 1)
        }
        self.check_members(key, revision, deliveries)
        self.check_retention()

    def write_within_bound(self, key: bytes) -> int | None:
        """The revision of a put that commits within the bound, freeing the
        fill keys first whenever the store is full."""
        outcome: dict[str, object] = {"attempts": 0}

        def commit() -> bool:
            outcome["attempts"] += 1
            try:
                request = {"success": [{"requestPut": {"key": b64(key), "value": b64(b"live")}}]}
                outcome["revision"] = int(run(0, lambda url: txn(url, request), key)["revision"])
                return True
            except Unavailable as error:
                outcome["error"] = str(error)
                if error.code == "resource_exhausted" and FULL in str(error):
                    self.free_space()
                return False

        committed = until(BOUND_SECONDS, commit)
        properties.always(committed, "A write commits within 10 s of faults stopping", outcome)
        return outcome.get("revision") if committed else None

    @staticmethod
    def free_space() -> None:
        """Delete the fill keys and compact their range's history away, which
        the range holding them admits even when full."""
        try:
            run(0, lambda url: txn(url, empty_request()), FILL)
            at = run(0, lambda url: progress(url, FILL), FILL)
            request = {"revision": str(at.applied), "rangeId": str(at.range_id)}
            run(
                0,
                lambda url: rpc(url, "Compact", request, refused=("is compacted",)),
                FILL,
            )
        except (Unavailable, Refused):
            return

    @staticmethod
    def check_members(key: bytes, revision: int, deliveries: dict[int, Delivery]) -> None:
        """Check every range's members, then the watches on the members of
        the range holding key, which revision wrote."""
        state: dict[str, object] = {}
        groups: dict[bytes, Members] = {}

        def settled() -> bool:
            try:
                ranges = run(0, spans)
                groups.update({start: members(range_id, start) for range_id, start, _ in ranges})
            except Unavailable:
                return False
            views = {g.range_id: g._asdict() | lagging(g, start) for start, g in groups.items()}
            state["ranges"] = views
            state["campaigning"] = {
                r: v["campaigning"] for r, v in views.items() if v["campaigning"]
            }
            state["behind"] = {r: v["behind"] for r, v in views.items() if v["behind"]}
            return not state["campaigning"] and not state["behind"]

        caught_up = until(BOUND_SECONDS, settled)
        properties.always(
            not state.get("campaigning", True),
            "No member is stuck campaigning after faults stop",
            state,
        )
        properties.always(
            caught_up, "Every member applies through the leader's applied index", state
        )
        for delivery in deliveries.values():
            delivery.thread.join(BOUND_SECONDS)
        if not groups:
            return
        # Ranges are contiguous from the empty key, so the one holding key
        # starts at the greatest start not past it.
        holding = groups[max(start for start in groups if start <= key)]
        member_nodes = holding.voters + holding.learners
        missing = [node for node in member_nodes if revision not in deliveries[node].revisions]
        properties.always(
            not missing,
            "A fresh watch on every member receives a committed write",
            {
                "range": holding.range_id,
                "revision": revision,
                "missing": missing,
                "watches": {node: deliveries[node].diagnostics() for node in missing},
            },
        )
        for start, group in groups.items():
            if JOINING_NODE in group.voters + group.learners:
                LivenessRules.check_joining_node(group)
            LivenessRules.check_digests(group, start)

    @staticmethod
    def check_digests(group: Members, start: bytes) -> None:
        """Compare every member at a fresh revision before retention compacts it."""
        outcome: dict[str, object] = {"range": group.range_id}

        def compared() -> bool:
            try:
                at = run(0, lambda url: progress(url, start), start)
            except Unavailable:
                return False
            digests = agree(at.applied, group.range_id)
            outcome.update(revision=at.applied, digests=digests)
            if not set(group.voters + group.learners).issubset(digests):
                return False
            check_agreement(at.applied, digests, "Replicas are compared after faults stop")
            return True

        properties.always(
            until(BOUND_SECONDS, compared),
            "Every member serves a digest after faults stop",
            outcome,
        )

    @staticmethod
    def check_joining_node(group: Members) -> None:
        """Node 4 follows the configuration the range's leader committed for it."""
        url = replicas()[JOINING_NODE - 1]
        response = None

        def answered() -> bool:
            nonlocal response
            try:
                response = rpc(url, "Membership", {"rangeId": str(group.range_id)}, service=ADMIN)
                return True
            except Unavailable:
                return False

        until(BOUND_SECONDS, answered)
        own = response and (
            sorted(slot(node) for node in response.get("voters", [])),
            sorted(slot(node) for node in response.get("learners", [])),
        )
        agrees = own == (sorted(group.voters), sorted(group.learners))
        details = {
            "range": group.range_id,
            "own": own,
            "voters": group.voters,
            "learners": group.learners,
        }
        properties.always(agrees, "Node 4 agrees with the leader on its membership", details)

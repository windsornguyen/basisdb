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
import subprocess
import sys
import time
from collections.abc import Callable
from itertools import count
from threading import Lock, Thread

import hegel
from antithesis import assertions
from checks import agree, check_agreement
from hegel import generators
from kv import ADMIN, Refused, Unavailable, replicas, rpc, slot
from probes import FULL, empty_request
from versioned import Progress, b64, progress, run, txn, watch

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


def members() -> tuple[list[int], list[int]]:
    """The voters and learners the leader follows."""
    response = run(0, lambda url: rpc(url, "Membership", {}, service=ADMIN))
    return [slot(node) for node in response.get("voters", [])], [
        slot(node) for node in response.get("learners", [])
    ]


class Delivery:
    """The revisions a fresh watch on one replica delivers for one key, until
    it delivers `expected` or the bound passes."""

    def __init__(self, url: str, key: bytes) -> None:
        self.revisions: list[int] = []
        self.expected: int | None = None
        start = answers(url, key)
        revision = start.applied + 1 if start else 0
        self.thread = Thread(target=self.follow, args=(url, key, revision), daemon=True)
        self.thread.start()

    def follow(self, url: str, key: bytes, revision: int) -> None:
        deadline = time.monotonic() + 2 * BOUND_SECONDS
        try:
            for message in watch(url, key, b"", revision, quiet=2 * BOUND_SECONDS):
                self.revisions += [
                    int(event["kv"]["modRevision"]) for event in message.get("events", [])
                ]
                # A put whose outcome was lost may commit too, before the one acknowledged.
                if self.expected in self.revisions or time.monotonic() > deadline:
                    return
        except Unavailable:
            return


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
        sys.stdout.flush()
        os._exit(0)

    def recover_and_check(self) -> None:
        stop_faults = os.environ.get("ANTITHESIS_STOP_FAULTS")
        if stop_faults:
            subprocess.run([stop_faults, str(STOP_FAULTS_SECONDS)], check=True)
        print("Liveness: waiting for every replica to answer", flush=True)
        recovered = until(RECOVERY_SECONDS, lambda: all(answers(url) for url in replicas()))
        details = {"replicas": {url: described(answers(url)) for url in replicas()}}
        assertions.always(recovered, "Every replica answers after faults stop", details)
        assertions.reachable("The liveness check ran", details)
        print("Liveness: checking", flush=True)
        key = LIVENESS + str(next(self.writes)).encode()
        deliveries = {node: Delivery(url, key) for node, url in enumerate(replicas(), 1)}
        revision = self.write_within_bound(key)
        if revision is None:
            return
        self.check_members(revision, deliveries)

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
        assertions.always(committed, "A write commits within 10 s of faults stopping", outcome)
        return outcome.get("revision") if committed else None

    @staticmethod
    def free_space() -> None:
        try:
            run(0, lambda url: txn(url, empty_request()))
            applied = run(0, progress).applied
            run(
                0,
                lambda url: rpc(
                    url, "Compact", {"revision": str(applied)}, refused=("is compacted",)
                ),
            )
        except (Unavailable, Refused):
            return

    @staticmethod
    def check_members(revision: int, deliveries: dict[int, Delivery]) -> None:
        state: dict[str, object] = {}

        def settled() -> bool:
            try:
                voters, learners = members()
                leader_at = run(0, progress)
            except Unavailable:
                return False
            nodes = {node: answers(url) for node, url in enumerate(replicas(), 1)}
            described_nodes = {node: described(at) for node, at in nodes.items()}
            state.update(
                voters=voters, learners=learners, leader=leader_at.applied, nodes=described_nodes
            )
            serving = [nodes[node] for node in voters + learners]
            state["campaigning"] = [
                p.node for p in serving if p is None or p.mode not in ("leader", "follower")
            ]
            state["behind"] = [
                p.node for p in serving if p is None or p.applied < leader_at.applied
            ]
            return not state["campaigning"] and not state["behind"]

        caught_up = until(BOUND_SECONDS, settled)
        assertions.always(
            not state.get("campaigning", True),
            "No member is stuck campaigning after faults stop",
            state,
        )
        assertions.always(
            caught_up, "Every member applies through the leader's applied index", state
        )
        member_nodes = state.get("voters", []) + state.get("learners", [])
        for delivery in deliveries.values():
            delivery.expected = revision
            delivery.thread.join(BOUND_SECONDS)
        missing = [node for node in member_nodes if revision not in deliveries[node].revisions]
        assertions.always(
            not missing,
            "A fresh watch on every member receives a committed write",
            {"revision": revision, "missing": missing},
        )
        if JOINING_NODE in member_nodes:
            LivenessRules.check_joining_node(state)
        digests = agree(state.get("leader", revision))
        check_agreement(
            state.get("leader", revision), digests, "Replicas are compared after faults stop"
        )

    @staticmethod
    def check_joining_node(state: dict[str, object]) -> None:
        """Node 4 follows the configuration the leader committed for it."""
        url = replicas()[JOINING_NODE - 1]
        try:
            response = rpc(url, "Membership", {}, service=ADMIN)
        except Unavailable:
            response = None
        own = response and (
            sorted(slot(node) for node in response.get("voters", [])),
            sorted(slot(node) for node in response.get("learners", [])),
        )
        agrees = own == (sorted(state["voters"]), sorted(state["learners"]))
        details = {"own": own, "voters": state["voters"], "learners": state["learners"]}
        assertions.always(agrees, "Node 4 agrees with the leader on its membership", details)

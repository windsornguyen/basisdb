#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

"""Check that acknowledged keys, ingested rows and stream appends stay readable
across Raft leaders, and that a watch delivers every append in order, while
membership, leadership and client sessions change underneath them."""

import base64
import json
import sys
import time
from collections import deque
from itertools import count
from pathlib import Path
from threading import Lock
from typing import NamedTuple
from urllib.parse import urlsplit

import hegel
import properties
from bank import BankRules
from checks import CheckRules
from cycle import CycleRules
from hegel import generators
from knobs import draw_nodes
from kv import (
    ADMIN,
    TRANSIENT_CODES,
    Compacted,
    MissingKey,
    ProposalPending,
    Refused,
    Replica,
    Unavailable,
    leader,
    replicas,
    rpc,
    slot,
)
from liveness import LivenessRules
from probes import ProbeRules
from retention import RetentionRules
from sql import SqlRules
from streams import Streams
from tables import Tables
from txn_refs import TxnRefRules

NAMESPACE = "fault-test"
# The store keys of the register workload, which one range holds.
REGISTERS = NAMESPACE.encode() + b"\0"
# The first key of the stream workload's range.
STREAM_KEYS = b"s/"
# Sessions serve one range, so the register workload registers in its own.
SESSION_RANGE = {"key": base64.b64encode(REGISTERS).decode()}
WORKLOAD_ACTIVE = Path("/workload-active")
# A membership change can be refused for reasons the cluster expects: the
# learner has not caught up, or another change has not committed yet.
MEMBERSHIP_TRANSIENT_CODES = TRANSIENT_CODES | {"failed_precondition", "aborted"}
RECONFIGURE_COOLDOWN_SECONDS = 10
RAFT_PORT = 19091
# The cluster boots without this node. The driver adds it at its own address.
JOINING_NODE = 4
# The harness runs on stable disks, so every node keeps its first incarnation.
INCARNATION = 1
NO_RAFT_ADDRESS = "has no Raft address"
UNKNOWN_SESSION = "unknown client session"
# Nodes expire sessions idle for ten minutes of log time and sweep every minute.
SESSION_EXPIRED_SECONDS = 11 * 60
MAX_ABANDONED_SESSIONS = 8
# Few names, so the same field recurs across documents with a different type.
FIELDS = ["a", "b", "nested", "tags"]


class AcknowledgedWrite(NamedTuple):
    key: str
    body: str
    writer: int


class PendingWrite(NamedTuple):
    key: str
    body: str
    range_id: int
    term: int
    index: int


class AbandonedSession(NamedTuple):
    client_id: str
    registered: float


def node_ids() -> list[int]:
    """Node slots, the ids in the node configurations."""
    return list(range(1, len(replicas()) + 1))


def member(node: int) -> str:
    """The Raft member id the admin API names a slot's node by."""
    return str((node << 32) | INCARNATION)


def raft_addr(node: int) -> str:
    return f"{urlsplit(replicas()[node - 1]).hostname}:{RAFT_PORT}"


def client_addr(node: int) -> str:
    return urlsplit(replicas()[node - 1]).netloc


def write(replica: Replica, key: str, value: int) -> AcknowledgedWrite:
    client_id = rpc(replica.url, "RegisterSession", SESSION_RANGE)["clientId"]
    body = base64.b64encode(str(value).encode()).decode()
    rpc(
        replica.url,
        "Put",
        {
            "clientId": client_id,
            "sequence": "1",
            "namespace": NAMESPACE,
            "key": key,
            "body": body,
            "ifNoneMatch": True,
        },
    )
    return AcknowledgedWrite(key, body, replica.node_id)


def read(replica: Replica, key: str) -> str | None:
    try:
        response = rpc(replica.url, "Get", {"namespace": NAMESPACE, "key": key})
        return response["body"]
    except MissingKey:
        return None


def value(case: hegel.TestCase, depth: int = 0) -> object:
    """A JSON value of a drawn type, nesting at most twice."""
    kinds = ["int", "text", "bool", "null"] + (["list", "object"] if depth < 2 else [])
    kind = case.draw(generators.sampled_from(kinds))
    if kind == "int":
        return case.draw(generators.integers(min_value=-1_000_000, max_value=1_000_000))
    if kind == "text":
        return f"t{case.draw(generators.integers(min_value=0, max_value=100))}"
    if kind == "bool":
        return case.draw(generators.sampled_from([True, False]))
    if kind == "list":
        return [value(case, depth + 1) for _ in range(case.draw(generators.integers(0, 3)))]
    if kind == "object":
        return document(case, depth + 1)
    return None


def document(case: hegel.TestCase, depth: int = 0) -> dict[str, object]:
    """A JSON object over a few recurring fields and, now and then, a new one."""
    names = FIELDS + [f"f{case.draw(generators.integers(min_value=0, max_value=1_000))}"]
    count_fields = case.draw(generators.integers(min_value=0, max_value=4))
    return {case.draw(generators.sampled_from(names)): value(case, depth) for _ in range(count_fields)}


def membership(replica: Replica) -> tuple[list[int], list[int]]:
    """The voters and learners the replica follows."""
    response = rpc(replica.url, "Membership", {}, service=ADMIN)
    voters = sorted(slot(node) for node in response.get("voters", []))
    learners = sorted(slot(node) for node in response.get("learners", []))
    return voters, learners


def change_membership(replica: Replica, change: str, node: int) -> None:
    # Only ADD_LEARNER reads the addresses, so every change can carry them.
    rpc(
        replica.url,
        "ChangeMembership",
        {
            "change": change,
            "nodeId": member(node),
            "raftAddr": raft_addr(node),
            "clientAddr": client_addr(node),
        },
        service=ADMIN,
        transient=MEMBERSHIP_TRANSIENT_CODES,
    )


def matches(replica: Replica, acknowledged: AcknowledgedWrite) -> bool:
    actual = read(replica, acknowledged.key)
    agrees = actual == acknowledged.body
    details = {
        "key": acknowledged.key,
        "expected": acknowledged.body,
        "actual": actual,
        "writer": acknowledged.writer,
        "reader": replica.node_id,
    }
    properties.always(agrees, "Acknowledged immutable key returns the written value", details)
    properties.sometimes(
        agrees and replica.node_id != acknowledged.writer,
        "Acknowledged key is read from another leader",
        details,
    )
    return agrees


class Workload(
    BankRules,
    CycleRules,
    CheckRules,
    ProbeRules,
    RetentionRules,
    LivenessRules,
    SqlRules,
    TxnRefRules,
    hegel.StateMachine,
):
    def __init__(self) -> None:
        super().__init__()
        self.lock = Lock()
        self.keys = count()
        self.acknowledged: deque[AcknowledgedWrite] = deque(maxlen=256)
        self.pending_writes: deque[PendingWrite] = deque(maxlen=256)
        self.last_reconfigure = 0.0
        self.abandoned: deque[AbandonedSession] = deque()
        self.tables = Tables()
        self.streams = Streams()

    def take_reconfigure_turn(self) -> bool:
        """Admit one membership or leadership change per cooldown."""
        with self.lock:
            now = time.monotonic()
            if now - self.last_reconfigure < RECONFIGURE_COOLDOWN_SECONDS:
                return False
            self.last_reconfigure = now
            return True

    @hegel.rule(weight=2)
    def put(self, case: hegel.TestCase) -> None:
        value = case.draw(generators.integers(min_value=0, max_value=1_000_000))
        with self.lock:
            key = f"generated/{next(self.keys)}"
        first_replica = case.draw(generators.integers(0, len(replicas()) - 1))
        try:
            replica = leader(first_replica, REGISTERS)
            client_id = rpc(replica.url, "RegisterSession", SESSION_RANGE)["clientId"]
            body = base64.b64encode(str(value).encode()).decode()
            try:
                rpc(
                    replica.url,
                    "Put",
                    {
                        "clientId": client_id,
                        "sequence": "1",
                        "namespace": NAMESPACE,
                        "key": key,
                        "body": body,
                        "ifNoneMatch": True,
                    },
                )
            except ProposalPending as pending:
                with self.lock:
                    self.pending_writes.append(
                        PendingWrite(key, body, pending.range_id, pending.term, pending.index)
                    )
                return
            acknowledged = AcknowledgedWrite(key, body, replica.node_id)
        except Unavailable:
            # An ambiguous write may land. The key is never reused.
            return
        with self.lock:
            self.acknowledged.append(acknowledged)
        properties.reachable("A Put is acknowledged")

    @hegel.rule(weight=2)
    def resolve_pending(self, case: hegel.TestCase) -> None:
        """Resolve a ProposalPending write via ProposalStatus and assert that
        SUPERSEDED is never visible and COMMITTED is always visible."""
        with self.lock:
            pending_list = list(self.pending_writes)
        if not pending_list:
            return
        pending = case.draw(generators.sampled_from(pending_list))
        first_replica = case.draw(generators.integers(0, len(replicas()) - 1))
        try:
            replica = leader(first_replica, REGISTERS)
            response = rpc(
                replica.url,
                "ProposalStatus",
                {
                    "rangeId": str(pending.range_id),
                    "term": str(pending.term),
                    "index": str(pending.index),
                },
            )
            state = response.get("state", "")
            if state == "STATE_PENDING":
                return
            actual = read(leader(first_replica, REGISTERS), pending.key)
        except Compacted as compacted_err:
            with self.lock:
                if pending in self.pending_writes:
                    self.pending_writes.remove(pending)
            properties.reachable(
                "A ProposalPending write was compacted before resolution",
                {
                    "key": pending.key,
                    "range_id": pending.range_id,
                    "term": pending.term,
                    "index": pending.index,
                    "snapshot_index": compacted_err.snapshot_index,
                    "snapshot_term": compacted_err.snapshot_term,
                },
            )
            return
        except Unavailable:
            return
        details = {
            "key": pending.key,
            "expected": pending.body,
            "actual": actual,
            "range_id": pending.range_id,
            "term": pending.term,
            "index": pending.index,
            "state": state,
        }
        if state == "STATE_COMMITTED":
            properties.always(
                actual == pending.body,
                "A committed ProposalPending write is visible",
                details,
            )
            properties.reachable("A ProposalPending write resolves as committed", details)
        elif state == "STATE_SUPERSEDED":
            properties.always(
                actual is None,
                "A superseded ProposalPending write is not visible",
                details,
            )
            properties.reachable("A ProposalPending write resolves as superseded", details)
        else:
            properties.unreachable("ProposalStatus returns an unexpected state", details)
            return
        with self.lock:
            if pending in self.pending_writes:
                self.pending_writes.remove(pending)

    @hegel.rule(weight=2)
    def ingest_documents(self, case: hegel.TestCase) -> None:
        """Ingest a few documents whose fields appear and change type, then
        count the table on a leader. The count equals the acknowledged rows."""
        documents = [document(case) for _ in range(case.draw(generators.integers(1, 8)))]
        writer = case.draw(generators.integers(0, len(replicas()) - 1))
        reader = case.draw(generators.integers(0, len(replicas()) - 1))
        try:
            self.tables.check_rows(writer, reader, documents)
        except Unavailable:
            return

    @hegel.rule(weight=1)
    def reconfigure(self, case: hegel.TestCase) -> None:
        """Move membership one server at a time: promote a learner, else
        shrink a full cluster, else add the missing node back as a learner."""
        if not self.take_reconfigure_turn():
            return
        ids = node_ids()
        first_replica = case.draw(generators.integers(0, len(replicas()) - 1))
        try:
            replica = leader(first_replica)
            voters, learners = membership(replica)
            if learners:
                change, node = "MEMBERSHIP_CHANGE_ADD_VOTER", learners[0]
            elif voters == ids:
                change, node = (
                    "MEMBERSHIP_CHANGE_REMOVE_VOTER",
                    case.draw(generators.sampled_from(voters)),
                )
            else:
                change, node = (
                    "MEMBERSHIP_CHANGE_ADD_LEARNER",
                    next(node for node in ids if node not in voters),
                )
            change_membership(replica, change, node)
        except Unavailable:
            return
        properties.reachable(
            "A membership change commits",
            {"change": change, "node": node, "voters": voters, "learners": learners},
        )

    @hegel.rule(weight=1)
    def add_server(self, case: hegel.TestCase) -> None:
        """Add the node the cluster booted without: as a learner at its own
        address, then as a voter on a later call."""
        if not self.take_reconfigure_turn():
            return
        first_replica = case.draw(generators.integers(0, len(replicas()) - 1))
        try:
            replica = leader(first_replica)
            voters, learners = membership(replica)
            if JOINING_NODE in voters:
                return
            if JOINING_NODE in learners:
                change = "MEMBERSHIP_CHANGE_ADD_VOTER"
            else:
                change = "MEMBERSHIP_CHANGE_ADD_LEARNER"
            change_membership(replica, change, JOINING_NODE)
        except Unavailable:
            return
        if change == "MEMBERSHIP_CHANGE_ADD_VOTER":
            properties.reachable(
                "A node joins at a new address",
                {"node": JOINING_NODE, "raft_addr": raft_addr(JOINING_NODE), "voters": voters},
            )

    @hegel.rule(weight=1)
    def set_members(self, case: hegel.TestCase) -> None:
        """Replace the voters with three or four of the ids in one request,
        keeping the rest as learners. Moving more than one voter goes
        through joint consensus (§4.3)."""
        if not self.take_reconfigure_turn():
            return
        ids = node_ids()
        voter_sets = [ids] + [[node for node in ids if node != out] for out in ids]
        target = case.draw(generators.sampled_from(voter_sets))
        learners = [node for node in ids if node not in target]
        first_replica = case.draw(generators.integers(0, len(replicas()) - 1))
        try:
            replica = leader(first_replica)
            voters, _ = membership(replica)
            rpc(
                replica.url,
                "SetMembers",
                {
                    "voters": [member(node) for node in target],
                    "learners": [member(node) for node in learners],
                },
                service=ADMIN,
                transient=MEMBERSHIP_TRANSIENT_CODES,
                # Until the joining node is added at its address, no server can name it.
                refused=(NO_RAFT_ADDRESS,),
            )
        except (Unavailable, Refused):
            return
        if len(set(voters) ^ set(target)) > 1:
            properties.reachable(
                "A joint membership change commits", {"from": voters, "to": target}
            )

    @hegel.rule(weight=1)
    def transfer(self, case: hegel.TestCase) -> None:
        """Hand leadership to another voter (§3.10)."""
        if not self.take_reconfigure_turn():
            return
        first_replica = case.draw(generators.integers(0, len(replicas()) - 1))
        try:
            replica = leader(first_replica)
            voters, _ = membership(replica)
            targets = [node for node in voters if node != replica.node_id]
            if not targets:
                return
            target = case.draw(generators.sampled_from(targets))
            rpc(
                replica.url,
                "TransferLeadership",
                {"nodeId": member(target)},
                service=ADMIN,
                transient=MEMBERSHIP_TRANSIENT_CODES,
            )
            # The old leader steps down before it hears from the new one, so ask the target.
            status = rpc(replicas()[target - 1], "Status", {})
        except Unavailable:
            return
        if status["mode"] == "leader":
            properties.reachable(
                "A leadership transfer completes", {"from": replica.node_id, "to": target}
            )

    @hegel.rule(weight=1)
    def abandon_session(self, case: hegel.TestCase) -> None:
        """Register sessions and never use them. Once one has been idle past
        the expiry, a Put on it must be refused as an unknown session (§6.3)."""
        now = time.monotonic()
        with self.lock:
            due = (
                bool(self.abandoned)
                and now - self.abandoned[0].registered > SESSION_EXPIRED_SECONDS
            )
            session = self.abandoned.popleft() if due else None
            full = len(self.abandoned) >= MAX_ABANDONED_SESSIONS
        if session is None and full:
            return
        first_replica = case.draw(generators.integers(0, len(replicas()) - 1))
        try:
            replica = leader(first_replica)
            if session is None:
                client_id = rpc(replica.url, "RegisterSession", SESSION_RANGE)["clientId"]
                with self.lock:
                    self.abandoned.append(AbandonedSession(client_id, time.monotonic()))
                return
            refusal = self.put_abandoned(replica, session)
        except Unavailable:
            return
        details = {
            "client_id": session.client_id,
            "idle_seconds": now - session.registered,
            "replica": replica.node_id,
            "refusal": refusal,
        }
        expired = refusal == ("invalid_argument", UNKNOWN_SESSION)
        properties.always(expired, "An abandoned session is refused as unknown", details)
        if expired:
            properties.reachable("An abandoned session expires", details)

    @staticmethod
    def put_abandoned(replica: Replica, session: AbandonedSession) -> tuple[str, str] | None:
        """The code and message a Put on the session is refused with, or None
        if the Put is acknowledged."""
        try:
            rpc(
                replica.url,
                "Put",
                {
                    "clientId": session.client_id,
                    "sequence": "1",
                    "namespace": NAMESPACE,
                    "key": f"abandoned/{session.client_id}",
                    "body": base64.b64encode(b"abandoned").decode(),
                    "ifNoneMatch": True,
                },
                refused=(UNKNOWN_SESSION,),
            )
        except Refused as refusal:
            return refusal.code, refusal.message
        return None

    @hegel.rule(weight=2)
    def txn_append(self, case: hegel.TestCase) -> None:
        """Append to the stream with a Txn on the head's revision."""
        try:
            start = case.draw(generators.integers(0, len(replicas()) - 1))
            self.streams.append(leader(start, STREAM_KEYS))
        except Unavailable:
            return

    @hegel.rule(weight=1)
    def follow(self, case: hegel.TestCase) -> None:
        """Watch the stream on any replica from the last revision received."""
        node = case.draw(generators.integers(0, len(replicas()) - 1))
        try:
            self.streams.follow(Replica(replicas()[node], node + 1))
        except Unavailable:
            return

    @hegel.rule(weight=1)
    def slow_follow(self, case: hegel.TestCase) -> None:
        """Watch a range on any replica and stall the reader while other ranges are written."""
        node = case.draw(generators.integers(0, len(replicas()) - 1))
        try:
            self.streams.slow_follow(Replica(replicas()[node], node + 1))
        except Unavailable:
            return

    @hegel.rule(weight=3)
    def get(self, case: hegel.TestCase) -> None:
        with self.lock:
            writes = list(self.acknowledged)
        if not writes:
            return
        acknowledged = case.draw(generators.sampled_from(writes))
        first_replica = case.draw(generators.integers(0, len(replicas()) - 1))
        try:
            matches(leader(first_replica, REGISTERS), acknowledged)
        except Unavailable:
            return


@hegel.main(phases=[hegel.Phase.generate])
def exercise(case: hegel.TestCase) -> None:
    # The nodes start once their limits are drawn, so every timeline runs its own.
    draw_nodes(lambda low, high: case.draw(generators.integers(low, high)))
    wait_for_cluster()
    hegel.run_state_machine(case, Workload(), steps=2**63 - 1, max_concurrency=4)


def wait_for_cluster() -> None:
    print("Waiting for every replica to answer and a serving leader", flush=True)
    while True:
        try:
            for url in replicas():
                rpc(url, "Status", {})
            read(leader(key=REGISTERS), "readiness-check")
            return
        except Unavailable:
            time.sleep(0.1)


def smoke(arguments: list[str]) -> None:
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        try:
            replica = leader(key=REGISTERS)
            if arguments == ["write"]:
                print(json.dumps(write(replica, "smoke", 42)._asdict()), flush=True)
                return
            acknowledged = AcknowledgedWrite(**json.loads(arguments[1]))
            if arguments[0] == "read-other" and replica.node_id == acknowledged.writer:
                time.sleep(0.1)
                continue
            if not matches(replica, acknowledged):
                raise SystemExit("a serving leader lost the acknowledged smoke write")
            print(f"Replica {replica.node_id} returned the acknowledged write", flush=True)
            return
        except Unavailable:
            time.sleep(0.1)
    raise SystemExit(f"{arguments[0]} did not find a serving leader before the deadline")


if __name__ == "__main__":
    if sys.argv[1:] == ["ready"]:
        wait_for_cluster()
    elif len(sys.argv) > 1:
        smoke(sys.argv[1:])
    else:
        # The nodes wait for the limits exercise draws, so no node serves yet.
        properties.setup_complete({"replicas": replicas()})
        while not WORKLOAD_ACTIVE.exists():
            time.sleep(0.1)
        properties.reachable("The workload starts")
        exercise()

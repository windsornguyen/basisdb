#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

"""Check that acknowledged immutable keys and ingested table rows remain
readable across Raft leaders, while membership, leadership and client
sessions change underneath them."""

import base64
import http.client
import json
import os
import sys
import time
from collections import deque
from itertools import count
from pathlib import Path
from threading import Lock
from typing import NamedTuple
from urllib.error import HTTPError, URLError
from urllib.parse import urlsplit
from urllib.request import Request, urlopen

import hegel
from antithesis import assertions, lifecycle
from hegel import generators

SERVICE = "basisdb.kv.v1.KvService"
ADMIN = "basisdb.admin.v1.AdminService"
NAMESPACE = "fault-test"
WORKLOAD_ACTIVE = Path("/workload-active")
REQUEST_TIMEOUT_SECONDS = 1
TRANSIENT_CODES = {"aborted", "canceled", "deadline_exceeded", "resource_exhausted", "unavailable"}
# A membership change can be refused for reasons the cluster expects: the
# learner has not caught up, or another change has not committed yet.
MEMBERSHIP_TRANSIENT_CODES = TRANSIENT_CODES | {"failed_precondition", "aborted"}
RECONFIGURE_COOLDOWN_SECONDS = 10
RAFT_PORT = 19091
# The cluster boots without this node; the driver adds it at its own address.
JOINING_NODE = 4
# The harness runs on stable disks, so every node keeps its first incarnation.
INCARNATION = 1
NO_RAFT_ADDRESS = "has no Raft address"
UNKNOWN_SESSION = "unknown client session"
# Nodes expire sessions idle for ten minutes of log time and sweep every minute.
SESSION_EXPIRED_SECONDS = 11 * 60
MAX_ABANDONED_SESSIONS = 8
TABLE = "docs"
# Few names, so the same field recurs across documents with a different type.
FIELDS = ["a", "b", "nested", "tags"]


class Replica(NamedTuple):
    url: str
    node_id: int


class AcknowledgedWrite(NamedTuple):
    key: str
    body: str
    writer: int


class AbandonedSession(NamedTuple):
    client_id: str
    registered: float


class Unavailable(Exception):
    """The request never obtained a definitive response."""


class MissingKey(Exception):
    """A serving leader reported that the key does not exist."""


class Refused(Exception):
    """The replica refused the request with an error the caller expects."""

    def __init__(self, code: str, message: str) -> None:
        super().__init__(f"{code}: {message}")
        self.code = code
        self.message = message


def rpc(
    url: str,
    method: str,
    request: dict[str, str | bool | list[str]],
    service: str = SERVICE,
    transient: set[str] = TRANSIENT_CODES,
    refused: tuple[str, ...] = (),
) -> dict[str, str]:
    target = f"{url}/{service}/{method}"
    return call(target, method, json.dumps(request).encode(), transient, refused)


def call(
    target: str,
    method: str,
    data: bytes | None,
    transient: set[str] = TRANSIENT_CODES,
    refused: tuple[str, ...] = (),
) -> dict[str, str]:
    """POST data to target, or GET it when data is None, and classify a
    refusal by its Connect error code."""
    message = Request(
        target,
        data=data,
        headers={"Content-Type": "application/json", "Connect-Protocol-Version": "1"},
    )
    try:
        with urlopen(message, timeout=REQUEST_TIMEOUT_SECONDS) as response:
            return json.load(response)
    except HTTPError as error:
        try:
            details = json.load(error)
        except ValueError as undecodable:
            raise Unavailable(f"HTTP {error.code} without a Connect body") from undecodable
        code = details.get("code", "")
        if code in transient:
            raise Unavailable(str(details)) from error
        if code == "failed_precondition" and details.get("message", "").lower().startswith(
            "not leader"
        ):
            raise Unavailable(str(details)) from error
        if code == "not_found" and method in ("Get", "Count"):
            raise MissingKey(str(details)) from error
        message = details.get("message", "")
        if any(text in message for text in refused):
            raise Refused(code, message) from error
        assertions.unreachable(
            "KV API returns only expected error codes",
            {"target": target, "method": method, "details": details},
        )
        raise Unavailable(str(details)) from error
    except (URLError, TimeoutError, ConnectionError, http.client.HTTPException) as error:
        raise Unavailable(str(error)) from error


def replicas() -> list[str]:
    """Client URLs of every node, in node id order from 1."""
    return os.environ["BASISDB_NODES"].split(",")


def node_ids() -> list[int]:
    """Node slots, the ids in the node configurations."""
    return list(range(1, len(replicas()) + 1))


def slot(member: int | str) -> int:
    """The slot of a Raft member id, which packs the slot above the incarnation."""
    return int(member) >> 32


def member(node: int) -> str:
    """The Raft member id the admin API names a slot's node by."""
    return str((node << 32) | INCARNATION)


def raft_addr(node: int) -> str:
    return f"{urlsplit(replicas()[node - 1]).hostname}:{RAFT_PORT}"


def leader(start: int = 0) -> Replica:
    urls = replicas()
    for url in urls[start:] + urls[:start]:
        try:
            status = rpc(url, "Status", {})
        except Unavailable:
            continue
        if status["mode"] == "leader":
            return Replica(url, slot(status["nodeId"]))
    raise Unavailable("no replica reports leadership")


def write(replica: Replica, key: str, value: int) -> AcknowledgedWrite:
    client_id = rpc(replica.url, "RegisterSession", {})["clientId"]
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


def ingest(replica: Replica, documents: list[dict[str, object]]) -> None:
    lines = "".join(json.dumps(document) + "\n" for document in documents)
    call(f"{replica.url}/v1/tables/{TABLE}/ingest", "Ingest", lines.encode())


def table_rows(replica: Replica) -> int:
    """The rows a linearizable count reports; a table never ingested has none."""
    try:
        return int(call(f"{replica.url}/v1/tables/{TABLE}/count", "Count", None)["rows"])
    except MissingKey:
        return 0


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
    # Only ADD_LEARNER reads the address, so every change can carry it.
    rpc(
        replica.url,
        "ChangeMembership",
        {"change": change, "nodeId": member(node), "raftAddr": raft_addr(node)},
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
    assertions.always(agrees, "Acknowledged immutable key returns the written value", details)
    assertions.sometimes(
        agrees and replica.node_id != acknowledged.writer,
        "Acknowledged key is read from another leader",
        details,
    )
    return agrees


class Workload(hegel.StateMachine):
    def __init__(self) -> None:
        super().__init__()
        self.lock = Lock()
        self.keys = count()
        self.acknowledged: deque[AcknowledgedWrite] = deque(maxlen=256)
        self.last_reconfigure = 0.0
        self.abandoned: deque[AbandonedSession] = deque()
        # Rows acknowledged by an ingest, and rows sent at all, which an
        # ambiguous ingest may or may not have added.
        self.rows_acknowledged = 0
        self.rows_sent = 0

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
            acknowledged = write(leader(first_replica), key, value)
        except Unavailable:
            # An ambiguous write may land. The key is never reused.
            return
        with self.lock:
            self.acknowledged.append(acknowledged)
        assertions.reachable("A Put is acknowledged")

    @hegel.rule(weight=2)
    def ingest_documents(self, case: hegel.TestCase) -> None:
        """Ingest a few documents whose fields appear and change type, then
        count the table on a leader. The count covers every acknowledged row
        and never exceeds the rows sent."""
        documents = [document(case) for _ in range(case.draw(generators.integers(1, 8)))]
        with self.lock:
            self.rows_sent += len(documents)
        first_replica = case.draw(generators.integers(0, len(replicas()) - 1))
        try:
            ingest(leader(first_replica), documents)
        except Unavailable:
            return
        with self.lock:
            self.rows_acknowledged += len(documents)
            acknowledged = self.rows_acknowledged
        try:
            replica = leader(case.draw(generators.integers(0, len(replicas()) - 1)))
            rows = table_rows(replica)
        except Unavailable:
            return
        with self.lock:
            sent = self.rows_sent
        details = {"rows": rows, "acknowledged": acknowledged, "sent": sent, "reader": replica.node_id}
        assertions.always(
            acknowledged <= rows <= sent, "Ingested rows are never lost or duplicated", details
        )
        assertions.reachable("A table is queried after ingest", details)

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
        assertions.reachable(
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
            assertions.reachable(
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
            assertions.reachable(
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
            assertions.reachable(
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
                client_id = rpc(replica.url, "RegisterSession", {})["clientId"]
                with self.lock:
                    self.abandoned.append(AbandonedSession(client_id, time.monotonic()))
                return
            refusal = self.put_on_abandoned(replica, session)
        except Unavailable:
            return
        details = {
            "client_id": session.client_id,
            "idle_seconds": now - session.registered,
            "replica": replica.node_id,
            "refusal": refusal,
        }
        expired = refusal == ("invalid_argument", UNKNOWN_SESSION)
        assertions.always(expired, "An abandoned session is refused as unknown", details)
        if expired:
            assertions.reachable("An abandoned session expires", details)

    @staticmethod
    def put_on_abandoned(replica: Replica, session: AbandonedSession) -> tuple[str, str] | None:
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

    @hegel.rule(weight=3)
    def get(self, case: hegel.TestCase) -> None:
        with self.lock:
            writes = list(self.acknowledged)
        if not writes:
            return
        acknowledged = case.draw(generators.sampled_from(writes))
        first_replica = case.draw(generators.integers(0, len(replicas()) - 1))
        try:
            matches(leader(first_replica), acknowledged)
        except Unavailable:
            return


@hegel.main(phases=[hegel.Phase.generate])
def exercise(case: hegel.TestCase) -> None:
    hegel.run_state_machine(case, Workload(), steps=2**63 - 1, max_concurrency=4)


def wait_for_cluster() -> None:
    print("Waiting for every replica to answer and a serving leader", flush=True)
    while True:
        try:
            for url in replicas():
                rpc(url, "Status", {})
            read(leader(), "readiness-check")
            return
        except Unavailable:
            time.sleep(0.1)


def smoke(arguments: list[str]) -> None:
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        try:
            replica = leader()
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
    if len(sys.argv) > 1:
        smoke(sys.argv[1:])
    else:
        wait_for_cluster()
        lifecycle.setup_complete({"replicas": replicas()})
        while not WORKLOAD_ACTIVE.exists():
            time.sleep(0.1)
        assertions.reachable("The workload starts")
        exercise()

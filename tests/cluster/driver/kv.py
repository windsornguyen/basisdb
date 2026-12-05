#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

"""Connect JSON calls to the replicas, classified by their outcome."""

import base64
import http.client
import json
import os
import ssl
from functools import cache
from typing import NamedTuple
from urllib.error import HTTPError, URLError
from urllib.request import Request, urlopen

import properties

SERVICE = "basisdb.kv.v1.KvService"
ADMIN = "basisdb.admin.v1.AdminService"
# Fixed test tokens, whose SHA-256 digests are in config/node-*.toml.
CLIENT_TOKEN = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff"
ADMIN_TOKEN = "ffeeddccbbaa99887766554433221100ffeeddccbbaa99887766554433221100"
TOKENS = {SERVICE: CLIENT_TOKEN, ADMIN: ADMIN_TOKEN}
REQUEST_TIMEOUT_SECONDS = 1
TRANSIENT_CODES = {"aborted", "canceled", "deadline_exceeded", "resource_exhausted", "unavailable"}
# The Connect type of the detail a follower attaches when it refuses.
NOT_LEADER_TYPE = "basisdb.kv.v1.NotLeader"
PROPOSAL_PENDING_TYPE = "basisdb.kv.v1.ProposalPending"
COMPACTED_TYPE = "basisdb.kv.v1.Compacted"


class Replica(NamedTuple):
    url: str
    node_id: int


class Unavailable(Exception):
    """The request never obtained a definitive response, and `code` is the
    Connect code of a transient refusal, empty for any other cause."""

    def __init__(self, message: str, code: str = "") -> None:
        super().__init__(message)
        self.code = code


class NotLeader(Unavailable):
    """A follower refused and named the leader: its slot, 0 when unknown, and
    its client URL, empty when unknown."""

    def __init__(self, slot: int, client_url: str) -> None:
        super().__init__(f"not leader; the leader is node {slot} at {client_url!r}")
        self.slot = slot
        self.client_url = client_url


class ProposalPending(Unavailable):
    """A leader appended a proposal at (range_id, term, index) before failing to
    finish applying it, such as after losing leadership."""

    def __init__(self, term: int, index: int, range_id: int) -> None:
        super().__init__(
            f"proposal pending at range {range_id} term {term} index {index}", "unavailable"
        )
        self.term = term
        self.index = index
        self.range_id = range_id


class MissingKey(Exception):
    """A serving leader reported that the key does not exist."""


class Refused(Exception):
    """The replica refused the request with an error the caller expects."""

    def __init__(self, code: str, message: str) -> None:
        super().__init__(f"{code}: {message}")
        self.code = code
        self.message = message


class Compacted(Refused):
    """A ProposalStatus query landed below the snapshot boundary and could not
    be decided without guessing."""

    def __init__(self, snapshot_index: int, snapshot_term: int, range_id: int) -> None:
        super().__init__(
            "out_of_range",
            f"compacted at range {range_id} snapshot ({snapshot_index}, {snapshot_term})",
        )
        self.snapshot_index = snapshot_index
        self.snapshot_term = snapshot_term
        self.range_id = range_id


@cache
def tls_context() -> ssl.SSLContext | None:
    """Load the configured client identity once, after test certificates exist."""
    if os.environ.get("BASISDB_TLS") != "1":
        return None
    context = ssl.create_default_context(cafile="/certs/peer-ca.crt")
    context.load_cert_chain("/certs/client.crt", "/certs/client.key")
    return context


def rpc(
    url: str,
    method: str,
    request: dict[str, str | bool | list[str]],
    service: str = SERVICE,
    transient: set[str] = TRANSIENT_CODES,
    refused: tuple[str, ...] = (),
) -> dict[str, str]:
    target = f"{url}/{service}/{method}"
    body = json.dumps(request).encode()
    return call(target, method, body, transient, refused, TOKENS[service])


def call(
    target: str,
    method: str,
    data: bytes | None,
    transient: set[str] = TRANSIENT_CODES,
    refused: tuple[str, ...] = (),
    token: str = CLIENT_TOKEN,
) -> dict[str, str]:
    """POST data to target, or GET it when data is None, with token as the
    bearer credential, and classify a refusal by its Connect error code."""
    message = Request(
        target,
        data=data,
        headers={
            "Authorization": f"Bearer {token}",
            "Content-Type": "application/json",
            "Connect-Protocol-Version": "1",
        },
    )
    try:
        with urlopen(message, timeout=REQUEST_TIMEOUT_SECONDS, context=tls_context()) as response:
            return json.load(response)
    except HTTPError as error:
        try:
            details = json.load(error)
        except ValueError as undecodable:
            raise Unavailable(f"HTTP {error.code} without a Connect body") from undecodable
        code = details.get("code", "")
        pending = proposal_pending(details)
        if code == "unavailable" and pending is not None:
            properties.reachable(
                "A deposed leader returns ProposalPending",
                {"range_id": pending.range_id, "term": pending.term, "index": pending.index},
            )
            raise pending from error
        if code in transient:
            raise Unavailable(str(details), code) from error
        refusal = not_leader(details)
        if code == "failed_precondition" and refusal is not None:
            properties.reachable(
                "A follower names the leader's client URL",
                {"slot": refusal.slot, "client_url": refusal.client_url},
            )
            raise refusal from error
        compacted_detail = compacted(details)
        if code == "out_of_range" and compacted_detail is not None:
            raise compacted_detail from error
        if code == "not_found" and method in ("Get", "Count"):
            raise MissingKey(str(details)) from error
        message = details.get("message", "")
        if any(text in message for text in refused):
            raise Refused(code, message) from error
        properties.unreachable(
            "KV API returns only expected error codes",
            {"target": target, "method": method, "details": details},
        )
        raise Unavailable(str(details)) from error
    except (URLError, TimeoutError, ConnectionError, ssl.SSLError, http.client.HTTPException) as error:
        raise Unavailable(str(error)) from error


def not_leader(details: dict[str, object]) -> NotLeader | None:
    """The NotLeader detail of a Connect error body, decoded from its protobuf value."""
    for detail in details.get("details", []):
        if detail.get("type") == NOT_LEADER_TYPE:
            value = detail.get("value", "")
            fields = protobuf_fields(base64.b64decode(value + "=" * (-len(value) % 4)))
            return NotLeader(int(fields.get(1, 0)), bytes(fields.get(2, b"")).decode())
    return None


def proposal_pending(details: dict[str, object]) -> ProposalPending | None:
    """The ProposalPending detail of a Connect error body, decoded from its protobuf value."""
    for detail in details.get("details", []):
        if detail.get("type") == PROPOSAL_PENDING_TYPE:
            value = detail.get("value", "")
            fields = protobuf_fields(base64.b64decode(value + "=" * (-len(value) % 4)))
            return ProposalPending(
                int(fields.get(1, 0)), int(fields.get(2, 0)), int(fields.get(3, 0))
            )
    return None


def compacted(details: dict[str, object]) -> Compacted | None:
    """The Compacted detail of a Connect error body, decoded from its protobuf value."""
    for detail in details.get("details", []):
        if detail.get("type") == COMPACTED_TYPE:
            value = detail.get("value", "")
            fields = protobuf_fields(base64.b64decode(value + "=" * (-len(value) % 4)))
            return Compacted(int(fields.get(1, 0)), int(fields.get(2, 0)), int(fields.get(3, 0)))
    return None


def protobuf_fields(data: bytes) -> dict[int, int | bytes]:
    """The varint and length-delimited fields of a protobuf message, by number."""
    fields: dict[int, int | bytes] = {}
    offset = 0
    while offset < len(data):
        key, offset = varint(data, offset)
        number, wire_type = key >> 3, key & 7
        if wire_type == 0:
            fields[number], offset = varint(data, offset)
        elif wire_type == 2:
            length, offset = varint(data, offset)
            fields[number] = data[offset : offset + length]
            offset += length
        else:
            raise ValueError(f"unexpected protobuf wire type {wire_type}")
    return fields


def varint(data: bytes, offset: int) -> tuple[int, int]:
    value, shift = 0, 0
    while True:
        byte = data[offset]
        offset += 1
        value |= (byte & 0x7F) << shift
        if not byte & 0x80:
            return value, offset
        shift += 7


def replicas() -> list[str]:
    """Client URLs of every node, in node id order from 1."""
    return os.environ["BASISDB_NODES"].split(",")


def slot(member: int | str) -> int:
    """The slot of a Raft member id, which packs the slot above the incarnation."""
    return int(member) >> 32


def range_status(status: dict[str, object], key: bytes) -> dict[str, str]:
    """The entry of a Status response for the range holding key. Each range
    spans [startKey, endKey), and the last range's empty endKey is unbounded."""
    for entry in status["ranges"]:
        start = base64.b64decode(entry.get("startKey", ""))
        end = base64.b64decode(entry.get("endKey", ""))
        if start <= key and (not end or key < end):
            return entry
    raise ValueError(f"no range holds key {key!r}")


def span(url: str, key: bytes) -> tuple[bytes, bytes]:
    """The [start, end) of the range holding key on the node at url. An empty
    end is unbounded."""
    for _, start, end in spans(url):
        if start <= key and (not end or key < end):
            return start, end
    raise ValueError(f"no range holds key {key!r}")


def spans(url: str) -> list[tuple[int, bytes, bytes]]:
    """Each range's id and [start, end) on the node at url, in key order."""
    return [
        (
            int(entry["rangeId"]),
            base64.b64decode(entry.get("startKey", "")),
            base64.b64decode(entry.get("endKey", "")),
        )
        for entry in rpc(url, "Status", {})["ranges"]
    ]


def leader(start: int = 0, key: bytes = b"") -> Replica:
    """The replica that leads the range holding key, trying nodes from start."""
    urls = replicas()
    for url in urls[start:] + urls[:start]:
        try:
            status = rpc(url, "Status", {})
        except Unavailable:
            continue
        if range_status(status, key).get("mode") == "leader":
            return Replica(url, slot(status["nodeId"]))
    raise Unavailable(f"no replica leads the range holding {key!r}")

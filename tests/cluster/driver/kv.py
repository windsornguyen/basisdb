#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

"""Connect JSON calls to the replicas, classified by their outcome."""

import http.client
import json
import os
from typing import NamedTuple
from urllib.error import HTTPError, URLError
from urllib.request import Request, urlopen

from antithesis import assertions

SERVICE = "basisdb.kv.v1.KvService"
ADMIN = "basisdb.admin.v1.AdminService"
# Fixed test tokens, whose SHA-256 digests are in config/node-*.toml.
CLIENT_TOKEN = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff"
ADMIN_TOKEN = "ffeeddccbbaa99887766554433221100ffeeddccbbaa99887766554433221100"
TOKENS = {SERVICE: CLIENT_TOKEN, ADMIN: ADMIN_TOKEN}
REQUEST_TIMEOUT_SECONDS = 1
TRANSIENT_CODES = {"aborted", "canceled", "deadline_exceeded", "resource_exhausted", "unavailable"}


class Replica(NamedTuple):
    url: str
    node_id: int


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


def slot(member: int | str) -> int:
    """The slot of a Raft member id, which packs the slot above the incarnation."""
    return int(member) >> 32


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

#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

"""The versioned API the Cycle, check and liveness rules share: Status
progress, Range at a revision, Txn on the leader, Digest and Watch."""

import base64
import http.client
import json
import ssl
import struct
from collections.abc import Callable, Iterator
from typing import NamedTuple, TypeVar
from urllib.error import HTTPError, URLError
from urllib.request import Request, urlopen

from kv import (
    ADMIN,
    CLIENT_TOKEN,
    REQUEST_TIMEOUT_SECONDS,
    SERVICE,
    NotLeader,
    Unavailable,
    leader,
    range_status,
    rpc,
    slot,
    tls_context,
)

# With a range end of one NUL byte, a range covers every key from its start.
EVERY_KEY = b"\0"
# A Range or Digest at a revision the node has not applied or has compacted.
REVISION_REFUSALS = ("is compacted", "is ahead of applied")
# Connect ends a stream with a message whose flags have this bit set.
END_STREAM = 0x02

Result = TypeVar("Result")


class Progress(NamedTuple):
    """What Status says about a node's log and store."""

    node: int
    range_id: int
    mode: str
    applied: int
    watermark: int
    installs: int
    uptime_ms: int
    generation: int


def b64(data: bytes) -> str:
    return base64.b64encode(data).decode()


def unb64(text: str) -> bytes:
    return base64.b64decode(text)


def prefix_end(prefix: bytes) -> bytes:
    """etcd's range end for every key that starts with prefix."""
    if not prefix:
        return EVERY_KEY
    return prefix[:-1] + bytes([prefix[-1] + 1])


def progress(url: str, key: bytes = b"") -> Progress:
    """What the node at url says about the range holding key. Each range
    numbers its own revisions, so its applied index and watermark are its own."""
    status = rpc(url, "Status", {})
    entry = range_status(status, key)
    return Progress(
        node=slot(status["nodeId"]),
        range_id=int(entry["rangeId"]),
        mode=entry.get("mode", ""),
        applied=int(entry.get("appliedIndex", 0)),
        watermark=int(entry.get("compactionWatermark", 0)),
        installs=int(entry.get("snapshotsInstalled", 0)),
        uptime_ms=int(status.get("uptimeMs", 0)),
        generation=int(entry.get("generation", 0)),
    )


def range_at(
    url: str, start: bytes, end: bytes, revision: int = 0, limit: int = 0
) -> dict[str, object]:
    """A Range of [start, end) at revision, 0 being linearizable on the
    leader. Refused when the node has not applied or has compacted it."""
    request = {"key": b64(start), "rangeEnd": b64(end), "revision": str(revision)}
    if limit:
        request["limit"] = str(limit)
    return rpc(url, "Range", request, refused=REVISION_REFUSALS)


def run(start: int, operation: Callable[[str], Result], key: bytes = b"") -> Result:
    """Run operation on the replica that leads the range holding key, or once
    more on the leader a follower's refusal names."""
    try:
        return operation(leader(start, key).url)
    except NotLeader as refusal:
        if not refusal.client_url:
            raise
        return operation(refusal.client_url)


def txn(url: str, request: dict[str, object]) -> dict[str, object]:
    return rpc(url, "Txn", request)


def digest(url: str, revision: int, range_id: int = 1) -> str:
    request = {"revision": str(revision), "rangeId": str(range_id)}
    response = rpc(url, "Digest", request, service=ADMIN, refused=REVISION_REFUSALS)
    return response["digest"]


def watch_directory_refusal(ended: dict[str, str] | None) -> bool:
    """The server refused a watch before it subscribed because metadata was absent."""
    return (
        ended is not None
        and ended.get("code") == "unavailable"
        and ended.get("message") == "range directory is not ready"
    )


def watch(
    url: str, start: bytes, end: bytes, revision: int, quiet: float = REQUEST_TIMEOUT_SECONDS
) -> Iterator[dict[str, object]]:
    """The messages a Watch from revision sends, the error that ends it
    included, until it falls quiet for `quiet` seconds or the caller stops."""
    body = json.dumps({"key": b64(start), "rangeEnd": b64(end), "startRevision": str(revision)})
    message = Request(
        f"{url}/{SERVICE}/Watch",
        data=struct.pack(">BI", 0, len(body)) + body.encode(),
        headers={
            "Authorization": f"Bearer {CLIENT_TOKEN}",
            "Content-Type": "application/connect+json",
            "Connect-Protocol-Version": "1",
        },
    )
    try:
        with urlopen(message, timeout=quiet, context=tls_context()) as response:
            while True:
                flags, length = struct.unpack(">BI", response.read(5))
                yield json.loads(response.read(length))
                if flags & END_STREAM:
                    return
    except TimeoutError:
        return
    except (HTTPError, URLError, ConnectionError, ssl.SSLError, http.client.HTTPException, struct.error) as error:
        raise Unavailable(str(error)) from error

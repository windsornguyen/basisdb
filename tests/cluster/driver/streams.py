#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

"""Append to one stream the way Flume does, and follow it with Watch.

An append reads the stream's head, then commits a Txn that moves the head
and writes the next record only if the head is still at the revision it
read. A follower watches the records from the revision after the last one
it received, on any replica, and checks what arrives against a Range at
the last revision it received. A slow follower stops reading its watch
while writes to other ranges commit, so the node's feed passes it by, and
checks that it still receives every write to its range."""

import base64
import http.client
import json
import ssl
import struct
import time
from concurrent.futures import ThreadPoolExecutor
from itertools import pairwise
from threading import Lock
from urllib.error import HTTPError, URLError
from urllib.request import Request, urlopen

import properties
from kv import (
    CLIENT_TOKEN,
    REQUEST_TIMEOUT_SECONDS,
    SERVICE,
    NotLeader,
    Refused,
    Replica,
    Unavailable,
    leader,
    rpc,
    span,
    tls_context,
)
from versioned import watch_directory_refusal

HEAD = base64.b64encode(b"s/head").decode()
RECORDS = base64.b64encode(b"s/r/").decode()
RECORDS_END = base64.b64encode(b"s/r0").decode()
WATCH_SECONDS = 2
# Connect ends a stream with a message whose flags have this bit set.
END_STREAM = 0x02
# A watch ends only when compaction passes the next revision it needs.
EXPECTED_ENDS = {"out_of_range"}
REVISION_REFUSALS = ("is compacted", "is ahead of applied")
# Every key: a range_end of "\0" reads every key at or above the key.
SLOW = base64.b64encode(b"slow/").decode()
SLOW_END = base64.b64encode(b"slow0").decode()
# Large values, so the events a stalled reader leaves unread fill the socket
# buffers and the node stops reading its feed for the watch.
SLOW_VALUE = base64.b64encode(bytes(60_000)).decode()
SLOW_WRITES = 96
# Entries the node's feed holds for one watcher (basisdb-node/src/watch.rs).
CHANGES_BUFFER = 4096
# Writes to other ranges while the slow reader stalls. Hegel runs a round's
# rules together and waits for all of them, so other rules do not write
# while this one sleeps: the slow follower writes the burst itself.
BURST_WRITES = CHANGES_BUFFER + 256
BURST_KEYS = 64
BURST_IN_FLIGHT = 16
SLOW_READ_SECONDS = 10


def b64(text: str) -> str:
    return base64.b64encode(text.encode()).decode()


def head(url: str) -> tuple[int, int]:
    """The head's mod revision and the sequence it names, 0 and 0 when the
    stream is empty."""
    kvs = rpc(url, "Range", {"key": HEAD}).get("kvs", [])
    if not kvs:
        return 0, 0
    return int(kvs[0]["modRevision"]), int(base64.b64decode(kvs[0]["value"]))


def append_request(seq: int, head_revision: int) -> dict[str, object]:
    record = {"key": b64(f"s/r/{seq:08}"), "value": b64(f"event-{seq}")}
    return {
        "compare": [{"target": "TARGET_MOD", "key": HEAD, "modRevision": str(head_revision)}],
        "success": [
            {"requestPut": {"key": HEAD, "value": b64(str(seq))}},
            {"requestPut": record},
        ],
        "failure": [{"requestRange": {"key": HEAD}}],
    }


def open_watch(url: str, key: str, range_end: str, start: int) -> http.client.HTTPResponse:
    """A watch on [key, range_end) from `start`, once the node has subscribed it."""
    body = json.dumps({"key": key, "rangeEnd": range_end, "startRevision": str(start)})
    framed = struct.pack(">BI", 0, len(body)) + body.encode()
    message = Request(
        f"{url}/{SERVICE}/Watch",
        data=framed,
        headers={
            "Authorization": f"Bearer {CLIENT_TOKEN}",
            "Content-Type": "application/connect+json",
            "Connect-Protocol-Version": "1",
        },
    )
    try:
        return urlopen(message, timeout=REQUEST_TIMEOUT_SECONDS, context=tls_context())
    except (HTTPError, URLError, TimeoutError, ConnectionError, ssl.SSLError, http.client.HTTPException) as error:
        raise Unavailable(str(error)) from error


def read_events(
    response: http.client.HTTPResponse, seconds: float, through: int | None = None
) -> tuple[list[int], dict[str, str] | None]:
    """The revisions of the events a watch delivers in `seconds`, or until
    one at `through` or later arrives, and the error that ended it, if any."""
    revisions: list[int] = []
    deadline = time.monotonic() + seconds
    try:
        while time.monotonic() < deadline:
            if through is not None and revisions and revisions[-1] >= through:
                break
            flags, length = struct.unpack(">BI", response.read(5))
            payload = json.loads(response.read(length))
            if flags & END_STREAM:
                return revisions, payload.get("error")
            for event in payload.get("events", []):
                revisions.append(int(event["kv"]["modRevision"]))
    except TimeoutError:
        # A quiet stream: the watch delivered what it had.
        pass
    except (ConnectionError, ssl.SSLError, http.client.HTTPException, struct.error) as error:
        if revisions:
            return revisions, None
        raise Unavailable(str(error)) from error
    return revisions, None


def watch(url: str, start: int) -> tuple[list[int], dict[str, str] | None]:
    """The revisions of the record events a watch from `start` delivers in
    `WATCH_SECONDS`, and the error that ended it early, if any."""
    with open_watch(url, RECORDS, RECORDS_END, start) as response:
        return read_events(response, WATCH_SECONDS)


def present(replica: Replica) -> int:
    """The revision a linearizable read on the replica is served at."""
    return int(rpc(replica.url, "Range", {"key": SLOW, "countOnly": True}).get("revision", "0"))


def put_slow(replica: Replica, key: str, value: str) -> int:
    request = {"success": [{"requestPut": {"key": b64(key), "value": value}}]}
    return int(rpc(replica.url, "Txn", request)["revision"])


def burst(replica: Replica, n: int) -> None:
    """One small write beside the watched keys, in the same Raft range, so
    it moves the feed the slow watch reads. A write of unknown outcome is
    left alone: `entries_between` counts what committed."""
    try:
        put_slow(replica, f"slow-burst/{n % BURST_KEYS:02}", b64(str(n)))
    except Unavailable:
        pass


def entries_between(replica: Replica, after: int, before: int) -> int:
    """How many applied entries wrote a key after revision `after` and
    before `before`: each sent the node's feed one entry."""
    start, end = span(replica.url, b"slow/")
    keys = base64.b64encode(start).decode()
    range_end = base64.b64encode(end or b"\0").decode()
    with open_watch(replica.url, keys, range_end, after + 1) as response:
        revisions, _ = read_events(response, SLOW_READ_SECONDS, through=before)
    return len({revision for revision in revisions if revision < before})


class Streams:
    """The revision the next follow starts from."""

    def __init__(self) -> None:
        self.lock = Lock()
        self.follow_from = 1
        # One slow follower at a time, since they share the slow range.
        self.slow = Lock()

    def append(self, replica: Replica) -> None:
        """Append on `replica`, or once more on the leader a refusal names."""
        try:
            self.append_at(replica.url)
        except NotLeader as refusal:
            if not refusal.client_url:
                raise
            self.append_at(refusal.client_url)

    def append_at(self, url: str) -> None:
        head_revision, seq = head(url)
        response = rpc(url, "Txn", append_request(seq + 1, head_revision))
        details = {"seq": seq + 1, "head": head_revision, "response": response}
        if response.get("succeeded"):
            properties.reachable("A stream append commits", details)
            return
        moved = response["responses"][0]["responseRange"].get("kvs", [])
        moved_revision = int(moved[0]["modRevision"]) if moved else 0
        properties.always(
            moved_revision != head_revision, "A refused append found the head moved", details
        )
        properties.reachable("An append loses the head to another", details)

    def follow(self, replica: Replica) -> None:
        with self.lock:
            start = self.follow_from
        revisions, ended = watch(replica.url, start)
        details = {
            "start": start,
            "revisions": revisions,
            "ended": ended,
            "replica": replica.node_id,
        }
        if not revisions and watch_directory_refusal(ended):
            properties.reachable("A watch is refused before the directory is ready", details)
            return
        if ended is not None:
            expected = ended.get("code") in EXPECTED_ENDS
            properties.always(expected, "A watch ends only for expected reasons", details)
            if "is compacted" in ended.get("message", ""):
                self.restart_after_compaction(replica)
        ordered = all(earlier < later for earlier, later in pairwise(revisions))
        properties.always(ordered, "Watch events arrive in revision order", details)
        if not revisions:
            return
        last = revisions[-1]
        try:
            ranged = rpc(
                replica.url,
                "Range",
                {"key": RECORDS, "rangeEnd": RECORDS_END, "revision": str(last), "keysOnly": True},
                refused=REVISION_REFUSALS,
            )
        except Refused:
            return
        committed = sorted(
            revision
            for revision in (int(kv["modRevision"]) for kv in ranged.get("kvs", []))
            if start <= revision <= last
        )
        details["committed"] = committed
        missed = committed != revisions
        properties.always(not missed, "A resumed watch misses no committed append", details)
        with self.lock:
            self.follow_from = max(self.follow_from, last + 1)
        if start > 1:
            properties.reachable("A watch resumes from the last revision it received", details)

    def restart_after_compaction(self, replica: Replica) -> None:
        """History before the watermark is gone, so follow from the present."""
        present = {"key": RECORDS, "rangeEnd": RECORDS_END, "countOnly": True}
        revision = int(rpc(replica.url, "Range", present).get("revision", "0"))
        with self.lock:
            self.follow_from = max(self.follow_from, revision + 1)
        properties.reachable("A follower restarts after compaction", {"revision": revision})

    def slow_follow(self, replica: Replica) -> None:
        """Watch a range that only this follower writes, fill it with large
        values without reading, and stall while more writes to another range
        commit than the node's feed holds, so the feed passes the watch by.
        Then read: the watch is not ended, and every write to the range
        arrives once, in order."""
        if not self.slow.acquire(blocking=False):
            return
        try:
            self.stall_watch(replica, leader(key=b"slow/"))
        finally:
            self.slow.release()

    def stall_watch(self, replica: Replica, writer: Replica) -> None:
        with open_watch(replica.url, SLOW, SLOW_END, present(writer) + 1) as response:
            written = [put_slow(writer, f"slow/{n:03}", SLOW_VALUE) for n in range(SLOW_WRITES)]
            stalled = written[-1]
            with ThreadPoolExecutor(BURST_IN_FLIGHT) as pool:
                list(pool.map(lambda n: burst(writer, n), range(BURST_WRITES)))
            written.append(put_slow(writer, "slow/end", b64("end")))
            revisions, ended = read_events(response, SLOW_READ_SECONDS, through=written[-1])
        details: dict[str, object] = {
            "replica": replica.node_id,
            "written": written,
            "revisions": revisions,
            "ended": ended,
        }
        if not revisions and watch_directory_refusal(ended):
            properties.reachable("A watch is refused before the directory is ready", details)
            return
        properties.always(
            ended is None or ended.get("code") in EXPECTED_ENDS,
            "A watch on a quiet range is never ended by other ranges' writes",
            details,
        )
        if revisions[-1:] != written[-1:]:
            return
        delivered = revisions == written
        properties.always(
            delivered, "A slow watch receives every write to its range once, in order", details
        )
        passed = entries_between(writer, stalled, written[-1])
        details["passed"] = passed
        if delivered and passed > CHANGES_BUFFER:
            properties.reachable("A watch falls behind and catches up", details)

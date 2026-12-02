# ===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
# ===----------------------------------------------------------------------===#

"""Concurrent appenders allocate and write a batch in one transaction."""

from itertools import count, groupby, pairwise
from threading import Lock

import hegel
import properties
from hegel import generators
from kv import Refused, Unavailable, replicas, rpc
from versioned import b64, prefix_end, run, txn, unb64

HEAD = b"s/sequence/head"
RECORDS = b"s/sequence/records/"
REJECTED_HEAD = b"s/sequence/rejected"
MAX_BATCH = 256


def record_key(sequence: int) -> bytes:
    return RECORDS + sequence.to_bytes(8, "big")


def add(delta: int, key: bytes = HEAD) -> dict:
    return {
        "requestAtomic": {
            "key": b64(key),
            "mutation": "MUTATION_ADD_U64_CHECKED",
            "param": b64(delta.to_bytes(8, "little")),
        }
    }


def put(offset: int, value: bytes) -> dict:
    return {
        "requestPut": {
            "keyRef": {"prefix": b64(RECORDS), "op": 0, "offset": str(offset)},
            "value": b64(value),
        }
    }


class TxnRefRules:
    def __init__(self) -> None:
        super().__init__()
        self.append_ids = count(1)
        self.append_lock = Lock()

    @hegel.rule(weight=5)
    def append_references(self, case: hegel.TestCase) -> None:
        start = case.draw(generators.integers(0, len(replicas()) - 1))
        size = case.draw(generators.sampled_from([1, 2, 8, 32, MAX_BATCH]))
        replay = case.draw(generators.weighted_booleans(0.25))
        with self.append_lock:
            writer = next(self.append_ids)
        values = [f"{writer}:{size}:{i}".encode() for i in range(size)]
        request = {
            "success": [
                add(size),
                *[put(i + 1 - size, v) for i, v in enumerate(values)],
            ]
        }
        try:
            if replay:
                session = run(
                    start,
                    lambda url: rpc(url, "RegisterSession", {"key": b64(HEAD)}),
                    HEAD,
                )
                request.update(clientId=session["clientId"], sequence="1")
            committed = run(start, lambda url: txn(url, request), HEAD)
            total = int(committed["responses"][0]["responseAtomic"]["counter"])
            revision = int(committed["revision"])
            details = {
                "append": writer,
                "size": size,
                "end": total,
                "revision": revision,
            }
            properties.always(
                committed.get("succeeded")
                and total >= size
                and len(committed["responses"]) == size + 1,
                "A referenced append returns its complete allocation",
                details,
            )
            if total < size:
                return
            properties.reachable("A referenced batch append commits", details)
            properties.sometimes(
                size == MAX_BATCH, "A 256-record referenced append commits", details
            )
            first = total - size + 1
            response = run(
                start,
                lambda url: rpc(
                    url,
                    "Range",
                    {
                        "key": b64(record_key(first)),
                        "rangeEnd": b64(record_key(total + 1)),
                        "limit": str(size),
                    },
                ),
                HEAD,
            )
            expected = [
                (record_key(first + i), value, revision)
                for i, value in enumerate(values)
            ]
            actual = [
                (unb64(kv["key"]), unb64(kv["value"]), int(kv["modRevision"]))
                for kv in response.get("kvs", [])
            ]
            properties.always(
                actual == expected and not response.get("more"),
                "An acknowledged referenced append stores every record at its allocated key",
                details,
            )
            if replay:
                repeated = run(start, lambda url: txn(url, request), HEAD)
                properties.always(
                    committed == repeated,
                    "Replaying a referenced append returns its first result",
                    details,
                )
        except Unavailable:
            # An ambiguous append can commit. Its writes still have to pass the snapshot rule.
            return

    @hegel.rule(weight=2)
    def check_referenced_sequence(self, case: hegel.TestCase) -> None:
        start = case.draw(generators.integers(0, len(replicas()) - 1))
        probe = case.draw(generators.integers(0, 2**32 - 1))
        try:
            head = run(start, lambda url: rpc(url, "Range", {"key": b64(HEAD)}), HEAD)
            kvs = head.get("kvs", [])
            if not kvs:
                return
            total = int.from_bytes(unb64(kvs[0]["value"]), "little")
            properties.always(total > 0, "A published sequence head is positive")
            if total == 0:
                return
            # Read a bounded window at the head's snapshot. Half the time
            # include the tail to catch records beyond the head.
            first = (
                max(1, total - MAX_BATCH + 1) if probe % 2 == 0 else probe % total + 1
            )
            last = min(total, first + MAX_BATCH - 1)
            end = prefix_end(RECORDS) if last == total else record_key(last + 1)
            records = run(
                start,
                lambda url: rpc(
                    url,
                    "Range",
                    {
                        "key": b64(record_key(first)),
                        "rangeEnd": b64(end),
                        "revision": head["revision"],
                        "limit": str(MAX_BATCH),
                    },
                    refused=("is compacted", "is ahead of applied"),
                ),
                HEAD,
            )
        except (Unavailable, Refused):
            return
        found = records.get("kvs", [])
        keys = [unb64(kv["key"]) for kv in found]
        details = {
            "first": first,
            "last": last,
            "head": total,
            "revision": head["revision"],
        }
        properties.always(
            keys == [record_key(i) for i in range(first, last + 1)]
            and not records.get("more"),
            "Stream sequence numbers are dense and unique",
            details,
        )
        for revision, group in groupby(found, key=lambda kv: kv["modRevision"]):
            values = [unb64(kv["value"]).split(b":") for kv in group]
            valid = all(
                len(value) == 3 and all(part.isdigit() for part in value)
                for value in values
            )
            ordered = valid and all(
                left[:2] == right[:2] and int(left[2]) + 1 == int(right[2])
                for left, right in pairwise(values)
            )
            properties.always(
                ordered,
                "Each referenced append occupies one ordered interval",
                details | {"batch": revision},
            )

    @hegel.rule(weight=1)
    def reject_colliding_references(self, case: hegel.TestCase) -> None:
        start = case.draw(generators.integers(0, len(replicas()) - 1))
        request = {
            "success": [add(1, REJECTED_HEAD), put(0, b"rejected"), put(0, b"rejected")]
        }
        try:

            def check(url: str) -> bool:
                try:
                    rpc(url, "Txn", request, refused=("is written twice",))
                except Refused as error:
                    if error.code != "invalid_argument":
                        return False
                    return not rpc(url, "Range", {"key": b64(REJECTED_HEAD)}).get("kvs")
                return False

            unchanged = run(start, check, HEAD)
        except Unavailable:
            return
        properties.always(
            unchanged, "A rejected referenced append leaves its head unchanged"
        )

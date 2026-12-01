#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

"""Immutable keys inside a retention window survive while expired keys leave."""

import os
from collections import deque
from itertools import count

import hegel
import properties
from hegel import generators
from kv import Unavailable, replicas
from versioned import b64, range_at, run, txn

PREFIX = b"retention/"
FUTURE = (2**64 - 1).to_bytes(8, "big")


class RetentionRules:
    def __init__(self) -> None:
        super().__init__()
        self.retention_keys = count()
        self.retained: deque[tuple[bytes, bytes, bytes]] = deque(maxlen=256)

    @hegel.rule(weight=2)
    def retain_immutable_key(self, case: hegel.TestCase) -> None:
        if os.environ.get("BASISDB_RETENTION") != "1":
            return
        with self.lock:
            suffix = str(next(self.retention_keys)).encode()
        old = PREFIX + bytes(8) + suffix
        key = PREFIX + FUTURE + suffix
        value = b"retained/" + suffix
        request = {
            "success": [
                {"requestPut": {"key": b64(item), "value": b64(value)}}
                for item in (old, key)
            ]
        }
        node = case.draw(generators.integers(0, len(replicas()) - 1))
        try:
            run(node, lambda url: txn(url, request), PREFIX)
        except Unavailable:
            return
        with self.lock:
            self.retained.append((old, key, value))
        properties.reachable("A retention write is acknowledged")

    @hegel.rule(weight=2)
    def read_retained_key(self, case: hegel.TestCase) -> None:
        with self.lock:
            keys = list(self.retained)
        if not keys:
            return
        old, key, value = case.draw(generators.sampled_from(keys))
        node = case.draw(generators.integers(0, len(replicas()) - 1))
        try:
            response = run(node, lambda url: range_at(url, key, b""), PREFIX)
            expired = run(node, lambda url: range_at(url, old, b""), PREFIX)
        except Unavailable:
            return
        actual = [kv.get("value", "") for kv in response.get("kvs", [])]
        properties.always(
            actual == [b64(value)],
            "Acknowledged immutable key returns the written value",
            {"key": b64(key), "expected": b64(value), "actual": actual},
        )
        if not expired.get("kvs"):
            properties.reachable("Retention expires an old key during the workload")

    def check_retention(self) -> None:
        if os.environ.get("BASISDB_RETENTION") != "1":
            return
        # The eventually group excludes writers while it checks the acknowledged model.
        from liveness import BOUND_SECONDS, until

        with self.lock:
            keys = list(self.retained)
        if not keys:
            return

        def expired() -> bool:
            try:
                response = run(0, lambda url: range_at(url, PREFIX, b"retention0"), PREFIX)
            except Unavailable:
                return False
            found = {kv["key"]: kv.get("value", "") for kv in response.get("kvs", [])}
            intact = all(found.get(b64(key)) == b64(value) for _, key, value in keys)
            properties.always(
                intact,
                "Retained keys survive recovery from faults",
                {"acknowledged": len(keys), "visible": len(found)},
            )
            return intact and all(b64(old) not in found for old, _, _ in keys)

        properties.always(
            until(BOUND_SECONDS, expired),
            "Expired keys disappear within 10 s of faults stopping",
            {"acknowledged": len(keys)},
        )

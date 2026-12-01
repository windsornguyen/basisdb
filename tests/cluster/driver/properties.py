#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

"""The driver's interface to the fault-injection harness: the properties it
checks, the randomness it draws and the faults it stops.

Each property prints one JSON line to stdout the first time it holds and the
first time it fails, so a long run logs every property without logging every
call. BASISDB_PROPERTY_LOG=every prints a line for every call instead, so a
run can be counted. A failed `always` or a reached `unreachable` makes the process exit 1
when it ends, so the smoke and Jepsen scripts fail on it. A run submitted to
the fault-injection service replaces this module with one that reports to the
service."""

import atexit
import json
import os
import random
import sys
from collections.abc import Mapping
from threading import Lock
from typing import Literal, NoReturn

Details = Mapping[str, object] | None
Kind = Literal["always", "sometimes", "reachable", "unreachable"]

_lock = Lock()
_every = os.environ.get("BASISDB_PROPERTY_LOG") == "every"
_reported: set[tuple[str, bool]] = set()
_violated = False


def _report(kind: Kind, message: str, holds: bool, details: Details) -> None:
    global _violated
    with _lock:
        if (message, holds) in _reported and not _every:
            return
        _reported.add((message, holds))
        if not holds and kind in ("always", "unreachable"):
            _violated = True
        record = {"property": message, "kind": kind, "holds": holds, "details": details}
        print(json.dumps(record, default=str), flush=True)


def always(condition: bool, message: str, details: Details = None) -> None:
    _report("always", message, condition, details)


def sometimes(condition: bool, message: str, details: Details = None) -> None:
    _report("sometimes", message, condition, details)


def reachable(message: str, details: Details = None) -> None:
    _report("reachable", message, True, details)


def unreachable(message: str, details: Details = None) -> None:
    _report("unreachable", message, False, details)


def setup_complete(details: Details = None) -> None:
    print(json.dumps({"setup_complete": True, "details": details}, default=str), flush=True)


def get_random() -> int:
    """A random 64-bit integer."""
    return random.getrandbits(64)


def stop_faults(seconds: int) -> None:
    """Nothing injects faults into a local run, so there is nothing to stop."""


def end_timeline() -> NoReturn:
    """Exit at once, ending every rule thread, with the properties' verdict."""
    sys.stdout.flush()
    sys.stderr.flush()
    os._exit(1 if _violated else 0)


def _exit_if_violated() -> None:
    # The interpreter ignores a SystemExit raised by an exit handler.
    if _violated:
        end_timeline()


atexit.register(_exit_if_violated)

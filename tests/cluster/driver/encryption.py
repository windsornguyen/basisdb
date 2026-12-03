#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

"""Test keys live outside database volumes; the recovery probe searches those volumes."""

import os
from pathlib import Path

import properties

KEY = Path("/keys/cluster.key")
ROOT = Path("/encrypted-volumes")
MARKER = b"basisdb-encryption-probe-secret-value"


def generate() -> None:
    if os.environ.get("BASISDB_ENCRYPTION") != "1":
        return
    if not KEY.exists():
        KEY.parent.mkdir(parents=True, exist_ok=True)
        KEY.write_bytes(os.urandom(32))
        KEY.chmod(0o600)


def probe_value() -> bytes:
    return MARKER if os.environ.get("BASISDB_ENCRYPTION") == "1" else b"live"


def inspect(root: Path) -> tuple[int, list[str]]:
    files = 0
    failures = []
    for path in root.rglob("*"):
        if not path.is_file():
            continue
        try:
            with path.open("rb") as file:
                prefix = file.read(8)
                temporary = path.suffix in {".tmp", ".creating"}
                if prefix and not temporary:
                    files += 1
                    if prefix != b"BDBCRYPT":
                        failures.append(f"unencrypted header: {path}")
                tail = prefix
                while chunk := file.read(64 * 1024):
                    chunk = tail + chunk
                    if MARKER in chunk:
                        failures.append(f"plaintext probe: {path}")
                        break
                    tail = chunk[-len(MARKER) + 1 :]
        except FileNotFoundError:
            # Compaction can retire a file between listing and opening it.
            continue
    return files, failures


def verify() -> None:
    if os.environ.get("BASISDB_ENCRYPTION") != "1":
        return
    files, failures = inspect(ROOT)
    properties.always(
        files > 0 and not failures,
        "Persisted files are encrypted after faults stop",
        {"files": files, "failures": failures},
    )

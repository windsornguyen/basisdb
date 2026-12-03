#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

import os
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import encryption


class EncryptionTests(unittest.TestCase):
    def test_key_is_separate_and_survives_restarts(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            key = Path(directory) / "keys" / "cluster.key"
            with patch.object(encryption, "KEY", key), patch.dict(os.environ, BASISDB_ENCRYPTION="1"):
                encryption.generate()
                first = key.read_bytes()
                encryption.generate()
                self.assertEqual(len(first), 32)
                self.assertEqual(first, key.read_bytes())
                self.assertEqual(key.stat().st_mode & 0o777, 0o600)

    def test_probe_is_detected_across_read_boundaries(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            file = root / "data"
            file.write_bytes(b"BDBCRYPT" + bytes(65525) + encryption.MARKER)
            files, failures = encryption.inspect(root)
            self.assertEqual(files, 1)
            self.assertEqual(len(failures), 1)
            file.write_bytes(b"plaintext data")
            self.assertEqual(len(encryption.inspect(root)[1]), 1)
            file.write_bytes(b"BDBCRYPT" + bytes(100))
            self.assertEqual(encryption.inspect(root), (1, []))
            (root / "lock").touch()
            (root / "incomplete.tmp").write_bytes(b"BDB")
            self.assertEqual(encryption.inspect(root), (1, []))

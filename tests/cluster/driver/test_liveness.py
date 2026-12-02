#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

"""Recovery checks distinguish transient failures from inconsistent responses."""

import unittest
from types import SimpleNamespace
from unittest.mock import call, patch

from kv import Unavailable
from liveness import LivenessRules, Members


class MembershipRecovery(unittest.TestCase):
    def check(self, replies: list[object], attempts: int) -> tuple[object, ...]:
        with (
            patch("liveness.replicas", return_value=["http://node"] * 4),
            patch("liveness.rpc", side_effect=replies),
            patch("liveness.until", side_effect=lambda _, done: any(done() for _ in range(attempts))),
            patch("properties.always") as always,
        ):
            LivenessRules.check_joining_node(Members(1, [1, 2, 3, 4], [], 10))
        return always.call_args.args

    def test_retry_an_unavailable_membership_request(self) -> None:
        result = self.check(
            [Unavailable("connection reset"), {"voters": [(n << 32) | 1 for n in (1, 2, 3, 4)]}], 2
        )
        self.assertTrue(result[0])

    def test_an_inconsistent_response_fails_without_retry(self) -> None:
        result = self.check([{"voters": [(n << 32) | 1 for n in (1, 2, 3)]}], 2)
        self.assertFalse(result[0])
        self.assertEqual(result[2]["own"], ([1, 2, 3], []))

    def test_unavailable_through_the_bound_fails(self) -> None:
        result = self.check([Unavailable("connection reset")], 1)
        self.assertFalse(result[0])
        self.assertIsNone(result[2]["own"])


class DigestRecovery(unittest.TestCase):
    def test_retry_a_compacted_revision(self) -> None:
        group = Members(4, [1, 2, 3], [], 10)
        with (
            patch("liveness.run", side_effect=[SimpleNamespace(applied=20), SimpleNamespace(applied=21)]),
            patch("liveness.agree", side_effect=[{}, {1: "hash", 2: "hash", 3: "hash"}]) as agree,
            patch("liveness.until", side_effect=lambda _, done: done() or done()),
            patch("liveness.check_agreement") as check,
            patch("properties.always") as always,
        ):
            LivenessRules.check_digests(group, b"retention/")
        self.assertEqual(agree.call_args_list, [call(20, 4), call(21, 4)])
        check.assert_called_once_with(
            21, {1: "hash", 2: "hash", 3: "hash"}, "Replicas are compared after faults stop"
        )
        self.assertTrue(always.call_args.args[0])

    def test_a_removed_node_cannot_replace_a_missing_member(self) -> None:
        group = Members(4, [1, 2, 3], [], 10)
        with (
            patch("liveness.run", return_value=SimpleNamespace(applied=21)),
            patch("liveness.agree", return_value={1: "hash", 2: "hash", 4: "hash"}),
            patch("liveness.until", side_effect=lambda _, done: done()),
            patch("liveness.check_agreement") as check,
            patch("properties.always") as always,
        ):
            LivenessRules.check_digests(group, b"retention/")
        check.assert_not_called()
        self.assertFalse(always.call_args.args[0])


if __name__ == "__main__":
    unittest.main()

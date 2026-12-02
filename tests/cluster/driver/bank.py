#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

"""Transfers guarded by a document field preserve the total balance."""

import hegel
import properties
from hegel import generators
from kv import Unavailable, replicas
from versioned import b64, run, txn

ACCOUNTS = [b"bank/a", b"bank/b"]
OPENING_BALANCE = 100


def put(key: bytes, balance: int) -> dict[str, object]:
    value = {"mapValue": {"fields": {"balance": {"intValue": str(balance)}}}}
    return {"requestPut": {"key": b64(key), "typedValue": value}}


def balances(url: str) -> list[dict[str, object]]:
    response = txn(url, {"success": [
        {"requestRange": {"key": b64(key)}} for key in ACCOUNTS
    ]})
    return [operation["responseRange"]["kvs"][0] for operation in response["responses"]]


def amount(record: dict[str, object]) -> int:
    return int(record["typedValue"]["mapValue"]["fields"]["balance"]["intValue"])


def floor(case: hegel.TestCase, transfer: int) -> dict[str, object]:
    """A bound the integer balance must exceed to cover the transfer.

    A float bound between integers holds exactly when the int bound does, so
    the stores must compare an int field against a float by value.
    """
    if case.draw(generators.weighted_booleans(0.5)):
        return {"floatValue": transfer - 0.5}
    return {"intValue": str(transfer - 1)}


class BankRules:
    @hegel.rule(weight=1, groups=["bank"])
    def transfer_balance(self, case: hegel.TestCase) -> None:
        start = case.draw(generators.integers(0, len(replicas()) - 1))
        source = case.draw(generators.integers(0, 1))
        destination = 1 - source
        transfer = case.draw(generators.integers(1, 10))
        try:
            run(start, lambda url: txn(url, {
                "compare": [{"key": b64(ACCOUNTS[0]), "target": "TARGET_CREATE",
                             "createRevision": "0"}],
                "success": [put(key, OPENING_BALANCE) for key in ACCOUNTS],
            }), ACCOUNTS[0])
            before = run(start, balances, ACCOUNTS[0])
            guards = [{"key": b64(key), "target": "TARGET_MOD",
                       "modRevision": record["modRevision"]}
                      for key, record in zip(ACCOUNTS, before)]
            guards.append({
                "key": b64(ACCOUNTS[source]), "target": "TARGET_VALUE",
                "path": [{"key": "balance"}], "result": "RESULT_GREATER",
                "typedValue": floor(case, transfer),
            })
            response = run(start, lambda url: txn(url, {
                "compare": guards,
                "success": [
                    put(ACCOUNTS[source], amount(before[source]) - transfer),
                    put(ACCOUNTS[destination], amount(before[destination]) + transfer),
                ],
            }), ACCOUNTS[0])
            after = run(start, balances, ACCOUNTS[0])
        except Unavailable:
            return
        properties.always(
            sum(amount(record) for record in after) == 2 * OPENING_BALANCE,
            "Total balance is constant",
            {"balances": [amount(record) for record in after]},
        )
        properties.always(
            all(amount(record) >= 0 for record in after),
            "Account balances stay nonnegative",
            {"balances": [amount(record) for record in after]},
        )
        if response.get("succeeded", False):
            properties.reachable("A balance field guards a transfer")

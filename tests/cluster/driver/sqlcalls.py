#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

"""SQL statements as the fault driver sends them: through `bdb-sqlcheck
exec`, which prints one JSON line, to the nodes in a drawn order until one
does not refuse as not serving.

A refusal with 40001, or one before the statement reached a node, wrote
nothing. A statement whose outcome is unknown, 40003 or a lost connection or
reply, may have applied. Every other refusal of a statement the driver
expects to run is a failure, unless the rule names its code as an answer it
expects, so a rule that stops checking because its statements are refused
shows as a failed property rather than as silence."""

import json
import subprocess
from typing import NamedTuple
from urllib.parse import urlsplit

import hegel
import properties
from hegel import generators
from kv import CLIENT_TOKEN, replicas

SQL_PORT = 5433
CHECKER = "bdb-sqlcheck"
CALL_LIMIT_SECONDS = 30
# Codes after which another node may serve, because nothing ran here: the
# node does not lead, or it could not be reached.
NOT_LEADING = "57P03"
UNREACHABLE = "08001"
NOT_SERVING = {NOT_LEADING, UNREACHABLE}
CONFLICT = "40001"
UNKNOWN = "40003"
# Codes faults cause, which say nothing about the statement itself.
TRANSIENT = NOT_SERVING | {CONFLICT, UNKNOWN}
UNDEFINED_TABLE = "42P01"
DUPLICATE_TABLE = "42P07"
DUPLICATE_KEY = "23505"


class Answer(NamedTuple):
    ok: bool
    rows: list[list[str | None]]
    affected: int | None
    sqlstate: str | None
    message: str | None
    node: int
    # Whether the checker printed an answer. A crash or a call past the limit prints none.
    answered: bool = True

    @property
    def unknown(self) -> bool:
        """The statement may or may not have applied."""
        return not self.ok and self.sqlstate in (None, UNKNOWN)

    def details(self) -> dict[str, object]:
        return self._asdict()


def url(node: int) -> str:
    host = urlsplit(replicas()[node - 1]).hostname
    return f"postgres://bdb:{CLIENT_TOKEN}@{host}:{SQL_PORT}/bdb?connect_timeout=2"


def order(case: hegel.TestCase) -> list[int]:
    """Every node, from a drawn one on."""
    nodes = len(replicas())
    start = case.draw(generators.integers(0, nodes - 1))
    return [(start + i) % nodes + 1 for i in range(nodes)]


def exec_on(node: int, sql: str) -> Answer:
    try:
        done = subprocess.run(
            [CHECKER, "exec", "--target", url(node), sql],
            capture_output=True,
            text=True,
            timeout=CALL_LIMIT_SECONDS,
            check=False,
        )
    except subprocess.TimeoutExpired:
        return Answer(False, [], None, None, "no answer within the limit", node)
    try:
        answer = json.loads(done.stdout.strip().splitlines()[-1])
    except (json.JSONDecodeError, IndexError):
        message = f"exit {done.returncode}: {done.stderr.strip()}"
        return Answer(False, [], None, None, message, node, answered=False)
    fields = (answer[name] for name in ("ok", "rows", "affected", "sqlstate", "message"))
    return Answer(*fields, node)


def check(rule: str, sql: str, answer: Answer, done: frozenset[str] = frozenset()) -> Answer:
    """Fail the run when `sql` was refused for a reason no fault explains."""
    if answer.ok or answer.sqlstate in TRANSIENT | done:
        valid = True
    else:
        # A checker that printed nothing crashed. A call past the limit is a fault.
        valid = answer.sqlstate is None and answer.answered
    details = {"rule": rule, "statement": sql, "sqlstate": answer.sqlstate}
    details |= {"message": answer.message, "node": answer.node}
    properties.always(valid, "A valid SQL statement is never refused", details)
    return answer


def run(rule: str, nodes: list[int], sql: str, *done: str) -> Answer:
    """Run `sql` on the first of `nodes` that serves it. `done` names the
    codes the rule expects as an answer rather than a refusal."""
    answer = Answer(False, [], None, NOT_LEADING, "no node was tried", 0)
    for node in nodes:
        answer = exec_on(node, sql)
        if answer.sqlstate not in NOT_SERVING:
            break
    return check(rule, sql, answer, frozenset(done))


def run_on(rule: str, node: int, sql: str) -> Answer:
    """Run `sql` on `node` alone."""
    return check(rule, sql, exec_on(node, sql))


def first_count(answer: Answer) -> int:
    """The count a `SELECT count(*)` returned."""
    return int(answer.rows[0][0])

#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

"""SQL tables under faults: a bank whose total never changes, counters whose
increments are never lost or invented, a primary key that holds one row,
acknowledged inserts read on another node, dropped tables that stay dropped,
concurrent predicate updates that serialize, and generated statements
checked against SQLite.

Every statement goes through `bdb-sqlcheck exec`, which prints one JSON line,
to the nodes in a drawn order until one does not refuse as not serving. A
refusal with 40001 or a refusal before the statement reached a node wrote
nothing. A statement whose outcome is unknown, 40003 or a lost connection or
reply, is counted as possibly applied and never as success or failure."""

import json
import subprocess
from collections import deque
from concurrent.futures import ThreadPoolExecutor
from itertools import count
from threading import Lock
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
NOT_SERVING = {NOT_LEADING, "08001"}
CONFLICT = "40001"
UNKNOWN = "40003"
UNDEFINED_TABLE = "42P01"
DUPLICATE_TABLE = "42P07"
DUPLICATE_KEY = "23505"
ACCOUNTS = 8
OPENING_BALANCE = 100
COUNTERS = 4
# Keys a unique-key round draws from, and the calls before the next round.
UNIQUE_KEYS = 8
UNIQUE_ROUND_CALLS = 32
DIFF_STEPS = 30
# Two updates whose predicates each read the row the other writes. Run in
# either order they leave n as one of two pairs, so both committing from one
# snapshot, write skew, leaves a third.
SKEW_A = "UPDATE skew SET b = 1, n = n + 1 WHERE grp = {g} AND a = 1"
SKEW_B = "UPDATE skew SET a = 1, n = n + 10 WHERE grp = {g} AND b = 1"
# The pair's n by which updates were acknowledged, A then B.
SKEW_OUTCOMES = {
    (True, True): [["10", "11"], ["11", "1"]],
    (True, False): [["0", "1"]],
    (False, True): [["10", "0"]],
    (False, False): [["0", "0"]],
}
MAX_REMEMBERED = 256


class Answer(NamedTuple):
    ok: bool
    rows: list[list[str | None]]
    affected: int | None
    sqlstate: str | None
    node: int

    @property
    def unknown(self) -> bool:
        """The statement may or may not have applied."""
        return not self.ok and self.sqlstate in (None, UNKNOWN)

    def details(self) -> dict[str, object]:
        return self._asdict()


class Fresh(NamedTuple):
    id: int
    value: int
    writer: int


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
        answer = json.loads(done.stdout.strip().splitlines()[-1])
    except (subprocess.TimeoutExpired, json.JSONDecodeError, IndexError):
        return Answer(False, [], None, None, node)
    return Answer(answer["ok"], answer["rows"], answer["affected"], answer["sqlstate"], node)


def run(nodes: list[int], sql: str) -> Answer:
    """Run `sql` on the first of `nodes` that serves it."""
    answer = Answer(False, [], None, NOT_LEADING, 0)
    for node in nodes:
        answer = exec_on(node, sql)
        if answer.sqlstate not in NOT_SERVING:
            return answer
    return answer


def served(answer: Answer, *done: str) -> bool:
    """The statement succeeded, or failed with a code meaning it is already done."""
    return answer.ok or answer.sqlstate in done


class SqlRules:
    """The SQL rules, mixed into the driver's state machine."""

    def __init__(self) -> None:
        super().__init__()
        self.sql_lock = Lock()
        self.ready: set[str] = set()
        self.increments = {c: {"acked": 0, "unknown": 0, "flying": 0} for c in range(COUNTERS)}
        self.unique_calls = count()
        self.unique_writers = count(1)
        self.unique_acked: dict[int, int] = {}
        self.fresh_ids = count()
        self.fresh: deque[Fresh] = deque(maxlen=MAX_REMEMBERED)
        self.dropped_ids = count()
        self.stream_ids = count()
        self.skew_groups = count()
        self.dropped: deque[int] = deque(maxlen=MAX_REMEMBERED)

    def set_up(self, nodes: list[int], table: str, create: str, fill: str | None) -> bool:
        """Create `table` and its first rows once. A retry of a step whose
        outcome was unknown finds it done."""
        with self.sql_lock:
            if table in self.ready:
                return True
        if not served(run(nodes, create), DUPLICATE_TABLE):
            return False
        if fill is not None and not served(run(nodes, fill), DUPLICATE_KEY):
            return False
        with self.sql_lock:
            self.ready.add(table)
        return True

    @hegel.rule(weight=2)
    def sql_transfer(self, case: hegel.TestCase) -> None:
        nodes = order(case)
        accounts = ", ".join(f"({i}, {OPENING_BALANCE})" for i in range(ACCOUNTS))
        create = "CREATE TABLE bank (id BIGINT PRIMARY KEY, balance BIGINT NOT NULL)"
        if not self.set_up(nodes, "bank", create, f"INSERT INTO bank VALUES {accounts}"):
            return
        a = case.draw(generators.integers(0, ACCOUNTS - 1))
        b = (a + case.draw(generators.integers(1, ACCOUNTS - 1))) % ACCOUNTS
        k = case.draw(generators.integers(1, OPENING_BALANCE))
        answer = run(
            nodes,
            f"UPDATE bank SET balance = balance + CASE WHEN id = {b} THEN {k} ELSE -{k} END "
            f"WHERE id IN ({a}, {b})",
        )
        if answer.ok:
            properties.reachable("A SQL transfer commits", answer.details())

    @hegel.rule(weight=1)
    def sql_audit(self, case: hegel.TestCase) -> None:
        with self.sql_lock:
            if "bank" not in self.ready:
                return
        answer = run(order(case), "SELECT sum(balance), count(*) FROM bank")
        if not answer.ok:
            return
        total = [[str(ACCOUNTS * OPENING_BALANCE), str(ACCOUNTS)]]
        details = answer.details()
        properties.always(answer.rows == total, "SQL transfers conserve the bank's total", details)
        properties.reachable("A SQL audit reads the bank", details)

    @hegel.rule(weight=1)
    def sql_increment(self, case: hegel.TestCase) -> None:
        """Increment a counter, then read it. Its value lies between the
        increments acknowledged before the read and every increment that may
        have applied by its end."""
        nodes = order(case)
        rows = ", ".join(f"({c}, 0)" for c in range(COUNTERS))
        create = "CREATE TABLE counters (id BIGINT PRIMARY KEY, n BIGINT NOT NULL)"
        if not self.set_up(nodes, "counters", create, f"INSERT INTO counters VALUES {rows}"):
            return
        c = case.draw(generators.integers(0, COUNTERS - 1))
        tally = self.increments[c]
        with self.sql_lock:
            tally["flying"] += 1
        answer = run(nodes, f"UPDATE counters SET n = n + 1 WHERE id = {c}")
        with self.sql_lock:
            tally["flying"] -= 1
            tally["acked"] += int(answer.ok and answer.affected == 1)
            tally["unknown"] += int(answer.unknown)
            acked = tally["acked"]
        read = run(order(case), f"SELECT n FROM counters WHERE id = {c}")
        with self.sql_lock:
            most = tally["acked"] + tally["unknown"] + tally["flying"]
        if not read.ok:
            return
        n = int(read.rows[0][0]) if read.rows and read.rows[0][0] is not None else -1
        details = {"counter": c, "n": n, "acked": acked, "most": most, "read": read.details()}
        properties.always(acked <= n <= most, "SQL increments are never lost or invented", details)
        properties.reachable("A SQL counter is read after an increment", details)

    @hegel.rule(weight=1)
    def sql_unique(self, case: hegel.TestCase) -> None:
        """Insert a drawn key that other workers draw too, then read it back."""
        nodes = order(case)
        create = "CREATE TABLE uniq (id BIGINT PRIMARY KEY, writer BIGINT NOT NULL)"
        if not self.set_up(nodes, "uniq", create, None):
            return
        with self.sql_lock:
            base = next(self.unique_calls) // UNIQUE_ROUND_CALLS * UNIQUE_KEYS
            writer = next(self.unique_writers)
        key = base + case.draw(generators.integers(0, UNIQUE_KEYS - 1))
        answer = run(nodes, f"INSERT INTO uniq VALUES ({key}, {writer})")
        with self.sql_lock:
            first = self.unique_acked.setdefault(key, writer) if answer.ok else None
        details = {"key": key, "writer": writer, "insert": answer.details()}
        if answer.ok:
            properties.always(first == writer, "A primary key holds at most one row", details)
        read = run(order(case), f"SELECT count(*), min(writer) FROM uniq WHERE id = {key}")
        if not read.ok:
            return
        details = {**details, "read": read.details()}
        rows = int(read.rows[0][0])
        properties.always(rows <= 1, "A primary key holds at most one row", details)
        with self.sql_lock:
            acked = self.unique_acked.get(key)
        if acked is not None:
            properties.always(
                read.rows == [["1", str(acked)]], "An acknowledged SQL insert is readable", details
            )
            properties.reachable("A SQL primary key is checked after an insert", details)

    @hegel.rule(weight=1)
    def sql_insert_fresh(self, case: hegel.TestCase) -> None:
        nodes = order(case)
        create = "CREATE TABLE fresh (id BIGINT PRIMARY KEY, v BIGINT NOT NULL)"
        if not self.set_up(nodes, "fresh", create, None):
            return
        with self.sql_lock:
            key = next(self.fresh_ids)
        value = case.draw(generators.integers(0, 1_000_000))
        answer = run(nodes, f"INSERT INTO fresh VALUES ({key}, {value})")
        if answer.ok:
            with self.sql_lock:
                self.fresh.append(Fresh(key, value, answer.node))

    @hegel.rule(weight=1)
    def sql_read_fresh(self, case: hegel.TestCase) -> None:
        """Read an acknowledged insert, asking the node that wrote it last."""
        with self.sql_lock:
            written = list(self.fresh)
        if not written:
            return
        fresh = case.draw(generators.sampled_from(written))
        nodes = [node for node in order(case) if node != fresh.writer] + [fresh.writer]
        read = run(nodes, f"SELECT id, v FROM fresh WHERE id = {fresh.id}")
        if not read.ok:
            return
        details = {"written": fresh._asdict(), "read": read.details()}
        expected = [[str(fresh.id), str(fresh.value)]]
        properties.always(read.rows == expected, "SQL reads see every acknowledged write", details)
        if read.node != fresh.writer:
            properties.reachable("A SQL read on another node sees an acknowledged write", details)

    @hegel.rule(weight=1)
    def sql_drop(self, case: hegel.TestCase) -> None:
        """Create a table, fill it and drop it. Only an acknowledged drop counts."""
        nodes = order(case)
        with self.sql_lock:
            table = f"d{next(self.dropped_ids)}"
        for sql in (
            f"CREATE TABLE {table} (id BIGINT PRIMARY KEY, v TEXT)",
            f"INSERT INTO {table} VALUES (1, 'kept')",
            f"DROP TABLE {table}",
        ):
            if not run(nodes, sql).ok:
                return
        with self.sql_lock:
            self.dropped.append(int(table[1:]))

    @hegel.rule(weight=1)
    def sql_read_dropped(self, case: hegel.TestCase) -> None:
        with self.sql_lock:
            dropped = list(self.dropped)
        if not dropped:
            return
        table = f"d{case.draw(generators.sampled_from(dropped))}"
        sql = case.draw(
            generators.sampled_from(
                [
                    f"SELECT id, v FROM {table}",
                    f"INSERT INTO {table} VALUES (2, 'new')",
                    f"UPDATE {table} SET v = 'changed'",
                    f"DELETE FROM {table}",
                ]
            )
        )
        answer = run(order(case), sql)
        if answer.unknown or answer.sqlstate in NOT_SERVING | {CONFLICT}:
            return
        details = {"sql": sql, "answer": answer.details()}
        properties.always(
            answer.sqlstate == UNDEFINED_TABLE, "A dropped table is never readable", details
        )
        properties.reachable("A dropped SQL table is checked", details)

    @hegel.rule(weight=1)
    def sql_differential(self, case: hegel.TestCase) -> None:
        """Run a seeded statement stream on a serving node and SQLite. A
        fault that leaves a statement's outcome unknown ends the stream."""
        probe = run(order(case), "SELECT id FROM sql_probe")
        if probe.sqlstate != UNDEFINED_TABLE:
            return
        seed = case.draw(generators.integers(0, 2**64 - 1))
        # Draws repeat seeds, so a count names the tables and no two streams share one.
        with self.sql_lock:
            prefix = f"f{next(self.stream_ids)}_"
        command = [CHECKER, "diff", "--target", url(probe.node), "--oracle", "sqlite"]
        command += ["--seed", str(seed), "--steps", str(DIFF_STEPS), "--prefix", prefix]
        try:
            done = subprocess.run(
                command, capture_output=True, text=True, timeout=CALL_LIMIT_SECONDS, check=False
            )
        except subprocess.TimeoutExpired:
            return
        details = {"node": probe.node, "seed": seed, "prefix": prefix}
        details |= {"report": done.stdout, "stderr": done.stderr}
        if done.returncode in (0, 1):
            properties.always(done.returncode == 0, "SQL answers match SQLite", details)
        if done.returncode == 0:
            properties.reachable("SQL answers match SQLite under faults", details)

    @hegel.rule(weight=1)
    def sql_skew(self, case: hegel.TestCase) -> None:
        """Run two updates that read each other's writes, at once on one
        node, over a fresh pair of rows, then read the pair and delete it."""
        nodes = order(case)
        columns = "id BIGINT PRIMARY KEY, grp BIGINT NOT NULL, a BIGINT NOT NULL, "
        columns += "b BIGINT NOT NULL, n BIGINT NOT NULL"
        if not self.set_up(nodes, "skew", f"CREATE TABLE skew ({columns})", None):
            return
        with self.sql_lock:
            g = next(self.skew_groups)
        rows = f"({2 * g}, {g}, 0, 1, 0), ({2 * g + 1}, {g}, 1, 0, 0)"
        pair = run(nodes, f"INSERT INTO skew VALUES {rows}")
        if not pair.ok:
            return
        with ThreadPoolExecutor(max_workers=2) as pool:
            a, b = pool.map(lambda sql: exec_on(pair.node, sql.format(g=g)), [SKEW_A, SKEW_B])
        # Only a commit or a conflict says whether an update applied.
        if any(not answer.ok and answer.sqlstate != CONFLICT for answer in (a, b)):
            return
        read = run(order(case), f"SELECT id, n FROM skew WHERE grp = {g} ORDER BY id")
        if not read.ok:
            return
        n = [row[1] for row in read.rows]
        details = {"group": g, "n": n, "a": a.details(), "b": b.details(), "read": read.details()}
        properties.always(
            n in SKEW_OUTCOMES[(a.ok, b.ok)],
            "Concurrent predicate updates are serializable",
            details,
        )
        properties.reachable("Concurrent predicate updates are checked", details)
        if CONFLICT in (a.sqlstate, b.sqlstate):
            properties.reachable("A concurrent predicate update conflicts", details)
        run(nodes, f"DELETE FROM skew WHERE grp = {g}")

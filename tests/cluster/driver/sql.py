#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

"""SQL tables under faults: a bank whose total never changes, counters whose
increments are never lost or invented and whose reads never go back, a
primary key that holds one row, acknowledged inserts read on another node,
deleted rows and dropped tables that stay gone, refused statements that
write nothing, concurrent predicate updates that serialize, and generated
statements checked against SQLite, and rows that read the same through the
KV API as through SQL. `sqlcalls` sends every statement and fails the run on
any refusal no fault explains."""

import subprocess
from collections import deque
from concurrent.futures import ThreadPoolExecutor
from itertools import count
from threading import Lock
from typing import NamedTuple

import hegel
import properties
import versioned
from hegel import generators
from kv import Unavailable
from sqlcalls import (
    CALL_LIMIT_SECONDS,
    CHECKER,
    CONFLICT,
    DUPLICATE_KEY,
    DUPLICATE_TABLE,
    UNDEFINED_TABLE,
    first_count,
    order,
    run,
    run_on,
    url,
)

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
# The row every refused insert collides with, and the first id it writes after.
TAKEN = 0
# Acknowledged inserts a delete leaves in place, so some outlive a leader change.
KEEP_FRESH = 32
MAX_REMEMBERED = 256


class Fresh(NamedTuple):
    id: int
    value: int
    writer: int


class SqlRules:
    """The SQL rules, mixed into the driver's state machine."""

    def __init__(self) -> None:
        super().__init__()
        self.sql_lock = Lock()
        self.ready: set[str] = set()
        self.increments = {c: {"acked": 0, "unknown": 0, "flying": 0} for c in range(COUNTERS)}
        # The largest n any completed read of each counter returned.
        self.highest = dict.fromkeys(range(COUNTERS), 0)
        self.unique_calls = count()
        self.unique_writers = count(1)
        self.unique_acked: dict[int, int] = {}
        self.fresh_ids = count()
        self.fresh: deque[Fresh] = deque(maxlen=MAX_REMEMBERED)
        # Ids whose delete started, and those whose delete was acknowledged.
        self.deleting: set[int] = set()
        self.deleted: deque[int] = deque(maxlen=MAX_REMEMBERED)
        self.refused_ids = count(TAKEN + 1)
        self.dropped_ids = count()
        self.dropped: deque[int] = deque(maxlen=MAX_REMEMBERED)
        self.stream_ids = count()
        self.skew_groups = count()

    def set_up(self, rule: str, nodes: list[int], create: str, fill: str | None) -> bool:
        """Create a table and its first rows once. A retry of a step whose
        outcome was unknown finds it done."""
        with self.sql_lock:
            if create in self.ready:
                return True
        created = run(rule, nodes, create, DUPLICATE_TABLE)
        if not (created.ok or created.sqlstate == DUPLICATE_TABLE):
            return False
        if fill is not None:
            filled = run(rule, nodes, fill, DUPLICATE_KEY)
            if not (filled.ok or filled.sqlstate == DUPLICATE_KEY):
                return False
        with self.sql_lock:
            self.ready.add(create)
        return True

    def bank(self, rule: str, nodes: list[int]) -> bool:
        accounts = ", ".join(f"({i}, {OPENING_BALANCE})" for i in range(ACCOUNTS))
        create = "CREATE TABLE bank (id BIGINT PRIMARY KEY, balance BIGINT NOT NULL)"
        return self.set_up(rule, nodes, create, f"INSERT INTO bank VALUES {accounts}")

    def fresh_table(self, rule: str, nodes: list[int]) -> bool:
        create = "CREATE TABLE fresh (id BIGINT PRIMARY KEY, v BIGINT NOT NULL)"
        return self.set_up(rule, nodes, create, None)

    @hegel.rule(weight=2)
    def sql_transfer(self, case: hegel.TestCase) -> None:
        nodes = order(case)
        if not self.bank("sql_transfer", nodes):
            return
        a = case.draw(generators.integers(0, ACCOUNTS - 1))
        b = (a + case.draw(generators.integers(1, ACCOUNTS - 1))) % ACCOUNTS
        k = case.draw(generators.integers(1, OPENING_BALANCE))
        sql = f"UPDATE bank SET balance = balance + CASE WHEN id = {b} THEN {k} ELSE -{k} END "
        answer = run("sql_transfer", nodes, sql + f"WHERE id IN ({a}, {b})")
        if answer.ok:
            properties.reachable("A SQL transfer commits", answer.details())

    @hegel.rule(weight=1)
    def sql_audit(self, case: hegel.TestCase) -> None:
        nodes = order(case)
        if not self.bank("sql_audit", nodes):
            return
        answer = run("sql_audit", nodes, "SELECT sum(balance), count(*) FROM bank")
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
        have applied by its end, and is never below a read completed before
        this one started."""
        nodes = order(case)
        rows = ", ".join(f"({c}, 0)" for c in range(COUNTERS))
        create = "CREATE TABLE counters (id BIGINT PRIMARY KEY, n BIGINT NOT NULL)"
        if not self.set_up("sql_increment", nodes, create, f"INSERT INTO counters VALUES {rows}"):
            return
        c = case.draw(generators.integers(0, COUNTERS - 1))
        tally = self.increments[c]
        with self.sql_lock:
            tally["flying"] += 1
        answer = run("sql_increment", nodes, f"UPDATE counters SET n = n + 1 WHERE id = {c}")
        with self.sql_lock:
            tally["flying"] -= 1
            tally["acked"] += int(answer.ok and answer.affected == 1)
            tally["unknown"] += int(answer.unknown)
            acked = tally["acked"]
            floor = self.highest[c]
        read = run("sql_increment", order(case), f"SELECT n FROM counters WHERE id = {c}")
        with self.sql_lock:
            most = tally["acked"] + tally["unknown"] + tally["flying"]
        if not read.ok:
            return
        n = int(read.rows[0][0])
        with self.sql_lock:
            self.highest[c] = max(self.highest[c], n)
        details = {"counter": c, "n": n, "acked": acked, "most": most, "floor": floor}
        details["read"] = read.details()
        properties.always(acked <= n <= most, "SQL increments are never lost or invented", details)
        properties.reachable("A SQL counter is read after an increment", details)
        properties.always(n >= floor, "SQL reads never go back in time", details)
        if floor > 0:
            properties.reachable("A SQL read is checked against an earlier read", details)

    @hegel.rule(weight=1)
    def sql_unique(self, case: hegel.TestCase) -> None:
        """Insert a drawn key that other workers draw too, then read it back."""
        nodes = order(case)
        create = "CREATE TABLE uniq (id BIGINT PRIMARY KEY, writer BIGINT NOT NULL)"
        if not self.set_up("sql_unique", nodes, create, None):
            return
        with self.sql_lock:
            base = next(self.unique_calls) // UNIQUE_ROUND_CALLS * UNIQUE_KEYS
            writer = next(self.unique_writers)
        key = base + case.draw(generators.integers(0, UNIQUE_KEYS - 1))
        sql = f"INSERT INTO uniq VALUES ({key}, {writer})"
        answer = run("sql_unique", nodes, sql, DUPLICATE_KEY)
        with self.sql_lock:
            first = self.unique_acked.setdefault(key, writer) if answer.ok else None
        details = {"key": key, "writer": writer, "insert": answer.details()}
        if answer.ok:
            properties.always(first == writer, "A primary key holds at most one row", details)
        sql = f"SELECT count(*), min(writer) FROM uniq WHERE id = {key}"
        read = run("sql_unique", order(case), sql)
        if not read.ok:
            return
        details = {**details, "read": read.details()}
        properties.always(first_count(read) <= 1, "A primary key holds at most one row", details)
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
        if not self.fresh_table("sql_insert_fresh", nodes):
            return
        with self.sql_lock:
            key = next(self.fresh_ids)
        value = case.draw(generators.integers(0, 1_000_000))
        answer = run("sql_insert_fresh", nodes, f"INSERT INTO fresh VALUES ({key}, {value})")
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
        read = run("sql_read_fresh", nodes, f"SELECT id, v FROM fresh WHERE id = {fresh.id}")
        with self.sql_lock:
            deleting = fresh.id in self.deleting
        # A delete that started before the read ended may have removed the row.
        if not read.ok or deleting:
            return
        details = {"written": fresh._asdict(), "read": read.details()}
        expected = [[str(fresh.id), str(fresh.value)]]
        properties.always(read.rows == expected, "SQL reads see every acknowledged write", details)
        if read.node != fresh.writer:
            properties.reachable("A SQL read on another node sees an acknowledged write", details)

    @hegel.rule(weight=1)
    def sql_row_through_kv(self, case: hegel.TestCase) -> None:
        """Read an acknowledged SQL insert through the KV API, which sees the
        stored value, not SQL's answer."""
        with self.sql_lock:
            written = list(self.fresh)
        if not written:
            return
        fresh = case.draw(generators.sampled_from(written))
        start = case.draw(generators.integers(0, 3))
        key = fresh_key(fresh.id)
        try:
            response = versioned.run(start, lambda url: versioned.txn(url, read_key(key)), key)
        except Unavailable:
            return
        with self.sql_lock:
            deleting = fresh.id in self.deleting
        kvs = response["responses"][0]["responseRange"].get("kvs", [])
        if not kvs or deleting:
            return
        expected = typed_row(fresh.id, fresh.value)
        details = {"written": fresh._asdict(), "stored": kvs[0]}
        properties.always(
            kvs[0].get("typedValue") == expected,
            "A row written in one dialect reads the same in every dialect",
            details,
        )
        properties.reachable("A SQL row is read through the KV API", details)

    @hegel.rule(weight=1)
    def kv_row_through_sql(self, case: hegel.TestCase) -> None:
        """Write a row of the fresh table through the KV API, then read it
        through SQL, which must decode what another dialect stored."""
        nodes = order(case)
        if not self.fresh_table("kv_row_through_sql", nodes):
            return
        with self.sql_lock:
            key = next(self.fresh_ids)
        value = case.draw(generators.integers(0, 1_000_000))
        put = {"requestPut": {"key": versioned.b64(fresh_key(key)), "typedValue": typed_row(key, value)}}
        try:
            versioned.run(nodes[0], lambda url: versioned.txn(url, {"success": [put]}), fresh_key(key))
        except Unavailable:
            return
        read = run("kv_row_through_sql", nodes, f"SELECT id, v FROM fresh WHERE id = {key}")
        if not read.ok:
            return
        details = {"key": key, "value": value, "read": read.details()}
        properties.always(
            read.rows == [[str(key), str(value)]],
            "A row written in one dialect reads the same in every dialect",
            details,
        )
        properties.reachable("A KV row is read through SQL", details)

    @hegel.rule(weight=1)
    def sql_delete_fresh(self, case: hegel.TestCase) -> None:
        """Delete an acknowledged insert. Only an acknowledged delete counts."""
        with self.sql_lock:
            written = list(self.fresh)
        if len(written) <= KEEP_FRESH:
            return
        fresh = case.draw(generators.sampled_from(written))
        with self.sql_lock:
            if fresh not in self.fresh:
                return
            self.fresh.remove(fresh)
            self.deleting.add(fresh.id)
        sql = f"DELETE FROM fresh WHERE id = {fresh.id}"
        answer = run("sql_delete_fresh", order(case), sql)
        if answer.ok:
            with self.sql_lock:
                self.deleted.append(fresh.id)

    @hegel.rule(weight=1)
    def sql_read_deleted(self, case: hegel.TestCase) -> None:
        with self.sql_lock:
            deleted = list(self.deleted)
        if not deleted:
            return
        key = case.draw(generators.sampled_from(deleted))
        sql = f"SELECT count(*) FROM fresh WHERE id = {key}"
        read = run("sql_read_deleted", order(case), sql)
        if not read.ok:
            return
        details = {"id": key, "read": read.details()}
        properties.always(first_count(read) == 0, "A deleted SQL row never comes back", details)
        properties.reachable("A deleted SQL row is checked", details)

    @hegel.rule(weight=1)
    def sql_refused_insert(self, case: hegel.TestCase) -> None:
        """Insert two new ids around one already taken. The statement is
        refused, and neither new id may exist."""
        nodes = order(case)
        create = "CREATE TABLE atomic (id BIGINT PRIMARY KEY)"
        fill = f"INSERT INTO atomic VALUES ({TAKEN})"
        if not self.set_up("sql_refused_insert", nodes, create, fill):
            return
        with self.sql_lock:
            first, second = next(self.refused_ids), next(self.refused_ids)
        sql = f"INSERT INTO atomic VALUES ({first}), ({TAKEN}), ({second})"
        answer = run("sql_refused_insert", nodes, sql, DUPLICATE_KEY)
        details = {"ids": [first, second], "insert": answer.details()}
        if answer.ok:
            properties.always(False, "A primary key holds at most one row", details)
        if answer.sqlstate != DUPLICATE_KEY:
            return
        sql = f"SELECT count(*) FROM atomic WHERE id IN ({first}, {second})"
        read = run("sql_refused_insert", order(case), sql)
        if not read.ok:
            return
        details["read"] = read.details()
        properties.always(first_count(read) == 0, "A refused SQL statement writes nothing", details)
        properties.reachable("A refused SQL statement is checked", details)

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
            if not run("sql_drop", nodes, sql).ok:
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
        statements = [
            f"SELECT id, v FROM {table}",
            f"INSERT INTO {table} VALUES (2, 'new')",
            f"UPDATE {table} SET v = 'changed'",
            f"DELETE FROM {table}",
        ]
        sql = case.draw(generators.sampled_from(statements))
        answer = run("sql_read_dropped", order(case), sql, UNDEFINED_TABLE)
        if not (answer.ok or answer.sqlstate == UNDEFINED_TABLE):
            return
        details = {"sql": sql, "answer": answer.details()}
        properties.always(not answer.ok, "A dropped table is never readable", details)
        properties.reachable("A dropped SQL table is checked", details)

    @hegel.rule(weight=1)
    def sql_differential(self, case: hegel.TestCase) -> None:
        """Run a seeded statement stream on a serving node and SQLite. A
        fault that leaves a statement's outcome unknown ends the stream."""
        probe = run("sql_differential", order(case), "SELECT id FROM sql_probe", UNDEFINED_TABLE)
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
        details |= {"exit": done.returncode, "report": done.stdout, "stderr": done.stderr}
        # Exit 2 is a stream a fault cut short. Any exit but 0 and 2 is a failure.
        if done.returncode != 2:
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
        if not self.set_up("sql_skew", nodes, f"CREATE TABLE skew ({columns})", None):
            return
        with self.sql_lock:
            g = next(self.skew_groups)
        rows = f"({2 * g}, {g}, 0, 1, 0), ({2 * g + 1}, {g}, 1, 0, 0)"
        pair = run("sql_skew", nodes, f"INSERT INTO skew VALUES {rows}")
        if not pair.ok:
            return
        with ThreadPoolExecutor(max_workers=2) as pool:
            updates = [sql.format(g=g) for sql in (SKEW_A, SKEW_B)]
            a, b = pool.map(lambda sql: run_on("sql_skew", pair.node, sql), updates)
        # Only a commit or a conflict says whether an update applied.
        if any(not answer.ok and answer.sqlstate != CONFLICT for answer in (a, b)):
            return
        read = run("sql_skew", order(case), f"SELECT id, n FROM skew WHERE grp = {g} ORDER BY id")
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
        run("sql_skew", nodes, f"DELETE FROM skew WHERE grp = {g}")


def fresh_key(row: int) -> bytes:
    """The store key of the fresh table's row `row`: SQL's row prefix, then the
    integer tag and the value with its sign bit flipped, big-endian. Written
    here independently of the Rust encoder, so the two must agree."""
    return b"sql/r/fresh\x00\x01" + ((row + (1 << 63)) % (1 << 64)).to_bytes(8, "big")


def typed_row(row: int, value: int) -> dict[str, object]:
    """A fresh row as the KV API carries a typed map."""
    fields = {"id": {"intValue": str(row)}, "v": {"intValue": str(value)}}
    return {"mapValue": {"fields": fields}}


def read_key(key: bytes) -> dict[str, object]:
    return {"success": [{"requestRange": {"key": versioned.b64(key)}}]}

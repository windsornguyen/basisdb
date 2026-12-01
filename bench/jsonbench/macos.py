#!/usr/bin/env python3
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
"""Run the warm JSONBench comparison natively on macOS.

Uses run.sh's pinned SQL, casts, tie breaks and invalid-line handling. Inputs
are ten cached Bluesky files, a ClickHouse binary and before/after bdb binaries.
Keeps downloaded data and reports, and stops only the server it starts.
No CPU affinity or forced cache eviction is available in this runner.
"""

import argparse
import gzip
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import socket
import subprocess
import tempfile
import time

COMMIT = "e63711f32fe8f15f47125c0aca755c40e3dd9c52"
HASHES = {
    "ddl.sql": "fe77b96dc6d63845ef5e80a619e21ca7c86101197e004f7829d92410cf6e5467",
    "queries.sql": "86c590b7900fd7e7cceffcea7c1e44c24d996021e9ec1708f2435a863aef5c36",
}


def free_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def fetch_sql(cache):
    cache.mkdir(parents=True, exist_ok=True)
    for name, digest in HASHES.items():
        path = cache / name
        if not path.exists():
            subprocess.run([
                "curl", "-fsSL", "--retry", "3",
                f"https://raw.githubusercontent.com/ClickHouse/JSONBench/{COMMIT}/clickhouse/{name}",
                "-o", str(path),
            ], check=True)
        if hashlib.sha256(path.read_bytes()).hexdigest() != digest:
            raise ValueError(f"pinned SQL checksum mismatch: {path}")
    return (cache / "ddl.sql").read_text(), (cache / "queries.sql").read_text().splitlines()


def query_text(sql, variant):
    if variant == "nohints":
        sql = sql.replace("data.time_us", "data.time_us::Int64")
        sql = sql.replace("data.commit.collection in [", "data.commit.collection::String in [")
    return sql


def check_query(sql, index):
    if index == 1:
        return sql.replace("ORDER BY count DESC;", "ORDER BY count DESC, event ASC NULLS FIRST;")
    if index == 2:
        return sql.replace("ORDER BY count DESC;", "ORDER BY count DESC, event ASC NULLS FIRST, users ASC;")
    if index == 3:
        return sql.replace("ORDER BY hour_of_day, event;", "ORDER BY hour_of_day, event ASC NULLS FIRST, count;")
    if index == 4:
        sql = sql.replace("min(fromUnixTimestamp64Micro(data.time_us)) as first_post_ts",
                          "toUnixTimestamp64Micro(min(fromUnixTimestamp64Micro(data.time_us))) as first_post_ts")
        return sql.replace("ORDER BY first_post_ts ASC LIMIT 3;",
                           "ORDER BY first_post_ts ASC, user_id ASC LIMIT 3;")
    sql = sql.replace("date_diff( 'milliseconds', min(fromUnixTimestamp64Micro(data.time_us)), max(fromUnixTimestamp64Micro(data.time_us)))",
                      "intDiv(toUnixTimestamp64Micro(max(fromUnixTimestamp64Micro(data.time_us))) - toUnixTimestamp64Micro(min(fromUnixTimestamp64Micro(data.time_us))), 1000)")
    return sql.replace("ORDER BY activity_span DESC LIMIT 3;",
                       "ORDER BY activity_span DESC, user_id ASC LIMIT 3;")


class Benchmark:
    def __init__(self, args):
        self.args = args
        self.work = args.work.resolve()
        self.work.mkdir(parents=True, exist_ok=False)
        self.port = free_port()
        self.env = dict(os.environ, TZ="UTC", RAYON_NUM_THREADS=str(args.threads))
        self.result = {
            "platform": f"{platform.system()}-{platform.machine()}", "machine": platform.machine(),
            "threads": args.threads, "files": args.files, "rounds": args.rounds,
            "method": "warm only, no affinity, best of interleaved rounds, wall seconds for all systems, ClickHouse engine seconds also recorded",
            "sql_commit": COMMIT, "loads": {}, "timings": [], "checks": [],
            "binary_sha256": {name: hashlib.sha256(getattr(args, name).read_bytes()).hexdigest()
                              for name in ["before", "after", "clickhouse"]},
        }

    def save(self):
        (self.work / "results.json").write_text(json.dumps(self.result, indent=2) + "\n")

    def client(self, sql, variant=None, timed=False, **kwargs):
        command = [str(self.args.clickhouse), "client", "--host", "127.0.0.1", "--port", str(self.port),
                   "--max_threads", str(self.args.threads)]
        if timed:
            command += ["--time", "--progress", "0"]
        if variant:
            command += ["--database", f"bluesky_{variant}"]
        if variant == "nohints":
            command += ["--allow_suspicious_types_in_group_by", "1", "--allow_suspicious_types_in_order_by", "1"]
        return subprocess.run(command + ["--multiquery", "-q", sql], env=self.env,
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE, **kwargs)

    def bdb(self, system, *args):
        return subprocess.run([str(getattr(self.args, system)), *map(str, args)],
                              env=self.env, capture_output=True, check=True)

    def load(self, ddl, inputs):
        for system in ["before", "after"]:
            start = time.perf_counter()
            loaded = self.bdb(system, "load", "--skip-invalid", self.work / system, *inputs)
            seconds = time.perf_counter() - start
            report = dict(line.split() for line in loaded.stdout.decode().splitlines())
            self.result["loads"][system] = dict(report, seconds=seconds)
            (self.work / f"load-{system}.txt").write_bytes(loaded.stdout)
            self.save()
            print(system, self.result["loads"][system], flush=True)
        for variant in ["nohints", "hinted"]:
            self.client(f"CREATE DATABASE bluesky_{variant}", check=True)
            schema = "CREATE TABLE bluesky (data JSON) ORDER BY tuple()" if variant == "nohints" else ddl
            self.client(schema, variant, check=True)
            start = time.perf_counter()
            with tempfile.TemporaryFile() as raw:
                for path in inputs:
                    raw.seek(0)
                    raw.truncate()
                    with gzip.open(path, "rb") as source:
                        shutil.copyfileobj(source, raw)
                    raw.seek(0)
                    insert = "INSERT INTO bluesky SETTINGS min_insert_block_size_rows = 1_000_000, min_insert_block_size_bytes = 0"
                    loaded = self.client(insert + " FORMAT JSONAsObject", variant, stdin=raw)
                    if loaded.returncode:
                        raw.seek(0)
                        self.client(insert + ", input_format_allow_errors_num = 1_000_000_000, input_format_allow_errors_ratio = 1 FORMAT JSONAsObject",
                                    variant, stdin=raw, check=True)
                    print(f"loaded {variant} {path.name}", flush=True)
            report = self.client("SELECT sum(bytes_on_disk), sum(rows), count() FROM system.parts "
                                 f"WHERE database = 'bluesky_{variant}' AND table = 'bluesky' AND active", check=True)
            size, rows, parts = map(int, report.stdout.split())
            self.result["loads"][variant] = {"bytes": size, "rows": rows, "parts": parts,
                                              "seconds": time.perf_counter() - start}
            self.save()

    def check(self, queries):
        for index, sql in enumerate(queries, 1):
            expected = self.bdb("before", "query", self.work / "before", f"q{index}").stdout.decode().splitlines()[1:]
            for system in ["after", "nohints", "hinted"]:
                if system == "after":
                    actual = self.bdb(system, "query", self.work / system, f"q{index}").stdout.decode().splitlines()[1:]
                else:
                    checked = query_text(check_query(sql, index), system) + " FORMAT TabSeparatedWithNames"
                    actual = self.client(checked.replace("; FORMAT", " FORMAT"), system, check=True).stdout.decode().splitlines()
                    if system == "hinted" and index <= 3:
                        actual = [actual[0]] + [("\\N" + line if line.startswith("\t") else line) for line in actual[1:]]
                (self.work / f"q{index}-{system}.tsv").write_text("\n".join(actual) + "\n")
                if actual != expected:
                    raise ValueError(f"q{index} {system} differs from before: inspect {self.work}")
                self.result["checks"].append({"query": index, "system": system, "matches": True})
                self.save()
            print(f"q{index}: all results match", flush=True)

    def query(self, queries):
        for round_index in range(self.args.rounds + 1):
            for index, sql in enumerate(queries, 1):
                for system in ["before", "after", "nohints", "hinted"]:
                    engine_seconds = None
                    if system in ["before", "after"]:
                        start = time.perf_counter()
                        self.bdb(system, "query", self.work / system, f"q{index}")
                        seconds = time.perf_counter() - start
                    else:
                        command = query_text(sql, system).rstrip().rstrip(";") + " FORMAT Null"
                        start = time.perf_counter()
                        completed = self.client(command, system, timed=True, check=True)
                        seconds = time.perf_counter() - start
                        engine_seconds = float(completed.stderr.decode().strip().splitlines()[-1])
                    self.result["timings"].append({"round": round_index, "query": index,
                                                   "system": system, "wall_seconds": seconds, "engine_seconds": engine_seconds})
            self.save()
            print(f"completed warm round {round_index}", flush=True)

    def run(self):
        ddl, queries = fetch_sql(self.args.cache)
        if len(queries) != 5:
            raise ValueError("expected five pinned queries")
        inputs = [self.args.data / f"file_{index:04}.json.gz" for index in range(1, self.args.files + 1)]
        for path in inputs:
            if not path.is_file():
                raise FileNotFoundError(path)
        server_dir = self.work / "clickhouse"
        server_dir.mkdir()
        with (server_dir / "server.log").open("wb") as log:
            server = subprocess.Popen([
                str(self.args.clickhouse), "server", "--", f"--tcp_port={self.port}",
                f"--http_port={free_port()}", f"--interserver_http_port={free_port()}",
                "--listen_host=127.0.0.1", "--max_server_memory_usage=17179869184",
                "--logger.level=warning",
            ], cwd=server_dir, env=self.env, stdout=log, stderr=log)
            (self.work / "server.pid").write_text(str(server.pid))
            try:
                print(f"started isolated ClickHouse pid={server.pid} port={self.port}", flush=True)
                for _ in range(120):
                    if server.poll() is not None:
                        raise RuntimeError(f"ClickHouse exited: see {server_dir / 'server.log'}")
                    probe = self.client("SELECT version()")
                    if probe.returncode == 0:
                        self.result["clickhouse_version"] = probe.stdout.decode().strip()
                        break
                    time.sleep(0.5)
                else:
                    raise TimeoutError("ClickHouse did not become ready")
                self.load(ddl, inputs)
                counts = {system: int(load["rows"]) for system, load in self.result["loads"].items()}
                if len(set(counts.values())) != 1:
                    raise ValueError(f"loaded row counts differ: {counts}")
                self.check(queries)
                self.query(queries)
            finally:
                server.terminate()
                try:
                    server.wait(timeout=30)
                except subprocess.TimeoutExpired:
                    server.kill()
                    server.wait()
                self.save()
                (self.work / "server.pid").unlink(missing_ok=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ["before", "after", "clickhouse", "data", "cache", "work"]:
        parser.add_argument(f"--{name}", type=lambda value: Path(value).expanduser().resolve(), required=True)
    parser.add_argument("--files", type=int, default=10)
    parser.add_argument("--threads", type=int, default=6)
    parser.add_argument("--rounds", type=int, default=3)
    args = parser.parse_args()
    if min(args.files, args.threads, args.rounds) < 1:
        parser.error("files, threads and rounds must be positive")
    Benchmark(args).run()


if __name__ == "__main__":
    main()

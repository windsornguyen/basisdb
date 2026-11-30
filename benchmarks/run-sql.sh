#!/usr/bin/env bash
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# Run one sqlbench workload against a fresh Turso or SQLite file, or a
# fresh Postgres server, then delete it. The workload scripts call it once
# per cell.
#
#   $1   The engine: turso, turso-wal, sqlite or postgres.
#   $2   The sqlbench workload: counter, skew or insert.
#   $@   The rest goes to sqlbench after the workload, such as --clients 64
#        --out w1.csv. The script adds --engine and --db.
#   BENCH_BIN         The binaries: sqlbench.
#   BENCH_DATA        Where the database lives while it runs.
#   BENCH_SUT_CORES   The cores the engine runs on: Turso and SQLite with
#                     every connection thread, Postgres with its backends.
#   BENCH_LOAD_CORES  The cores sqlbench runs on against Postgres.
set -euo pipefail

: "${BENCH_BIN:?set BENCH_BIN by sourcing env.sh}"
: "${BENCH_DATA:?set BENCH_DATA by sourcing env.sh}"
: "${BENCH_SUT_CORES:?set BENCH_SUT_CORES by sourcing env.sh}"
: "${BENCH_LOAD_CORES:?set BENCH_LOAD_CORES by sourcing env.sh}"

# The postgres crate gives every connection its own runtime, so 256
# connections need more descriptors than the default soft limit of 1,024.
ulimit -n "$(ulimit -Hn)"

readonly ENGINE=$1
readonly WORKLOAD=$2
shift 2

BENCH=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
readonly BENCH
mkdir -p "$BENCH_DATA"
DB_DIR=$(mktemp -d "$BENCH_DATA/$ENGINE.XXXXXX")
readonly DB_DIR

cleanup() {
  if [[ "$ENGINE" == postgres ]]; then
    "$BENCH/postgres.sh" stop "$DB_DIR"
  fi
  rm -rf "$DB_DIR"
}
trap cleanup EXIT

# Turso and SQLite run in process, so their connection threads are the
# application and share the engine's cores. Postgres is a server, so its
# clients run on cores of their own, as kvload's do.
if [[ "$ENGINE" == postgres ]]; then
  "$BENCH/postgres.sh" init "$DB_DIR"
  conninfo=$("$BENCH/postgres.sh" start "$DB_DIR")
  taskset -c "$BENCH_LOAD_CORES" "$BENCH_BIN/sqlbench" "$WORKLOAD" --engine "$ENGINE" --db "$conninfo" "$@"
else
  taskset -c "$BENCH_SUT_CORES" "$BENCH_BIN/sqlbench" "$WORKLOAD" --engine "$ENGINE" --db "$DB_DIR/bench.db" "$@"
fi

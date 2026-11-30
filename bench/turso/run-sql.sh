#!/usr/bin/env bash
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# Run one sqlbench workload against Turso or SQLite on a fresh database
# file, then delete it. run-all.sh calls it once per cell.
#
#   $1   The engine: turso or sqlite.
#   $2   The sqlbench workload: counter, skew or insert.
#   $@   The rest goes to sqlbench after the workload, for example
#        --clients 64 --out w1.csv. The script adds --engine and --db.
#   BENCH_TURSO         Turso's work directory from build.sh. Its bin/ holds
#                       sqlbench; databases live under data/.
#   BENCH_ENGINE_CORES  The cores the engine and its connection threads run on.
set -euo pipefail

: "${BENCH_TURSO:?set BENCH_TURSO to the Turso work directory from build.sh}"
: "${BENCH_ENGINE_CORES:?set BENCH_ENGINE_CORES to the engine cores}"

readonly ENGINE=$1
readonly WORKLOAD=$2
shift 2
readonly SQLBENCH=$BENCH_TURSO/bin/sqlbench

mkdir -p "$BENCH_TURSO/data"
DB_DIR=$(mktemp -d "$BENCH_TURSO/data/run.XXXXXX")
readonly DB_DIR

cleanup() {
  rm -rf "$DB_DIR"
}
trap cleanup EXIT

# Run the engine in process, its connections on the engine's cores.
taskset -c "$BENCH_ENGINE_CORES" "$SQLBENCH" "$WORKLOAD" --engine "$ENGINE" --db "$DB_DIR/bench.db" "$@"

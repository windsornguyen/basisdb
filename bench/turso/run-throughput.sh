#!/usr/bin/env bash
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# Run Turso's perf/throughput harness once, with the arguments its
# scripts/bench.sh passes, on a fresh database file, then delete the file
# and the per-transaction CSV. run-all.sh calls it once per cell for W3.
#
# bench.sh also runs `sudo fstrim` on the database's filesystem, idles 30 s
# and drops the page cache before every run. On a shared host those touch
# other users' work, so this script leaves them out for every engine alike.
#
#   $1   The engine: turso or sqlite.
#   $2   Connections writing at once.
#   $3   The run number, which names the result files.
#   $4   Directory for the harness's result, timeline and checkpoint CSVs.
#   BENCH_TURSO         Turso's work directory from build.sh. Its bin/ holds
#                       txn-throughput; databases live under data/.
#   BENCH_ENGINE_CORES  The cores the engine and its connection threads run on.
set -euo pipefail

: "${BENCH_TURSO:?set BENCH_TURSO to the Turso work directory from build.sh}"
: "${BENCH_ENGINE_CORES:?set BENCH_ENGINE_CORES to the engine cores}"

readonly ENGINE=$1
readonly CONNECTIONS=$2
readonly RUN=$3
readonly OUT=$4
readonly HARNESS=$BENCH_TURSO/bin/txn-throughput
# bench.sh's defaults.
readonly -a SETTINGS=(--batch-size 100 --checkpointer 1000 --duration 30 --warmup 3)

mkdir -p "$BENCH_TURSO/data" "$OUT"
DB_DIR=$(mktemp -d "$BENCH_TURSO/data/run.XXXXXX")
readonly DB_DIR

cleanup() {
  rm -rf "$DB_DIR"
}
trap cleanup EXIT

# Run the harness on the engine's cores, as bench.sh would.
taskset -c "$BENCH_ENGINE_CORES" "$HARNESS" --engine "$ENGINE" --connections "$CONNECTIONS" \
  "${SETTINGS[@]}" --run "$RUN" --db-dir "$DB_DIR" --out-dir "$OUT"

# Keep the summaries. The per-transaction CSV runs to megabytes a run.
rm -f "$OUT/$ENGINE-c$CONNECTIONS-r$RUN.csv"

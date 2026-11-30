#!/usr/bin/env bash
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# Run Turso's perf/throughput harness once, with the arguments its
# scripts/bench.sh passes, on a fresh database file, then delete the file
# and the per-transaction CSV. w3.sh calls it once per cell.
#
# bench.sh also runs `sudo fstrim`, idles 30 s and drops the page cache
# before every run. This script leaves those out for every engine alike: the
# instance's NVMe is fresh, and cell.sh idles the disk between cells.
#
#   $1   The engine: turso (MVCC, BEGIN CONCURRENT), turso-wal (Turso's
#        default WAL journal, BEGIN IMMEDIATE) or sqlite.
#   $2   Connections writing at once.
#   $3   The run number, which names the result files.
#   $4   Directory for the results. Each engine writes into its own
#        subdirectory, since the harness names both Turso modes turso.
#   BENCH_BIN        The binaries: txn-throughput.
#   BENCH_DATA       Where the database lives while it runs.
#   BENCH_SUT_CORES  The cores the engine and its connection threads run on.
set -euo pipefail

: "${BENCH_BIN:?set BENCH_BIN by sourcing env.sh}"
: "${BENCH_DATA:?set BENCH_DATA by sourcing env.sh}"
: "${BENCH_SUT_CORES:?set BENCH_SUT_CORES by sourcing env.sh}"

readonly ENGINE=$1
readonly CONNECTIONS=$2
readonly RUN=$3
readonly OUT=$4/$ENGINE
# bench.sh's defaults.
readonly -a SETTINGS=(--batch-size 100 --checkpointer 1000 --duration 30 --warmup 3)

# Print the harness's engine and mode flags for $ENGINE.
engine_flags() {
  case $ENGINE in
    turso) printf '%s\n' --engine turso --mode concurrent ;;
    turso-wal) printf '%s\n' --engine turso --mode immediate ;;
    sqlite) printf '%s\n' --engine sqlite --mode immediate ;;
    *)
      printf 'error: unknown engine %s; use turso, turso-wal or sqlite\n' "$ENGINE" >&2
      exit 1
      ;;
  esac
}

mkdir -p "$BENCH_DATA" "$OUT"
DB_DIR=$(mktemp -d "$BENCH_DATA/throughput.XXXXXX")
readonly DB_DIR

cleanup() {
  rm -rf "$DB_DIR"
}
trap cleanup EXIT

# Run the harness on the engine's cores, as bench.sh would.
mapfile -t flags < <(engine_flags)
taskset -c "$BENCH_SUT_CORES" "$BENCH_BIN/txn-throughput" "${flags[@]}" --connections "$CONNECTIONS" \
  "${SETTINGS[@]}" --run "$RUN" --db-dir "$DB_DIR" --out-dir "$OUT"

# Keep the summaries. The per-transaction CSV runs to megabytes a run.
rm -f "$OUT"/*-c"$CONNECTIONS"-r"$RUN".csv

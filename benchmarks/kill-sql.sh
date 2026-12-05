#!/usr/bin/env bash
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# W5 for the SQL engines: SIGKILL the writer mid-run, start it again on the
# same data, and measure how long writes stop and whether any acknowledged
# write is gone. For Turso and SQLite the writer is the process running the
# engine; for Postgres it is the server, postmaster and backends. Each
# connection logs a batch only after its COMMIT returns, so the log is
# exactly the acknowledged writes.
#
#   $1   The engine: turso, turso-wal, sqlite or postgres.
#   $2   The CSV to append the result row to.
#   $3   Connections writing at once.
#   $4   Seconds into the run to send the SIGKILL.
#   BENCH_BIN         The binaries: sqlbench.
#   BENCH_DATA        Where the database lives while it runs.
#   BENCH_SUT_CORES   The cores the engine runs on.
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
readonly OUT=$2
readonly CLIENTS=$3
readonly KILL_AFTER=$4
# Longer than any kill point, so the writer is still running when it dies.
readonly RUN_SECONDS=600

BENCH=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
readonly BENCH
mkdir -p "$BENCH_DATA"
DB_DIR=$(mktemp -d "$BENCH_DATA/kill.XXXXXX")
readonly DB_DIR

writer=
cleanup() {
  if [[ -n "$writer" ]]; then
    kill -9 "$writer" 2> /dev/null || true
  fi
  if [[ "$ENGINE" == postgres ]]; then
    "$BENCH/postgres.sh" stop "$DB_DIR"
  fi
  rm -rf "$DB_DIR"
}
trap cleanup EXIT

# Point sqlbench at the database: a file in process on the engine's cores,
# or a fresh Postgres server with sqlbench on cores of its own.
if [[ "$ENGINE" == postgres ]]; then
  "$BENCH/postgres.sh" init "$DB_DIR"
  db=$("$BENCH/postgres.sh" start "$DB_DIR")
  cores=$BENCH_LOAD_CORES
else
  db=$DB_DIR/bench.db
  cores=$BENCH_SUT_CORES
fi
readonly -a SQLBENCH=(taskset -c "$cores" "$BENCH_BIN/sqlbench" insert --engine "$ENGINE"
  --clients "$CLIENTS" --db "$db" --ack-log "$DB_DIR/acks")

# Write until the kill.
"${SQLBENCH[@]}" --duration "$RUN_SECONDS" --warmup 0 --out "$DB_DIR/run.csv" &
writer=$!
sleep "$KILL_AFTER"
if [[ "$ENGINE" == postgres ]]; then
  "$BENCH/postgres.sh" crash "$DB_DIR"
  killed_ns=$(date +%s%N)
else
  kill -9 "$writer"
  killed_ns=$(date +%s%N)
fi
wait "$writer" || true
writer=

# Start again on the same data: Postgres recovers its server, and sqlbench
# reopens the database, commits one batch, then reads back every
# acknowledged batch.
if [[ "$ENGINE" == postgres ]]; then
  "$BENCH/postgres.sh" start "$DB_DIR" > /dev/null
fi
"${SQLBENCH[@]}" --resume --out "$DB_DIR/resume.csv"

# Report how long after the kill the first new commit returned.
header=$(head -n 1 "$DB_DIR/resume.csv")
row=$(tail -n 1 "$DB_DIR/resume.csv")
first_commit_ns=${row##*,}
resume_ms=$(( (first_commit_ns - killed_ns) / 1000000 ))
if [[ ! -f "$OUT" ]]; then
  printf '%s,clients,kill_after_s,resume_s\n' "$header" > "$OUT"
fi
printf '%s,%d,%d,%d.%03d\n' "$row" "$CLIENTS" "$KILL_AFTER" $(( resume_ms / 1000 )) $(( resume_ms % 1000 )) \
  | tee -a "$OUT"

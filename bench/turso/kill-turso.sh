#!/usr/bin/env bash
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# W5 for Turso: SIGKILL the process mid-run, start it again on the same
# database, and measure how long writes stop and whether any acknowledged
# write is gone. Each connection logs a batch only after its COMMIT
# returns, so the log is exactly the acknowledged writes.
#
#   $1   The CSV to append the result row to.
#   $2   Connections writing at once.
#   $3   Seconds into the run to send the SIGKILL.
#   BENCH_TURSO         Turso's work directory from build.sh. Its bin/ holds
#                       sqlbench; databases live under data/.
#   BENCH_ENGINE_CORES  The cores the engine and its connection threads run on.
set -euo pipefail

: "${BENCH_TURSO:?set BENCH_TURSO to the Turso work directory from build.sh}"
: "${BENCH_ENGINE_CORES:?set BENCH_ENGINE_CORES to the engine cores}"

readonly OUT=$1
readonly CLIENTS=$2
readonly KILL_AFTER=$3
readonly SQLBENCH=$BENCH_TURSO/bin/sqlbench
# Longer than any kill point, so the writer is still running when it dies.
readonly RUN_SECONDS=600

mkdir -p "$BENCH_TURSO/data"
DB_DIR=$(mktemp -d "$BENCH_TURSO/data/kill.XXXXXX")
readonly DB_DIR
readonly -a SQLBENCH_RUN=(taskset -c "$BENCH_ENGINE_CORES" "$SQLBENCH" insert --engine turso
  --clients "$CLIENTS" --db "$DB_DIR/bench.db" --ack-log "$DB_DIR/acks")

writer=
cleanup() {
  if [[ -n "$writer" ]]; then
    kill -9 "$writer" 2> /dev/null || true
  fi
  rm -rf "$DB_DIR"
}
trap cleanup EXIT

# Write until the kill.
"${SQLBENCH_RUN[@]}" --duration "$RUN_SECONDS" --warmup 0 --out "$DB_DIR/run.csv" &
writer=$!
sleep "$KILL_AFTER"
kill -9 "$writer"
killed_ns=$(date +%s%N)
wait "$writer" || true
writer=

# Start again on the same file. sqlbench reopens it, commits one batch,
# then reads back every acknowledged batch.
"${SQLBENCH_RUN[@]}" --resume --out "$DB_DIR/resume.csv"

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

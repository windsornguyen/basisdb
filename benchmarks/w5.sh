#!/usr/bin/env bash
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# W5: SIGKILL the writer 10 s into a W3 run at 64 connections, then count
# acknowledged writes lost and time how long writes stop, three runs each.
# BasisDB and etcd lose their leader on three nodes and keep serving from
# the other two; Turso, SQLite and Postgres lose their only writer and are
# started again on the same data. Run it on the benchmark host after
# setup.sh and build.sh.
#
#   $1   The results directory. Rows go to w5-kv.csv and w5-sql.csv, load
#        lines to noise.log.
#   BENCH_WORK  The work directory setup.sh prepared.
set -euo pipefail

BENCH=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
readonly BENCH
# shellcheck source=env.sh
source "$BENCH/env.sh"

readonly RESULTS=$1
readonly NOISE=$RESULTS/noise.log
readonly CONNECTIONS=64
readonly KILL_AFTER=10
readonly CELL_SECONDS=180
readonly -a KV_SYSTEMS=(basisdb etcd)
readonly -a SQL_ENGINES=(turso sqlite postgres)

read -r -a RUNS <<< "$BENCH_RUNS"
readonly RUNS
mkdir -p "$RESULTS"

for run in "${RUNS[@]}"; do
  for system in "${KV_SYSTEMS[@]}"; do
    "$BENCH/cell.sh" "$CELL_SECONDS" "w5 run=$run $system nodes=3" "$NOISE" \
      "$BENCH/run-kv.sh" "$system" 3 insert -clients "$CONNECTIONS" -duration 30s -warmup 0s \
      -kill-after "${KILL_AFTER}s" -out "$RESULTS/w5-kv.csv"
  done
  for engine in "${SQL_ENGINES[@]}"; do
    "$BENCH/cell.sh" "$CELL_SECONDS" "w5 run=$run $engine" "$NOISE" \
      "$BENCH/kill-sql.sh" "$engine" "$RESULTS/w5-sql.csv" "$CONNECTIONS" "$KILL_AFTER"
  done
done

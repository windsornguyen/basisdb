#!/usr/bin/env bash
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# W3: Turso's throughput workload, 100-row inserts on disjoint keys, at 1 to
# 64 connections, three runs of every cell. Turso and SQLite run Turso's own
# perf/throughput harness; Postgres runs sqlbench, and BasisDB and etcd run
# kvload, on one node and on three. Run it on the benchmark host after
# setup.sh and build.sh.
#
#   $1   The results directory. The harness writes under w3-harness/, the
#        rest to w3.csv, and load lines go to noise.log.
#   BENCH_WORK  The work directory setup.sh prepared.
set -euo pipefail

BENCH=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
readonly BENCH
# shellcheck source=env.sh
source "$BENCH/env.sh"

readonly RESULTS=$1
readonly OUT=$RESULTS/w3.csv
readonly NOISE=$RESULTS/noise.log
readonly CELL_SECONDS=180
readonly -a CONNECTIONS=(1 2 4 8 16 32 64)
readonly -a HARNESS_ENGINES=(turso turso-wal sqlite)
readonly -a CLUSTERS=("basisdb 1" "basisdb 3" "etcd 1" "etcd 3")

read -r -a RUNS <<< "$BENCH_RUNS"
readonly RUNS
mkdir -p "$RESULTS"

# Odd runs walk the connection counts up and even runs down, as Turso's
# bench.sh does, so an effect of the order shows between runs.
for run in "${RUNS[@]}"; do
  order=("${CONNECTIONS[@]}")
  if (( run % 2 == 0 )); then
    mapfile -t order < <(printf '%s\n' "${CONNECTIONS[@]}" | tac)
  fi
  for connections in "${order[@]}"; do
    for engine in "${HARNESS_ENGINES[@]}"; do
      "$BENCH/cell.sh" "$CELL_SECONDS" "w3 run=$run $engine connections=$connections" "$NOISE" \
        "$BENCH/run-throughput.sh" "$engine" "$connections" "$run" "$RESULTS/w3-harness"
    done
    "$BENCH/cell.sh" "$CELL_SECONDS" "w3 run=$run postgres connections=$connections" "$NOISE" \
      "$BENCH/run-sql.sh" postgres insert --clients "$connections" --out "$OUT"
    for cluster in "${CLUSTERS[@]}"; do
      read -r system nodes <<< "$cluster"
      "$BENCH/cell.sh" "$CELL_SECONDS" "w3 run=$run $system nodes=$nodes connections=$connections" "$NOISE" \
        "$BENCH/run-kv.sh" "$system" "$nodes" insert -clients "$connections" -out "$OUT"
    done
  done
done

#!/usr/bin/env bash
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# W2: write skew between two doctors on call, with 2 and with 8 attempts
# racing in each round, three runs of every cell. Run it on the benchmark
# host after setup.sh and build.sh.
#
#   $1   The results directory. Rows go to its w2.csv, load lines to its
#        noise.log.
#   BENCH_WORK  The work directory setup.sh prepared.
set -euo pipefail

BENCH=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
readonly BENCH
# shellcheck source=env.sh
source "$BENCH/env.sh"

readonly RESULTS=$1
readonly OUT=$RESULTS/w2.csv
readonly NOISE=$RESULTS/noise.log
readonly CELL_SECONDS=180
# Seconds a cell may spend on its rounds before it stops short of them.
readonly MAX_SECONDS=30
# Racing attempts and the rounds to run of each.
readonly -a SPECS=("2 10000" "8 2000")
readonly -a SQL_ENGINES=(turso turso-wal sqlite postgres)
readonly -a KV_SYSTEMS=(basisdb etcd)

read -r -a RUNS <<< "$BENCH_RUNS"
readonly RUNS
mkdir -p "$RESULTS"

# Run every system at both race widths, three times.
for run in "${RUNS[@]}"; do
  for spec in "${SPECS[@]}"; do
    read -r attempts rounds <<< "$spec"
    for engine in "${SQL_ENGINES[@]}"; do
      "$BENCH/cell.sh" "$CELL_SECONDS" "w2 run=$run $engine attempts=$attempts" "$NOISE" \
        "$BENCH/run-sql.sh" "$engine" skew --attempts "$attempts" --rounds "$rounds" \
        --max-seconds "$MAX_SECONDS" --out "$OUT"
    done
    for system in "${KV_SYSTEMS[@]}"; do
      "$BENCH/cell.sh" "$CELL_SECONDS" "w2 run=$run $system attempts=$attempts" "$NOISE" \
        "$BENCH/run-kv.sh" "$system" 1 skew -attempts "$attempts" -rounds "$rounds" \
        -max-time "${MAX_SECONDS}s" -out "$OUT"
    done
  done
done

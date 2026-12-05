#!/usr/bin/env bash
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# W4: a ten-minute soak of W3 at 64 connections, paced to a fixed rate
# every system can hold, recording latency percentiles and RSS every
# second: Turso with its default checkpointing, BasisDB and etcd on three
# nodes, three runs each. Run it on the benchmark host after setup.sh and
# build.sh.
#
# The rate is fixed because BasisDB keeps its store in memory: ten minutes
# at its unpaced W3 rate would hold more keys than three nodes fit in this
# host's memory. 200 transactions a second is 12 million rows in ten
# minutes.
#
#   $1   The results directory. Rows go to its w4.csv, one timeline per
#        run to w4-<system>-r<run>.csv, and load lines to noise.log.
#   BENCH_WORK  The work directory setup.sh prepared.
set -euo pipefail

BENCH=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
readonly BENCH
# shellcheck source=env.sh
source "$BENCH/env.sh"

readonly RESULTS=$1
readonly OUT=$RESULTS/w4.csv
readonly NOISE=$RESULTS/noise.log
readonly CONNECTIONS=64
readonly RATE=200
readonly SECONDS_RUN=600
# The longest a ten-minute soak may take with its setup and checks.
readonly CELL_SECONDS=900

read -r -a RUNS <<< "$BENCH_RUNS"
readonly RUNS
mkdir -p "$RESULTS"

for run in "${RUNS[@]}"; do
  # Turso, in process, with its default checkpointing.
  "$BENCH/cell.sh" "$CELL_SECONDS" "w4 run=$run turso" "$NOISE" \
    "$BENCH/run-sql.sh" turso insert --clients "$CONNECTIONS" --rate "$RATE" --duration "$SECONDS_RUN" \
    --warmup 0 --timeline "$RESULTS/w4-turso-r$run.csv" --out "$OUT"
  # BasisDB and etcd on three nodes.
  for system in basisdb etcd; do
    "$BENCH/cell.sh" "$CELL_SECONDS" "w4 run=$run $system nodes=3" "$NOISE" \
      "$BENCH/run-kv.sh" "$system" 3 insert -clients "$CONNECTIONS" -rate "$RATE" -duration "${SECONDS_RUN}s" \
      -warmup 0s -timeline "$RESULTS/w4-$system-r$run.csv" -out "$OUT"
  done
done

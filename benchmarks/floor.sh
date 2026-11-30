#!/usr/bin/env bash
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# Measure the client-server floor W3's server rows carry and its embedded
# rows do not: the latency of calls that write nothing, from one client
# over the same loopback connection, on one BasisDB node and one etcd node,
# three runs each. Run it on the benchmark host after setup.sh and build.sh.
#
#   $1   The results directory. Rows go to its w3-floor.csv, load lines to
#        its noise.log.
#   BENCH_WORK  The work directory setup.sh prepared.
set -euo pipefail

BENCH=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
readonly BENCH
# shellcheck source=env.sh
source "$BENCH/env.sh"

readonly RESULTS=$1
readonly OUT=$RESULTS/w3-floor.csv
readonly NOISE=$RESULTS/noise.log
readonly CELL_SECONDS=120
# A Status round trip, a linearizable read of one key, and a transaction
# whose only part is a compare that holds.
readonly -a OPS=(status read check)
readonly -a SYSTEMS=(basisdb etcd)

read -r -a RUNS <<< "$BENCH_RUNS"
readonly RUNS
mkdir -p "$RESULTS"

for run in "${RUNS[@]}"; do
  for system in "${SYSTEMS[@]}"; do
    for op in "${OPS[@]}"; do
      "$BENCH/cell.sh" "$CELL_SECONDS" "floor run=$run $system op=$op" "$NOISE" \
        "$BENCH/run-kv.sh" "$system" 1 ping -op "$op" -clients 1 -duration 10s -warmup 1s -out "$OUT"
    done
  done
done

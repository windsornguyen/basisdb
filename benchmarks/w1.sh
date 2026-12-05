#!/usr/bin/env bash
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# W1: the hot-key read-modify-write counter, on 1,000 keys at Zipfian skew
# 0.6 and 0.99 and on a single key, at 1 to 256 clients, three runs of every
# cell. BasisDB runs twice: reading then comparing, as every other system
# does, and with its atomic add, which no other system here offers inside a
# transaction. Run it on the benchmark host after setup.sh and build.sh.
#
#   $1   The results directory. Rows go to its w1.csv, load lines to its
#        noise.log.
#   BENCH_WORK  The work directory setup.sh prepared.
set -euo pipefail

BENCH=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
readonly BENCH
# shellcheck source=env.sh
source "$BENCH/env.sh"

readonly RESULTS=$1
readonly OUT=$RESULTS/w1.csv
readonly NOISE=$RESULTS/noise.log
# A 30 s cell with its setup and checks never needs more.
readonly CELL_SECONDS=180
# Key count and Zipfian skew; one key is the single-hot-key case.
readonly -a SPECS=("1000 0.6" "1000 0.99" "1 0.99")
readonly -a CLIENTS=(1 4 16 64 256)
readonly -a SQL_ENGINES=(turso turso-wal sqlite postgres)
readonly -a KV_SYSTEMS=(basisdb etcd)

read -r -a RUNS <<< "$BENCH_RUNS"
readonly RUNS
mkdir -p "$RESULTS"

# Every run walks every cell, with the systems side by side in each, so a
# drift in the host shows in all of them alike.
for run in "${RUNS[@]}"; do
  for spec in "${SPECS[@]}"; do
    read -r keys theta <<< "$spec"
    for clients in "${CLIENTS[@]}"; do
      for engine in "${SQL_ENGINES[@]}"; do
        "$BENCH/cell.sh" "$CELL_SECONDS" "w1 run=$run $engine keys=$keys theta=$theta clients=$clients" "$NOISE" \
          "$BENCH/run-sql.sh" "$engine" counter --keys "$keys" --theta "$theta" --clients "$clients" --out "$OUT"
      done
      for system in "${KV_SYSTEMS[@]}"; do
        "$BENCH/cell.sh" "$CELL_SECONDS" "w1 run=$run $system keys=$keys theta=$theta clients=$clients" "$NOISE" \
          "$BENCH/run-kv.sh" "$system" 1 counter -keys "$keys" -theta "$theta" -clients "$clients" -out "$OUT"
      done
      "$BENCH/cell.sh" "$CELL_SECONDS" "w1 run=$run basisdb-atomic keys=$keys theta=$theta clients=$clients" "$NOISE" \
        "$BENCH/run-kv.sh" basisdb 1 counter -atomic -keys "$keys" -theta "$theta" -clients "$clients" -out "$OUT"
    done
  done
done

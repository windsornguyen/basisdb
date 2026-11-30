#!/usr/bin/env bash
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# Run the BasisDB, Turso and SQLite comparison on this host, one workload
# at a time, after build.sh. Every cell runs bounded, and the host's load
# before and after each cell goes to noise.log, since the host is shared.
#
#   $1   The results directory. Each workload appends to its CSVs there.
#   $@   The workloads to run, in order: any of host w1 w2 w3 w4 w5.
#   BENCH_TURSO           Turso's work directory from build.sh.
#   BENCH_BASISDB         BasisDB's work directory from build.sh.
#   BENCH_BASISDB_COMMIT  The BasisDB commit bdb was built from, for host.txt.
#   BENCH_RUNS            The W3 run numbers to run, space-separated, "1"
#                         when unset. Odd runs walk the connection counts
#                         up, even runs down, so an effect of the order
#                         shows as a difference between them.
set -euo pipefail

: "${BENCH_TURSO:?set BENCH_TURSO to the Turso work directory from build.sh}"
: "${BENCH_BASISDB:?set BENCH_BASISDB to the BasisDB work directory from build.sh}"

readonly RESULTS=$1
shift
readonly -a WORKLOADS=("$@")
read -r -a RUNS <<< "${BENCH_RUNS:-1}"
readonly RUNS

BENCH=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
readonly BENCH
readonly NOISE=$RESULTS/noise.log

# Every engine, and BasisDB's first node, gets the same 16 physical cores.
# The other two nodes and the load generator get 16 cores each of their own.
# Cores n and n+64 share a physical core on this host, and none of these
# sets includes a sibling of another.
export BENCH_ENGINE_CORES=32-47
export BENCH_NODE_CORES="32-47 16-31 0-15"
export BENCH_LOAD_CORES=48-63

# Seconds the disk is left idle between cells, so one cell's writeback
# does not land in the next.
readonly IDLE=5
# The longest any 30 s cell may take, setup and checks included.
readonly CELL_SECONDS=300
# The longest a 10 minute soak may take.
readonly SOAK_SECONDS=900
# Free space every cell needs before it starts, in GiB. The disk is shared.
readonly MIN_FREE_GIB=8
readonly -a CLIENTS=(1 4 16 64 256)
readonly -a CONNECTIONS=(1 2 4 8 16 32 64)

# Run the rest of the arguments as one cell named $2, bounded by $1 seconds,
# logging the host's load around it.
cell() {
  local limit=$1 name=$2
  shift 2
  local free
  free=$(df --output=avail -BG "$BENCH_TURSO" | tail -n 1 | tr -dc 0-9)
  if (( free < MIN_FREE_GIB )); then
    printf 'error: %s GiB free, under the %s GiB a cell needs\n' "$free" "$MIN_FREE_GIB" >&2
    exit 1
  fi
  printf '%s start %s | %s\n' "$(date -u +%T)" "$name" "$(uptime)" >> "$NOISE"
  timeout "$limit" "$@"
  printf '%s end   %s | %s\n' "$(date -u +%T)" "$name" "$(uptime)" >> "$NOISE"
  sleep "$IDLE"
}

# The host, the versions and the disk's fsync latency.
run_host() {
  "$BENCH/host.sh" "$RESULTS/host.txt"
}

# W1: the counter on 1,000 keys at two skews and on one key, every system
# at every client count.
run_w1() {
  local spec keys theta clients engine
  for spec in "1000 0.6" "1000 0.99" "1 0.99"; do
    read -r keys theta <<< "$spec"
    for clients in "${CLIENTS[@]}"; do
      for engine in turso sqlite; do
        cell "$CELL_SECONDS" "w1 $engine keys=$keys theta=$theta clients=$clients" \
          "$BENCH/run-sql.sh" "$engine" counter --keys "$keys" --theta "$theta" --clients "$clients" \
          --out "$RESULTS/w1.csv"
      done
      cell "$CELL_SECONDS" "w1 basisdb keys=$keys theta=$theta clients=$clients" \
        "$BENCH/run-basisdb.sh" 1 counter -keys "$keys" -theta "$theta" -clients "$clients" \
        -out "$RESULTS/w1.csv"
    done
  done
}

# W2: write skew with 2 racing attempts, then 8.
run_w2() {
  local spec attempts rounds engine
  for spec in "2 10000" "8 2000"; do
    read -r attempts rounds <<< "$spec"
    for engine in turso sqlite; do
      cell "$CELL_SECONDS" "w2 $engine attempts=$attempts" \
        "$BENCH/run-sql.sh" "$engine" skew --attempts "$attempts" --rounds "$rounds" --max-seconds 240 \
        --out "$RESULTS/w2.csv"
    done
    cell "$CELL_SECONDS" "w2 basisdb attempts=$attempts" \
      "$BENCH/run-basisdb.sh" 1 skew -attempts "$attempts" -rounds "$rounds" -max-time 240s \
      -out "$RESULTS/w2.csv"
  done
}

# W3: Turso's throughput workload through Turso's own harness for Turso and
# SQLite, and through basisdb-load for one and three BasisDB nodes.
run_w3() {
  local run order connections engine nodes
  for run in "${RUNS[@]}"; do
    order=("${CONNECTIONS[@]}")
    if (( run % 2 == 0 )); then
      mapfile -t order < <(printf '%s\n' "${CONNECTIONS[@]}" | tac)
    fi
    for connections in "${order[@]}"; do
      for engine in sqlite turso; do
        cell "$CELL_SECONDS" "w3 $engine connections=$connections run=$run" \
          "$BENCH/run-throughput.sh" "$engine" "$connections" "$run" "$RESULTS/w3-turso-harness"
      done
      for nodes in 1 3; do
        cell "$CELL_SECONDS" "w3 basisdb nodes=$nodes connections=$connections run=$run" \
          "$BENCH/run-basisdb.sh" "$nodes" insert -clients "$connections" -out "$RESULTS/w3-basisdb.csv"
      done
    done
  done
  # sqlbench's own insert loop at 64 connections, with Turso's default
  # checkpointing, checks that sqlbench measures Turso as its harness does.
  cell "$CELL_SECONDS" "w3 turso sqlbench connections=64" \
    "$BENCH/run-sql.sh" turso insert --clients 64 --out "$RESULTS/w3-sqlbench.csv"
}

# W4: ten minutes of W3 at 64 connections, Turso with its default
# checkpointing and BasisDB on three nodes.
run_w4() {
  cell "$SOAK_SECONDS" "w4 turso" \
    "$BENCH/run-sql.sh" turso insert --clients 64 --duration 600 --warmup 0 \
    --timeline "$RESULTS/w4-turso-timeline.csv" --out "$RESULTS/w4.csv"
  cell "$SOAK_SECONDS" "w4 basisdb nodes=3" \
    "$BENCH/run-basisdb.sh" 3 insert -clients 64 -duration 600s -warmup 0s \
    -timeline "$RESULTS/w4-basisdb-timeline.csv" -out "$RESULTS/w4.csv"
}

# W5: SIGKILL the writer 10 s into a 64-connection W3 run, three times each.
run_w5() {
  local attempt
  for attempt in 1 2 3; do
    cell "$CELL_SECONDS" "w5 basisdb nodes=3 attempt=$attempt" \
      "$BENCH/run-basisdb.sh" 3 insert -clients 64 -duration 30s -warmup 0s -kill-after 10s \
      -out "$RESULTS/w5-basisdb.csv"
    cell "$CELL_SECONDS" "w5 turso attempt=$attempt" \
      "$BENCH/kill-turso.sh" "$RESULTS/w5-turso.csv" 64 10
  done
}

mkdir -p "$RESULTS"
for workload in "${WORKLOADS[@]}"; do
  case $workload in
    host | w1 | w2 | w3 | w4 | w5) "run_$workload" ;;
    *)
      printf 'error: unknown workload %s; use host, w1, w2, w3, w4 or w5\n' "$workload" >&2
      exit 1
      ;;
  esac
done

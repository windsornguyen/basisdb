#!/usr/bin/env bash
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# Run one basisdb-load workload against a fresh BasisDB cluster on this
# host, then stop the cluster and delete its data. run-all.sh calls it once
# per cell.
#
#   $1   Nodes in the cluster: 1, or 3 for the replicated runs. Node i
#        listens on 127.0.0.i, so every node keeps the same ports.
#   $2   The basisdb-load workload: counter, skew or insert.
#   $@   The rest goes to basisdb-load after the workload, for example
#        -clients 64 -out w3.csv. The script adds -nodes, -pids and
#        -cluster-size.
#   BENCH_BASISDB     BasisDB's work directory from build.sh. Its bin/ holds
#                     bdb and basisdb-load; clusters live under data/.
#   BENCH_NODE_CORES  One taskset core list per node, space-separated, such
#                     as "32-47 16-31 0-15". Node i runs on the i-th.
#   BENCH_LOAD_CORES  The cores basisdb-load runs on, apart from every node's.
set -euo pipefail

: "${BENCH_BASISDB:?set BENCH_BASISDB to the BasisDB work directory from build.sh}"
: "${BENCH_NODE_CORES:?set BENCH_NODE_CORES to one core list per node}"
: "${BENCH_LOAD_CORES:?set BENCH_LOAD_CORES to the load generator cores}"

readonly NODES=$1
readonly WORKLOAD=$2
shift 2
# The ports every node serves on, away from bdb's defaults, which other
# users of a shared host may hold.
readonly CLIENT_PORT=29090
readonly RAFT_PORT=29091
readonly BDB=$BENCH_BASISDB/bin/bdb
readonly LOAD=$BENCH_BASISDB/bin/basisdb-load
# How long a node may take to report ready, in tenths of a second.
readonly READY_TENTHS=300

read -r -a NODE_CORES <<< "$BENCH_NODE_CORES"
readonly NODE_CORES
mkdir -p "$BENCH_BASISDB/data"
CLUSTER=$(mktemp -d "$BENCH_BASISDB/data/cluster.XXXXXX")
readonly CLUSTER

# Print the client URL of node $1.
url_of() {
  printf 'http://127.0.0.%d:%d' "$1" "$CLIENT_PORT"
}

# Succeed once node $1 answers /readyz with every range led and applied.
is_ready() {
  curl -fsS "$(url_of "$1")/readyz" > /dev/null 2>&1
}

pids=()
cleanup() {
  local status=$?
  for pid in "${pids[@]}"; do
    kill -9 "$pid" 2> /dev/null || true
    wait "$pid" 2> /dev/null || true
  done
  if (( status != 0 )); then
    tail -n 20 "$CLUSTER"/node-*.log >&2 || true
  fi
  rm -rf "$CLUSTER"
}
trap cleanup EXIT

# Write the cluster's configs and tokens, then give each node its own data
# directory, since every node shares this host's disk.
hosts=()
for (( i = 1; i <= NODES; i++ )); do
  hosts+=(--host "127.0.0.$i")
done
"$BDB" init --cluster bench "${hosts[@]}" --client-port "$CLIENT_PORT" --raft-port "$RAFT_PORT" \
  --data-dir "$CLUSTER/data" --out "$CLUSTER/config" > /dev/null
for (( i = 1; i <= NODES; i++ )); do
  sed -i "s|^data_dir = .*|data_dir = \"$CLUSTER/data-$i\"|" "$CLUSTER/config/node-$i.toml"
done

# Start each node pinned to its own cores.
for (( i = 1; i <= NODES; i++ )); do
  taskset -c "${NODE_CORES[i - 1]}" "$BDB" start --config "$CLUSTER/config/node-$i.toml" \
    > "$CLUSTER/node-$i.log" 2>&1 &
  pids+=("$!")
done

# Hold the load until every node has a leader for every range and has
# applied what it knows committed.
for (( i = 1; i <= NODES; i++ )); do
  for (( tenth = 0; tenth < READY_TENTHS; tenth++ )); do
    if is_ready "$i"; then
      break
    fi
    sleep 0.1
  done
  if ! is_ready "$i"; then
    printf 'error: node %d was not ready after %d tenths of a second\n' "$i" "$READY_TENTHS" >&2
    exit 1
  fi
done

# Run the workload from its own cores, naming every node and its process.
urls=()
pid_pairs=()
for (( i = 1; i <= NODES; i++ )); do
  urls+=("$(url_of "$i")")
  pid_pairs+=("$i=${pids[i - 1]}")
done
BASISDB_TOKEN=$(sed -n 's/^client_token = "\(.*\)"$/\1/p' "$CLUSTER/config/tokens.toml")
export BASISDB_TOKEN
taskset -c "$BENCH_LOAD_CORES" "$LOAD" "$WORKLOAD" \
  -nodes "$(IFS=,; printf '%s' "${urls[*]}")" \
  -pids "$(IFS=,; printf '%s' "${pid_pairs[*]}")" \
  -cluster-size "$NODES" "$@"

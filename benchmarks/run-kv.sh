#!/usr/bin/env bash
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# Run one kvload workload against a fresh BasisDB or etcd cluster on this
# host, then stop the cluster and delete its data. The workload scripts call
# it once per cell.
#
#   $1   The system: basisdb or etcd.
#   $2   Nodes in the cluster: 1, or 3 for the replicated runs. Node i
#        listens on 127.0.0.i, so every node keeps the same ports.
#   $3   The kvload workload: counter, skew or insert.
#   $@   The rest goes to kvload after the workload, such as -clients 64
#        -out w3.csv. The script adds -system, -nodes, -pids and
#        -cluster-size.
#   BENCH_BIN         The binaries: bdb, etcd and kvload.
#   BENCH_DATA        Where the cluster's data lives while it runs.
#   BENCH_SUT_CORES   The cores every node runs on.
#   BENCH_LOAD_CORES  The cores kvload runs on.
set -euo pipefail

: "${BENCH_BIN:?set BENCH_BIN by sourcing env.sh}"
: "${BENCH_DATA:?set BENCH_DATA by sourcing env.sh}"
: "${BENCH_SUT_CORES:?set BENCH_SUT_CORES by sourcing env.sh}"
: "${BENCH_LOAD_CORES:?set BENCH_LOAD_CORES by sourcing env.sh}"

readonly SYSTEM=$1
readonly NODES=$2
readonly WORKLOAD=$3
shift 3
# The ports every node serves clients and peers on.
readonly CLIENT_PORT=2379
readonly PEER_PORT=2380
# How long a node may take to report ready, in tenths of a second.
readonly READY_TENTHS=300
# etcd's documented largest backend, so the soak cannot fill the default 2 GiB.
readonly ETCD_QUOTA_BYTES=8589934592

mkdir -p "$BENCH_DATA"
CLUSTER=$(mktemp -d "$BENCH_DATA/$SYSTEM.XXXXXX")
readonly CLUSTER

# Print the client URL of node $1.
url_of() {
  printf 'http://127.0.0.%d:%d' "$1" "$CLIENT_PORT"
}

# Succeed once node $1 says it is ready to serve.
is_ready() {
  case $SYSTEM in
    basisdb) curl -fsS "$(url_of "$1")/readyz" > /dev/null 2>&1 ;;
    etcd) curl -fsS "$(url_of "$1")/health" 2> /dev/null | grep -q '"health":"true"' ;;
  esac
}

# Write a BasisDB cluster's configs and tokens with bdb init, giving each
# node its own data directory.
configure_basisdb() {
  local hosts=() i
  for (( i = 1; i <= NODES; i++ )); do
    hosts+=(--host "127.0.0.$i")
  done
  "$BENCH_BIN/bdb" init --cluster bench "${hosts[@]}" --client-port "$CLIENT_PORT" --raft-port "$PEER_PORT" \
    --data-dir "$CLUSTER/data" --out "$CLUSTER/config" > /dev/null
  for (( i = 1; i <= NODES; i++ )); do
    sed -i "s|^data_dir = .*|data_dir = \"$CLUSTER/data-$i\"|" "$CLUSTER/config/node-$i.toml"
  done
  sed -n 's/^client_token = "\(.*\)"$/\1/p' "$CLUSTER/config/tokens.toml" > "$CLUSTER/token"
}

# Print the command line that starts node $1.
node_command() {
  local i=$1
  case $SYSTEM in
    basisdb) printf '%s\n' "$BENCH_BIN/bdb" start --config "$CLUSTER/config/node-$i.toml" ;;
    etcd)
      printf '%s\n' "$BENCH_BIN/etcd" --name "n$i" --data-dir "$CLUSTER/data-$i" \
        --listen-client-urls "$(url_of "$i")" --advertise-client-urls "$(url_of "$i")" \
        --listen-peer-urls "http://127.0.0.$i:$PEER_PORT" --initial-advertise-peer-urls "http://127.0.0.$i:$PEER_PORT" \
        --initial-cluster "$(etcd_peers)" --initial-cluster-state new --initial-cluster-token bench \
        --quota-backend-bytes "$ETCD_QUOTA_BYTES" --log-level warn
      ;;
  esac
}

# Print etcd's --initial-cluster list.
etcd_peers() {
  local peers=() i
  for (( i = 1; i <= NODES; i++ )); do
    peers+=("n$i=http://127.0.0.$i:$PEER_PORT")
  done
  (IFS=,; printf '%s' "${peers[*]}")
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

case $SYSTEM in
  basisdb) configure_basisdb ;;
  etcd) ;;
  *)
    printf 'error: unknown system %s; use basisdb or etcd\n' "$SYSTEM" >&2
    exit 1
    ;;
esac

# Start every node on the system's cores.
for (( i = 1; i <= NODES; i++ )); do
  mapfile -t command < <(node_command "$i")
  taskset -c "$BENCH_SUT_CORES" "${command[@]}" > "$CLUSTER/node-$i.log" 2>&1 &
  pids+=("$!")
done

# Hold the load until every node is ready.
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
if [[ -f "$CLUSTER/token" ]]; then
  BASISDB_TOKEN=$(< "$CLUSTER/token")
  export BASISDB_TOKEN
fi
taskset -c "$BENCH_LOAD_CORES" "$BENCH_BIN/kvload" "$WORKLOAD" -system "$SYSTEM" \
  -nodes "$(IFS=,; printf '%s' "${urls[*]}")" \
  -pids "$(IFS=,; printf '%s' "${pid_pairs[*]}")" \
  -cluster-size "$NODES" "$@"

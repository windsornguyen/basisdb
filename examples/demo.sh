#!/usr/bin/env bash
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# Start a three-node BasisDB cluster on this host, send it one million raw
# Bluesky events as NDJSON with no CREATE TABLE, and answer five SQL queries
# from psql. Then kill the leader and ask another node the same queries. The
# script fails unless both answers are identical. Run it by hand from any
# directory on Linux; it needs curl, jq, psql and GNU split.
#
#   BDB                 A bdb binary to run. Without it the script builds one
#                       from this checkout with cargo.
#   BASISDB_DEMO_DIR    Where the nodes keep their data, about 3 GB in all.
#                       Defaults to $TMPDIR, else /tmp.
#   BASISDB_DEMO_CACHE  Where the Bluesky file is kept between runs. Defaults
#                       to ~/.cache/basisdb/demo.
set -euo pipefail

# The checkout this script belongs to.
ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
readonly ROOT

# The five JSONBench queries, which read a table named bluesky.
readonly QUERIES=$ROOT/basisdb-sql/tests/queries.sql
readonly TABLE=bluesky

# One million events from the public JSONBench dataset.
readonly DATA_URL=https://clickhouse-public-datasets.s3.amazonaws.com/bluesky/file_0001.json.gz
readonly CACHE=${BASISDB_DEMO_CACHE:-$HOME/.cache/basisdb/demo}
readonly DATA=$CACHE/file_0001.json.gz

# The largest body one ingest accepts.
readonly CHUNK_BYTES=1048576

# Node i listens on these ports plus i.
readonly CLIENT_PORT=29090
readonly RAFT_PORT=29190
readonly SQL_PORT=29290
readonly -a NODES=(1 2 3)

# The run's own directory: configs, data, logs and query output.
WORK=$(mktemp -d "${BASISDB_DEMO_DIR:-${TMPDIR:-/tmp}}/basisdb-demo.XXXXXX")
readonly WORK

# The process id of each running node, by node id.
declare -A PIDS=()

# Stop every node and remove the run's directory on any exit, and show the
# node logs first when the run failed.
cleanup() {
  local status=$?
  local node
  for node in "${!PIDS[@]}"; do
    kill -9 "${PIDS[$node]}" 2>/dev/null || true
  done
  wait 2>/dev/null || true
  if (( status != 0 )); then
    tail -n 20 "$WORK"/node-*.log >&2 || true
  fi
  rm -rf "$WORK"
}
trap cleanup EXIT

# Stop with an error naming the missing tool.
require() {
  if ! command -v "$1" >/dev/null; then
    printf 'error: %s is not on PATH; %s\n' "$1" "$2" >&2
    exit 127
  fi
}

# Print the path of a bdb binary, building one from this checkout unless BDB
# names one.
bdb_binary() {
  if [[ -n "${BDB:-}" ]]; then
    printf '%s\n' "$BDB"
    return
  fi
  cargo build --release --locked --bin bdb --manifest-path "$ROOT/Cargo.toml" >&2
  local target
  target=$(cargo metadata --format-version 1 --no-deps --manifest-path "$ROOT/Cargo.toml" \
    | jq -er .target_directory)
  printf '%s/release/bdb\n' "$target"
}

# Write node $1's configuration file and print its path.
write_config() {
  local node=$1 peers="" peer
  for peer in "${NODES[@]}"; do
    peers+="  { id = $peer, host = \"127.0.0.1\", raft_port = $((RAFT_PORT + peer)) },"$'\n'
  done
  cat > "$WORK/node-$node.toml" <<CONFIG
[node]
id = $node
host = "127.0.0.1"
client_port = $((CLIENT_PORT + node))
raft_port = $((RAFT_PORT + node))
sql_port = $((SQL_PORT + node))

[storage]
data_dir = "$WORK/data-$node"

[durability]
disk = "stable"

[cluster]
raft_key = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f"
peers = [
$peers]
CONFIG
  printf '%s\n' "$WORK/node-$node.toml"
}

# Print the Raft mode node $1 reports, or nothing if it does not answer.
mode_of() {
  curl -fsS -X POST -H 'Content-Type: application/json' -d '{}' \
    "http://127.0.0.1:$((CLIENT_PORT + $1))/basisdb.kv.v1.KvService/Status" 2>/dev/null \
    | jq -r .mode || true
}

# Print the id of the running node that leads, waiting up to 30 seconds for
# an election.
leader() {
  local deadline=$((SECONDS + 30)) node
  while (( SECONDS < deadline )); do
    for node in "${!PIDS[@]}"; do
      if ! kill -0 "${PIDS[$node]}" 2>/dev/null; then
        printf 'error: node %s exited before a leader was elected\n' "$node" >&2
        exit 1
      fi
      if [[ "$(mode_of "$node")" == leader ]]; then
        printf '%s\n' "$node"
        return
      fi
    done
    sleep 0.1
  done
  printf 'error: no running node became leader within 30 seconds\n' >&2
  exit 1
}

# Run the queries against node $1, writing the answers to $2 and printing
# each query's time.
ask() {
  local node=$1 answers=$2
  psql -X -q -A -v ON_ERROR_STOP=1 -h 127.0.0.1 -p $((SQL_PORT + node)) -U demo -d demo \
    -c '\timing on' -f "$QUERIES" > "$WORK/psql.out"
  grep -v '^Time: ' "$WORK/psql.out" > "$answers"
  printf 'Query times in ms: %s\n' "$(grep '^Time: ' "$WORK/psql.out" | cut -d' ' -f2 | paste -sd' ' -)"
}

# Print the microseconds elapsed since $1, a value of EPOCHREALTIME, in
# seconds with three decimals.
seconds_since() {
  local micros=$(( ${EPOCHREALTIME/./} - ${1/./} ))
  printf '%d.%03d\n' $((micros / 1000000)) $((micros / 1000 % 1000))
}

# Fail early when a tool the demo needs is missing.
require curl "install curl"
require jq "install jq"
require psql "install the PostgreSQL client"
if ! split --version >/dev/null 2>&1; then
  printf 'error: split is not GNU split; install GNU coreutils\n' >&2
  exit 127
fi

# Build or locate bdb, then start three nodes that elect a leader.
BDB_PATH=$(bdb_binary)
readonly BDB_PATH
for node in "${NODES[@]}"; do
  "$BDB_PATH" start --config "$(write_config "$node")" > "$WORK/node-$node.log" 2>&1 &
  PIDS[$node]=$!
done
LEADER=$(leader)
printf 'Three nodes are up. Node %s leads.\n' "$LEADER"

# Fetch the dataset once; later runs reuse the cached file.
if [[ ! -f "$DATA" ]]; then
  mkdir -p "$CACHE"
  curl -fL --retry 3 -o "$DATA.partial" "$DATA_URL"
  mv "$DATA.partial" "$DATA"
fi

# Stream the raw events to the leader in requests of at most 1 MiB, cut at
# line boundaries. No table or schema is declared first.
INGEST_URL=http://127.0.0.1:$((CLIENT_PORT + LEADER))/v1/tables/$TABLE/ingest
readonly INGEST_URL
START=$EPOCHREALTIME
gzip -dc "$DATA" | split -C "$CHUNK_BYTES" \
  --filter="curl -fsS --data-binary @- '$INGEST_URL' > /dev/null"
INGEST_SECONDS=$(seconds_since "$START")
readonly INGEST_SECONDS
ROWS=$(curl -fsS "http://127.0.0.1:$((CLIENT_PORT + LEADER))/v1/tables/$TABLE/count" | jq -er .rows)
readonly ROWS
printf 'Ingested %s rows in %s s.\n' "$ROWS" "$INGEST_SECONDS"

# Ask the leader the five queries.
printf '\nQueries on node %s, the leader:\n' "$LEADER"
ask "$LEADER" "$WORK/before.txt"
cat "$WORK/before.txt"

# Kill the leader without warning, so another node must answer.
kill -9 "${PIDS[$LEADER]}"
wait "${PIDS[$LEADER]}" 2>/dev/null || true
unset "PIDS[$LEADER]"
START=$EPOCHREALTIME
SURVIVOR=$(leader)
readonly SURVIVOR
printf '\nKilled node %s. Node %s leads after %s s.\n' "$LEADER" "$SURVIVOR" "$(seconds_since "$START")"

# Ask the new leader the same queries, and fail unless the answers match.
# Its first query also seals the segments this node has not built yet.
printf '\nThe same queries on node %s:\n' "$SURVIVOR"
ask "$SURVIVOR" "$WORK/after.txt"
diff -u "$WORK/before.txt" "$WORK/after.txt"
printf '\nNode %s gave the same answers as node %s.\n' "$SURVIVOR" "$LEADER"

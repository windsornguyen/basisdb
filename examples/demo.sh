#!/usr/bin/env bash
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# Start a three-node BasisDB cluster on this host, send it one million raw
# Bluesky events as NDJSON with no CREATE TABLE, and answer seven SQL queries
# from psql: the five JSONBench queries and two that return rows. Then ingest
# a second million events into a second table while the leader is killed
# mid-stream, and ask the new leader the same queries. The script fails unless
# both answers are identical and the second table holds every event the
# client sent exactly once. Run it by hand from any directory on Linux; it
# needs curl, jq, psql, awk and GNU split.
#
#   BDB                 A bdb binary to run. Without it the script builds one
#                       from this checkout with cargo.
#   BASISDB_DEMO_DIR    Where the nodes keep their data, about 3 GB in all.
#                       Defaults to $TMPDIR, else /tmp.
#   BASISDB_DEMO_CACHE  Where the Bluesky files are kept between runs.
#                       Defaults to ~/.cache/basisdb/demo.
set -euo pipefail

# The checkout this script belongs to.
ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
readonly ROOT

# The five JSONBench queries, which read a table named bluesky.
readonly QUERIES=$ROOT/basisdb-sql/tests/queries.sql
readonly TABLE=bluesky

# Two queries that return rows rather than aggregates.
readonly SELECTS="SELECT data ->> 'did' AS did, (data ->> 'time_us')::BIGINT AS time_us,
       data -> 'commit' ->> 'collection' AS collection
  FROM bluesky WHERE data ->> 'kind' = 'commit' ORDER BY time_us DESC LIMIT 5;
SELECT data FROM bluesky LIMIT 3;"

# The second load goes to its own table, so the queries over the first give
# the same answers before and after it.
readonly TABLE2=bluesky2

# Each line of the second load carries this field, numbered from 1 by the
# client, so the result can show every line landed exactly once.
readonly SEQ_FIELD=_demo_seq

# The second load's leader is killed once this many requests are done.
readonly KILL_AFTER_CHUNKS=150

# How long one request may keep failing over before the script gives up.
readonly CHUNK_DEADLINE_SECONDS=60

# Two files of one million events each from the public JSONBench dataset.
readonly DATA_URL=https://clickhouse-public-datasets.s3.amazonaws.com/bluesky
readonly CACHE=${BASISDB_DEMO_CACHE:-$HOME/.cache/basisdb/demo}
readonly DATA=$CACHE/file_0001.json.gz
readonly DATA2=$CACHE/file_0002.json.gz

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

# The process id of the second load while it runs.
INGEST_PID=

# Stop every node and remove the run's directory on any exit, and show the
# node logs first when the run failed.
cleanup() {
  local status=$?
  local node
  if [[ -n "$INGEST_PID" ]]; then
    kill "$INGEST_PID" 2>/dev/null || true
  fi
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
    peers+="  { id = $peer, host = \"127.0.0.1\", client_port = $((CLIENT_PORT + peer)),"
    peers+=" raft_port = $((RAFT_PORT + peer)) },"$'\n'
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

[auth]
mode = "token"
client_token_sha256 = "$CLIENT_SHA256"
admin_token_sha256 = "$ADMIN_SHA256"

[cluster]
raft_key = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f"
peers = [
$peers]
CONFIG
  printf '%s\n' "$WORK/node-$node.toml"
}

# Print the Raft mode node $1 reports, or nothing if it does not answer.
mode_of() {
  curl -fsS -X POST -H "$AUTHORIZATION" -H 'Content-Type: application/json' -d '{}' \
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

# Run psql against node $1 with the remaining arguments.
sql() {
  local node=$1
  shift
  PGPASSWORD=$CLIENT_TOKEN psql -X -q -A -v ON_ERROR_STOP=1 -h 127.0.0.1 -p $((SQL_PORT + node)) \
    -U demo -d demo "$@"
}

# Run the queries against node $1, writing the answers to $2 and printing
# each query's time.
ask() {
  local node=$1 answers=$2
  sql "$node" -c '\timing on' -f "$QUERIES" -f "$WORK/selects.sql" > "$WORK/psql.out"
  grep -v '^Time: ' "$WORK/psql.out" > "$answers"
  printf 'Query times in ms: %s\n' "$(grep '^Time: ' "$WORK/psql.out" | cut -d' ' -f2 | paste -sd' ' -)"
}

# Print the microseconds elapsed since $1, a value of EPOCHREALTIME, in
# seconds with three decimals.
seconds_since() {
  local micros=$(( ${EPOCHREALTIME/./} - ${1/./} ))
  printf '%d.%03d\n' $((micros / 1000000)) $((micros / 1000 % 1000))
}

# Fetch the cached file $1 from the dataset once; later runs reuse it.
fetch() {
  local file=$CACHE/$1
  if [[ ! -f "$file" ]]; then
    mkdir -p "$CACHE"
    curl -fL --retry 3 -o "$file.partial" "$DATA_URL/$1"
    mv "$file.partial" "$file"
  fi
}

# Print 1 if node $1, leading, holds the second load's line numbered $2, 0 if
# it does not. Fail if the node cannot answer, as a follower cannot, and
# leave its error in $WORK/reply.
holds_seq() {
  local out
  if out=$(sql "$1" -t -c \
    "SELECT count(*) FROM $TABLE2 WHERE (data ->> '$SEQ_FIELD')::BIGINT = $2" 2>&1); then
    printf '%s\n' "$out"
  elif [[ "$out" == *"Relation $TABLE2 does not exist."* ]]; then
    printf '0\n'
  else
    printf '%s\n' "$out" > "$WORK/reply"
    return 1
  fi
}

# Print the node id that a refusal in $WORK/reply names as leader, if any,
# from its NotLeader error detail. The detail's debug field is its JSON form.
leader_hint() {
  jq -er '.details[]? | select(.type == "basisdb.kv.v1.NotLeader") | .debug.slot // empty' \
    "$WORK/reply" 2>/dev/null || true
}

# Deliver chunk file $1 once, to whichever node leads, and log the outcome
# with the number of times it was sent and the leader hints it followed.
# Node $2 is the first one tried. A node that refuses as a follower names
# the leader, and the request goes there next; any other failure tries the
# next node. The ingest route has no idempotency key, so a request whose
# outcome is unknown, because its node died or refused mid-request, is
# resent only after the leader answers that the chunk's first line is
# absent. One request is one log entry, so the first line stands for the
# chunk.
deliver() {
  local chunk=$1 node=$2 unknown=0 sends=0 hops=0 deadline=$((SECONDS + CHUNK_DEADLINE_SECONDS))
  local first rows code held hint
  first=$(head -c 64 "$chunk" | grep -o "\"$SEQ_FIELD\":[0-9]*" | cut -d: -f2)
  rows=$(wc -l < "$chunk")
  while (( SECONDS < deadline )); do
    if (( unknown )) && held=$(holds_seq "$node" "$first"); then
      if (( held == 1 )); then
        printf 'confirmed %s %s %s %s %s\n' "$first" "$rows" "$EPOCHREALTIME" "$sends" "$hops"
        printf '%s\n' "$node" > "$WORK/target"
        return
      fi
      unknown=0
    fi
    if (( ! unknown )); then
      sends=$((sends + 1))
      code=$(curl -sS -o "$WORK/reply" -w '%{http_code}' -H "$AUTHORIZATION" --data-binary @"$chunk" \
        "http://127.0.0.1:$((CLIENT_PORT + node))/v1/tables/$TABLE2/ingest" 2>/dev/null) \
        || code=000
      if [[ "$code" == 200 ]]; then
        printf 'acked %s %s %s %s %s\n' "$first" "$(jq -er .rows "$WORK/reply")" \
          "$EPOCHREALTIME" "$sends" "$hops"
        printf '%s\n' "$node" > "$WORK/target"
        return
      fi
      if [[ "$code" == 000 ]]; then
        : > "$WORK/reply"
      fi
    fi
    hint=$(leader_hint)
    if [[ -n "$hint" && "$hint" != "$node" ]]; then
      node=$hint
      hops=$((hops + 1))
      continue
    fi
    unknown=1
    node=$((node % ${#NODES[@]} + 1))
    sleep 0.05
  done
  printf 'error: chunk %s found no leader within %s seconds\n' "$chunk" "$CHUNK_DEADLINE_SECONDS" >&2
  exit 1
}

# Send every chunk of the second load in order, starting at node $1, and log
# one line per chunk to $WORK/ingest.log.
ingest_second() {
  printf '%s\n' "$1" > "$WORK/target"
  local chunk
  for chunk in "$WORK"/chunks/*; do
    deliver "$chunk" "$(cat "$WORK/target")" >> "$WORK/ingest.log"
  done
}

# Fail early when a tool the demo needs is missing.
require curl "install curl"
require jq "install jq"
require psql "install the PostgreSQL client"
require awk "install awk"
if ! split --version >/dev/null 2>&1; then
  printf 'error: split is not GNU split; install GNU coreutils\n' >&2
  exit 127
fi

# Build or locate bdb, make the run's tokens, then start three nodes that
# elect a leader.
BDB_PATH=$(bdb_binary)
readonly BDB_PATH
{ read -r _ CLIENT_TOKEN; read -r _ CLIENT_SHA256; } < <("$BDB_PATH" token new)
{ read -r _ _; read -r _ ADMIN_SHA256; } < <("$BDB_PATH" token new)
readonly CLIENT_TOKEN CLIENT_SHA256 ADMIN_SHA256
readonly AUTHORIZATION="Authorization: Bearer $CLIENT_TOKEN"
for node in "${NODES[@]}"; do
  "$BDB_PATH" start --config "$(write_config "$node")" > "$WORK/node-$node.log" 2>&1 &
  PIDS[$node]=$!
done
LEADER=$(leader)
printf 'Three nodes are up. Node %s leads.\n' "$LEADER"

fetch file_0001.json.gz
fetch file_0002.json.gz
printf '%s\n' "$SELECTS" > "$WORK/selects.sql"

# Stream the raw events to the leader in requests of at most 1 MiB, cut at
# line boundaries. No table or schema is declared first.
INGEST_URL=http://127.0.0.1:$((CLIENT_PORT + LEADER))/v1/tables/$TABLE/ingest
readonly INGEST_URL
START=$EPOCHREALTIME
gzip -dc "$DATA" | split -C "$CHUNK_BYTES" \
  --filter="curl -fsS -H '$AUTHORIZATION' --data-binary @- '$INGEST_URL' > /dev/null"
INGEST_SECONDS=$(seconds_since "$START")
readonly INGEST_SECONDS
ROWS=$(curl -fsS -H "$AUTHORIZATION" "http://127.0.0.1:$((CLIENT_PORT + LEADER))/v1/tables/$TABLE/count" | jq -er .rows)
readonly ROWS
printf 'Ingested %s rows in %s s.\n' "$ROWS" "$INGEST_SECONDS"

# Ask the leader the seven queries.
printf '\nQueries on node %s, the leader:\n' "$LEADER"
ask "$LEADER" "$WORK/before.txt"
cat "$WORK/before.txt"

# A query that returns rows has a cap, and a query past it is refused.
printf '\nA SELECT without LIMIT over all one million rows:\n'
if sql "$LEADER" -c "SELECT data ->> 'did' FROM $TABLE" > /dev/null 2> "$WORK/refused.txt"; then
  printf 'error: the uncapped SELECT was not refused\n' >&2
  exit 1
fi
cat "$WORK/refused.txt"

# Number every line of the second file, cut it into requests of at most
# 1 MiB, and send them in the background to whichever node leads.
mkdir "$WORK/chunks"
gzip -dc "$DATA2" \
  | awk -v field="$SEQ_FIELD" '{ print "{\"" field "\":" NR "," substr($0, 2) }' \
  | split -C "$CHUNK_BYTES" -a 4 -d - "$WORK/chunks/"
LINES2=$(cat "$WORK"/chunks/* | wc -l)
readonly LINES2
CHUNKS2=$(find "$WORK/chunks" -type f | wc -l)
readonly CHUNKS2
printf '\nIngesting %s more rows into %s in %s requests.\n' "$LINES2" "$TABLE2" "$CHUNKS2"
touch "$WORK/ingest.log"
ingest_second "$LEADER" &
INGEST_PID=$!

# Kill the leader without warning partway through the second load, so
# another node must take over both the load and the queries.
while (( $(wc -l < "$WORK/ingest.log") < KILL_AFTER_CHUNKS )); do
  if ! kill -0 "$INGEST_PID" 2>/dev/null; then
    printf 'error: the second load stopped before the kill\n' >&2
    exit 1
  fi
  sleep 0.05
done
kill -9 "${PIDS[$LEADER]}"
KILLED_AT=$EPOCHREALTIME
readonly KILLED_AT
wait "${PIDS[$LEADER]}" 2>/dev/null || true
unset "PIDS[$LEADER]"
SURVIVOR=$(leader)
readonly SURVIVOR
printf 'Killed node %s after %s requests. Node %s leads after %s s.\n' \
  "$LEADER" "$KILL_AFTER_CHUNKS" "$SURVIVOR" "$(seconds_since "$KILLED_AT")"
wait "$INGEST_PID"
INGEST_PID=

# The longest gap between two finished requests is the load's stall.
awk '
  NR > 1 && $4 - last > stall { stall = $4 - last }
  { last = $4 }
  $1 == "acked" { acked += $3 }
  $1 == "acked" && $5 > 1 { resent++ }
  $1 == "confirmed" { confirmed += $3; found++ }
  $6 > 0 { redirected++ }
  END {
    printf "The load stalled at most %.3f s. The leader acknowledged %d rows.\n", stall, acked
    printf "Requests sent on to the leader a node named: %d.\n", redirected
    printf "Requests resent after the new leader showed them absent: %d.\n", resent
    printf "Requests whose replies were lost but which committed, so not resent: %d, of %d rows.\n", found, confirmed
  }' "$WORK/ingest.log"
ACKED=$(awk '{ rows += $3 } END { print rows + 0 }' "$WORK/ingest.log")
readonly ACKED

# Every line the client numbered must be in the second table exactly once.
START=$EPOCHREALTIME
read -r COUNT DISTINCT LOW HIGH < <(sql "$SURVIVOR" -t -F ' ' -c \
  "SELECT count(*), count(DISTINCT data ->> '$SEQ_FIELD'),
          min((data ->> '$SEQ_FIELD')::BIGINT), max((data ->> '$SEQ_FIELD')::BIGINT)
     FROM $TABLE2")
FIRST_ROWS=$(sql "$SURVIVOR" -t -c "SELECT count(*) FROM $TABLE")
readonly COUNT DISTINCT LOW HIGH FIRST_ROWS
printf 'On node %s, %s holds %s rows, %s distinct sequence numbers from %s to %s, checked in %s s.\n' \
  "$SURVIVOR" "$TABLE2" "$COUNT" "$DISTINCT" "$LOW" "$HIGH" "$(seconds_since "$START")"
if (( FIRST_ROWS != ROWS || COUNT != ACKED || COUNT != LINES2 || DISTINCT != COUNT
      || LOW != 1 || HIGH != LINES2 )); then
  printf 'error: expected %s rows in %s and %s rows numbered 1 to %s in %s, each once\n' \
    "$ROWS" "$TABLE" "$ACKED" "$LINES2" "$TABLE2" >&2
  exit 1
fi
printf 'Both tables hold %s rows: %s + %s acknowledged or found committed, each once.\n' \
  "$((FIRST_ROWS + COUNT))" "$FIRST_ROWS" "$ACKED"

# Ask the new leader the same queries, and fail unless the answers match.
printf '\nThe same queries on node %s:\n' "$SURVIVOR"
ask "$SURVIVOR" "$WORK/after.txt"
diff -u "$WORK/before.txt" "$WORK/after.txt"
printf '\nNode %s gave the same answers as node %s.\n' "$SURVIVOR" "$LEADER"

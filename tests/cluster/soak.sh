#!/usr/bin/env bash
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#
# Run the driver workload against the three-replica cluster for hours and
# check that no replica's Raft directory grows without bound. Run it by hand
# from any directory, one instance per Docker engine: the cluster's fixed
# subnet admits only one. The check means something only when snapshots fire
# many times per run. The driver draws storage.snapshot_entries from 4 to 64,
# so they do. The driver's eventually is off, so it runs until the deadline.
#
#   $1   Whole hours to run. The bound check compares the end of the run
#        with its first quarter, so a run under four samples fails.
#
# Every 60 seconds it appends one CSV line to stdout: the time, the leader's
# key count, one Put's latency through the leader in microseconds, and each
# replica's RSS, Raft directory and snapshot directory in KiB. A field is
# empty when its sample failed, such as during an election. The summary and
# any error go to stderr.
set -euo pipefail

: "${1:?usage: soak.sh <hours>}"
readonly HOURS=$1

# The directory that holds this script, build.sh and the Compose config.
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
readonly HERE

# Compose scoped to a project of its own, so cleanup removes only this run.
readonly -a COMPOSE=(docker compose -p "basisdb-soak-$$" -f "$HERE/config/docker-compose.yaml")

# The replicas, and the one that uses cURL to reach the others by service name.
readonly -a REPLICAS=(node-1 node-2 node-3)
readonly PROBE=node-1

# The fixed test client token, whose SHA-256 digest is in config/node-*.toml.
readonly AUTHORIZATION="Authorization: Bearer 00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff"

# Seconds between samples.
readonly INTERVAL=60

# The first column of each per-replica group, counted from 1.
readonly RAFT_COLUMN=7
readonly SNAPSHOT_COLUMN=10

# The CSV header. The per-replica columns repeat in REPLICAS order.
readonly HEADER=time,keys,put_us,rss_kib_1,rss_kib_2,rss_kib_3,raft_kib_1,raft_kib_2,raft_kib_3,snapshot_kib_1,snapshot_kib_2,snapshot_kib_3

if [[ ! $HOURS =~ ^[1-9][0-9]*$ ]]; then
  printf 'error: hours must be a whole number above zero, not %s\n' "$HOURS" >&2
  exit 1
fi

# The driver container, once started, and every CSV line taken so far.
DRIVER=
ROWS=()

# Remove the driver, then the run's containers and volumes, on any exit, and
# show the end of the logs first when the run failed.
cleanup() {
  local status=$?
  if (( status != 0 )); then
    "${COMPOSE[@]}" logs --tail 200 </dev/null >&2
  fi
  if [[ -n $DRIVER ]]; then
    docker rm -f "$DRIVER" </dev/null >/dev/null
  fi
  "${COMPOSE[@]}" down --volumes </dev/null
}
trap cleanup EXIT

# Print the response to the KV method $2 called with the JSON body $3 on
# replica $1, or fail when the call fails.
rpc() {
  "${COMPOSE[@]}" exec -T "$PROBE" curl -fsS --max-time 2 -H "$AUTHORIZATION" \
    -H 'Content-Type: application/json' -H 'Connect-Protocol-Version: 1' \
    --data "$3" "http://$1:19090/basisdb.kv.v1.KvService/$2" </dev/null
}

# Print the replica that reports leadership, or fail when none does.
leader() {
  local replica
  for replica in "${REPLICAS[@]}"; do
    if [[ $(rpc "$replica" Status '{}' | jq -r .mode) == leader ]]; then
      printf '%s\n' "$replica"
      return 0
    fi
  done
  return 1
}

# Print the number of keys the leader $1 holds.
key_count() {
  rpc "$1" Status '{}' | jq -er '.keyCount // "0"'
}

# Write the never-reused key named $2 through the leader $1 and print the
# Put's latency in microseconds. cURL prints seconds with six decimals, so
# dropping the point leaves microseconds.
put_latency_us() {
  local client request seconds
  client=$(rpc "$1" RegisterSession '{}' | jq -er .clientId)
  request=$(jq -cn --arg client "$client" --arg key "$2" \
    '{clientId: $client, sequence: "1", namespace: "soak", key: $key,
      body: "MQ==", ifNoneMatch: true}')
  seconds=$("${COMPOSE[@]}" exec -T "$PROBE" curl -fsS --max-time 2 -o /dev/null \
    -w '%{time_total}' -H "$AUTHORIZATION" -H 'Content-Type: application/json' \
    -H 'Connect-Protocol-Version: 1' --data "$request" \
    "http://$1:19090/basisdb.kv.v1.KvService/Put" </dev/null)
  printf '%d\n' "$((10#${seconds/./}))"
}

# Print the resident set of replica $1's server in KiB. docker stats prints
# only rounded, unit-suffixed sizes, so read the kernel's count instead.
rss_kib() {
  local kib
  read -r _ kib _ < <("${COMPOSE[@]}" exec -T "$1" grep -m1 '^VmRSS:' /proc/1/status </dev/null)
  printf '%s\n' "$kib"
}

# Print the KiB the directory $2 occupies on replica $1, or fail when it does
# not exist, as before the first snapshot or during a WAL swap.
dir_kib() {
  local kib
  read -r kib _ < <("${COMPOSE[@]}" exec -T "$1" du -sk "$2" </dev/null 2>/dev/null)
  if [[ -z $kib ]]; then
    return 1
  fi
  printf '%s\n' "$kib"
}

# Print one CSV line. A failed sample leaves its field empty, because an
# election or a WAL swap in progress is expected under the workload.
sample() {
  local serving keys='' put_us='' replica
  local -a rss=() raft=() snapshot=()
  if serving=$(leader); then
    keys=$(key_count "$serving") || keys=''
    put_us=$(put_latency_us "$serving" "sample/${#ROWS[@]}") || put_us=''
  fi
  for replica in "${REPLICAS[@]}"; do
    rss+=("$(rss_kib "$replica" || true)")
    raft+=("$(dir_kib "$replica" /data/raft || true)")
    snapshot+=("$(dir_kib "$replica" /data/snapshot || true)")
  done
  local IFS=,
  printf '%s\n' "$(date -u +%FT%TZ),$keys,$put_us,${rss[*]},${raft[*]},${snapshot[*]}"
}

# Print column $1 (1-based) of every row, one value per line, skipping
# empty fields.
column() {
  local row
  local -a fields
  for row in "${ROWS[@]}"; do
    IFS=, read -r -a fields <<< "$row,"
    if [[ -n ${fields[$1 - 1]} ]]; then
      printf '%s\n' "${fields[$1 - 1]}"
    fi
  done
}

# Print the largest value of column $1 among the first $2 rows.
peak_of_first() {
  local row value peak=0
  local -a fields
  for row in "${ROWS[@]:0:$2}"; do
    IFS=, read -r -a fields <<< "$row,"
    value=${fields[$1 - 1]}
    if [[ -n $value ]] && (( value > peak )); then
      peak=$value
    fi
  done
  printf '%s\n' "$peak"
}

# Print the last non-empty value of column $1.
last_of() {
  column "$1" | tail -n 1
}

# Print min, max and last of every numeric column to stderr.
summarize() {
  local -a names values
  local index
  IFS=, read -r -a names <<< "$HEADER"
  printf '%-16s %12s %12s %12s\n' column min max last >&2
  for (( index = 2; index <= ${#names[@]}; index++ )); do
    mapfile -t values < <(column "$index" | sort -n)
    if (( ${#values[@]} == 0 )); then
      printf '%-16s %12s %12s %12s\n' "${names[index - 1]}" - - - >&2
      continue
    fi
    printf '%-16s %12s %12s %12s\n' "${names[index - 1]}" \
      "${values[0]}" "${values[-1]}" "$(last_of "$index")" >&2
  done
}

# Report each replica that never took a snapshot, and fail if one did not,
# since without snapshots the Raft directory may grow and the bound check
# proves nothing.
took_snapshots() {
  local node missing=0
  for (( node = 0; node < ${#REPLICAS[@]}; node++ )); do
    if [[ -z $(last_of $((SNAPSHOT_COLUMN + node))) ]]; then
      printf 'error: %s took no snapshot; lower storage.snapshot_entries\n' \
        "${REPLICAS[node]}" >&2
      missing=1
    fi
  done
  return "$missing"
}

# Report each replica whose final Raft directory is more than twice its peak
# up to the 25% mark, and fail if one is. Compaction swaps in a short WAL, so
# the size is a sawtooth and only a peak is a fair reference.
stayed_bounded() {
  local node peak final grew=0
  local quarter=$(( (${#ROWS[@]} + 3) / 4 ))
  for (( node = 0; node < ${#REPLICAS[@]}; node++ )); do
    peak=$(peak_of_first $((RAFT_COLUMN + node)) "$quarter")
    final=$(last_of $((RAFT_COLUMN + node)))
    if (( final > 2 * peak )); then
      printf 'error: %s Raft directory grew from a %d KiB peak to %d KiB\n' \
        "${REPLICAS[node]}" "$peak" "$final" >&2
      grew=1
    fi
  done
  return "$grew"
}

# Build the images, start the cluster and start the workload. The driver
# waits for the harness's start signal, so send it the same command the
# fault-injection harness would, and then draws the limits the nodes wait for.
"$HERE/build.sh" </dev/null >&2
"${COMPOSE[@]}" up -d --no-build "${REPLICAS[@]}" </dev/null >&2
DRIVER=$("${COMPOSE[@]}" run -d --no-deps -T -e BASISDB_EVENTUALLY=off driver </dev/null)
docker exec "$DRIVER" /opt/harness/test/v1/main/first_start_workload </dev/null

# Sample until the deadline. A driver that stops ends the soak, because the
# numbers after it no longer describe a loaded cluster.
printf '%s\n' "$HEADER"
DEADLINE=$((SECONDS + HOURS * 3600))
readonly DEADLINE
while (( SECONDS < DEADLINE )); do
  sleep "$INTERVAL"
  if [[ $(docker inspect -f '{{.State.Running}}' "$DRIVER" </dev/null) != true ]]; then
    printf 'error: the driver stopped before the soak ended\n' >&2
    exit 1
  fi
  ROW=$(sample)
  ROWS+=("$ROW")
  printf '%s\n' "$ROW"
done

summarize

# Fail when the run is too short to have a first quarter to compare against,
# or when a replica's Raft directory was not bounded by compaction.
if (( ${#ROWS[@]} < 4 )); then
  printf 'error: %d samples are too few for the bound check\n' "${#ROWS[@]}" >&2
  exit 1
fi
if ! took_snapshots || ! stayed_bounded; then
  exit 1
fi
printf 'Every Raft directory stayed within twice its early peak.\n' >&2

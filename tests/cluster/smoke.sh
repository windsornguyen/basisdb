#!/usr/bin/env bash
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# Check that an acknowledged write survives a leader kill and a full cluster
# restart. Run it by hand from any directory, one instance per Docker engine:
# the cluster's fixed subnet admits only one.
#
#   BASISDB_TLS          Set to 1 to exercise mutual TLS on peer and client ports.
#   BASISDB_ENCRYPTION   Set to 1 to encrypt and inspect database volumes.
set -euo pipefail

# The directory that holds this script, build.sh and the Compose config.
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
readonly HERE

# Compose scoped to a project of its own, so cleanup removes only this run.
COMPOSE=(docker compose -p "basisdb-smoke-$$" -f "$HERE/config/docker-compose.yaml")
# Enable mutual TLS on both node ports when this run requests it.
if [[ "${BASISDB_TLS:-0}" == 1 ]]; then
  COMPOSE+=(-f "$HERE/config/docker-compose.tls.yaml")
fi
# Exercise encryption with keys mounted outside the inspected database volumes.
if [[ "${BASISDB_ENCRYPTION:-0}" == 1 ]]; then
  COMPOSE+=(-f "$HERE/config/docker-compose.encryption.yaml")
fi
readonly -a COMPOSE


# The replicas, and a driver invocation that talks to them once. node-4
# boots outside the voter set and stays there, so it never leads.
readonly -a REPLICAS=(node-1 node-2 node-3 node-4)
readonly -a DRIVER=("${COMPOSE[@]}" run --rm --no-deps -T driver)

# Print the driver's acknowledged write from its JSON lines on stdin, which
# also report the properties it checked.
acknowledged_write() {
  jq -ce 'select(has("writer"))'
}

# Print the replica that acknowledged the write described by the JSON in $1.
# Only the three voters can lead, so any other value is an error.
writer_of() {
  jq -er '.writer | select(. == 1 or . == 2 or . == 3)' <<< "$1"
}

# Remove the run's containers and volumes on any exit, and show the logs
# first when the run failed.
cleanup() {
  local status=$?
  if (( status != 0 )); then
    "${COMPOSE[@]}" logs >&2
  fi
  "${COMPOSE[@]}" down --volumes
}
trap cleanup EXIT

# Build the images, draw the nodes' storage limits and start the cluster.
"$HERE/build.sh"
"${COMPOSE[@]}" run --rm --no-deps -T --entrypoint python driver knobs.py
"${COMPOSE[@]}" up -d --no-build "${REPLICAS[@]}"

# Write one key and learn which replica led when it was acknowledged.
ACKNOWLEDGED=$("${DRIVER[@]}" write | acknowledged_write)
readonly ACKNOWLEDGED
WRITER=$(writer_of "$ACKNOWLEDGED")
readonly WRITER

# Kill that leader, so a new one must serve the read.
"${COMPOSE[@]}" stop -t 0 "node-$WRITER"
"${DRIVER[@]}" read-other "$ACKNOWLEDGED"

# Restart every replica at once, so the key must come back from the WALs.
"${COMPOSE[@]}" stop -t 0 "${REPLICAS[@]}"
"${COMPOSE[@]}" start "${REPLICAS[@]}"
"${DRIVER[@]}" read "$ACKNOWLEDGED"

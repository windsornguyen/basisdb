#!/usr/bin/env bash
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# Run seeded SQL statement streams on one BasisDB node and check every
# outcome against Postgres, then against SQLite. Usage: diff.sh [seeds],
# 200 by default. Prints each stream's report, then each oracle's counts.
# Exits 1 if any stream disagrees or is cut short: nothing injects faults
# here, so an outcome the checker cannot know is a failure too. Build the
# node image with tests/cluster/build.sh first.
set -euo pipefail

readonly SEEDS=${1:-200}

# The directory that holds this script and its Compose config.
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
readonly HERE

# Compose scoped to a project of its own, so cleanup removes only this run.
readonly -a COMPOSE=(docker compose -p "basisdb-sql-$$" -f "$HERE/docker-compose.yaml")
readonly -a CHECK=("${COMPOSE[@]}" run --rm --no-deps -T check)

# The client token whose digest node.toml holds, as the SQL password.
readonly TOKEN=00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff
readonly TARGET="postgres://bdb:$TOKEN@bdb:5433/bdb?connect_timeout=5"
readonly POSTGRES="postgres://postgres@pg:5432/postgres?connect_timeout=5"
# Each oracle by name, and the letter its streams' tables start with.
readonly -A ORACLES=([postgres]="$POSTGRES" [sqlite]=sqlite)

# Codes that mean the server did not run the statement yet: it could not be
# reached, or it is still starting.
readonly NOT_SERVING='["08001","57P03"]'

cleanup() {
  local status=$?
  if (( status != 0 )); then
    "${COMPOSE[@]}" logs >&2
  fi
  "${COMPOSE[@]}" down --volumes
}
trap cleanup EXIT

# Wait until the server at $1 answers a statement with anything but a code
# that it is not serving yet.
await() {
  local deadline=$((SECONDS + 60))
  # exec exits 1 on the refusal this waits for, so only jq's verdict counts.
  until { "${CHECK[@]}" exec --target "$1" 'DROP TABLE readiness' || true; } \
    | jq -e --argjson codes "$NOT_SERVING" '.sqlstate as $s | $codes | index($s) | not' >/dev/null; do
    if (( SECONDS > deadline )); then
      printf 'error: %s did not start serving\n' "$1" >&2
      return 1
    fi
    sleep 0.5
  done
}

"${COMPOSE[@]}" up -d pg bdb
await "$TARGET"
await "$POSTGRES"

declare -A matched=() inconclusive=() mismatched=()
for seed in $(seq 1 "$SEEDS"); do
  for name in postgres sqlite; do
    status=0
    report=$("${CHECK[@]}" diff --target "$TARGET" --oracle "${ORACLES[$name]}" \
      --seed "$seed" --steps 60 --prefix "s${seed}${name:0:1}") || status=$?
    printf '%s %s\n' "$name" "$report"
    case $status in
      0) matched[$name]=$((${matched[$name]:-0} + 1)) ;;
      2) inconclusive[$name]=$((${inconclusive[$name]:-0} + 1)) ;;
      *) mismatched[$name]=$((${mismatched[$name]:-0} + 1)) ;;
    esac
  done
done

failed=0
for name in postgres sqlite; do
  printf '%s: matched %d, inconclusive %d, mismatched %d\n' "$name" \
    "${matched[$name]:-0}" "${inconclusive[$name]:-0}" "${mismatched[$name]:-0}"
  failed=$((failed + ${inconclusive[$name]:-0} + ${mismatched[$name]:-0}))
done
(( failed == 0 ))

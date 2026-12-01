#!/usr/bin/env bash
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# Run seeded SQL statement streams on one BasisDB node and check every
# outcome against Postgres, then against SQLite. Usage: diff.sh [seeds],
# 200 by default. Exits 1 if any stream disagrees. Build the node image with
# tests/cluster/build.sh first.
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
readonly -a ORACLES=("$POSTGRES" sqlite)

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

matched=0 inconclusive=0 mismatched=0
for seed in $(seq 1 "$SEEDS"); do
  for oracle in "${ORACLES[@]}"; do
    status=0
    report=$("${CHECK[@]}" diff --target "$TARGET" --oracle "$oracle" --seed "$seed" \
      --steps 60 --prefix "s${seed}${oracle:0:1}") || status=$?
    case $status in
      0) matched=$((matched + 1)) ;;
      2) inconclusive=$((inconclusive + 1)) ;;
      *)
        mismatched=$((mismatched + 1))
        printf '%s\n' "$report" >&2
        ;;
    esac
  done
done

printf 'matched %d, inconclusive %d, mismatched %d\n' "$matched" "$inconclusive" "$mismatched"
(( mismatched == 0 ))

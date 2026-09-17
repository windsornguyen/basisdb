#!/usr/bin/env bash
set -euo pipefail

ROOT=$(git rev-parse --show-toplevel)
CRATE="$ROOT/consensus/basisdb-raft"
FORMAL="$CRATE/formal/lean"
AENEAS_ROOT="$ROOT/references/aeneas"
CHARON="$AENEAS_ROOT/charon/bin/charon"
AENEAS="$AENEAS_ROOT/bin/aeneas"
AENEAS_REV=8f5c80b9152b1cc5bf4242408ebc59255f7f9ec1
CHARON_REV=89ac118194b978d8cf753222c19f313521377aa0

require_revision() {
  local path=$1
  local expected=$2
  local actual

  actual=$(git -C "$path" rev-parse HEAD)
  if [[ "$actual" != "$expected" ]]; then
    printf 'error: %s is at %s, expected %s\n' "$path" "$actual" "$expected" >&2
    exit 1
  fi
}

if [[ ! -x "$CHARON" || ! -x "$AENEAS" ]]; then
  printf 'error: build pinned Aeneas and Charon under %s\n' "$AENEAS_ROOT" >&2
  exit 1
fi

require_revision "$AENEAS_ROOT" "$AENEAS_REV"
require_revision "$AENEAS_ROOT/charon" "$CHARON_REV"

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT

(
  cd "$CRATE"
  "$CHARON" cargo --preset=aeneas \
    --start-from-attribute=verify::start_from \
    --rustc-arg=--cfg=basisdb_verify \
    --rustc-arg=--cfg=basisdb_verify_log_freshness \
    --dest-file="$TMP/log-freshness.llbc" -- --lib
)

"$AENEAS" -backend lean -dest "$TMP/lean" \
  -subdir BasisdbRaft.Generated -split-files -emit-json \
  "$TMP/log-freshness.llbc"

diff -u "$FORMAL/BasisdbRaft/Generated/Types.lean" \
  "$TMP/lean/BasisdbRaft.Generated/Types.lean"
diff -u "$FORMAL/BasisdbRaft/Generated/Funs.lean" \
  "$TMP/lean/BasisdbRaft.Generated/Funs.lean"
diff -u "$FORMAL/translation.json" "$TMP/lean/translation.json"

printf 'log freshness extraction matches tracked Lean\n'

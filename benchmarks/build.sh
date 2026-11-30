#!/usr/bin/env bash
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# Build every binary the benchmarks run, at pinned versions and in release
# profiles, into the work directory's bin/, then delete the build trees.
# Run it on the benchmark host after setup.sh, from any directory.
#
#   $1   The work directory setup.sh prepared. Turso is checked out in its
#        turso/ at TURSO_COMMIT.
set -euo pipefail

# Turso's 0.8.0 release, the commit whose published numbers W3 reproduces.
readonly TURSO_COMMIT=8cdb22087ac55d5c66d9e622d53f94f2344733e8
readonly TURSO_REPO=https://github.com/tursodatabase/turso.git
readonly WORK=$1
readonly BIN=$WORK/bin
readonly TURSO_DIR=$WORK/turso
readonly TARGET=$WORK/target

BENCH=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
readonly BENCH
REPO=$(cd "$BENCH/.." && pwd)
readonly REPO

# The tools setup.sh installed.
export PATH=$WORK/tools/go/bin:$WORK/tools/protoc/bin:$HOME/.cargo/bin:$PATH
export PROTOC=$WORK/tools/protoc/bin/protoc

cleanup() {
  rm -rf "$TARGET"
}
trap cleanup EXIT

for tool in cargo go git protoc; do
  if ! command -v "$tool" > /dev/null; then
    printf 'error: %s is not on PATH; run setup.sh first\n' "$tool" >&2
    exit 127
  fi
done
mkdir -p "$BIN"

# Check out Turso at the pinned commit, cloning it the first time.
if [[ ! -d "$TURSO_DIR" ]]; then
  git clone --quiet --filter=blob:none "$TURSO_REPO" "$TURSO_DIR"
fi
git -C "$TURSO_DIR" checkout --quiet "$TURSO_COMMIT"

# Build Turso's throughput harness as its bench.sh does, with its own
# toolchain and lockfile.
(cd "$TURSO_DIR" && CARGO_TARGET_DIR=$TARGET/turso cargo build --release --locked -p txn-throughput)
cp "$TARGET/turso/release/txn-throughput" "$BIN/"

# Build sqlbench against the same checkout. Its lockfile began as Turso's,
# so both harnesses link the same dependency versions.
ln -sfn "$TURSO_DIR" "$BENCH/turso-checkout"
(cd "$BENCH/sql" && CARGO_TARGET_DIR=$TARGET/sqlbench cargo build --release --locked)
cp "$TARGET/sqlbench/release/sqlbench" "$BIN/"

# Build bdb from this checkout, and kvload against its Go client.
(cd "$REPO" && CARGO_TARGET_DIR=$TARGET/basisdb cargo build --release --locked -p basisdb --bin bdb)
cp "$TARGET/basisdb/release/bdb" "$BIN/"
(cd "$BENCH/kvload" && go build -o "$BIN/kvload" .)

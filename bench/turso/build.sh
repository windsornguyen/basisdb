#!/usr/bin/env bash
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# Build every binary the BasisDB and Turso comparison runs, at pinned
# versions and in release profiles, then delete the build trees. Run it on
# the benchmark host from any directory.
#
#   $1   Turso's work directory. It receives the Turso checkout at
#        TURSO_COMMIT, and bin/ with txn-throughput and sqlbench.
#   $2   BasisDB's work directory. It receives bin/ with bdb, built from this
#        checkout's HEAD, and basisdb-load.
set -euo pipefail

# Turso's 0.8.0 release, the commit whose numbers the comparison checks.
readonly TURSO_COMMIT=8cdb22087ac55d5c66d9e622d53f94f2344733e8
readonly TURSO_REPO=https://github.com/tursodatabase/turso.git
readonly TURSO_WORK=$1
readonly BASISDB_WORK=$2
readonly TURSO_DIR=$TURSO_WORK/turso
readonly TURSO_BIN=$TURSO_WORK/bin
readonly BASISDB_BIN=$BASISDB_WORK/bin

BENCH=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
readonly BENCH
REPO=$(cd "$BENCH/../.." && pwd)
readonly REPO

# Build trees live beside the binaries and go once the binaries are copied
# out; the host's disk is shared and small.
readonly TURSO_TARGET=$TURSO_WORK/target
readonly SQLBENCH_TARGET=$TURSO_WORK/sqlbench-target
readonly BASISDB_TARGET=$BASISDB_WORK/target

cleanup() {
  rm -rf "$TURSO_TARGET" "$SQLBENCH_TARGET" "$BASISDB_TARGET"
}
trap cleanup EXIT

for tool in cargo go git taskset; do
  if ! command -v "$tool" > /dev/null; then
    printf 'error: %s is not on PATH\n' "$tool" >&2
    exit 127
  fi
done
mkdir -p "$TURSO_BIN" "$BASISDB_BIN"

# Check out Turso at the pinned commit, cloning it the first time.
if [[ ! -d "$TURSO_DIR" ]]; then
  git clone --quiet --filter=blob:none "$TURSO_REPO" "$TURSO_DIR"
fi
git -C "$TURSO_DIR" checkout --quiet "$TURSO_COMMIT"

# Build Turso's throughput harness as its bench.sh does, with its own
# toolchain and lockfile.
(cd "$TURSO_DIR" && CARGO_TARGET_DIR=$TURSO_TARGET cargo build --release --locked -p txn-throughput)
cp "$TURSO_TARGET/release/txn-throughput" "$TURSO_BIN/"
rm -rf "$TURSO_TARGET"

# Build sqlbench against the same checkout. Its lockfile began as Turso's,
# so both harnesses link the same dependency versions.
ln -sfn "$TURSO_DIR" "$BENCH/turso-checkout"
(cd "$BENCH/sql" && CARGO_TARGET_DIR=$SQLBENCH_TARGET cargo build --release --locked)
cp "$SQLBENCH_TARGET/release/sqlbench" "$TURSO_BIN/"
rm -rf "$SQLBENCH_TARGET"

# Build bdb from this checkout and the load generator against its Go client.
(cd "$REPO" && CARGO_TARGET_DIR=$BASISDB_TARGET cargo build --release --locked -p basisdb --bin bdb)
cp "$BASISDB_TARGET/release/bdb" "$BASISDB_BIN/"
(cd "$BENCH/basisdb-load" && go build -o "$BASISDB_BIN/basisdb-load" .)

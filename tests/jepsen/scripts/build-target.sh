#!/usr/bin/env bash
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# Build the release bdb binary that the Jepsen harness installs on its DB
# nodes. Run it by hand from any directory before a Jepsen run.
set -euo pipefail

# The repository root, found from this script so the caller's directory
# doesn't matter.
REPO=$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)
readonly REPO

# The DB nodes run Linux, so a binary built anywhere else won't run there.
if [[ "$(uname -s)" != Linux ]]; then
  printf 'error: build bdb on a Linux host matching the Jepsen DB nodes\n' >&2
  exit 1
fi

cd "$REPO"
cargo build --release -p basisdb --bin bdb --locked

# Report where the binary landed.
printf '  ok  bdb (%s)\n' "$REPO/target/release/bdb"

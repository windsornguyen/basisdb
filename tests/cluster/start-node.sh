#!/bin/sh
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# Start node $BASISDB_NODE once the driver has written its storage limits to
# the shared knobs volume. The driver draws them after the timeline branches,
# so each timeline runs other limits, as FoundationDB's BUGGIFY varies knobs
# per seed. A restart reads the same file again.
set -eu

readonly KNOBS=/knobs/node-$BASISDB_NODE.toml
readonly CONFIG=/tmp/basisdb.toml

until [ -s "$KNOBS" ]; do sleep 0.1; done
# The base config ends in its [storage] table, so these keys extend it.
cat /etc/basisdb.toml "$KNOBS" > "$CONFIG"
exec bdb start --config "$CONFIG"

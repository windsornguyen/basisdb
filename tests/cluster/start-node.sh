#!/bin/sh
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# Start node $BASISDB_NODE once the driver has written its storage limits to
# the shared knobs volume. The driver draws them after the timeline branches,
# so each timeline runs other limits. A restart reads the same file again.
set -eu

readonly KNOBS=/knobs/node-$BASISDB_NODE.toml
readonly CONFIG=/tmp/basisdb.toml

until [ -s "$KNOBS" ]; do sleep 0.1; done
# SQL has no TLS, so a node whose knobs enable [tls] serves no SQL.
if grep -q '^\[tls\]' "$KNOBS"; then
  grep -v '^sql_port' /etc/basisdb.toml > "$CONFIG"
else
  cat /etc/basisdb.toml > "$CONFIG"
fi
# The base config ends in its [storage] table, so these keys extend it.
cat "$KNOBS" >> "$CONFIG"
exec bdb start --config "$CONFIG"

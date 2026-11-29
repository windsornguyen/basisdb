#!/usr/bin/env bash
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# Generate the Go client for BasisDB's services into gen/ from basisdb-proto.
#
# Requires buf, protoc-gen-go and protoc-gen-connect-go on PATH.
set -euo pipefail

HERE=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
readonly HERE
readonly MODULE=github.com/dedalus-labs/basisdb/examples/go-client

cd "$HERE"
buf generate ../../basisdb-proto/proto --template "$(cat <<JSON
{
  "version": "v2",
  "managed": {
    "enabled": true,
    "override": [{"file_option": "go_package_prefix", "value": "$MODULE/gen"}]
  },
  "plugins": [
    {"local": "protoc-gen-go", "out": "gen", "opt": "paths=source_relative"},
    {"local": "protoc-gen-connect-go", "out": "gen", "opt": "paths=source_relative"}
  ]
}
JSON
)"

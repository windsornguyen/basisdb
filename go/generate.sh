#!/usr/bin/env bash
#===----------------------------------------------------------------------===#
# Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
# SPDX-License-Identifier: MIT
#===----------------------------------------------------------------------===#

# Generate the Go types and Connect clients of BasisDB's client and admin
# services into gen/, from basisdb-proto. CI runs it and fails when gen/
# changes, so run it after editing a .proto file. It needs only Go: buf and
# both plugins run at the versions buf.gen.yaml and BUF pin.
set -euo pipefail

HERE=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
readonly HERE

# buf, at the version that parses BasisDB's protos the same way every time.
readonly BUF=github.com/bufbuild/buf/cmd/buf@v1.72.0

# The protos clients call. The Raft service is internal to the cluster.
readonly -a SERVICES=(
  --path ../basisdb-proto/proto/basisdb/kv
  --path ../basisdb-proto/proto/basisdb/admin
)

# Regenerate from scratch, so a removed message leaves no file behind.
cd "$HERE"
rm -rf gen
go run "$BUF" generate ../basisdb-proto/proto "${SERVICES[@]}" --template buf.gen.yaml

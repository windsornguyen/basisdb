//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

fn main() -> Result<(), Box<dyn std::error::Error>> {
    connectrpc_build::Config::new()
        .files(&[
            "proto/basisdb/kv/v1/kv.proto",
            "proto/basisdb/kv/v1/path.proto",
            "proto/basisdb/kv/v1/value.proto",
            "proto/basisdb/admin/v1/admin.proto",
            "proto/basisdb/raft/v1/raft.proto",
        ])
        .includes(&["proto"])
        .include_file("_basisdb_connect.rs")
        .compile()?;
    Ok(())
}

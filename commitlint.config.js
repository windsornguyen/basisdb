//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

export default {
  extends: ["@commitlint/config-conventional"],
  rules: {
    "scope-enum": [
      2,
      "always",
      [
        // Crates, one scope per workspace member without its basisdb- prefix.
        // The basisdb crate holds the bdb command, so its scope is cli.
        "cli",
        "columnar",
        "core",
        "mvcc",
        "node",
        "proto",
        "sql",
        "sqltest",
        "storage",
        "wal",
        // The Raft integration across crates.
        "consensus",
        // Clients and tools
        "go",
        "console",
        "bench",
        // Specifications, their TLA+ models and Verus proofs.
        "spec",
        // Infrastructure
        "ci",
        "deps",
        "release",
        // Documentation
        "docs",
        // Tests
        "tests",
      ],
    ],
    "scope-empty": [1, "never"], // Warn if no scope
    "body-max-line-length": [0], // Disable line length limit
  },
};

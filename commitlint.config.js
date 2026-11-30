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
        // Crates
        "columnar",
        "sql",
        "core",
        "mvcc",
        "consensus",
        "storage",
        "node",
        "proto",
        // Clients
        "go",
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

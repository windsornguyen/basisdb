//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Invariant tests for shipped node configurations and the release packaging contract.

#![allow(clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::process::Command;

use fs_err as fs;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("basisdb crate sits directly under workspace root")
        .to_path_buf()
}

fn collect_tomls(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            collect_tomls(&path, out);
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("toml") {
            out.push(path);
        }
    }
}

/// Invariant: every shipped example and cluster node configuration declares `[durability]`
/// and passes `bdb check-config`. Witness: all `.toml` files in `basisdb.example.toml`,
/// `examples/`, and `tests/cluster/config/` are validated by `bdb check-config`.
#[test]
fn invariant_every_shipped_config_parses() {
    let root = repo_root();
    let mut configs = vec![root.join("basisdb.example.toml")];
    collect_tomls(&root.join("examples"), &mut configs);
    collect_tomls(&root.join("tests/cluster/config"), &mut configs);
    configs.sort();
    assert!(configs.len() >= 9, "expected shipped configs, found {configs:?}");

    let dir = tempfile::tempdir().expect("tempdir");
    let key = "01".repeat(32);
    for (idx, config) in configs.into_iter().enumerate() {
        let raw = fs::read_to_string(&config).expect("read shipped config");
        // Container template uses literal placeholders for secrets, which we fill before check-config.
        let path = if raw.contains("RAFT_KEY") {
            let filled = raw
                .replace("RAFT_KEY", &key)
                .replace("CLIENT_TOKEN_SHA256", &key)
                .replace("ADMIN_TOKEN_SHA256", &key);
            let tmp = dir.path().join(format!("filled-{idx}.toml"));
            fs::write(&tmp, filled).expect("write filled config");
            tmp
        } else {
            config.clone()
        };
        let output = Command::new(env!("CARGO_BIN_EXE_bdb"))
            .args(["check-config", "--config"])
            .arg(&path)
            .output()
            .expect("run bdb check-config");
        assert!(
            output.status.success(),
            "shipped config {} failed check-config:\n{}",
            config.display(),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

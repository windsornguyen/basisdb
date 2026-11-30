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

/// Invariant: workspace manifests, release-please config, commitlint scopes, typos
/// exclusions, dist opt-in, and `ci/release.ts` satisfy every invariant whose breach
/// broke the first release and forced a reset and second pass. Witness: parses each
/// repository metadata file and checks every coupling directly.
#[test]
fn invariant_release_packaging_matches_ci_contract() {
    let root = repo_root();

    // 1. Internal workspace path dependencies carry no pinned version, and workspace is publish = false (0956cff).
    let cargo_toml: toml::Value =
        toml::from_str(&fs::read_to_string(root.join("Cargo.toml")).expect("read Cargo.toml"))
            .expect("parse Cargo.toml");
    let workspace = cargo_toml["workspace"].as_table().expect("workspace table");
    let pkg = workspace["package"].as_table().expect("workspace.package");
    assert_eq!(
        pkg.get("publish").and_then(toml::Value::as_bool),
        Some(false),
        "workspace.package.publish must be false"
    );
    let workspace_version =
        pkg.get("version").and_then(toml::Value::as_str).expect("workspace.package.version");
    let deps = workspace["dependencies"].as_table().expect("workspace.dependencies");
    for (name, spec) in deps {
        if let Some(table) = spec.as_table()
            && table.contains_key("path")
        {
            assert!(
                !table.contains_key("version"),
                "internal path dependency {name} must not pin a version"
            );
        }
    }

    // 2. Every workspace member inherits publish = false, and only `basisdb` opts into dist (6f6139c).
    let dist_toml: toml::Value = toml::from_str(
        &fs::read_to_string(root.join("dist-workspace.toml")).expect("read dist-workspace.toml"),
    )
    .expect("parse dist-workspace.toml");
    assert_eq!(
        dist_toml["dist"].get("dist").and_then(toml::Value::as_bool),
        Some(false),
        "dist-workspace.toml must disable dist by default"
    );
    let members = workspace["members"].as_array().expect("workspace.members");
    let mut dist_opt_ins = Vec::new();
    for member in members {
        let member = member.as_str().expect("member name");
        let member_toml: toml::Value = toml::from_str(
            &fs::read_to_string(root.join(member).join("Cargo.toml")).expect("member Cargo.toml"),
        )
        .expect("parse member Cargo.toml");
        let dist_enabled = member_toml
            .get("package")
            .and_then(|p| p.get("metadata"))
            .and_then(|m| m.get("dist"))
            .and_then(|d| d.get("dist"))
            .and_then(toml::Value::as_bool)
            .unwrap_or(false);
        if dist_enabled {
            dist_opt_ins.push(member.to_owned());
        }
    }
    assert_eq!(dist_opt_ins, vec!["basisdb".to_owned()], "only basisdb may opt into dist");

    // 3. Generated CHANGELOG.md is excluded from typos (7410ddf).
    let typos_toml: toml::Value =
        toml::from_str(&fs::read_to_string(root.join("typos.toml")).expect("read typos.toml"))
            .expect("parse typos.toml");
    let excluded = typos_toml["files"]["extend-exclude"].as_array().expect("typos extend-exclude");
    assert!(
        excluded.iter().any(|item| item.as_str() == Some("CHANGELOG.md")),
        "typos.toml must exclude CHANGELOG.md"
    );

    // 4. Release PR title scope is accepted by commitlint.config.js (f4d583c).
    let rp_config = fs::read_to_string(root.join("release-please-config.json"))
        .expect("read release-please-config.json");
    let pattern_line = rp_config
        .lines()
        .find(|line| line.contains("pull-request-title-pattern"))
        .expect("release-please-config.json must set pull-request-title-pattern");
    let scope = pattern_line
        .split('(')
        .nth(1)
        .and_then(|rest| rest.split(')').next())
        .expect("pull-request-title-pattern must name a scope in parentheses");
    let commitlint =
        fs::read_to_string(root.join("commitlint.config.js")).expect("read commitlint.config.js");
    assert!(
        commitlint.contains(&format!("\"{scope}\"")),
        "commitlint.config.js must allow release PR scope {scope:?}"
    );

    // 5. Release manifest version matches workspace Cargo.toml version (25ec315).
    let manifest = fs::read_to_string(root.join(".release-please-manifest.json"))
        .expect("read .release-please-manifest.json");
    assert!(
        manifest.contains(&format!("\"{workspace_version}\"")),
        "release manifest must match workspace version {workspace_version}"
    );

    // 6. Release workflow opens release PRs with the bot token (4b5d3c8) and tags go/<tag> (4284f18).
    let release_ts = fs::read_to_string(root.join("ci/release.ts")).expect("read ci/release.ts");
    assert!(
        release_ts.contains("createAppToken") && release_ts.contains("CIND_BOT_APP_PRIVATE_KEY"),
        "ci/release.ts must mint the bot app token for release PRs"
    );
    assert!(
        release_ts.contains("refs/tags/go/"),
        "ci/release.ts must tag the Go module on every release"
    );
}

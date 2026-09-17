//! Structural checks for the dissertation coverage ledger.
#![allow(clippy::disallowed_methods, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const LEDGER: &str = include_str!("../DISSERTATION_CHECKLIST.md");
const PIN: &str = "0c10ea1b53d73bf6d163bdde8e4141a1cbd8f36a";
const PREFIX: &str = "RAFT-AUDIT-BEGIN";

#[derive(Debug)]
struct Marker {
    id: String,
    status: String,
    thesis: String,
    commits: String,
    prs: String,
    header: String,
    body: String,
}

#[test]
fn invariant_dissertation_claims_have_auditable_evidence() {
    let markers = parse_markers(LEDGER);
    let by_id = unique_markers(&markers);
    assert_chapter_inventory();
    assert_eq!(36, markers.len(), "update the expected inventory intentionally");
    assert_status_inventory(&markers);

    let root = repository_root();
    assert_local_thesis_checkout(&root, &markers);
    let source = source_files(&root)
        .into_iter()
        .map(|path| {
            let text = fs::read_to_string(&path).unwrap_or_else(|error| {
                panic!("failed to read {}: {error}", path.display());
            });
            (path, text)
        })
        .collect::<Vec<_>>();

    for marker in &markers {
        assert_marker_shape(marker);
        assert_thesis_source(marker);
        assert_provenance(&root, marker);
        if field_value(marker, "Proof").is_some() {
            assert_anchors(&root, marker, "Proof");
        }

        match marker.status.as_str() {
            "DONE" => {
                assert_field(marker, "Scope");
                assert_anchors(&root, marker, "Code");
                assert_anchors(&root, marker, "Tests");
                assert!(!marker.body.contains("- Gap:"), "{} DONE has a gap", marker.id);
                assert_code_marker(&source, marker);
            }
            "PARTIAL" => {
                assert_field(marker, "Scope");
                assert_field(marker, "Gap");
                assert_anchors(&root, marker, "Code");
                assert_anchors(&root, marker, "Tests");
                assert_code_marker(&source, marker);
            }
            "TODO" => {
                assert_field(marker, "Gap");
                assert_eq!("none", marker.commits, "{} TODO has commits", marker.id);
            }
            "NA" => {
                assert_field(marker, "Reason");
                assert_eq!("none", marker.commits, "{} NA has commits", marker.id);
            }
            status => panic!("{} has unknown status {status}", marker.id),
        }
    }

    for (path, text) in source {
        for marker in parse_markers(&text) {
            let ledger = by_id.get(marker.id.as_str()).unwrap_or_else(|| {
                panic!("{} has unknown marker {}", path.display(), marker.id);
            });
            assert_eq!(ledger.header, marker.header, "{} marker drift", marker.id);
        }
    }
}

fn parse_markers(text: &str) -> Vec<Marker> {
    let lines = text.lines().collect::<Vec<_>>();
    let mut markers = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let Some(start) = line.find(PREFIX) else { continue };
        let header = trim_comment(&line[start..]);
        if !header.starts_with("RAFT-AUDIT-BEGIN[") || header.contains("[id]") {
            continue;
        }
        let fields = bracket_fields(header);
        assert_eq!(5, fields.len(), "malformed marker: {header}");
        let id = fields[0];
        let end = format!("RAFT-AUDIT-END[{id}]");
        let end_index = lines[index + 1..]
            .iter()
            .position(|candidate| candidate.contains(&end))
            .map_or_else(|| panic!("missing {end}"), |offset| index + offset + 1);
        let body = lines[index + 1..end_index].join("\n");
        markers.push(Marker {
            id: id.to_owned(),
            status: fields[1].to_owned(),
            thesis: fields[2].to_owned(),
            commits: fields[3].to_owned(),
            prs: fields[4].to_owned(),
            header: header.to_owned(),
            body,
        });
    }
    markers
}

fn bracket_fields(header: &str) -> Vec<&str> {
    let mut fields = Vec::new();
    let mut rest = header.strip_prefix(PREFIX).expect("marker prefix");
    while let Some(open) = rest.find('[') {
        rest = &rest[open + 1..];
        let close = rest.find(']').expect("closing marker bracket");
        fields.push(&rest[..close]);
        rest = &rest[close + 1..];
    }
    fields
}

fn trim_comment(line: &str) -> &str {
    line.trim().trim_start_matches("<!-- ").trim_start_matches("// ").trim()
}

fn unique_markers(markers: &[Marker]) -> BTreeMap<&str, &Marker> {
    let mut by_id = BTreeMap::new();
    for marker in markers {
        assert!(
            by_id.insert(marker.id.as_str(), marker).is_none(),
            "duplicate marker {}",
            marker.id
        );
    }
    by_id
}

fn assert_chapter_inventory() {
    for chapter in 1..=12 {
        assert!(LEDGER.contains(&format!("## Chapter {chapter}:")), "missing chapter {chapter}");
    }
    assert!(LEDGER.contains("## Appendix: Safety Proof and Formal Specification"));
}

fn assert_status_inventory(markers: &[Marker]) {
    let mut counts = BTreeMap::new();
    for marker in markers {
        *counts.entry(marker.status.as_str()).or_insert(0) += 1;
    }
    for (status, expected) in [("DONE", 7), ("PARTIAL", 13), ("TODO", 7), ("NA", 9)] {
        assert_eq!(Some(&expected), counts.get(status), "unexpected {status} count");
        assert!(LEDGER.contains(&format!("| `{status}` | {expected} |")));
    }
}

fn assert_marker_shape(marker: &Marker) {
    assert!(!marker.id.is_empty());
    assert!(marker.thesis.contains(".tex:L"), "{} has no TeX range", marker.id);
    assert!(marker.prs.starts_with("PR:"), "{} has malformed PR field", marker.id);
    for pr in marker.prs.trim_start_matches("PR:").split(',') {
        assert!(pr == "none" || pr.strip_prefix('#').is_some_and(is_digits), "bad PR {pr}");
    }
}

fn assert_thesis_source(marker: &Marker) {
    let (path, range) = marker.thesis.rsplit_once(":L").expect("TeX line range");
    let (start, end) = range.split_once("-L").expect("TeX start and end lines");
    assert!(is_digits(start) && is_digits(end), "{} has malformed lines", marker.id);
    let expected =
        format!("https://github.com/ongardie/dissertation/blob/{PIN}/{path}#L{start}-L{end}");
    assert!(marker.body.contains(&expected), "{} must link {expected}", marker.id);
}

fn assert_local_thesis_checkout(root: &Path, markers: &[Marker]) {
    let checkout = root.join("references/ongaro-dissertation");
    if !checkout.exists() {
        return;
    }
    let output = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(&checkout)
        .output()
        .expect("read local dissertation revision");
    assert!(output.status.success());
    assert_eq!(PIN, String::from_utf8(output.stdout).expect("UTF-8 commit").trim());

    for marker in markers {
        let (path, range) = marker.thesis.rsplit_once(":L").expect("TeX line range");
        let (_, end) = range.split_once("-L").expect("TeX end line");
        let path = checkout.join(path);
        let lines = fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("{} cannot read {}: {error}", marker.id, path.display()))
            .lines()
            .count();
        assert!(
            end.parse::<usize>().expect("numeric TeX line") <= lines,
            "{} exceeds {}",
            marker.id,
            path.display()
        );
    }
}

fn assert_provenance(root: &Path, marker: &Marker) {
    if marker.commits == "none" {
        return;
    }
    for commit in marker.commits.split(',') {
        assert_eq!(40, commit.len(), "{} has abbreviated commit {commit}", marker.id);
        assert!(commit.bytes().all(|byte| byte.is_ascii_hexdigit()));
        let exists = Command::new("git")
            .args(["cat-file", "-e", &format!("{commit}^{{commit}}")])
            .current_dir(root)
            .status()
            .expect("run git cat-file")
            .success();
        assert!(exists, "{} references missing commit {commit}", marker.id);
    }
}

fn assert_field(marker: &Marker, field: &str) {
    assert!(field_value(marker, field).is_some(), "{} lacks {field}", marker.id);
}

fn assert_anchors(root: &Path, marker: &Marker, field: &str) {
    let anchors =
        field_value(marker, field).unwrap_or_else(|| panic!("{} lacks {field}", marker.id));
    for anchor in anchors.split(',').map(str::trim) {
        let (path, needle) = anchor
            .rsplit_once("::")
            .unwrap_or_else(|| panic!("{} has malformed {field} anchor {anchor}", marker.id));
        let path = root.join("consensus/basisdb-raft").join(path);
        let text = fs::read_to_string(&path).unwrap_or_else(|error| {
            panic!("{} cannot read {}: {error}", marker.id, path.display())
        });
        assert!(text.contains(needle), "{} anchor {anchor} does not exist", marker.id);
    }
}

fn field_value<'a>(marker: &'a Marker, field: &str) -> Option<&'a str> {
    let prefix = format!("- {field}: ");
    marker
        .body
        .lines()
        .map(|line| line.trim().trim_start_matches("// "))
        .find_map(|line| line.strip_prefix(&prefix))
}

fn assert_code_marker(source: &[(PathBuf, String)], marker: &Marker) {
    let matches =
        source.iter().filter(|(_, text)| text.contains(&marker.header)).collect::<Vec<_>>();
    assert_eq!(1, matches.len(), "{} must have exactly one code marker", marker.id);
    assert!(matches[0].1.contains(field_value(marker, "Source").expect("source field")));
}

fn repository_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().expect("repository root")
}

fn source_files(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    visit(root, &mut files);
    files
}

fn visit(path: &Path, files: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(path).unwrap_or_else(|error| panic!("{}: {error}", path.display())) {
        let path = entry.expect("directory entry").path();
        if path.is_dir() {
            if !matches!(
                path.file_name().and_then(|name| name.to_str()),
                Some(".git" | "target" | "references")
            ) {
                visit(&path, files);
            }
        } else if matches!(
            path.extension().and_then(|extension| extension.to_str()),
            Some("rs" | "clj")
        ) {
            files.push(path);
        }
    }
}

fn is_digits(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
}

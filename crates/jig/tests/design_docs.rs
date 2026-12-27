//! `AGENTS.md` and `docs/design/` cite only paths of this repository that exist.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// The documents. `include_str!` also tells `jig-affected` that a change to one is a change to `jig`.
const DOCS: &[(&str, &str)] = &[
    ("AGENTS.md", include_str!("../../../AGENTS.md")),
    (
        "docs/design/README.md",
        include_str!("../../../docs/design/README.md"),
    ),
    (
        "docs/design/01-overview.md",
        include_str!("../../../docs/design/01-overview.md"),
    ),
    (
        "docs/design/02-architecture.md",
        include_str!("../../../docs/design/02-architecture.md"),
    ),
    (
        "docs/design/03-concepts.md",
        include_str!("../../../docs/design/03-concepts.md"),
    ),
    (
        "docs/design/04-storage.md",
        include_str!("../../../docs/design/04-storage.md"),
    ),
    (
        "docs/design/05-flows.md",
        include_str!("../../../docs/design/05-flows.md"),
    ),
    (
        "docs/design/06-protocol.md",
        include_str!("../../../docs/design/06-protocol.md"),
    ),
    (
        "docs/design/07-security.md",
        include_str!("../../../docs/design/07-security.md"),
    ),
    (
        "docs/design/08-performance.md",
        include_str!("../../../docs/design/08-performance.md"),
    ),
    (
        "docs/design/09-testing.md",
        include_str!("../../../docs/design/09-testing.md"),
    ),
    (
        "docs/design/10-decisions.md",
        include_str!("../../../docs/design/10-decisions.md"),
    ),
];

/// A backticked word that starts like this is a path of the repository.
const DIRS: &[&str] = &[
    "crates/",
    "docs/",
    "resolvers/",
    "agent-kit/",
    "editors/",
    "embed/",
    "tools/",
];
const FILES: &[&str] = &[
    "AGENTS.md",
    "README.md",
    "LICENSE",
    "Cargo.toml",
    "Cargo.lock",
    "jig.toml",
    "rust-toolchain.toml",
];
/// Names the documents cite that are not files of this repository, each with its reason.
const NOT_IN_REPO: &[&str] = &[
    "jigd.toml", // the server's runtime configuration, in the jig home, not in the repository
];

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// The paths `text` (the document at `doc`) cites, relative to the root: backticked words (odd pieces
/// between backticks, outside code blocks) and the targets of Markdown links.
fn cited(doc: &str, text: &str) -> Vec<String> {
    let dir = Path::new(doc).parent().unwrap_or(Path::new(""));
    let mut found = Vec::new();
    let mut fenced = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            continue;
        }
        if fenced {
            continue;
        }
        for span in line.split('`').skip(1).step_by(2) {
            let path = span.split("::").next().unwrap_or(span);
            if path.contains([' ', '*', '<', '{', '$', '?']) {
                continue;
            }
            if NOT_IN_REPO.contains(&path) {
                continue;
            }
            if FILES.contains(&path) || DIRS.iter().any(|d| path.starts_with(d)) {
                found.push(path.to_string());
            }
        }
        for rest in line.split("](").skip(1) {
            let Some((target, _)) = rest.split_once(')') else {
                continue;
            };
            let target = target.split('#').next().unwrap_or(target);
            if target.is_empty() || target.contains("://") {
                continue;
            }
            found.push(dir.join(target).to_string_lossy().into_owned());
        }
    }
    found
}

#[test]
fn every_path_the_documents_cite_exists() {
    let mut missing = Vec::new();
    for (doc, text) in DOCS {
        for path in cited(doc, text) {
            if !root().join(&path).exists() {
                missing.push(format!("{doc}: {path}"));
            }
        }
    }
    assert!(
        missing.is_empty(),
        "paths that do not exist:\n{}",
        missing.join("\n")
    );
}

#[test]
fn every_design_document_is_checked() {
    let on_disk: BTreeSet<String> = std::fs::read_dir(root().join("docs/design"))
        .unwrap()
        .map(|e| format!("docs/design/{}", e.unwrap().file_name().to_string_lossy()))
        .filter(|p| p.ends_with(".md"))
        .collect();
    for path in on_disk {
        assert!(DOCS.iter().any(|(d, _)| *d == path), "add {path} to DOCS");
    }
}

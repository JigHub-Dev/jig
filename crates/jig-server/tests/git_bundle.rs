//! `git_bundle` against a real `jigd` and real Git: the history in pieces, and what keeps it inside.

mod common;

use std::path::Path;
use std::process::Command;

use base64::Engine;
use common::{Daemon, synthetic_project, write};
use serde_json::{Value, json};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn land(d: &Daemon, files: &[(&str, &str)], motive: &str) {
    let (folder, path) = d.start("p", motive, "a");
    for (rel, text) in files {
        write(&path, rel, text);
    }
    d.ok(
        "land",
        json!({"folder": folder, "agent": "a", "motive": motive}),
    );
    d.ok("release", json!({"folder": folder, "agent": "a"}));
}

/// The whole bundle, asked in pieces of `length` bytes, written to `file`.
fn download(d: &Daemon, base: Option<u64>, length: u64, file: &Path) -> Value {
    let first = d.ok(
        "git_bundle",
        json!({"project": "p", "base": base, "length": length}),
    );
    let mut bytes = Vec::new();
    let mut piece = first.clone();
    loop {
        let content = piece["content_base64"].as_str().unwrap();
        bytes.extend(
            base64::engine::general_purpose::STANDARD
                .decode(content)
                .unwrap(),
        );
        if piece["eof"] == true {
            break;
        }
        piece = d.ok(
            "git_bundle",
            json!({"project": "p", "base": base, "tip": first["tip"], "offset": bytes.len(), "length": length}),
        );
        assert_eq!(piece["hash"], first["hash"]);
    }
    assert_eq!(bytes.len() as u64, first["size"].as_u64().unwrap());
    std::fs::write(file, bytes).unwrap();
    first
}

#[test]
fn a_bundle_read_in_pieces_clones_and_a_later_one_brings_only_what_is_new() {
    let d = Daemon::launch();
    let p = synthetic_project(&[("a.txt", "uno\n")]);
    d.import("p", p.path(), false);
    let out = tempfile::tempdir().unwrap();

    let full = out.path().join("full.bundle");
    let first = download(&d, None, 100, &full);
    assert_eq!(first["tip"], 1);
    git(
        out.path(),
        &["clone", "-q", "-b", "main", "full.bundle", "c"],
    );
    let clone = out.path().join("c");
    let mirror = d.ok("git_mirror", json!({"project": "p"}));
    assert_eq!(git(&clone, &["rev-parse", "HEAD"]), mirror["head_commit"]);
    assert_eq!(first["head_commit"], mirror["head_commit"]);

    land(&d, &[("b.txt", "dos\n")], "segundo");
    let next = out.path().join("next.bundle");
    let second = download(&d, Some(1), 1 << 20, &next);
    assert_eq!(second["tip"], 2);
    assert_eq!(second["base_commit"], mirror["head_commit"]);
    git(&clone, &["pull", "-q", next.to_str().unwrap(), "main"]);
    assert_eq!(git(&clone, &["rev-parse", "HEAD"]), second["head_commit"]);
    assert_eq!(git(&clone, &["rev-list", "--count", "HEAD"]), "2");

    let none = d.ok("git_bundle", json!({"project": "p", "base": 2}));
    assert_eq!(
        (none["size"].as_u64(), none["eof"].as_bool()),
        (Some(0), Some(true))
    );
    d.err("git_bundle", json!({"project": "p", "base": 3}));
}

#[test]
fn a_path_that_was_private_at_its_change_keeps_the_history_inside() {
    let d = Daemon::launch();
    let p = synthetic_project(&[("a.txt", "uno\n")]);
    d.import("p", p.path(), false);
    d.ok("git_bundle", json!({"project": "p"}));

    land(
        &d,
        &[
            ("jig.toml", "[export]\nprivate = [\"secreto/**\"]\n"),
            ("secreto/x.txt", "x\n"),
        ],
        "privado",
    );
    let refused = d.err("git_bundle", json!({"project": "p"}));
    assert_eq!(refused["details"]["reason"], "private_paths", "{refused}");

    land(
        &d,
        &[("jig.toml", "[export]\nprivate = []\n")],
        "sin reglas",
    );
    let still = d.err("git_bundle", json!({"project": "p"}));
    assert_eq!(still["details"]["reason"], "private_paths", "{still}");
    // What entered before is still downloadable.
    d.ok("git_bundle", json!({"project": "p", "tip": 1}));
}

#[test]
fn content_rules_added_after_a_bundle_was_built_apply_to_it() {
    let d = Daemon::launch();
    let p = synthetic_project(&[("plan.md", "un secreto\n")]);
    d.import("p", p.path(), false);
    d.ok("git_bundle", json!({"project": "p"}));
    write(d.home.path(), "export-scan/p.txt", "secreto\n");
    for args in [
        json!({"project": "p"}),
        json!({"project": "p", "tip": 1, "offset": 10}),
    ] {
        let refused = d.err("git_bundle", args);
        assert_eq!(refused["details"]["reason"], "private_content", "{refused}");
    }
}

#[test]
fn a_reader_that_stops_asking_holds_up_nobody() {
    let d = Daemon::launch();
    let p = synthetic_project(&[("a.txt", "uno\n")]);
    d.import("p", p.path(), false);
    let stalled = d.ok("git_bundle", json!({"project": "p", "length": 10}));
    assert_eq!(stalled["eof"], false);
    let out = tempfile::tempdir().unwrap();
    download(&d, None, 100, &out.path().join("otra.bundle"));
}

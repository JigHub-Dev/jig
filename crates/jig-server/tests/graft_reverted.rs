//! Content that was reverted does not come back by `graft` untested, with a folder or without one.

mod common;

use std::path::PathBuf;

use common::{Daemon, synthetic_project, write};
use serde_json::{Value, json};

/// Starts a folder on `trunk`, writes `bad.txt` and lands it.
fn land_bad(d: &Daemon, trunk: &str) {
    let started = d.ok(
        "start",
        json!({"project": "p", "trunk": trunk, "task": trunk, "agent": "a1"}),
    );
    let folder = started["folder"].as_str().unwrap().to_string();
    let path = PathBuf::from(started["path"].as_str().unwrap());
    write(&path, "bad.txt", "bad\n");
    d.ok(
        "land",
        json!({"folder": folder, "agent": "a1", "motive": "bad"}),
    );
    d.ok("release", json!({"folder": folder, "agent": "a1"}));
}

/// `v1@2` holds what principal reverted, and the project's tests fail with it.
fn reverted() -> (Daemon, tempfile::TempDir) {
    let d = Daemon::launch();
    let p = synthetic_project(&[
        ("a.txt", "uno\n"),
        ("jig.toml", "[commands]\ntest = \"test ! -e bad.txt\"\n"),
    ]);
    d.import("p", p.path(), false);
    d.ok(
        "trunk_create",
        json!({"project": "p", "name": "v1", "origin": "principal@1", "purpose": "prueba"}),
    );
    land_bad(&d, "v1");
    land_bad(&d, "principal");
    let of = d.tip("p");
    d.ok(
        "revert",
        json!({"project": "p", "tx": of, "motive": "rompe"}),
    );
    (d, p)
}

fn refused(e: &Value) {
    assert_eq!(e["code"], "CheckFailed", "{e}");
    assert_eq!(e["details"]["reason"], "reverted_content_needs_test", "{e}");
}

#[test]
fn a_graft_from_a_folder_tests_reverted_content() {
    let (d, _p) = reverted();
    let started = d.ok(
        "start",
        json!({"project": "p", "task": "graft", "agent": "a1"}),
    );
    let tip = d.tip("p");
    let e = d.err(
        "graft",
        json!({"folder": started["folder"], "agent": "a1", "source": "v1@2", "motive": "vuelve"}),
    );
    refused(&e);
    assert_eq!(d.tip("p"), tip);
}

#[test]
fn a_graft_without_a_folder_does_not_bring_it_back_untested() {
    let (d, _p) = reverted();
    let tip = d.tip("p");
    let e = d.err(
        "graft",
        json!({"project": "p", "source": "v1@2", "motive": "vuelve", "agent": "a1"}),
    );
    refused(&e);
    assert_eq!(d.tip("p"), tip);
}

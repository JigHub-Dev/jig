//! The content rules of `<home>/export-scan/<project>.txt` (see `exportscan`) on every way a project
//! is exported. Real `jigd`, real files, real Git.

mod common;

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use common::{Daemon, synthetic_project, wait_until, write};
use serde_json::{Value, json};

const TOML: &str = "[commands]\ntest = \"true\"\n[verify]\nenabled = true\npoll_ms = 50\n";

/// A project `p` whose `docs/plan.md` holds `text`, with no rule file yet.
fn setup(text: &str) -> (Daemon, tempfile::TempDir) {
    let d = Daemon::launch();
    let p = synthetic_project(&[("jig.toml", TOML), ("docs/plan.md", text)]);
    d.import("p", p.path(), true);
    (d, p)
}

fn forbid(d: &Daemon, word: &str) {
    write(d.home.path(), "export-scan/p.txt", &format!("{word}\n"));
}

fn land(d: &Daemon, rel: &str, text: &str, motive: &str) {
    let (folder, path) = d.start("p", "cambio", "a");
    write(&path, rel, text);
    d.ok(
        "land",
        json!({"folder": folder, "agent": "a", "motive": motive}),
    );
}

/// Runs `op` into a new directory, with `extra` added to its arguments.
fn run(d: &Daemon, op: &str, extra: Value) -> (Value, tempfile::TempDir) {
    let out = tempfile::tempdir().unwrap();
    let mut args = json!({"project": "p", "dest": out.path().join("out")});
    for (key, value) in extra.as_object().unwrap() {
        args[key] = value.clone();
    }
    (d.call(op, args), out)
}

fn refused(d: &Daemon, op: &str, extra: Value, what: &str) {
    let (r, out) = run(d, op, extra);
    assert_eq!(r["ok"], false, "{op}: {r}");
    assert_eq!(
        r["error"]["details"]["reason"], "private_content",
        "{op}: {r}"
    );
    let paths = r["error"]["details"]["paths"].to_string();
    assert!(paths.contains(what), "{op}: {r}");
    assert!(!out.path().join("out").exists(), "{op} wrote something");
}

fn passes(d: &Daemon, op: &str, extra: Value) {
    let (r, _out) = run(d, op, extra);
    assert_eq!(r["ok"], true, "{op}: {r}");
}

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

#[test]
fn export_and_git_export_are_refused_on_a_matching_rule() {
    let (d, _p) = setup("un Secreto\n");
    forbid(&d, "secreto");
    refused(&d, "export", json!({}), "docs/plan.md");
    refused(&d, "git_export", json!({}), "docs/plan.md");
}

#[test]
fn export_green_is_refused_on_a_matching_rule() {
    let (d, _p) = setup("un secreto\n");
    assert!(wait_until(Duration::from_secs(60), || {
        d.ok("verify_status", json!({"project": "p"}))["green"]["tx"] == 1
    }));
    forbid(&d, "secreto");
    let green = json!({"green": true, "level": "fast"});
    refused(&d, "export", green.clone(), "docs/plan.md");
    refused(&d, "git_export", green, "docs/plan.md");
}

#[test]
fn a_git_export_with_push_is_refused_and_the_remote_gets_nothing() {
    let (d, _p) = setup("un secreto\n");
    forbid(&d, "secreto");
    let remote = tempfile::tempdir().unwrap();
    git(remote.path(), &["init", "--quiet", "--bare"]);
    refused(
        &d,
        "git_export",
        json!({"push": remote.path()}),
        "docs/plan.md",
    );
    assert_eq!(git(remote.path(), &["for-each-ref"]), "");
}

#[test]
fn an_export_of_a_copy_keeps_the_rules_of_its_source() {
    let (d, _p) = setup("un secreto\n");
    forbid(&d, "secreto");
    d.ok("project_copy", json!({"project": "p", "as": "copia"}));
    refused(&d, "export", json!({"project": "copia"}), "docs/plan.md");
    refused(
        &d,
        "git_export",
        json!({"project": "copia"}),
        "docs/plan.md",
    );
}

#[test]
fn an_export_of_another_trunk_is_refused_on_the_same_rules() {
    let (d, _p) = setup("un secreto\n");
    d.ok(
        "trunk_create",
        json!({"project": "p", "name": "v1", "origin": "principal@1", "purpose": "x"}),
    );
    forbid(&d, "secreto");
    refused(&d, "export", json!({"trunk": "v1"}), "docs/plan.md");
}

#[test]
fn a_git_export_reads_the_older_contents_and_the_messages() {
    let (d, _p) = setup("un secreto\n");
    land(&d, "docs/plan.md", "limpio\n", "limpiar");
    forbid(&d, "secreto");
    passes(&d, "export", json!({}));
    refused(&d, "git_export", json!({}), "docs/plan.md en @1");
    forbid(&d, "reservado");
    land(&d, "docs/otro.md", "limpio\n", "sobre lo reservado");
    passes(&d, "export", json!({}));
    refused(&d, "git_export", json!({}), "@3");
}

#[test]
fn without_a_rules_file_nothing_is_checked_and_only_its_own_flag_skips_one() {
    let (d, _p) = setup("un secreto\n");
    write(d.home.path(), "export-scan/otro.txt", "secreto\n");
    passes(&d, "export", json!({}));
    passes(&d, "git_export", json!({}));
    forbid(&d, "secreto");
    refused(
        &d,
        "export",
        json!({"include_private": true}),
        "docs/plan.md",
    );
    refused(
        &d,
        "git_export",
        json!({"include_private": true}),
        "docs/plan.md",
    );
    let skip = json!({"skip_export_scan": true});
    let (r, _out) = run(&d, "export", skip.clone());
    assert_eq!(r["result"]["export_rules"]["skipped"], true, "{r}");
    passes(&d, "git_export", skip);
    let events = d
        .ok("events", json!({"project": "p", "after": 0}))
        .to_string();
    assert!(events.contains("export_scan_skipped"), "{events}");
    let remote = tempfile::tempdir().unwrap();
    git(remote.path(), &["init", "--quiet", "--bare"]);
    let (r, _out) = run(
        &d,
        "git_export",
        json!({"skip_export_scan": true, "push": remote.path()}),
    );
    assert_eq!(r["ok"], false, "{r}");
    assert_eq!(git(remote.path(), &["for-each-ref"]), "");
}

#[test]
fn a_copy_of_a_copy_keeps_the_rules_when_the_one_between_is_deleted() {
    let (d, _p) = setup("un secreto\n");
    forbid(&d, "secreto");
    d.ok("project_copy", json!({"project": "p", "as": "b"}));
    d.ok("project_copy", json!({"project": "b", "as": "c"}));
    // The copy is verified by itself: it cannot be deleted while that runs.
    let delete = || d.call("project_delete", json!({"project": "b", "confirm": "b"}));
    assert!(
        wait_until(Duration::from_secs(60), || delete()["ok"] == true),
        "b was never deleted"
    );
    refused(&d, "export", json!({"project": "c"}), "docs/plan.md");
}

#[test]
fn the_answer_names_the_rules_and_the_files_it_could_not_read() {
    let p = synthetic_project(&[("jig.toml", TOML)]);
    std::fs::write(p.path().join("datos.gz"), [0x1f, 0x8b, 0x08, 0x00, 0x00]).unwrap();
    let d = Daemon::launch();
    d.import("p", p.path(), true);
    let (r, _out) = run(&d, "export", json!({}));
    assert_eq!(r["result"]["export_rules"]["applied"], false, "{r}");
    forbid(&d, "secreto");
    for op in ["export", "git_export"] {
        let (r, _out) = run(&d, op, json!({}));
        let rules = &r["result"]["export_rules"];
        assert_eq!(rules["applied"], true, "{r}");
        assert_eq!(rules["unread"], json!(["datos.gz"]), "{r}");
        assert!(
            rules["files"][0].as_str().unwrap().ends_with("p.txt"),
            "{r}"
        );
    }
}

#[test]
fn utf16_contents_symlink_targets_and_marker_names_are_checked() {
    let p = synthetic_project(&[("jig.toml", TOML)]);
    let mut wide = vec![0xff, 0xfe];
    wide.extend("un Secreto".encode_utf16().flat_map(u16::to_le_bytes));
    std::fs::write(p.path().join("ancho.txt"), wide).unwrap();
    std::os::unix::fs::symlink("reservado/x", p.path().join("enlace")).unwrap();
    let d = Daemon::launch();
    d.import("p", p.path(), true);
    forbid(&d, "secreto");
    refused(&d, "export", json!({}), "ancho.txt");
    forbid(&d, "reservado");
    refused(&d, "export", json!({}), "enlace");
    d.ok(
        "mark_create",
        json!({"project": "p", "name": "antes-zorro", "kind": "fixed", "tx": 1, "reason": "x", "agent": "a"}),
    );
    forbid(&d, "zorro");
    refused(&d, "git_export", json!({}), "antes-zorro");
}

#[test]
fn a_co_author_address_in_the_history_needs_an_exception() {
    let (d, _p) = setup("limpio\n");
    let mail = concat!("noreply", "@", "anthropic.com");
    land(
        &d,
        "docs/plan.md",
        "otro\n",
        &format!("cambio\n\nCo-Authored-By: Claude <{mail}>"),
    );
    forbid(&d, "secreto");
    refused(&d, "git_export", json!({}), "@2");
    write(
        d.home.path(),
        "export-scan/p.txt",
        &format!("secreto\n+{mail}\n"),
    );
    passes(&d, "git_export", json!({}));
}

#[test]
fn a_restored_backup_still_refuses_the_export() {
    let (mut d, _p) = setup("un secreto\n");
    forbid(&d, "secreto");
    let dest = tempfile::tempdir().unwrap();
    let report = jig_store::backup(
        d.home.path(),
        dest.path(),
        &jig_store::BackupOptions::default(),
    )
    .unwrap();
    let restored = tempfile::Builder::new().prefix("h").tempdir().unwrap();
    jig_store::restore(
        &report.dir,
        restored.path(),
        &jig_store::RestoreOptions::default(),
    )
    .unwrap();
    d.stop();
    d.home = restored;
    d.restart();
    refused(&d, "export", json!({}), "docs/plan.md");
}

#[test]
fn a_mirror_made_before_the_rules_is_not_pushed() {
    let (d, _p) = setup("un secreto\n");
    let out = tempfile::tempdir().unwrap();
    let mirror = out.path().join("espejo");
    d.ok("git_export", json!({"project": "p", "dest": mirror}));
    forbid(&d, "secreto");
    let remote = tempfile::tempdir().unwrap();
    git(remote.path(), &["init", "--quiet", "--bare"]);
    let r = d.call(
        "git_export",
        json!({"project": "p", "dest": mirror, "push": remote.path()}),
    );
    assert_eq!(r["error"]["details"]["reason"], "private_content", "{r}");
    assert_eq!(git(remote.path(), &["for-each-ref"]), "");
}

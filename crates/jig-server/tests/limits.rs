//! The most a short field holds: a request over it is refused, and what comes from Git history
//! enters cut and marked. The Git tests are skipped (with a notice) when `git` is missing.

mod common;

use std::path::Path;
use std::process::Command;

use common::{Daemon, synthetic_project, write};
use serde_json::{Value, json};

fn has_git() -> bool {
    let found = Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !found {
        eprintln!("AVISO: git no está instalado; se saltan las pruebas de límites con git");
    }
    found
}

fn git(dir: &Path, args: &[&str]) -> String {
    let o = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Ana")
        .env("GIT_AUTHOR_EMAIL", "ana@example.com")
        .env("GIT_COMMITTER_NAME", "Ana")
        .env("GIT_COMMITTER_EMAIL", "ana@example.com")
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

#[test]
fn every_entry_route_refuses_an_over_long_agent_and_task() {
    let d = Daemon::launch();
    let long = "a".repeat(300);
    let refused = |op: &str, key: &str, limit: u64| {
        // One over the limit, and never less than the 300 of the names.
        let length = 300.max(limit + 1);
        let mut args = json!({"project": "demo", "folder": "demo-01"});
        args[key] = json!("a".repeat(length as usize));
        if op == "land files" {
            args["files"] = json!([{"path": "a.txt", "content": "a"}]);
        }
        let error = d.err(op.split(' ').next().unwrap(), args);
        assert_eq!(error["code"], "InvalidArgument", "{op} {key}: {error}");
        let details = &error["details"];
        assert_eq!(details["reason"], "field_too_long", "{op} {key}: {error}");
        assert_eq!(details["field"], key, "{op} {key}: {error}");
        assert_eq!(details["limit"], limit, "{op} {key}: {error}");
        assert_eq!(details["length"], length, "{op} {key}: {error}");
    };
    for op in [
        "start",
        "land",
        "land files",
        "graft",
        "revert",
        "approve",
        "note",
        "presence",
    ] {
        refused(op, "agent", 64);
        refused(op, "task", 200);
    }
    refused("child", "agent_path", 64);
    refused("child", "agent_parent", 64);
    refused("child", "subtask", 200);
    refused("land", "as", 64);
    refused("land", "motive", 500);
    refused("land", "author", 128);
    refused("land", "human", 128);
    refused("reject", "reason", 500);
    refused("mark_move", "by", 64);
    let error = d.err(
        "start",
        json!({"project": "demo", "task": "t", "agent": long}),
    );
    assert_eq!(
        error["message"],
        "el nombre de agente tiene 300 caracteres; el máximo es 64"
    );
}

/// A commit whose trailers are far over every limit.
fn huge_message() -> String {
    format!(
        "enorme\n\nJig-Task: {}\nJig-Agent: {}\n",
        "t".repeat(1_000),
        "ñ".repeat(10_000)
    )
}

fn assert_cut(d: &Daemon, project: &str, tx: u64, fields: &[&str]) {
    let shown: Value = d.ok("show", json!({"project": project, "tx": tx}));
    assert_eq!(shown["agent"], "ñ".repeat(64), "{shown}");
    let cuts = shown["server_saw"]["truncated"].as_array().unwrap();
    for field in fields {
        assert!(
            cuts.iter().any(|c| c["field"] == *field),
            "{field}: {shown}"
        );
    }
    assert!(
        cuts.iter()
            .any(|c| c["field"] == "agent" && c["length"] == 10_000),
        "{shown}"
    );
}

#[test]
fn an_import_and_a_push_cut_a_huge_agent_trailer_and_mark_it() {
    if !has_git() {
        return;
    }
    let d = Daemon::launch();
    let scratch = tempfile::tempdir().unwrap();
    let source = scratch.path().join("s");
    std::fs::create_dir(&source).unwrap();
    git(&source, &["init", "-q", "-b", "main"]);
    write(&source, "a.txt", "uno\n");
    git(&source, &["add", "-A"]);
    git(&source, &["commit", "-q", "-m", &huge_message()]);
    d.ok(
        "git_import",
        json!({"project": "imported", "repo": source, "history": true}),
    );
    assert_cut(&d, "imported", 1, &["agent", "task"]);

    let project = synthetic_project(&[("a.txt", "uno\n")]);
    d.import("pushed", project.path(), false);
    let mirror = d.ok("git_mirror", json!({"project": "pushed", "sync": true}));
    let repo = scratch.path().join("c");
    git(
        scratch.path(),
        &[
            "clone",
            "-q",
            mirror["path"].as_str().unwrap(),
            repo.to_str().unwrap(),
        ],
    );
    write(&repo, "nuevo.txt", "n\n");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", &huge_message()]);
    let sha = git(&repo, &["rev-parse", "HEAD"]);
    let pushed = d.ok(
        "git_push",
        json!({"project": "pushed", "gitdir": repo.join(".git"), "sha": sha, "base": mirror["head_commit"]}),
    );
    assert_eq!(pushed["same_head"], true, "{pushed}");
    assert_cut(&d, "pushed", 2, &["agent"]);
}

#[test]
fn cutting_a_name_cannot_make_it_the_daemons() {
    if !has_git() {
        return;
    }
    let d = Daemon::launch();
    let scratch = tempfile::tempdir().unwrap();
    let source = scratch.path().join("s");
    std::fs::create_dir(&source).unwrap();
    git(&source, &["init", "-q", "-b", "main"]);
    write(&source, "a.txt", "uno\n");
    git(&source, &["add", "-A"]);
    // `jigdx` as it reads; its first 64 characters read `jigd`.
    let name = format!("jigd{}x", "\u{200b}".repeat(60));
    let message = format!("m\n\nJig-Agent: {name}\n");
    git(&source, &["commit", "-q", "-m", &message]);
    d.ok(
        "git_import",
        json!({"project": "imported", "repo": source, "history": true}),
    );
    let shown = d.ok("show", json!({"project": "imported", "tx": 1}));
    assert_eq!(shown["agent"], "git", "{shown}");
}

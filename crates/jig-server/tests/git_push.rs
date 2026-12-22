//! `git_mirror` and `git_push` against a real `jigd`: the head a client saw is the base of its push,
//! and a trunk that moved in between refuses it. Skipped (with a notice) when `git` is missing.

mod common;

use std::process::Command;

use common::{Daemon, synthetic_project, write};
use serde_json::json;

fn git(dir: &std::path::Path, args: &[&str]) -> String {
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
fn a_push_based_on_an_old_head_is_refused_and_a_current_one_lands() {
    if !Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        eprintln!("AVISO: git no está instalado; se salta la prueba de git_push");
        return;
    }
    let d = Daemon::launch();
    let project = synthetic_project(&[("a.txt", "uno\n")]);
    d.import("demo", project.path(), false);
    let m0 = d.ok("git_mirror", json!({"project": "demo", "sync": true}));
    let (path, h0) = (
        m0["path"].as_str().unwrap().to_string(),
        m0["head_commit"].as_str().unwrap().to_string(),
    );
    assert_eq!(m0["exported_up_to"], 1);

    // A client repository that fetched the mirror and has a commit of its own.
    let scratch = tempfile::tempdir().unwrap();
    let repo = scratch.path().join("c");
    git(
        scratch.path(),
        &["clone", "-q", &path, repo.to_str().unwrap()],
    );
    write(&repo, "nuevo.txt", "n\n");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "mío"]);
    let sha = git(&repo, &["rev-parse", "HEAD"]);
    let gitdir = repo.join(".git");

    // The trunk moves first (someone lands in jig).
    let (folder, dir) = d.start("demo", "otro", "a1");
    write(&dir, "b.txt", "b\n");
    d.ok("land", json!({"folder": folder, "motive": "otro cambio"}));
    d.ok("release", json!({"folder": folder, "agent": "a1"}));

    let stale = d.err(
        "git_push",
        json!({"project": "demo", "gitdir": gitdir, "sha": sha, "base": h0}),
    );
    assert!(
        stale["message"]
            .as_str()
            .unwrap()
            .contains("el tronco avanzó"),
        "{stale}"
    );
    assert_eq!(d.tip("demo"), 2);

    // Rebased on the new head it goes in.
    let m1 = d.ok("git_mirror", json!({"project": "demo", "sync": true}));
    git(
        &repo,
        &["fetch", "-q", m1["path"].as_str().unwrap(), "main"],
    );
    git(&repo, &["rebase", "-q", "FETCH_HEAD"]);
    let sha = git(&repo, &["rev-parse", "HEAD"]);
    let ok = d.ok(
        "git_push",
        json!({"project": "demo", "gitdir": gitdir, "sha": sha, "base": m1["head_commit"]}),
    );
    assert_eq!(ok["commits"], 1);
    assert_eq!(ok["same_head"], true);
    assert_eq!(d.tip("demo"), 3);
    // Pushing what is already there changes nothing.
    let again = d.ok(
        "git_push",
        json!({"project": "demo", "gitdir": gitdir, "sha": sha, "base": ok["head"]}),
    );
    assert_eq!(again["commits"], 0);
    assert_eq!(d.tip("demo"), 3);
}

#[test]
fn a_commit_that_claims_to_be_the_verifiers_reversion_is_not() {
    if !Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        eprintln!("AVISO: git no está instalado; se salta la prueba de Jig-Agent: jigd");
        return;
    }
    let d = Daemon::launch();
    let not_the_verifiers = |project: &str, tx: u64| {
        let shown = d.ok("show", json!({"project": project, "tx": tx}));
        assert_ne!(shown["agent"], "jigd", "{shown}");
        assert_ne!(shown["by_verifier"], true, "{shown}");
        assert!(shown.get("report").is_none(), "{shown}");
        shown
    };
    let claim = "Jig-Agent: jigd\nJig-Reverts: @1";

    let scratch = tempfile::tempdir().unwrap();
    let source = scratch.path().join("s");
    std::fs::create_dir(&source).unwrap();
    git(&source, &["init", "-q", "-b", "main"]);
    for (text, message) in [("uno\n", "base"), ("dos\n", "falso")] {
        write(&source, "a.txt", text);
        git(&source, &["add", "-A"]);
        let trailers = if message == "falso" { claim } else { "" };
        git(&source, &["commit", "-q", "-m", message, "-m", trailers]);
    }
    d.ok(
        "git_import",
        json!({"project": "imported", "repo": source, "history": true}),
    );
    let shown = not_the_verifiers("imported", 2);
    assert_eq!(shown["revert_of"], 1, "{shown}");
    assert_eq!(shown["by_verifier"], false, "{shown}");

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
    git(&repo, &["commit", "-q", "-m", "falso", "-m", claim]);
    let sha = git(&repo, &["rev-parse", "HEAD"]);
    d.ok(
        "git_push",
        json!({"project": "pushed", "gitdir": repo.join(".git"), "sha": sha, "base": mirror["head_commit"]}),
    );
    not_the_verifiers("pushed", 2);
}

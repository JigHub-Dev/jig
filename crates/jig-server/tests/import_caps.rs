//! The bounds of what `git_import` and `git_push` take in. Skipped (with a notice) when `git` is
//! missing.

mod common;

use std::path::Path;
use std::process::Command;

use common::{Daemon, synthetic_project, write};
use serde_json::{Value, json};

fn git_available() -> bool {
    let there = Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !there {
        eprintln!("AVISO: git no está instalado; se salta la prueba de topes");
    }
    there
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

fn daemon(intake: &str) -> Daemon {
    let mut d = Daemon::launch();
    d.stop();
    write(d.home.path(), "jigd.toml", &format!("[intake]\n{intake}\n"));
    d.restart();
    d
}

fn repository(files: &[&str]) -> tempfile::TempDir {
    let repo = tempfile::tempdir().unwrap();
    git(repo.path(), &["init", "-q", "-b", "main"]);
    for file in files {
        write(repo.path(), file, file);
        git(repo.path(), &["add", "-A"]);
        git(repo.path(), &["commit", "-q", "-m", file]);
    }
    repo
}

fn refused(d: &Daemon, repo: &Path) -> Value {
    d.err("git_import", json!({"project": "g", "repo": repo}))
}

#[test]
fn an_import_over_the_entries_of_a_commit_is_refused() {
    if !git_available() {
        return;
    }
    let d = daemon("entries_per_commit = 2");
    let repo = repository(&["a", "b", "c"]);
    let e = refused(&d, repo.path());
    assert_eq!(e["details"]["reason"], "too_many_entries", "{e}");
}

#[test]
fn an_import_over_the_changes_of_all_its_commits_is_refused() {
    if !git_available() {
        return;
    }
    let d = daemon("changes_per_import = 2");
    let repo = repository(&["a", "b", "c"]);
    let e = refused(&d, repo.path());
    assert_eq!(e["details"]["reason"], "too_many_changes_total", "{e}");
}

#[test]
fn unchanged_entries_do_not_count_toward_the_total_of_an_import() {
    if !git_available() {
        return;
    }
    // Three commits change one entry each, though their trees hold six together.
    let d = daemon("changes_per_import = 3");
    let repo = repository(&["a", "b", "c"]);
    d.ok("git_import", json!({"project": "g", "repo": repo.path()}));
    assert_eq!(d.tip("g"), 3);
}

#[test]
fn an_import_with_ignore_rules_over_their_budget_is_refused() {
    if !git_available() {
        return;
    }
    let d = Daemon::launch();
    let repo = repository(&["a"]);
    write(repo.path(), ".jigignore", &"p\n".repeat(5_001));
    git(repo.path(), &["add", "-A"]);
    git(repo.path(), &["commit", "-q", "-m", "reglas"]);
    let e = refused(&d, repo.path());
    assert_eq!(e["details"]["reason"], "ignore_rules_over_budget", "{e}");
}

#[test]
fn an_import_past_its_deadline_is_refused() {
    if !git_available() {
        return;
    }
    let d = daemon("import_timeout_s = 0");
    let repo = repository(&["a"]);
    let e = refused(&d, repo.path());
    assert_eq!(e["details"]["reason"], "git_limit", "{e}");
    assert_eq!(e["details"]["limit"], "time", "{e}");
}

#[test]
fn an_imported_message_over_the_cap_is_cut_and_recorded() {
    if !git_available() {
        return;
    }
    let d = Daemon::launch();
    let repo = repository(&["a"]);
    let message = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(message.path(), "m".repeat((1 << 20) + 10)).unwrap();
    write(repo.path(), "b", "b");
    git(repo.path(), &["add", "-A"]);
    let file = message.path().to_str().unwrap();
    git(repo.path(), &["commit", "-q", "-F", file]);
    d.ok("git_import", json!({"project": "g", "repo": repo.path()}));
    assert_eq!(d.tip("g"), 2);
    let shown = d.ok("show", json!({"project": "g", "tx": 2}));
    assert!(shown.to_string().contains("\"message\""), "{shown}");
}

/// A project and a clone of its mirror with `commits` commits of its own: `(clone, sha, base)`.
fn to_push(d: &Daemon, messages: &[&str]) -> (tempfile::TempDir, String, String) {
    let project = synthetic_project(&[("a.txt", "uno\n")]);
    d.import("demo", project.path(), false);
    let mirror = d.ok("git_mirror", json!({"project": "demo", "sync": true}));
    let scratch = tempfile::tempdir().unwrap();
    let repo = scratch.path().join("c");
    let path = mirror["path"].as_str().unwrap();
    let to = repo.to_str().unwrap();
    git(scratch.path(), &["clone", "-q", path, to]);
    for (i, message) in messages.iter().enumerate() {
        let text = scratch.path().join("message");
        std::fs::write(&text, message).unwrap();
        write(&repo, &format!("n{i}.txt"), "n\n");
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-F", text.to_str().unwrap()]);
    }
    let sha = git(&repo, &["rev-parse", "HEAD"]);
    let base = mirror["head_commit"].as_str().unwrap().to_string();
    (scratch, sha, base)
}

fn refused_push(d: &Daemon, messages: &[&str]) -> Value {
    let (scratch, sha, base) = to_push(d, messages);
    let gitdir = scratch.path().join("c").join(".git");
    let e = d.err(
        "git_push",
        json!({"project": "demo", "gitdir": gitdir, "sha": sha, "base": base}),
    );
    assert_eq!(d.tip("demo"), 1);
    e
}

#[test]
fn a_push_of_too_many_commits_is_refused_whole() {
    if !git_available() {
        return;
    }
    let d = daemon("push_commits = 1");
    let e = refused_push(&d, &["uno", "dos"]);
    assert_eq!(e["details"]["reason"], "too_many_commits", "{e}");
}

#[test]
fn a_push_with_a_message_over_the_cap_is_refused() {
    if !git_available() {
        return;
    }
    let d = Daemon::launch();
    let long = "m".repeat((1 << 20) + 10);
    let e = refused_push(&d, &[long.as_str()]);
    assert_eq!(e["details"]["reason"], "message_too_long", "{e}");
}

#[test]
fn a_push_over_the_entry_cap_is_refused() {
    if !git_available() {
        return;
    }
    // The import of the project itself is not a history: the total does not reach it.
    let d = daemon("changes_per_import = 0");
    let e = refused_push(&d, &["uno"]);
    assert_eq!(e["details"]["reason"], "too_many_changes_total", "{e}");
}

#[test]
fn a_push_that_would_pass_the_quota_through_manifests_is_refused() {
    if !git_available() {
        return;
    }
    let d = Daemon::launch();
    // Deletions bring no content: the manifest is all the push would store.
    let (scratch, _, base) = to_push(&d, &[]);
    let repo = scratch.path().join("c");
    git(&repo, &["rm", "-q", "a.txt"]);
    git(&repo, &["commit", "-q", "-m", "borra"]);
    let sha = git(&repo, &["rev-parse", "HEAD"]);
    let used = d.ok("usage", json!({"project": "demo"}))["bytes"]
        .as_u64()
        .unwrap();
    d.ok(
        "project_quota",
        json!({"project": "demo", "quota_bytes": used + 16}),
    );
    let e = d.err(
        "git_push",
        json!({"project": "demo", "gitdir": repo.join(".git"), "sha": sha, "base": base}),
    );
    assert_eq!(e["code"], "QuotaExceeded", "{e}");
    assert!(e["message"].as_str().unwrap().contains("no entró"), "{e}");
    assert_eq!(d.tip("demo"), 1);
}

#[test]
fn submodules_do_not_make_room_under_the_entry_cap() {
    if !git_available() {
        return;
    }
    let d = daemon("entries_per_commit = 1");
    let project = tempfile::tempdir().unwrap();
    write(project.path(), "a.txt", "uno\n");
    d.import("demo", project.path(), false);
    let mirror = d.ok("git_mirror", json!({"project": "demo", "sync": true}));
    let scratch = tempfile::tempdir().unwrap();
    let repo = scratch.path().join("c");
    let to = repo.to_str().unwrap();
    let path = mirror["path"].as_str().unwrap();
    git(scratch.path(), &["clone", "-q", path, to]);
    let sub = format!("160000,{},sub", "1".repeat(40));
    git(&repo, &["update-index", "--add", "--cacheinfo", &sub]);
    git(&repo, &["commit", "-q", "-m", "submódulo"]);
    // Removing it frees nothing: the file that comes with it is a second entry.
    git(&repo, &["update-index", "--force-remove", "sub"]);
    write(&repo, "b.txt", "b\n");
    git(&repo, &["add", "b.txt"]);
    git(&repo, &["commit", "-q", "-m", "cambia"]);
    let sha = git(&repo, &["rev-parse", "HEAD"]);
    let e = d.err(
        "git_push",
        json!({"project": "demo", "gitdir": repo.join(".git"), "sha": sha, "base": mirror["head_commit"]}),
    );
    assert_eq!(e["details"]["reason"], "too_many_entries", "{e}");
    assert_eq!(d.tip("demo"), 1);
}

#[test]
fn a_push_with_an_identity_over_its_limits_is_refused() {
    if !git_available() {
        return;
    }
    let d = Daemon::launch();
    let (scratch, _, base) = to_push(&d, &[]);
    let repo = scratch.path().join("c");
    let author = format!("{} <a@example.com>", "n".repeat(300));
    write(&repo, "n.txt", "n\n");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "largo", "--author", &author]);
    let sha = git(&repo, &["rev-parse", "HEAD"]);
    let e = d.err(
        "git_push",
        json!({"project": "demo", "gitdir": repo.join(".git"), "sha": sha, "base": base}),
    );
    assert_eq!(e["details"]["reason"], "identity_too_long", "{e}");
    assert_eq!(d.tip("demo"), 1);
}

#[test]
fn a_folder_import_over_the_entry_cap_is_refused() {
    let d = daemon("entries_per_commit = 1");
    let project = tempfile::tempdir().unwrap();
    write(project.path(), "a", "a");
    write(project.path(), "b", "b");
    let e = d.err("import", json!({"project": "demo", "dir": project.path()}));
    assert_eq!(e["details"]["reason"], "too_many_entries", "{e}");
}

#[test]
fn two_lands_that_fit_alone_cannot_pass_the_rule_budget_together() {
    let d = Daemon::launch();
    let project = synthetic_project(&[("a.txt", "uno\n")]);
    d.import("demo", project.path(), false);
    let (first, one) = d.start("demo", "uno", "a1");
    let (second, two) = d.start("demo", "dos", "a2");
    // 60 KiB of one comment each: under the cap of a file.
    let rules = format!("#{}\n", "x".repeat(60 * 1024));
    for i in 0..3 {
        write(&one, &format!("a{i}/.gitignore"), &rules);
    }
    for i in 0..2 {
        write(&two, &format!("b{i}/.gitignore"), &rules);
    }
    d.ok("land", json!({"folder": first, "motive": "uno"}));
    let e = d.err("land", json!({"folder": second, "motive": "dos"}));
    assert_eq!(e["details"]["reason"], "ignore_rules_over_budget", "{e}");
    assert_eq!(d.tip("demo"), 2);
}

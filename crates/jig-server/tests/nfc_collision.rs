//! Two paths of an outside source that are one path once normalized to NFC: every way in refuses
//! them, naming both, instead of keeping one.

mod common;

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use common::Daemon;
use jig_types::Hash;
use serde_json::{Value, json};

const NFC: &str = "\u{e9}.txt";
const NFD: &str = "e\u{301}.txt";

fn git_in(dir: &Path, args: &[&str], input: &str) -> String {
    let mut child = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "core.precomposeunicode=false"])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Ana")
        .env("GIT_AUTHOR_EMAIL", "ana@example.com")
        .env("GIT_COMMITTER_NAME", "Ana")
        .env("GIT_COMMITTER_EMAIL", "ana@example.com")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let o = child.wait_with_output().unwrap();
    assert!(
        o.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

/// A repository whose commits are written to the index, so that the disk of the test decides nothing.
struct Repo(tempfile::TempDir);

impl Repo {
    fn new() -> Repo {
        let dir = tempfile::tempdir().unwrap();
        git_in(dir.path(), &["init", "-q", "-b", "main"], "");
        Repo(dir)
    }

    fn git(&self, args: &[&str]) -> String {
        git_in(self.0.path(), args, "")
    }

    /// Commits `add` and removes `drop` on top of what the index holds.
    fn commit(&self, add: &[&str], drop: &[&str]) -> String {
        for path in drop {
            self.git(&["update-index", "--force-remove", path]);
        }
        for path in add {
            let text = format!("{}\n", path.escape_unicode());
            let blob = git_in(self.0.path(), &["hash-object", "-w", "--stdin"], &text);
            let entry = format!("100644,{blob},{path}");
            self.git(&["update-index", "--add", "--cacheinfo", &entry]);
        }
        self.git(&["commit", "-q", "--allow-empty", "-m", "c"]);
        self.git(&["rev-parse", "HEAD"])
    }

    fn path(&self) -> &Path {
        self.0.path()
    }

    fn upload(&self, d: &Daemon, project: &str, range: &str, new: bool) -> Value {
        let out = tempfile::tempdir().unwrap();
        let file = out.path().join("b");
        self.git(&["bundle", "create", "-q", file.to_str().unwrap(), range]);
        let bytes = std::fs::read(file).unwrap();
        let hash = Hash::of(&bytes).to_hex();
        d.ok(
            "git_bundle_put",
            json!({"project": project, "hash": hash, "offset": 0, "new": new,
                   "data": STANDARD.encode(&bytes), "last": true}),
        );
        d.call_with_id(
            "",
            "git_bundle_apply",
            json!({"project": project, "hash": hash, "new": new}),
        )
    }
}

fn names_both(error: &Value) {
    assert_eq!(error["code"], "CaseCollision", "{error}");
    assert_eq!(
        error["details"]["reason"], "unicode_normalization",
        "{error}"
    );
    let mut paths: Vec<&str> = error["details"]["paths"]
        .as_array()
        .unwrap_or_else(|| panic!("{error}"))
        .iter()
        .filter_map(Value::as_str)
        .collect();
    paths.sort_unstable();
    assert_eq!(paths, [NFD, NFC], "{error}");
    let message = error["message"].as_str().unwrap();
    assert!(
        message.contains("NFC") && message.contains("NFD"),
        "{error}"
    );
}

#[test]
fn git_import_refuses_the_pair_in_the_snapshot_and_in_history() {
    let d = Daemon::launch();
    let tip = Repo::new();
    tip.commit(&[NFC, NFD], &[]);
    // Only in an old commit: the tip is clean.
    let old = Repo::new();
    old.commit(&[NFC, NFD], &[]);
    old.commit(&[], &[NFD]);
    for (repo, history) in [(&tip, false), (&tip, true), (&old, true)] {
        let args = json!({"project": "p", "repo": repo.path(), "history": history});
        names_both(&d.err("git_import", args));
        d.err("project_info", json!({"project": "p"}));
    }
    // The name is free and the source without the pair enters.
    tip.commit(&[], &[NFD]);
    let args = json!({"project": "p", "repo": tip.path(), "history": false});
    assert_eq!(d.ok("git_import", args)["files"], 1);
}

#[test]
fn changing_the_form_of_a_name_in_one_commit_is_not_a_pair() {
    let d = Daemon::launch();
    let repo = Repo::new();
    repo.commit(&[NFC], &[]);
    repo.commit(&[NFD], &[NFC]);
    let made = d.ok("git_import", json!({"project": "p", "repo": repo.path()}));
    assert_eq!(made["files"], 1, "{made}");
}

#[test]
fn an_uploaded_new_project_with_the_pair_is_refused_and_frees_the_upload() {
    let d = Daemon::launch();
    let repo = Repo::new();
    repo.commit(&[NFC], &[]);
    repo.commit(&[NFD], &[]);
    let reply = repo.upload(&d, "p", "main", true);
    names_both(&reply["error"]);
    d.err("project_info", json!({"project": "p"}));

    let good = Repo::new();
    good.commit(&[NFC], &[]);
    let made = good.upload(&d, "q", "main", true);
    assert_eq!(made["result"]["tx"], 1, "{made}");
}

#[test]
fn an_upload_that_brings_the_pair_to_a_project_enters_nothing() {
    let d = Daemon::launch();
    let repo = Repo::new();
    let first = repo.commit(&[NFC], &[]);
    let made = repo.upload(&d, "p", "main", true);
    assert_eq!(made["result"]["tx"], 1, "{made}");

    repo.commit(&["b.txt"], &[]);
    repo.commit(&[NFD], &[]);
    let reply = repo.upload(&d, "p", &format!("{first}..main"), false);
    names_both(&reply["error"]);
    assert_eq!(d.ok("log", json!({"project": "p"}))["tip"], 1);

    repo.git(&["reset", "-q", "--mixed", "HEAD~1"]);
    let reply = repo.upload(&d, "p", &format!("{first}..main"), false);
    assert_eq!(reply["result"]["tx"], 2, "{reply}");
}

/// Only where the disk keeps both spellings.
#[cfg(target_os = "linux")]
#[test]
fn a_folder_import_refuses_the_pair() {
    let d = Daemon::launch();
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("sub")).unwrap();
    std::fs::write(dir.path().join("sub").join(NFC), "uno\n").unwrap();
    std::fs::write(dir.path().join("sub").join(NFD), "dos\n").unwrap();
    let args = json!({"project": "p", "dir": dir.path()});
    let error = d.err("import", args.clone());
    assert_eq!(error["code"], "CaseCollision", "{error}");
    let paths = error["details"]["paths"].to_string();
    assert!(
        paths.contains(&format!("sub/{NFC}")) && paths.contains(&format!("sub/{NFD}")),
        "{error}"
    );
    d.err("project_info", json!({"project": "p"}));

    std::fs::remove_file(dir.path().join("sub").join(NFD)).unwrap();
    assert_eq!(d.ok("import", args)["files"], 1);
}

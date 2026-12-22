//! D78, what the release battery was missing: the other ways in, a tree that already holds the
//! names, a nested rename resumed by the server, two versions in the folders that are nobody's, and
//! a folder update that fails after the change entered.

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use common::{Daemon, synthetic_project, wait_until, write};
use jig_store::Store;
use jig_types::{Entry, Hash, RelPath, TxId, TxKind};
use serde_json::{Value, json};

const RESERVED: &str = "x/.d.jig-rename-1/f.txt";

fn start(files: &[(&str, &str)]) -> (Daemon, String, PathBuf) {
    let project = synthetic_project(files);
    let d = Daemon::launch();
    d.import("p", project.path(), false);
    let (a, path) = d.start("p", "mine", "a1");
    (d, a, path)
}

fn folds(d: &Daemon) -> bool {
    jig_fs::folds_names(d.home.path()).unwrap()
}

fn temporary(key: &str) -> String {
    format!(".jr-{}", &Hash::of(key.as_bytes()).to_hex()[..16])
}

fn put(at: &Path, rel: &str, content: &str) {
    let path = at.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

fn text(at: &Path) -> String {
    std::fs::read_to_string(at).unwrap()
}

fn names_in(at: &Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(at)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    out.sort();
    out
}

/// A case-only rename as a person makes it, in two steps.
fn rename_case(at: &Path, from: &str, to: &str) {
    std::fs::rename(at.join(from), at.join("tmp-y")).unwrap();
    std::fs::rename(at.join("tmp-y"), at.join(to)).unwrap();
}

/// Whether the answer of a `land` says the folder could not take the trunk.
fn not_updated(result: &Value) -> bool {
    result["warnings"]
        .as_array()
        .is_some_and(|w| w.iter().any(|w| w["code"] == "folder_not_updated"))
}

fn land_files(d: &Daemon, files: Value) -> Value {
    let r = d.call(
        "land",
        json!({"project": "p", "agent": "a2", "motive": "m", "files": files}),
    );
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["result"]["landed"], true, "{r}");
    r["result"].clone()
}

fn in_trunk(d: &Daemon, path: &str) -> bool {
    d.call("cat", json!({"project": "p", "path": path}))["ok"] == true
}

fn draft(d: &Daemon, folder: &str) -> Value {
    d.ok("diff", json!({"folder": folder}))["files"].clone()
}

fn cards(d: &Daemon) -> PathBuf {
    d.home.path().join("projects/p/folders")
}

fn card(d: &Daemon, id: &str) -> Value {
    serde_json::from_slice(&std::fs::read(cards(d).join(format!("{id}.json"))).unwrap()).unwrap()
}

/// Writes down the rename `old` to `new` under `parent`, as the server does before making it.
fn write_down(d: &Daemon, id: &str, parent: &str, old: &str, new: &str) {
    let record = serde_json::to_vec(&[parent, old, new]).unwrap();
    std::fs::write(cards(d).join(format!("{id}.rename")), record).unwrap();
}

/// No folder of the project is left with a task.
fn assert_none_busy(d: &Daemon) {
    let list = d.ok("folders", json!({"project": "p"}));
    let busy = list["folders"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f["state"] == "busy");
    assert!(!busy, "{list}");
}

fn verify(d: &Daemon) {
    d.ok("verify_now", json!({"project": "p"}));
    let mut last = Value::Null;
    let green = wait_until(Duration::from_secs(60), || {
        last = d.ok("verify_status", json!({"project": "p"}));
        last["green"]["tx"] == last["tip"]
    });
    assert!(green, "{last}");
}

fn git_missing() -> bool {
    let there = Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !there {
        eprintln!("AVISO: git no está instalado; se salta la prueba");
    }
    !there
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

/// A clone of the mirror of `p`, and the commit it stands on.
fn clone(d: &Daemon, scratch: &Path) -> (PathBuf, String) {
    let mirror = d.ok("git_mirror", json!({"project": "p", "sync": true}));
    let repo = scratch.join("c");
    git(
        scratch,
        &[
            "clone",
            "-q",
            mirror["path"].as_str().unwrap(),
            repo.to_str().unwrap(),
        ],
    );
    (repo, mirror["head_commit"].as_str().unwrap().to_string())
}

/// Commits what `repo` holds and pushes it.
fn push(d: &Daemon, repo: &Path, base: &str) -> Value {
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-q", "-m", "mío"]);
    let sha = git(repo, &["rev-parse", "HEAD"]);
    d.call(
        "git_push",
        json!({"project": "p", "gitdir": repo.join(".git"), "sha": sha, "base": base}),
    )
}

#[test]
fn git_push_refuses_a_reserved_name() {
    if git_missing() {
        return;
    }
    let (d, a, _) = start(&[("readme.txt", "r\n")]);
    d.ok("release", json!({"folder": a, "agent": "a1"}));
    let scratch = tempfile::tempdir().unwrap();
    let (repo, base) = clone(&d, scratch.path());
    let tip = d.tip("p");
    write(&repo, RESERVED, "2\n");
    let r = push(&d, &repo, &base);
    assert_eq!(r["ok"], false, "{r}");
    assert!(r["error"]["message"].to_string().contains("reserva"), "{r}");
    assert_eq!(d.tip("p"), tip);
    assert_none_busy(&d);
}

#[test]
fn import_and_project_create_refuse_a_reserved_name() {
    let d = Daemon::launch();
    let project = synthetic_project(&[("readme.txt", "r\n"), (RESERVED, "2\n")]);
    let e = d.err("import", json!({"project": "p", "dir": project.path()}));
    assert!(e["message"].to_string().contains("reserva"), "{e}");
    let e = d.err(
        "project_create",
        json!({"project": "q", "files": [{"path": RESERVED, "content": "2\n"}]}),
    );
    assert!(e["message"].to_string().contains("reserva"), "{e}");
}

/// A trunk that took such names before they were refused: they are ordinary files, nothing moves.
#[test]
fn a_tree_that_holds_reserved_names_moves_nothing() {
    let (mut d, _a, _) = start(&[("x/d/f.txt", "1\n")]);
    d.stop();
    let store = Store::open(d.home.path(), "p").unwrap();
    let tip = store.tip();
    let mut record = store.record(tip).unwrap();
    let before = store.manifest(tip).unwrap();
    let mut after = before.clone();
    let entry = Entry {
        hash: store.put_bytes(b"2\n").unwrap(),
        size: 2,
        ..*before.get(&RelPath::new("x/d/f.txt").unwrap()).unwrap()
    };
    after.insert(RelPath::new(RESERVED).unwrap(), entry);
    record.id = TxId(tip.0 + 1);
    record.parent = tip;
    record.kind = TxKind::Land;
    record.folder = None;
    record.manifest = store.put_manifest(&after).unwrap();
    record.changes = jig_core::diff(&before, &after);
    store.sync_blobs().unwrap();
    store.append_unsynced(&record).unwrap();
    store.sync_log().unwrap();
    drop(store);
    d.restart();

    let (b, path) = d.start("p", "after", "a3");
    for _ in 0..2 {
        d.ok("sync", json!({"folder": b}));
        assert_eq!(draft(&d, &b), json!([]));
    }
    assert_eq!(text(&path.join(RESERVED)), "2\n");
    assert_eq!(text(&path.join("x/d/f.txt")), "1\n");
    // What the trunk already holds does not stop other changes.
    land_files(&d, json!([{"path": "other.txt", "content": "o\n"}]));
    d.ok("sync", json!({"folder": b}));
    assert_eq!(text(&path.join(RESERVED)), "2\n");
}

/// The server stops with `Dir` already `dir` and `Dir/Sub` at each step of becoming `sub`.
#[test]
fn the_server_resumes_a_nested_rename_from_every_step() {
    for step in 0..3 {
        let (mut d, a, path) = start(&[("Dir/Sub/f", "1\n"), ("Dir/g", "1\n")]);
        if !folds(&d) {
            return;
        }
        land_files(
            &d,
            json!([
                {"path": "Dir/Sub/f", "delete": true}, {"path": "Dir/g", "delete": true},
                {"path": "dir/sub/f", "content": "1\n"}, {"path": "dir/g", "content": "1\n"},
            ]),
        );
        d.stop();
        // The write the server saved before touching the folder.
        let store = Store::open(d.home.path(), "p").unwrap();
        let tip = store.tip();
        let to = store.record(tip).unwrap().manifest.to_hex();
        drop(store);
        let mut c = card(&d, &a);
        c["pending"] = json!({"from": c["base"], "to": to, "base": to, "base_tx": tip.0});
        std::fs::write(
            cards(&d).join(format!("{a}.json")),
            serde_json::to_vec(&c).unwrap(),
        )
        .unwrap();
        rename_case(&path, "Dir", "dir");
        if step >= 1 {
            write_down(&d, &a, "dir", "Sub", "sub");
        }
        if step == 2 {
            std::fs::rename(
                path.join("dir/Sub"),
                path.join("dir").join(temporary("sub")),
            )
            .unwrap();
        }
        d.restart();

        assert_eq!(draft(&d, &a), json!([]), "step {step}");
        d.ok("sync", json!({"folder": a}));
        assert_eq!(names_in(&path.join("dir")), ["g", "sub"], "step {step}");
        assert_eq!(names_in(&path.join("dir/sub")), ["f"], "step {step}");
        assert!(in_trunk(&d, "dir/sub/f"));
        assert!(!cards(&d).join(format!("{a}.rename")).exists());
    }
}

#[test]
fn the_check_folder_resumes_a_nested_rename() {
    let (d, _a, _) = start(&[
        ("jig.toml", "[commands]\ncheck = \"true\"\n"),
        ("Dir/Sub/f", "1\n"),
    ]);
    if !folds(&d) {
        return;
    }
    land_files(&d, json!([{"path": "x", "content": "1\n"}]));
    let batch = PathBuf::from(card(&d, "_batch")["path"].as_str().unwrap());
    rename_case(&batch, "Dir", "dir");
    std::fs::rename(
        batch.join("dir/Sub"),
        batch.join("dir").join(temporary("sub")),
    )
    .unwrap();
    write_down(&d, "_batch", "dir", "Sub", "sub");
    land_files(
        &d,
        json!([{"path": "Dir/Sub/f", "delete": true}, {"path": "dir/sub/f", "content": "1\n"}]),
    );
    assert_eq!(names_in(&batch.join("dir")), ["sub"]);
    assert_eq!(names_in(&batch.join("dir/sub")), ["f"]);
}

#[test]
fn the_verification_folder_keeps_the_base_of_two_versions() {
    let toml = "[commands]\ntest = \"true\"\ncheck = \"true\"\n[verify]\nenabled = true\nmode = \"manual\"\npoll_ms = 50\n";
    let (d, _a, _) = start(&[("jig.toml", toml), ("Dir/one", "1\n")]);
    if !folds(&d) {
        return;
    }
    land_files(&d, json!([{"path": "x", "content": "1\n"}]));
    verify(&d);
    let folder = PathBuf::from(card(&d, "_verify")["path"].as_str().unwrap());
    std::fs::rename(folder.join("Dir"), folder.join(temporary("dir"))).unwrap();
    put(&folder, "Dir/one", "other\n");
    write_down(&d, "_verify", "", "Dir", "dir");
    land_files(&d, json!([{"path": "x", "content": "2\n"}]));
    verify(&d);
    assert!(!folder.join(temporary("dir")).exists());
    assert_eq!(text(&folder.join("Dir/one")), "1\n");
}

#[test]
fn a_free_folder_keeps_the_base_of_two_versions() {
    let (d, a, path) = start(&[("Dir/one", "1\n")]);
    if !folds(&d) {
        return;
    }
    d.ok("release", json!({"folder": a, "agent": "a1"}));
    std::fs::rename(path.join("Dir"), path.join(temporary("dir"))).unwrap();
    put(&path, "Dir/one", "other\n");
    write_down(&d, &a, "", "Dir", "dir");
    let (again, at) = d.start("p", "next", "a1");
    assert_eq!(again, a);
    assert!(!at.join(temporary("dir")).exists());
    assert_eq!(text(&at.join("Dir/one")), "1\n");
    assert_eq!(draft(&d, &again), json!([]));
}

/// A project whose check runs `flag`, when it exists, before the change enters.
fn with_hook(flag: &Path) -> (Daemon, String, PathBuf) {
    let toml = format!(
        "[commands]\ncheck = 'test ! -f \"{f}\" || sh \"{f}\"'\n",
        f = flag.display()
    );
    start(&[("jig.toml", &toml), ("Dir/one", "1\n")])
}

/// Puts `at` back under the old spelling with a file of its own: the folder can no longer take the
/// trunk, and it is found out before the write is saved.
fn spoil(at: &str) -> String {
    format!(
        "mv \"{at}/dir\" \"{at}/tmp-z\" && mv \"{at}/tmp-z\" \"{at}/Dir\" && echo m > \"{at}/Dir/mine\"\n"
    )
}

/// The same for every folder that took the new spelling, but the one the check runs in.
fn spoil_the_others(d: &Daemon) -> String {
    format!(
        "for f in \"{}\"/p/*; do [ \"$f\" -ef . ] && continue; [ -d \"$f/dir\" ] || continue; {}done\n",
        d.work.path().display(),
        spoil("$f").replace('\n', "; ")
    )
}

#[test]
fn a_folder_update_that_fails_before_it_is_saved_still_says_it_entered() {
    let scratch = tempfile::tempdir().unwrap();
    let flag = scratch.path().join("hook.sh");
    let (d, a, path) = with_hook(&flag);
    if !folds(&d) {
        return;
    }
    rename_case(&path, "Dir", "dir");
    std::fs::write(&flag, spoil(&path.display().to_string())).unwrap();
    let r = d.call(
        "land",
        json!({"folder": a, "agent": "a1", "motive": "respell"}),
    );
    assert_eq!(r["result"]["landed"], true, "{r}");
    assert!(not_updated(&r["result"]), "{r}");
    assert!(in_trunk(&d, "dir/one"));
    assert!(card(&d, &a)["pending"].is_null());

    std::fs::remove_file(&flag).unwrap();
    std::fs::remove_file(path.join("Dir/mine")).unwrap();
    d.ok("sync", json!({"folder": a}));
    assert_eq!(draft(&d, &a), json!([]));
    put(&path, "after", "a\n");
    let r = d.ok(
        "land",
        json!({"folder": a, "agent": "a1", "motive": "after"}),
    );
    assert_eq!(r["landed"], true, "{r}");
    assert!(!not_updated(&r), "{r}");
    assert!(in_trunk(&d, "dir/one"));
    assert!(!in_trunk(&d, "dir/mine"));
}

#[test]
fn the_folder_of_land_files_is_released_when_it_cannot_take_the_trunk() {
    let scratch = tempfile::tempdir().unwrap();
    let flag = scratch.path().join("hook.sh");
    let (d, a, _) = with_hook(&flag);
    if !folds(&d) {
        return;
    }
    d.ok("release", json!({"folder": a, "agent": "a1"}));
    std::fs::write(&flag, spoil_the_others(&d)).unwrap();
    let r = land_files(
        &d,
        json!([{"path": "Dir/one", "delete": true}, {"path": "dir/one", "content": "1\n"}]),
    );
    assert!(not_updated(&r), "{r}");
    assert_none_busy(&d);
}

#[test]
fn the_folder_of_a_git_push_is_released_when_it_cannot_take_the_trunk() {
    if git_missing() {
        return;
    }
    let scratch = tempfile::tempdir().unwrap();
    let flag = scratch.path().join("hook.sh");
    let (d, a, _) = with_hook(&flag);
    if !folds(&d) {
        return;
    }
    d.ok("release", json!({"folder": a, "agent": "a1"}));
    let (repo, base) = clone(&d, scratch.path());
    git(&repo, &["mv", "Dir", "tmp-y"]);
    git(&repo, &["mv", "tmp-y", "dir"]);
    std::fs::write(&flag, spoil_the_others(&d)).unwrap();
    let r = push(&d, &repo, &base);
    assert_eq!(r["ok"], true, "{r}");
    assert!(in_trunk(&d, "dir/one"));
    assert_none_busy(&d);
}

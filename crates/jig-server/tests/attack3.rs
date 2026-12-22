//! D78 round 4: the server's own folders never stop at a respelled directory because of output a
//! command left there, nothing is renamed when another directory conflicts, and a rename that was
//! cut never reads as deleted files.

mod common;

use std::path::Path;

use common::{Daemon, synthetic_project, wait_until};
use jig_types::Hash;
use serde_json::{Value, json};

const OUTPUT: &str = "test ! -d Dir || { mkdir -p Dir/out && echo c > Dir/out/cache; }";

fn folds(d: &Daemon) -> bool {
    jig_fs::folds_names(d.home.path()).unwrap()
}

fn start(files: &[(&str, &str)]) -> (Daemon, String, std::path::PathBuf) {
    let project = synthetic_project(files);
    let d = Daemon::launch();
    d.import("p", project.path(), false);
    let (a, path) = d.start("p", "mine", "a1");
    (d, a, path)
}

/// Lands `files` straight into the trunk.
fn trunk(d: &Daemon, files: Value) {
    let r = d.ok(
        "land",
        json!({"project": "p", "agent": "a2", "motive": "m", "files": files}),
    );
    assert_eq!(r["landed"], true, "{r}");
}

/// The trunk moves `dirs`, each holding `one`, to lower case.
fn respell(d: &Daemon, dirs: &[&str]) {
    let files: Vec<Value> = dirs
        .iter()
        .flat_map(|dir| {
            [
                json!({"path": format!("{dir}/one"), "delete": true}),
                json!({"path": format!("{}/one", dir.to_lowercase()), "content": "1\n"}),
            ]
        })
        .collect();
    trunk(d, Value::Array(files));
}

fn listed(at: &Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(at)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    out.sort();
    out
}

fn temporary(key: &str) -> String {
    format!(".jr-{}", &Hash::of(key.as_bytes()).to_hex()[..16])
}

#[test]
fn check_output_does_not_stop_the_batch_folder() {
    let toml = format!("[commands]\ncheck = \"{OUTPUT}\"\n");
    let (d, _a, _) = start(&[
        ("jig.toml", &toml),
        (".gitignore", "out/\n"),
        ("Dir/one", "1\n"),
    ]);
    trunk(&d, json!([{"path": "x", "content": "1\n"}]));
    respell(&d, &["Dir"]);
    trunk(&d, json!([{"path": "x", "content": "2\n"}]));
}

#[test]
fn test_output_does_not_stop_the_verification_folder() {
    let toml = format!(
        "[commands]\ntest = \"{OUTPUT}\"\ncheck = \"true\"\n[verify]\nenabled = true\nmode = \"manual\"\npoll_ms = 50\n"
    );
    let (d, _a, _) = start(&[
        ("jig.toml", &toml),
        (".gitignore", "out/\n"),
        ("Dir/one", "1\n"),
    ]);
    let verify = || {
        d.ok("verify_now", json!({"project": "p"}));
        let mut last = Value::Null;
        let green = wait_until(std::time::Duration::from_secs(60), || {
            last = d.ok("verify_status", json!({"project": "p"}));
            last["green"]["tx"] == last["tip"]
        });
        assert!(green, "{last}");
    };
    trunk(&d, json!([{"path": "x", "content": "1\n"}]));
    verify();
    respell(&d, &["Dir"]);
    verify();
}

#[test]
fn a_reassigned_folder_is_not_stopped_by_what_was_ignored_in_it() {
    let (d, a, path) = start(&[(".gitignore", "out/\n"), ("Dir/one", "1\n")]);
    std::fs::create_dir(path.join("Dir/out")).unwrap();
    std::fs::write(path.join("Dir/out/cache"), "c\n").unwrap();
    d.ok("release", json!({"folder": a}));
    respell(&d, &["Dir"]);
    let (_, again) = d.start("p", "next", "a1");
    assert_eq!(
        std::fs::read_to_string(again.join("dir/one")).unwrap(),
        "1\n"
    );
}

#[test]
fn a_file_saved_in_nfd_is_still_the_tracked_one() {
    let (d, a, path) = start(&[("Dir/one", "1\n"), ("Dir/caf\u{e9}", "c\n")]);
    std::fs::remove_file(path.join("Dir/caf\u{e9}")).unwrap();
    std::fs::write(path.join("Dir/cafe\u{301}"), "c\n").unwrap();
    trunk(
        &d,
        json!([
            {"path": "Dir/one", "delete": true}, {"path": "Dir/caf\u{e9}", "delete": true},
            {"path": "dir/one", "content": "1\n"}, {"path": "dir/caf\u{e9}", "content": "c\n"},
        ]),
    );
    let r = d.call("sync", json!({"folder": a}));
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(
        std::fs::read_to_string(path.join("dir/caf\u{e9}")).unwrap(),
        "c\n"
    );
}

#[test]
fn a_conflict_in_the_second_directory_leaves_the_first() {
    let (d, a, path) = start(&[("Aaa/one", "1\n"), ("Bbb/one", "1\n")]);
    std::fs::write(path.join("Bbb/mine"), "m\n").unwrap();
    respell(&d, &["Aaa", "Bbb"]);
    let r = d.call("sync", json!({"folder": a}));
    if folds(&d) {
        assert_eq!(r["error"]["code"], "Conflict", "{r}");
        let names = listed(&path);
        assert!(names.contains(&"Aaa".to_string()), "{names:?}");
        assert!(names.contains(&"Bbb".to_string()), "{names:?}");
    } else {
        assert_eq!(r["ok"], true, "{r}");
    }
}

#[test]
fn a_cut_rename_never_reads_as_deleted_files() {
    let (d, a, path) = start(&[("Dir/one", "1\n"), ("readme", "r\n")]);
    if !folds(&d) {
        return;
    }
    std::fs::rename(path.join("Dir"), path.join(temporary("dir"))).unwrap();
    let record = d.home.path().join(format!("projects/p/folders/{a}.rename"));
    std::fs::write(&record, r#"["","Dir","dir"]"#).unwrap();
    std::fs::write(path.join("readme"), "mine\n").unwrap();
    let files = d.ok("diff", json!({"folder": a}))["files"].to_string();
    assert!(!files.contains("Dir/one"), "{files}");
    assert!(listed(&path).contains(&"Dir".to_string()));
    assert!(!record.exists());
    let r = d.ok(
        "land",
        json!({"folder": a, "agent": "a1", "motive": "mine"}),
    );
    assert_eq!(r["landed"], true, "{r}");
    let r = d.call("cat", json!({"project": "p", "path": "Dir/one"}));
    assert_eq!(r["ok"], true, "{r}");
}

#[test]
fn sync_says_that_a_deleted_file_came_back() {
    let (d, a, path) = start(&[("Dir/one", "1\n")]);
    std::fs::remove_file(path.join("Dir/one")).unwrap();
    respell(&d, &["Dir"]);
    let r = d.call("sync", json!({"folder": a}));
    if folds(&d) {
        assert_eq!(r["ok"], true, "{r}");
    } else {
        assert_eq!(
            r["result"]["came_back"],
            json!([{"deleted": "Dir/one", "path": "dir/one"}]),
            "{r}"
        );
    }
}

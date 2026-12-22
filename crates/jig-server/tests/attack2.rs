//! D78 round 3: a trunk that respells a directory never takes, moves or publishes what is a
//! person's own. Where the disk keeps the two spellings apart it is a plain delete and add; where
//! it folds them the directory is renamed, or `sync` stops with a conflict.

mod common;

use std::path::Path;

use common::{Daemon, synthetic_project};
use serde_json::{Value, json};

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

fn trunk(d: &Daemon, files: Value) {
    let r = d.ok(
        "land",
        json!({"project": "p", "agent": "a2", "motive": "m", "files": files}),
    );
    assert_eq!(r["landed"], true, "{r}");
}

fn respell_one(d: &Daemon, old: &str, new: &str) {
    trunk(
        d,
        json!([{"path": old, "delete": true}, {"path": new, "content": "1\n"}]),
    );
}

fn respell_both(d: &Daemon) {
    trunk(
        d,
        json!([
            {"path": "Dir/one", "delete": true}, {"path": "Dir/two", "delete": true},
            {"path": "dir/one", "content": "1\n"}, {"path": "dir/two", "content": "2\n"},
        ]),
    );
}

fn read(at: &Path, rel: &str) -> String {
    std::fs::read_to_string(at.join(rel)).unwrap()
}

fn sync(d: &Daemon, folder: &str) -> Value {
    d.call("sync", json!({"folder": folder}))
}

fn land(d: &Daemon, folder: &str) -> Value {
    d.call(
        "land",
        json!({"folder": folder, "agent": "a1", "motive": "mine"}),
    )
}

fn not_in_trunk(d: &Daemon, path: &str) {
    let r = d.call("cat", json!({"project": "p", "path": path}));
    assert_eq!(r["ok"], false, "{r}");
}

fn draft(d: &Daemon, folder: &str) -> String {
    d.ok("diff", json!({"folder": folder}))["files"].to_string()
}

#[test]
fn an_ignored_local_directory_never_reaches_the_trunk() {
    let (d, a, path) = start(&[(".gitignore", "Build/\n"), ("readme", "r\n")]);
    std::fs::create_dir(path.join("Build")).unwrap();
    std::fs::write(path.join("Build/dataset.bin"), "local only\n").unwrap();
    trunk(&d, json!([{"path": "build/run.sh", "content": "x\n"}]));
    let r = sync(&d, &a);
    if folds(&d) {
        assert_eq!(r["error"]["code"], "Conflict", "{r}");
        assert!(r.to_string().contains("Build/dataset.bin"), "{r}");
    } else {
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(read(&path, "build/run.sh"), "x\n");
    }
    assert_eq!(read(&path, "Build/dataset.bin"), "local only\n");
    land(&d, &a);
    not_in_trunk(&d, "build/dataset.bin");
    not_in_trunk(&d, "Build/dataset.bin");
}

#[test]
fn a_persons_own_directory_does_not_take_the_trunks_file() {
    let (d, a, path) = start(&[("Dir/one", "1\n"), ("readme", "r\n")]);
    std::fs::create_dir_all(path.join("DIR")).unwrap();
    std::fs::write(path.join("DIR/one"), "PERSON WORK\n").unwrap();
    respell_one(&d, "Dir/one", "dir/one");
    let r = sync(&d, &a);
    assert_eq!(r["ok"], true, "{r}");
    if folds(&d) {
        // `DIR/one` was the tracked file: their edit of it follows the trunk's spelling.
        assert_eq!(read(&path, "dir/one"), "PERSON WORK\n");
    } else {
        assert!(
            r["result"]["conflicts"].to_string().contains("dir/one"),
            "{r}"
        );
        assert_eq!(read(&path, "DIR/one"), "PERSON WORK\n");
        // What it says entered did: the old file is gone, the trunk's was not written.
        assert!(!path.join("Dir/one").exists() && !path.join("dir/one").exists());
        land(&d, &a);
        let c = d.ok(
            "cat",
            json!({"project": "p", "path": "dir/one", "inline": true}),
        );
        assert!(!c.to_string().contains("PERSON"), "{c}");
    }
}

#[test]
fn an_untracked_file_in_the_renamed_directory_is_not_moved() {
    let (d, a, path) = start(&[("Dir/one", "1\n"), ("Dir/two", "2\n")]);
    std::fs::write(path.join("Dir/mine.txt"), "unsaved\n").unwrap();
    std::fs::write(path.join("Dir/.DS_Store"), "x").unwrap();
    respell_both(&d);
    let r = sync(&d, &a);
    assert_eq!(read(&path, "Dir/mine.txt"), "unsaved\n", "{r}");
    not_in_trunk(&d, "dir/mine.txt");
    if folds(&d) {
        assert_eq!(r["error"]["code"], "Conflict", "{r}");
        assert!(r.to_string().contains("Dir/mine.txt"), "{r}");
        // Once the person has put it away, the directory is renamed with what is left.
        std::fs::rename(path.join("Dir/mine.txt"), path.join("mine.txt")).unwrap();
        let r = sync(&d, &a);
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(read(&path, "dir/one"), "1\n");
        let names: Vec<_> = std::fs::read_dir(&path)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert!(names.contains(&"dir".to_string()), "{names:?}");
    }
}

#[test]
fn a_deliberate_delete_is_respected_where_the_directory_is_the_same_one() {
    let (d, a, path) = start(&[("Dir/one", "1\n"), ("Dir/two", "2\n")]);
    std::fs::remove_file(path.join("Dir/two")).unwrap();
    respell_both(&d);
    assert_eq!(sync(&d, &a)["ok"], true);
    assert_eq!(sync(&d, &a)["ok"], true);
    if folds(&d) {
        assert!(!path.join("dir/two").exists());
        assert!(draft(&d, &a).contains("dir/two"));
    } else {
        // A plain delete and add: `dir/two` is another file, and arrives.
        assert_eq!(read(&path, "dir/two"), "2\n");
        assert!(!path.join("Dir/two").exists());
    }
}

#[test]
fn a_directory_with_a_very_long_name_is_respelled() {
    let low = "d".repeat(240);
    let up = format!("D{}", &low[1..]);
    let file = "f".repeat(250);
    let (d, a, path) = start(&[(&format!("{up}/one"), "1\n"), (&file, "f\n")]);
    respell_one(&d, &format!("{up}/one"), &format!("{low}/one"));
    trunk(&d, json!([{"path": file, "content": "g\n"}]));
    for _ in 0..2 {
        let r = sync(&d, &a);
        assert_eq!(r["ok"], true, "{r}");
    }
    assert_eq!(read(&path, &format!("{low}/one")), "1\n");
    assert_eq!(read(&path, &file), "g\n");
}

#[test]
fn a_folder_left_with_an_empty_shell_heals() {
    let (d, a, path) = start(&[("readme", "r\n")]);
    std::fs::create_dir(path.join("Dir")).unwrap();
    std::fs::write(path.join("Dir/.DS_Store"), "x").unwrap();
    trunk(&d, json!([{"path": "dir/one", "content": "1\n"}]));
    let r = sync(&d, &a);
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(read(&path, "dir/one"), "1\n");
}

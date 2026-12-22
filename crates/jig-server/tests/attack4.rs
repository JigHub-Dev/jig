//! D78 round 5: a name in the trunk never makes jig move anything. Names of the shape of a rename's
//! temporary directory are refused on the way in, only a rename this machine wrote down is finished,
//! and what `land` answers is what the trunk did.

mod common;

use std::path::{Path, PathBuf};

use common::{Daemon, synthetic_project};
use jig_types::Hash;
use serde_json::{Value, json};

const LEFTOVERS: [&str; 6] = [
    "x/....jig-rename-1/....jig-rename-1/planted/pwn",
    "x/....jig-rename-1/.secret.jig-rename-1/pwn-prot",
    "x/....jig-rename-1/..git.jig-rename-1/hooks/pwn-hook",
    "x/.d.jig-rename-1/f",
    "x/.jr-0123456789abcdef/f",
    "x/.JR-0123456789ABCDEF/f",
];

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

fn land_files(d: &Daemon, files: Value) -> Value {
    d.call(
        "land",
        json!({"project": "p", "agent": "a2", "motive": "m", "files": files}),
    )
}

fn in_trunk(d: &Daemon, path: &str) -> bool {
    d.call("cat", json!({"project": "p", "path": path}))["ok"] == true
}

fn temporary(key: &str) -> String {
    format!(".jr-{}", &Hash::of(key.as_bytes()).to_hex()[..16])
}

fn put(at: &Path, rel: &str, content: &str) {
    let path = at.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

/// The reviewer's planted paths: the `..`, `.git`, protected-zone and two-version ones.
#[test]
fn files_named_like_leftovers_never_enter() {
    let zone = "[[approval.zones]]\nname = \"z\"\npaths = [\"secret/**\"]\n";
    let (d, a, _) = start(&[("jig.toml", zone), ("readme", "r\n")]);
    for leftover in LEFTOVERS {
        let r = land_files(
            &d,
            json!([{"path": "x/d/f", "content": "1\n"}, {"path": leftover, "content": "2\n"}]),
        );
        assert_eq!(r["ok"], false, "{leftover}: {r}");
        assert!(!in_trunk(&d, leftover), "{leftover}");
        assert!(!in_trunk(&d, "x/d/f"), "{leftover}");
    }
    let r = d.call("sync", json!({"folder": a}));
    assert_eq!(r["ok"], true, "{r}");
}

#[test]
fn a_folder_cannot_land_such_a_name() {
    let (d, a, path) = start(&[("readme", "r\n")]);
    put(&path, "x/.d.jig-rename-1/f", "2\n");
    let r = d.call("land", json!({"folder": a, "agent": "a1", "motive": "m"}));
    assert_eq!(r["ok"], false, "{r}");
    assert!(!in_trunk(&d, "x/.d.jig-rename-1/f"));
}

#[test]
fn what_nobody_wrote_down_is_not_moved() {
    let (d, a, path) = start(&[("Dir/one", "1\n")]);
    put(&path, ".Dir.jig-rename-1-0/two", "2\n");
    put(&path, &format!("{}/three", temporary("dir")), "3\n");
    d.ok("diff", json!({"folder": a}));
    d.ok("sync", json!({"folder": a}));
    assert!(path.join(".Dir.jig-rename-1-0/two").exists());
    assert!(path.join(temporary("dir")).join("three").exists());
    assert!(!path.join("Dir/two").exists());
    assert!(!path.join("Dir/three").exists());
}

/// The author's ignored files stop the respelling: the refused `land` entered nothing, or it says so.
#[test]
fn the_answer_of_land_matches_the_trunk() {
    let (d, a, path) = start(&[("Dir/one", "1\n"), ("readme", "r\n")]);
    put(&path, "readme", "mine\n");
    put(&path, "Dir/node_modules/m.js", "x");
    put(&path, ".gitignore", "node_modules/\n");
    let r = land_files(
        &d,
        json!([{"path": "Dir/one", "delete": true}, {"path": "dir/one", "content": "1\n"}]),
    );
    assert_eq!(r["ok"], true, "{r}");
    let r = d.call(
        "land",
        json!({"folder": a, "agent": "a1", "motive": "work"}),
    );
    let trunk = d.ok(
        "cat",
        json!({"project": "p", "path": "readme", "inline": true}),
    );
    let entered = trunk["content"] == "mine\n";
    assert_eq!(r["result"]["landed"] == true, entered, "{r} {trunk}");
}

/// A real cut rename that left two versions: the check folder chooses, a person's folder stops.
#[test]
fn two_versions_block_only_a_persons_folder() {
    let (d, a, path) = start(&[
        ("jig.toml", "[commands]\ncheck = \"true\"\n"),
        ("Dir/one", "1\n"),
    ]);
    if !folds(&d) {
        return;
    }
    let landed = land_files(&d, json!([{"path": "x", "content": "1\n"}]));
    assert_eq!(landed["ok"], true, "{landed}");
    let cards = d.home.path().join("projects/p/folders");
    let card: Value =
        serde_json::from_slice(&std::fs::read(cards.join("_batch.json")).unwrap()).unwrap();
    let batch = PathBuf::from(card["path"].as_str().unwrap());
    for (folder, id) in [(&batch, "_batch"), (&path, a.as_str())] {
        std::fs::rename(folder.join("Dir"), folder.join(temporary("dir"))).unwrap();
        put(folder, "Dir/one", "other\n");
        std::fs::write(cards.join(format!("{id}.rename")), r#"["","Dir","dir"]"#).unwrap();
    }
    let r = land_files(&d, json!([{"path": "x", "content": "2\n"}]));
    assert_eq!(r["ok"], true, "{r}");
    assert!(!batch.join(temporary("dir")).exists());
    let r = d.call("diff", json!({"folder": a}));
    assert_eq!(r["error"]["code"], "Conflict", "{r}");
    assert!(path.join(temporary("dir")).join("one").exists());
    assert!(path.join("Dir/one").exists());
}

/// Leaves in `folder`'s card a write that can never be finished.
fn leave_a_stuck_write(d: &mut Daemon, folder: &str) {
    d.stop();
    let at = d
        .home
        .path()
        .join(format!("projects/p/folders/{folder}.json"));
    let mut card: Value = serde_json::from_slice(&std::fs::read(&at).unwrap()).unwrap();
    card["pending"] = json!({
        "from": card["base"], "to": "0".repeat(64), "base": card["base"], "base_tx": card["base_tx"],
    });
    std::fs::write(&at, serde_json::to_vec(&card).unwrap()).unwrap();
    d.restart();
}

#[test]
fn a_retried_land_says_it_entered_and_release_lets_go() {
    let (mut d, a, path) = start(&[("readme", "r\n")]);
    put(&path, "readme", "mine\n");
    let args = json!({"folder": a, "agent": "a1", "motive": "work"});
    let first = d.call_with_id("retried-land", "land", args.clone());
    assert_eq!(first["result"]["landed"], true, "{first}");
    leave_a_stuck_write(&mut d, &a);
    let again = d.call_with_id("retried-land", "land", args);
    assert_eq!(again["result"]["landed"], true, "{again}");
    assert_eq!(again["result"]["tx"], first["result"]["tx"], "{again}");
    assert_eq!(
        again["result"]["warnings"][0]["code"], "folder_not_updated",
        "{again}"
    );
    let released = d.ok("release", json!({"folder": a, "agent": "a1"}));
    assert_eq!(
        released["warnings"][0]["code"], "folder_not_updated",
        "{released}"
    );
    d.start("p", "next", "a1");
}

/// The same rule as git push: the names of a rename are neither written nor deleted.
#[test]
fn land_files_does_not_delete_a_reserved_name() {
    let (d, _a, _) = start(&[("readme", "r\n")]);
    let r = land_files(&d, json!([{"path": "x/.d.jig-rename-1/f", "delete": true}]));
    assert_eq!(r["ok"], false, "{r}");
    assert!(r["error"]["message"].to_string().contains("reserva"), "{r}");
}

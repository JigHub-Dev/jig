//! The main folder: adopting a folder changes none of its files, it follows the trunk only while
//! it holds nothing of its own, and no operation deletes it. Real `jigd`, real files.

mod common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use common::{Daemon, read, synthetic_project, wait_until, write};
use serde_json::{Value, json};

/// Longer than the server waits for the trunk to settle.
const FOLLOWED: Duration = Duration::from_secs(30);
const SETTLED: Duration = Duration::from_secs(8);

fn demo() -> Daemon {
    let d = Daemon::launch();
    let project = synthetic_project(&[]);
    d.import("demo", project.path(), false);
    d
}

/// An agent changes `path` and lands it.
fn land(d: &Daemon, path: &str, content: &str) {
    let (folder, dir) = d.start("demo", &format!("cambia {path} {content}"), "a1");
    write(&dir, path, content);
    d.ok("land", json!({"folder": folder, "motive": "cambio"}));
    d.ok("release", json!({"folder": folder}));
}

fn adopt(d: &Daemon, dir: &Path) -> Value {
    d.ok("main_folder", json!({"project": "demo", "dir": dir}))
}

/// Every file below `dir` but jig's own, with its content.
fn files(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    fn walk(dir: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_str().unwrap().to_string();
            if name == ".jig" || name == ".claude" {
                continue;
            }
            match path.is_dir() {
                true => walk(&path, out),
                false => out.push((path.clone(), std::fs::read(&path).unwrap())),
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, &mut out);
    out.sort();
    out
}

#[test]
fn adopting_changes_no_file_and_takes_each_path_at_the_version_it_holds() {
    let d = demo();
    land(&d, "README.md", "# v2\n");
    land(&d, "src/mod0/file0.rs", "// v3\n");
    // The folder of a person: the first version, one file already brought to the second.
    let person = synthetic_project(&[]);
    write(person.path(), "README.md", "# v2\n");
    write(person.path(), "mio.txt", "mio\n");
    write(person.path(), "node_modules/x/i.js", "x\n");
    let before = files(person.path());

    let adopted = adopt(&d, person.path());
    assert_eq!(adopted["adopted"], true, "{adopted}");
    assert_eq!(adopted["filled"], false, "{adopted}");
    // The old file is no draft: the trunk had it.
    assert_eq!(adopted["draft_paths"], json!(["mio.txt"]), "{adopted}");
    assert_eq!(
        adopted["local_only"]["paths"],
        json!(["node_modules/"]),
        "{adopted}"
    );
    assert_eq!(files(person.path()), before);

    d.ok("sync", json!({"folder": "demo-00"}));
    assert_eq!(read(person.path(), "src/mod0/file0.rs"), "// v3\n");
    assert_eq!(read(person.path(), "mio.txt"), "mio\n");
    assert_eq!(read(person.path(), "node_modules/x/i.js"), "x\n");
}

#[test]
fn it_follows_the_trunk_only_while_it_holds_nothing_of_its_own() {
    let d = demo();
    let at = tempfile::tempdir().unwrap();
    let dir = at.path().join("demo");
    assert_eq!(adopt(&d, &dir)["filled"], true);

    // An empty directory is no work of anyone's.
    std::fs::create_dir(dir.join("vacia")).unwrap();
    land(&d, "README.md", "# v2\n");
    assert!(wait_until(FOLLOWED, || read(&dir, "README.md") == "# v2\n"));

    write(&dir, "src/mod1/file0.rs", "// a medias\n");
    land(&d, "src/mod0/file0.rs", "// v3\n");
    assert!(!wait_until(SETTLED, || read(&dir, "src/mod0/file0.rs") == "// v3\n"));
    assert_eq!(read(&dir, "src/mod1/file0.rs"), "// a medias\n");

    d.ok(
        "discard",
        json!({"folder": "demo-00", "paths": ["src/mod1/file0.rs"]}),
    );
    // Clean again: it catches up without waiting for another change.
    assert!(wait_until(FOLLOWED, || read(&dir, "src/mod0/file0.rs") == "// v3\n"));
}

#[test]
fn no_operation_deletes_the_main_folder() {
    let mut d = demo();
    let person = synthetic_project(&[]);
    write(person.path(), "mio.txt", "mio\n");
    adopt(&d, person.path());
    let before = files(person.path());

    let refused = d.err("release", json!({"folder": "demo-00"}));
    assert_eq!(refused["details"]["reason"], "main_folder", "{refused}");
    let (first, _) = d.start("demo", "carpeta principal", "a1");
    let (again, _) = d.start("demo", "carpeta principal", "a1");
    assert_ne!(first, "demo-00");
    assert_eq!(first, again);
    d.ok("release", json!({"folder": first}));

    d.crash_and_restart();
    let main = d.ok("main_folder", json!({"project": "demo"}));
    assert_eq!(main["main"]["exists"], true, "{main}");
    assert_eq!(files(person.path()), before);

    d.ok(
        "project_delete",
        json!({"project": "demo", "confirm": "demo"}),
    );
    assert_eq!(files(person.path()), before);
    assert!(!person.path().join(".jig").exists());
}

#[test]
fn a_moved_main_folder_is_followed_and_a_copy_is_refused() {
    let d = demo();
    let at = tempfile::tempdir().unwrap();
    let old = at.path().join("demo");
    adopt(&d, &old);
    let moved = at.path().join("movida");
    std::fs::rename(&old, &moved).unwrap();
    let from =
        |root: &Path| json!({"folder": "demo-00", "from_folder": "demo-00", "folder_root": root});

    d.ok("status", from(&moved));
    let main = d.ok("main_folder", json!({"project": "demo"}));
    let now = PathBuf::from(main["main"]["path"].as_str().unwrap());
    assert_eq!(now, jig_fs::canonicalize(&moved).unwrap(), "{main}");

    let copy = at.path().join("copia");
    for (path, content) in files(&moved) {
        let to = copy.join(path.strip_prefix(&moved).unwrap());
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        std::fs::write(to, content).unwrap();
    }
    write(&copy, ".jig/folder.json", &read(&moved, ".jig/folder.json"));
    let refused = d.err("status", from(&copy));
    assert_eq!(refused["details"]["reason"], "main_copy", "{refused}");
}

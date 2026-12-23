//! A `land` that entered and whose answer (and folder update) never happened: asked again with the
//! same request, it answers the first result, repairs the folder and nothing enters twice.

mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use common::{Daemon, synthetic_project, write};
use serde_json::{Value, json};

/// The folder's files and its card, as they were before the `land`.
struct Before {
    files: BTreeMap<PathBuf, Vec<u8>>,
    card: (PathBuf, Vec<u8>),
}

fn files(dir: &Path, root: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.file_name().is_some_and(|n| n == ".jig") {
            continue;
        }
        if path.is_dir() {
            files(&path, root, out);
        } else {
            out.insert(
                path.strip_prefix(root).unwrap().to_path_buf(),
                std::fs::read(&path).unwrap(),
            );
        }
    }
}

fn before(d: &Daemon, folder: &str, root: &Path) -> Before {
    let card = d
        .home
        .path()
        .join("projects/demo/folders")
        .join(format!("{folder}.json"));
    let bytes = std::fs::read(&card).unwrap();
    let mut held = BTreeMap::new();
    files(root, root, &mut held);
    Before {
        files: held,
        card: (card, bytes),
    }
}

/// What a `jigd` killed between the append and the folder update leaves behind.
fn die_before_the_folder_update(d: &mut Daemon, root: &Path, was: &Before) {
    let mut now = BTreeMap::new();
    files(root, root, &mut now);
    for path in now.keys().filter(|p| !was.files.contains_key(*p)) {
        std::fs::remove_file(root.join(path)).unwrap();
    }
    for (path, bytes) in &was.files {
        std::fs::write(root.join(path), bytes).unwrap();
    }
    std::fs::write(&was.card.0, &was.card.1).unwrap();
    d.crash_and_restart();
}

fn resume(args: &Value) -> Value {
    let mut args = args.clone();
    args["resume_only"] = json!(true);
    args
}

fn draft(d: &Daemon, folder: &str) -> Value {
    d.ok("status", json!({"folder": folder}))["draft"]["total"].clone()
}

#[test]
fn a_renumbered_migration_does_not_enter_twice() {
    let toml = "[[merge.sequence]]\npaths = [\"db/*.sql\"]\non_duplicate = \"renumber\"\n";
    let mut d = Daemon::launch();
    let project = synthetic_project(&[("jig.toml", toml), ("db/0001_init.sql", "x\n")]);
    d.import("demo", project.path(), true);
    let (f1, p1) = d.start("demo", "uno", "a1");
    let (f2, p2) = d.start("demo", "dos", "a2");
    write(&p1, "db/0002_a.sql", "a\n");
    write(&p2, "db/0002_b.sql", "b\n");
    d.ok("land", json!({"folder": f1, "motive": "a"}));

    let was = before(&d, &f2, &p2);
    let args = json!({"folder": f2, "motive": "b"});
    let first = d.call_with_id("land-b", "land", args.clone());
    assert_eq!(first["ok"], true, "{first}");
    let tip = d.tip("demo");
    die_before_the_folder_update(&mut d, &p2, &was);

    let again = d.call_with_id("land-b", "land", resume(&args));
    assert_eq!(again["result"]["tx"], first["result"]["tx"], "{again}");
    assert!(p2.join("db/0003_b.sql").exists());
    assert!(!p2.join("db/0002_b.sql").exists());
    assert_eq!(draft(&d, &f2), 0);
    let next = d.ok("land", args);
    assert_eq!(next["nothing_to_land"], true, "{next}");
    assert_eq!(d.tip("demo"), tip);
}

#[test]
fn asking_about_a_land_that_never_entered_enters_nothing() {
    let d = Daemon::launch();
    let project = synthetic_project(&[("a.txt", "uno\n")]);
    d.import("demo", project.path(), true);
    let (f, p) = d.start("demo", "uno", "a1");
    write(&p, "a.txt", "dos\n");
    let tip = d.tip("demo");
    let found = d.ok(
        "land",
        json!({"folder": f, "motive": "m", "resume_only": true}),
    );
    assert_eq!(found["resumed"], false);
    assert_eq!(d.tip("demo"), tip);
    assert_eq!(draft(&d, &f), 1);
}

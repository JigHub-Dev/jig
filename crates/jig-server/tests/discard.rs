//! `discard` (files of a folder back to its base), `cat` of the base, and what a `start` says about a
//! folder deleted by hand. Real `jigd`, real files.

mod common;

use common::{Daemon, read, synthetic_project, tree, write};
use serde_json::{Value, json};

fn setup() -> (Daemon, tempfile::TempDir, String, std::path::PathBuf) {
    let d = Daemon::launch();
    let project = synthetic_project(&[]);
    d.import("demo", project.path(), true);
    let (f, dir) = d.start("demo", "descartar", "a1");
    (d, project, f, dir)
}

/// One modified, one deleted and one new file.
fn dirty(dir: &std::path::Path) {
    write(dir, "README.md", "cambiado");
    std::fs::remove_file(dir.join("src/mod0/file0.rs")).unwrap();
    write(dir, "nuevo/a.txt", "nuevo");
}

fn changes(result: &Value) -> Vec<(String, String)> {
    result["discarded"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            (
                c["path"].as_str().unwrap().to_string(),
                c["change"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

#[test]
fn discard_brings_named_modified_deleted_and_new_files_back_to_the_base() {
    let (d, _p, f, dir) = setup();
    dirty(&dir);
    write(&dir, "src/mod1/file0.rs", "se queda");

    let done = d.ok(
        "discard",
        json!({"folder": f, "paths": ["README.md", "src/mod0/file0.rs", "nuevo"]}),
    );
    assert_eq!(
        changes(&done),
        [
            ("README.md", "modified"),
            ("nuevo/a.txt", "new"),
            ("src/mod0/file0.rs", "deleted"),
        ]
        .map(|(p, c)| (p.to_string(), c.to_string()))
    );
    assert_eq!(read(&dir, "README.md"), "# Synthetic\n");
    assert!(dir.join("src/mod0/file0.rs").is_file());
    assert!(!dir.join("nuevo").exists());
    assert_eq!(read(&dir, "src/mod1/file0.rs"), "se queda");
    let undo = format!("jig undo {}", done["safety_photo"]);
    assert_eq!(done["undo"], undo.as_str());
}

#[test]
fn discard_all_leaves_the_folder_at_its_base_not_at_the_tip() {
    let (d, _p, f, dir) = setup();
    let (other, their) = d.start("demo", "otro", "a2");
    write(&their, "README.md", "del tronco");
    d.ok("land", json!({"folder": other, "motive": "entra otro"}));
    let base = tree(&dir);
    dirty(&dir);

    let done = d.ok("discard", json!({"folder": f, "all": true}));
    assert_eq!(done["total"], 3);
    assert_eq!(tree(&dir), base);
    assert_eq!(d.ok("status", json!({"folder": f}))["draft"]["total"], 0);
}

#[test]
fn undo_takes_back_a_discard() {
    let (d, _p, f, dir) = setup();
    dirty(&dir);
    let before = tree(&dir);
    let done = d.ok("discard", json!({"folder": f, "all": true}));
    d.ok("undo", json!({"folder": f, "photo": done["safety_photo"]}));
    assert_eq!(tree(&dir), before);
}

#[test]
fn discard_never_touches_ignored_files() {
    let (d, _p, f, dir) = setup();
    write(&dir, "target/out.bin", "compilado");
    // Without its rule the output would be a new file; the base's rule still keeps it.
    write(&dir, ".gitignore", "nada\n");
    write(&dir, "README.md", "cambiado");

    let done = d.ok("discard", json!({"folder": f, "all": true}));
    assert_eq!(read(&dir, "target/out.bin"), "compilado");
    assert_eq!(read(&dir, ".gitignore"), ".env\ntarget/\n");
    assert_eq!(read(&dir, "README.md"), "# Synthetic\n");
    assert_eq!(done["ignored"], json!(["target/out.bin"]), "{done}");

    let named = d.ok("discard", json!({"folder": f, "paths": ["target/out.bin"]}));
    assert_eq!(named["total"], 0);
    assert_eq!(named["ignored"], json!(["target/out.bin"]));
    assert!(named["undo"].is_null());
    assert_eq!(read(&dir, "target/out.bin"), "compilado");
}

#[test]
fn discard_refuses_a_path_outside_the_folder_and_writes_nothing() {
    let (d, p, f, dir) = setup();
    write(&dir, "README.md", "cambiado");
    let outside = p.path().join("README.md");
    for bad in ["../x", "a/../../x", outside.to_str().unwrap()] {
        let error = d.err("discard", json!({"folder": f, "paths": ["README.md", bad]}));
        assert_eq!(error["code"], "InvalidArgument", "{bad}: {error}");
    }
    let missing = d.err("discard", json!({"folder": f, "paths": ["no/existe"]}));
    assert_eq!(missing["code"], "NotFound");
    assert_eq!(
        d.err("discard", json!({"folder": f}))["code"],
        "InvalidArgument"
    );
    assert_eq!(read(&dir, "README.md"), "cambiado");

    // An absolute path inside the folder is one of its files.
    let inside = dir.join("README.md");
    d.ok("discard", json!({"folder": f, "paths": [inside]}));
    assert_eq!(read(&dir, "README.md"), "# Synthetic\n");
}

#[test]
fn cat_of_a_folder_shows_the_file_as_its_base_holds_it() {
    let (d, _p, f, dir) = setup();
    write(&dir, "README.md", "cambiado");
    let shown = d.ok(
        "cat",
        json!({"folder": f, "path": "README.md", "inline": true}),
    );
    assert_eq!(shown["content"], "# Synthetic\n");
    assert_eq!(
        d.err("cat", json!({"folder": f, "path": "nuevo.txt"}))["code"],
        "NotFound"
    );
}

#[test]
fn a_start_over_a_deleted_folder_names_the_photo_that_holds_the_lost_work() {
    let (d, _p, f, dir) = setup();
    dirty(&dir);
    let photo = d.ok("photo", json!({"folder": f}))["photo"]
        .as_u64()
        .unwrap();
    let before = tree(&dir);
    std::fs::remove_dir_all(&dir).unwrap();

    let again = d.ok(
        "start",
        json!({"project": "demo", "task": "descartar", "agent": "a1"}),
    );
    let warning = &again["warnings"][0];
    assert_eq!(warning["code"], "folder_recreated");
    assert_eq!(warning["photo"], photo);
    let next = warning["next"].as_str().unwrap();
    assert!(next.starts_with(&format!("jig undo {photo} ")), "{next}");

    d.ok("undo", json!({"folder": f, "photo": photo}));
    assert_eq!(tree(&dir), before);
}

#[test]
fn a_start_over_a_deleted_clean_folder_says_no_photo_holds_work() {
    let (d, _p, _f, dir) = setup();
    std::fs::remove_dir_all(&dir).unwrap();
    let again = d.ok(
        "start",
        json!({"project": "demo", "task": "descartar", "agent": "a1"}),
    );
    let warning = &again["warnings"][0];
    assert!(warning["photo"].is_null());
    assert!(
        warning["message"]
            .as_str()
            .unwrap()
            .contains("ninguna foto"),
        "{warning}"
    );
}

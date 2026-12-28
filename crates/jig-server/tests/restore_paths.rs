//! `restore_paths`: some files or folders of a snapshot back into a folder, all or none, with a
//! safety photo.

mod common;

use std::path::Path;
use std::time::Duration;

use common::{Daemon, read, send_and_forget, synthetic_project, tree, wait_until, write};
use serde_json::{Value, json};

/// A folder of `demo` with what a snapshot will hold; returns the id of that snapshot.
fn kept() -> (Daemon, String, std::path::PathBuf, u64) {
    let d = Daemon::launch();
    let p = synthetic_project(&[("a.txt", "uno\n"), (".gitignore", "*.log\n")]);
    d.import("demo", p.path(), false);
    let (f, path) = d.start("demo", "t", "a1");
    write(&path, "a.txt", "de la foto\n");
    write(&path, "box/one.txt", "1\n");
    write(&path, "box/deep/two.txt", "2\n");
    write(&path, "run.sh", "#!/bin/sh\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path.join("run.sh"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        std::os::unix::fs::symlink("a.txt", path.join("link")).unwrap();
    }
    let photo = d.ok("photo", json!({"folder": f}))["photo"]
        .as_u64()
        .unwrap();
    (d, f, path, photo)
}

fn restore(f: &str, photo: u64, paths: &[&str]) -> Value {
    json!({"folder": f, "photo": photo, "paths": paths})
}

fn gone(path: &Path, rel: &str) -> bool {
    std::fs::symlink_metadata(path.join(rel)).is_err()
}

#[test]
fn a_deleted_file_comes_back_and_nothing_else_moves() {
    let (d, f, path, photo) = kept();
    std::fs::remove_file(path.join("box/one.txt")).unwrap();
    write(&path, "a.txt", "de ahora\n");
    let r = d.ok("restore_paths", restore(&f, photo, &["box/one.txt"]));
    assert_eq!(r["written"], json!(["box/one.txt"]), "{r}");
    assert_eq!(r["deleted"], json!([]), "{r}");
    assert_eq!(read(&path, "box/one.txt"), "1\n");
    assert_eq!(read(&path, "a.txt"), "de ahora\n");
    // The safety photo takes it all back.
    d.ok("undo", json!({"folder": f, "photo": r["safety_photo"]}));
    assert!(gone(&path, "box/one.txt"));
}

#[test]
fn a_folder_ends_as_in_the_snapshot_and_what_was_added_is_named() {
    let (d, f, path, photo) = kept();
    write(&path, "box/one.txt", "otro\n");
    write(&path, "box/added.txt", "nuevo\n");
    write(&path, "box/build.log", "ignorado\n");
    write(&path, "outside.txt", "queda\n");
    let r = d.ok("restore_paths", restore(&f, photo, &["box/"]));
    assert_eq!(r["written"], json!(["box/one.txt"]), "{r}");
    assert_eq!(r["deleted"], json!(["box/added.txt"]), "{r}");
    assert!(gone(&path, "box/added.txt"));
    assert_eq!(read(&path, "box/one.txt"), "1\n");
    assert_eq!(read(&path, "box/build.log"), "ignorado\n");
    assert_eq!(read(&path, "outside.txt"), "queda\n");
    d.ok("undo", json!({"folder": f, "photo": r["safety_photo"]}));
    assert_eq!(read(&path, "box/added.txt"), "nuevo\n");
}

#[cfg(unix)]
#[test]
fn links_and_the_execute_bit_come_back() {
    use std::os::unix::fs::PermissionsExt;
    let (d, f, path, photo) = kept();
    std::fs::remove_file(path.join("link")).unwrap();
    write(&path, "link", "un archivo\n");
    std::fs::set_permissions(path.join("run.sh"), std::fs::Permissions::from_mode(0o644)).unwrap();
    d.ok("restore_paths", restore(&f, photo, &["link", "run.sh"]));
    assert_eq!(
        std::fs::read_link(path.join("link")).unwrap(),
        Path::new("a.txt")
    );
    let mode = std::fs::metadata(path.join("run.sh"))
        .unwrap()
        .permissions()
        .mode();
    assert_ne!(mode & 0o111, 0);
}

#[test]
fn one_path_that_was_not_in_the_snapshot_changes_nothing() {
    let (d, f, path, photo) = kept();
    write(&path, "later.txt", "despues\n");
    write(&path, "a.txt", "de ahora\n");
    std::fs::remove_file(path.join("box/one.txt")).unwrap();
    let before = tree(&path);
    for paths in [
        &["later.txt"][..],
        &["never/there.txt"],
        &["a.txt", "box/one.txt", "later.txt"],
        &["a.txt", "../outside"],
        &["a.txt", "."],
        &[],
    ] {
        let e = d.err("restore_paths", restore(&f, photo, paths));
        assert!(
            e["code"] == "NotFound" || e["code"] == "InvalidArgument",
            "{paths:?}: {e}"
        );
        assert_eq!(tree(&path), before, "{paths:?}");
    }
    let e = d.err("restore_paths", restore(&f, photo, &["later.txt"]));
    assert_eq!(e["details"]["reason"], "not_in_snapshot", "{e}");
    assert!(
        d.ok("ping", json!({}))["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("restore_paths"))
    );
}

#[test]
fn a_server_killed_midway_leaves_the_folder_as_before_or_as_the_snapshot() {
    for point in ["restore_intent", "apply_written"] {
        let (mut d, f, path, photo) = kept();
        write(&path, "a.txt", "de ahora\n");
        std::fs::remove_file(path.join("box/one.txt")).unwrap();
        d.ok("photo", json!({"folder": f}));
        d.stop();
        d.set_env("JIG_FAULT", point);
        d.restart();
        let _stream = send_and_forget(
            &d.socket(),
            "restore-1",
            "restore_paths",
            restore(&f, photo, &["a.txt", "box"]),
        );
        assert!(
            wait_until(Duration::from_secs(60), || d.has_exited()),
            "the fault {point} never fired"
        );
        d.stop();
        d.clear_env();
        d.restart();
        // The next operation on the folder finishes the write.
        let photos = d.ok("photos", json!({"folder": f}));
        d.ok("status", json!({"folder": f}));
        assert_eq!(read(&path, "a.txt"), "de la foto\n", "{point}");
        assert_eq!(read(&path, "box/one.txt"), "1\n", "{point}");
        let safety = (photos["photos"].as_array().unwrap().iter())
            .filter_map(|p| p["photo"].as_u64())
            .max()
            .unwrap_or_else(|| panic!("no safety photo: {photos}"));
        d.ok("undo", json!({"folder": f, "photo": safety}));
        assert_eq!(read(&path, "a.txt"), "de ahora\n", "{point}");
        assert!(gone(&path, "box/one.txt"), "{point}");
    }
}

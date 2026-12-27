//! The data that goes next to the texts: a client reads these fields instead of the wording.

mod common;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use common::{Daemon, synthetic_project, write};
use serde_json::{Value, json};

fn mark(d: &Daemon, op: &str, name: &str, extra: Value) -> Value {
    let mut args = json!({"project": "p", "name": name, "reason": "x", "agent": "ana"});
    for (k, v) in extra.as_object().unwrap() {
        args[k] = v.clone();
    }
    d.call(op, args)
}

#[test]
fn an_unknown_operation_and_a_missing_argument_say_which() {
    let d = Daemon::launch();
    let e = d.err("no_such_op", json!({}));
    assert_eq!(e["details"]["reason"], "unknown_op", "{e}");
    assert_eq!(e["message"], "operación desconocida: no_such_op");

    let project = synthetic_project(&[]);
    d.import("p", project.path(), true);
    let e = d.err("cat", json!({"project": "p"}));
    assert_eq!(e["details"]["reason"], "missing_argument", "{e}");
    assert_eq!(e["details"]["argument"], "path", "{e}");
}

#[test]
fn a_marker_that_exists_or_is_fixed_says_so() {
    let d = Daemon::launch();
    let project = synthetic_project(&[]);
    d.import("p", project.path(), true);
    let args = json!({"kind": "fixed", "tx": 1});
    assert_eq!(mark(&d, "mark_create", "v1", args.clone())["ok"], true);
    let again = mark(&d, "mark_create", "v1", args);
    assert_eq!(again["error"]["details"]["reason"], "exists", "{again}");
    let moved = mark(&d, "mark_move", "v1", json!({"tx": 1}));
    assert_eq!(moved["error"]["details"]["reason"], "fixed", "{moved}");
}

#[test]
fn a_bad_jig_toml_says_the_line_and_why() {
    let d = Daemon::launch();
    let project = synthetic_project(&[]);
    d.import("p", project.path(), true);
    let (folder, path) = d.start("p", "reglas", "a1");
    write(&path, "jig.toml", "[land]\nmass_delete_guard = = 3\n");
    let e = d.err("land", json!({"folder": folder, "motive": "mal"}));
    assert_eq!(e["details"]["reason"], "invalid_config", "{e}");
    assert_eq!(e["details"]["line"], 2, "{e}");
    let why = e["details"]["why"].as_str().unwrap();
    assert!(why.starts_with("jig.toml inválido"), "{e}");
    assert!(e["message"].as_str().unwrap().ends_with(why), "{e}");
}

#[test]
fn a_file_over_the_limit_comes_with_its_bytes_and_the_limit() {
    let d = Daemon::launch();
    let project = synthetic_project(&[("jig.toml", "[land]\nmax_file_bytes = 1000\n")]);
    d.import("p", project.path(), true);
    let (folder, path) = d.start("p", "grande", "a1");
    write(&path, "big.txt", &"a".repeat(1500));
    write(&path, "target/x.txt", "x");
    let e = d.err("land", json!({"folder": folder, "motive": "grande"}));
    assert_eq!(e["details"]["reason"], "not_source", "{e}");
    let files = e["details"]["files"].as_array().unwrap();
    let big = files.iter().find(|f| f["path"] == "big.txt").unwrap();
    assert_eq!(big["bytes"], 1500, "{e}");
    assert_eq!(big["max_bytes"], 1000, "{e}");
    // Only size refusals carry sizes.
    for other in files.iter().filter(|f| f["path"] != "big.txt") {
        assert!(other["bytes"].is_null(), "{e}");
    }
}

#[cfg(unix)]
#[test]
fn every_note_of_a_diff_has_its_code() {
    let d = Daemon::launch();
    let project = synthetic_project(&[("run.sh", "true\n")]);
    d.import("p", project.path(), true);
    let (folder, path) = d.start("p", "notas", "a1");
    std::fs::set_permissions(path.join("run.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
    write(&path, "empty.txt", "");
    write(&path, "bin.dat", "a\0b");
    write(&path, "big.txt", &"a\n".repeat(3 * 1024 * 1024));
    std::fs::create_dir(path.join("nothing")).unwrap();
    let files = d.ok("diff", json!({"folder": folder}))["files"].clone();
    let row = |name: &str| {
        files
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["path"] == name)
            .unwrap_or_else(|| panic!("{name}: {files}"))
            .clone()
    };
    for (name, code) in [
        ("run.sh", "mode_only"),
        ("empty.txt", "no_diff"),
        ("bin.dat", "binary"),
        ("big.txt", "too_large"),
        ("nothing", "empty_dir"),
    ] {
        assert_eq!(row(name)["note_code"], code, "{name}: {}", row(name));
        assert!(row(name)["note"].is_string(), "{name}");
    }
}

#[test]
fn an_error_that_names_a_command_brings_it_alone() {
    let d = Daemon::launch();
    let project = synthetic_project(&[]);
    d.import("p", project.path(), true);
    let args = json!({"kind": "moving", "tx": 1});
    assert_eq!(mark(&d, "mark_create", "prod", args.clone())["ok"], true);
    let again = mark(&d, "mark_create", "prod", args);
    assert_eq!(
        again["error"]["details"]["next"], "jig mark move prod @N \"motivo\"",
        "{again}"
    );
    let (folder, _path) = d.start("p", "nada", "a1");
    let e = d.err("discard", json!({"folder": folder, "paths": []}));
    assert_eq!(e["details"]["next"], "jig discard --all", "{e}");
}

#[test]
fn an_export_over_another_repository_says_it_is_not_a_mirror() {
    let d = Daemon::launch();
    let project = synthetic_project(&[]);
    d.import("p", project.path(), true);
    let foreign = d.work.path().join("ajeno");
    std::fs::create_dir(&foreign).unwrap();
    let commit = "-c user.name=a -c user.email=a@b commit -q --allow-empty -m x";
    for args in ["init -q -b main", commit] {
        let done = std::process::Command::new("git")
            .args(args.split(' '))
            .current_dir(&foreign)
            // Far from the time of the import: a mirror is recognised by it when nothing else says.
            .env("GIT_COMMITTER_DATE", "2000-01-01T00:00:00Z")
            .status()
            .unwrap();
        assert!(done.success());
    }
    let e = d.err("git_export", json!({"project": "p", "dest": foreign}));
    assert_eq!(e["details"]["reason"], "not_a_mirror", "{e}");
}

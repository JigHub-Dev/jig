//! `expect_project_id`: a write meant for a project that was deleted and created again under the
//! same name is refused without effect.

mod common;

use common::{Daemon, synthetic_project, write};
use serde_json::{Value, json};

const WRONG: &str = "00000000-0000-4000-8000-000000000000";

fn id_of(d: &Daemon, project: &str) -> String {
    let path = d
        .home
        .path()
        .join("projects")
        .join(project)
        .join("project.json");
    let info: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    info["project_id"].as_str().unwrap().to_string()
}

fn setup() -> (Daemon, tempfile::TempDir, String) {
    let d = Daemon::launch();
    let source = synthetic_project(&[("a.txt", "uno\n")]);
    d.import("demo", source.path(), false);
    let id = id_of(&d, "demo");
    (d, source, id)
}

fn refused(d: &Daemon, op: &str, args: Value, expected: &str, actual: Option<&str>) {
    let error = d.err(op, args);
    assert_eq!(error["code"], "ProjectMismatch", "{op}: {error}");
    assert_eq!(
        error["details"],
        json!({"expected": expected, "actual": actual}),
        "{op}: {error}"
    );
}

#[test]
fn a_land_with_the_right_id_enters_and_with_a_wrong_one_leaves_the_trunk_alone() {
    let (d, _source, id) = setup();
    let capabilities = d.ok("ping", json!({}))["capabilities"].clone();
    assert!(
        capabilities
            .as_array()
            .unwrap()
            .contains(&json!("expect_project_id")),
        "{capabilities}"
    );
    let (folder, dir) = d.start("demo", "tarea", "a1");
    write(&dir, "b.txt", "b\n");
    refused(
        &d,
        "land",
        json!({"folder": folder, "motive": "m", "expect_project_id": WRONG}),
        WRONG,
        Some(&id),
    );
    assert_eq!(d.tip("demo"), 1);
    d.ok(
        "land",
        json!({"folder": folder, "motive": "m", "expect_project_id": id}),
    );
    assert_eq!(d.tip("demo"), 2);
}

#[test]
fn the_id_of_a_deleted_project_is_refused_by_the_one_created_under_its_name() {
    let (d, source, old) = setup();
    d.ok(
        "project_delete",
        json!({"project": "demo", "confirm": "demo", "expect_project_id": old}),
    );
    refused(
        &d,
        "note",
        json!({"project": "demo", "tx": 1, "text": "n", "expect_project_id": old}),
        &old,
        None,
    );
    d.import("demo", source.path(), false);
    let new = id_of(&d, "demo");
    assert_ne!(old, new);
    let (folder, dir) = d.start("demo", "tarea", "a1");
    write(&dir, "b.txt", "b\n");
    refused(
        &d,
        "land",
        json!({"folder": folder, "motive": "m", "expect_project_id": old}),
        &old,
        Some(&new),
    );
    assert_eq!(d.tip("demo"), 1);
}

#[test]
fn a_missing_project_has_no_actual_id() {
    let (d, _source, id) = setup();
    refused(
        &d,
        "note",
        json!({"project": "nadie", "tx": 1, "text": "n", "expect_project_id": id}),
        &id,
        None,
    );
}

#[test]
fn the_folder_counts_whatever_project_says() {
    let (d, source, id) = setup();
    d.import("otro", source.path(), false);
    let (folder, dir) = d.start("otro", "tarea", "a1");
    write(&dir, "b.txt", "b\n");
    let other = id_of(&d, "otro");
    refused(
        &d,
        "land",
        json!({"project": "demo", "folder": folder, "motive": "m", "expect_project_id": id}),
        &id,
        Some(&other),
    );
    assert_eq!(d.tip("otro"), 1);
}

#[test]
fn a_note_is_refused() {
    let (d, _source, id) = setup();
    let args = |expected: &str| json!({"project": "demo", "tx": 1, "text": "n", "expect_project_id": expected});
    refused(&d, "note", args(WRONG), WRONG, Some(&id));
    d.ok("note", args(&id));
}

#[test]
fn a_revert_is_refused() {
    let (d, _source, id) = setup();
    let (folder, dir) = d.start("demo", "tarea", "a1");
    write(&dir, "b.txt", "b\n");
    d.ok("land", json!({"folder": folder, "motive": "m"}));
    refused(
        &d,
        "revert",
        json!({"project": "demo", "tx": 2, "motive": "r", "expect_project_id": WRONG}),
        WRONG,
        Some(&id),
    );
    assert_eq!(d.tip("demo"), 2);
}

#[test]
fn a_git_push_is_refused_before_the_repository_is_read() {
    let (d, _source, id) = setup();
    refused(
        &d,
        "git_push",
        json!({"project": "demo", "gitdir": "/no/such.git", "sha": "0", "base": "0",
               "expect_project_id": WRONG}),
        WRONG,
        Some(&id),
    );
    assert_eq!(d.tip("demo"), 1);
}

#[test]
fn a_release_is_refused_and_the_folder_stays_taken() {
    let (d, _source, id) = setup();
    let (folder, _dir) = d.start("demo", "tarea", "a1");
    let args =
        |expected: &str| json!({"folder": folder, "agent": "a1", "expect_project_id": expected});
    refused(&d, "release", args(WRONG), WRONG, Some(&id));
    let error = d.err(
        "project_delete",
        json!({"project": "demo", "confirm": "demo"}),
    );
    assert_eq!(error["details"]["reason"], "busy_folders", "{error}");
    d.ok("release", args(&id));
}

#[test]
fn administration_is_refused() {
    let (d, _source, id) = setup();
    for (op, args) in [
        (
            "project_delete",
            json!({"project": "demo", "confirm": "demo"}),
        ),
        ("project_group", json!({"project": "demo", "clear": true})),
        (
            "project_server_exec",
            json!({"project": "demo", "enabled": false}),
        ),
        ("trust", json!({"project": "demo", "revoke": true})),
        ("verify_now", json!({"project": "demo"})),
    ] {
        let mut args = args;
        args["expect_project_id"] = json!(WRONG);
        refused(&d, op, args, WRONG, Some(&id));
    }
    assert_eq!(id_of(&d, "demo"), id);
    let error = d.err("gc", json!({"expect_project_id": id}));
    assert_eq!(error["code"], "InvalidArgument", "{error}");
}

#[test]
fn every_way_of_learning_of_a_project_says_its_id() {
    let d = Daemon::launch();
    let source = synthetic_project(&[("a.txt", "uno\n")]);
    let imported = d.import("demo", source.path(), false);
    assert_eq!(imported["project_id"], id_of(&d, "demo"), "{imported}");
    let created = d.ok("project_create", json!({"project": "nuevo"}));
    assert_eq!(created["project_id"], id_of(&d, "nuevo"), "{created}");
    let copied = d.ok("project_copy", json!({"project": "demo", "as": "copia"}));
    assert_eq!(copied["project_id"], id_of(&d, "copia"), "{copied}");
    assert_ne!(copied["project_id"], imported["project_id"]);
    let info = d.ok("project_info", json!({"project": "demo"}));
    assert_eq!(info["project_id"], imported["project_id"], "{info}");
    let listed = d.ok("projects", json!({}));
    for name in ["demo", "nuevo", "copia"] {
        assert_eq!(listed["ids"][name], id_of(&d, name), "{listed}");
    }
}

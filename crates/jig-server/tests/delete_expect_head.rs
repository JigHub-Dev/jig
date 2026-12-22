//! `project_delete` with `expect_head`: nothing is deleted if the project is not where the caller
//! saw it, or if a change still waits to enter.

mod common;

use common::{Daemon, synthetic_project, write};
use serde_json::{Value, json};

const WRONG_ID: &str = "00000000-0000-4000-8000-000000000000";

fn setup() -> (Daemon, tempfile::TempDir) {
    let d = Daemon::launch();
    let source = synthetic_project(&[("a.txt", "uno\n")]);
    d.import("demo", source.path(), false);
    (d, source)
}

fn delete(extra: Value) -> Value {
    let mut args = json!({"project": "demo", "confirm": "demo"});
    for (key, value) in extra.as_object().unwrap() {
        args[key] = value.clone();
    }
    args
}

fn land_one(d: &Daemon) {
    let (folder, dir) = d.start("demo", "tarea", "a1");
    write(&dir, "b.txt", "b\n");
    d.ok("land", json!({"folder": folder, "motive": "m"}));
    d.ok("release", json!({"folder": folder, "agent": "a1"}));
}

fn head_moved(d: &Daemon, args: Value, expected: Value, actual: Value) {
    let error = d.err("project_delete", args);
    assert_eq!(error["code"], "Conflict", "{error}");
    assert_eq!(
        error["details"],
        json!({"reason": "head_moved", "expected": expected, "actual": actual}),
        "{error}"
    );
}

#[test]
fn a_delete_with_the_right_head_goes_through() {
    let (d, _source) = setup();
    let capabilities = d.ok("ping", json!({}))["capabilities"].clone();
    assert!(
        capabilities
            .as_array()
            .unwrap()
            .contains(&json!("delete_expect_head")),
        "{capabilities}"
    );
    let gone = d.ok("project_delete", delete(json!({"expect_head": 1})));
    assert_eq!(gone["deleted"], true, "{gone}");
}

#[test]
fn a_delete_with_a_wrong_head_leaves_the_project_intact() {
    let (d, _source) = setup();
    head_moved(
        &d,
        delete(json!({"expect_head": {"principal": 7}})),
        json!({"principal": 7}),
        json!({"principal": 1}),
    );
    assert_eq!(d.tip("demo"), 1);
    d.start("demo", "tarea", "a1");
}

#[test]
fn a_land_between_the_read_and_the_delete_refuses_it() {
    let (d, _source) = setup();
    let seen = d.tip("demo");
    land_one(&d);
    head_moved(
        &d,
        delete(json!({"expect_head": seen})),
        json!({"principal": 1}),
        json!({"principal": 2}),
    );
    assert_eq!(d.tip("demo"), 2);
}

#[test]
fn an_object_that_misses_or_adds_a_trunk_refuses_the_delete() {
    let (d, _source) = setup();
    d.ok(
        "trunk_create",
        json!({"project": "demo", "name": "v1", "purpose": "mantenimiento"}),
    );
    let both = json!({"principal": 1, "v1": 1});
    for seen in [
        json!({"principal": 1}),
        json!({"principal": 1, "v1": 1, "v2": 1}),
    ] {
        head_moved(&d, delete(json!({"expect_head": seen})), seen, both.clone());
    }
    let error = d.err("project_delete", delete(json!({"expect_head": 1})));
    assert_eq!(error["code"], "InvalidArgument", "{error}");
    assert_eq!(
        error["details"]["reason"], "expect_head_needs_every_trunk",
        "{error}"
    );
    d.ok("project_delete", delete(json!({"expect_head": both})));
}

#[test]
fn a_wrong_project_id_refuses_the_delete_even_with_the_right_head() {
    let (d, _source) = setup();
    let error = d.err(
        "project_delete",
        delete(json!({"expect_head": 1, "expect_project_id": WRONG_ID})),
    );
    assert_eq!(error["code"], "ProjectMismatch", "{error}");
    assert_eq!(d.tip("demo"), 1);
    let id = d.ok("project_info", json!({"project": "demo"}))["project_id"].clone();
    head_moved(
        &d,
        delete(json!({"expect_head": 2, "expect_project_id": id})),
        json!({"principal": 2}),
        json!({"principal": 1}),
    );
    d.ok(
        "project_delete",
        delete(json!({"expect_head": 1, "expect_project_id": id})),
    );
}

#[test]
fn a_pending_land_refuses_the_delete_unless_forced() {
    let d = Daemon::launch();
    let config = "[approval]\n\n[[approval.zones]]\nname = \"dinero\"\npaths = [\"money/**\"]\n";
    let source = synthetic_project(&[("jig.toml", config), ("money/ledger.txt", "uno\n")]);
    d.import("demo", source.path(), false);
    let (folder, dir) = d.start("demo", "tarea", "a1");
    write(&dir, "money/ledger.txt", "uno\ndos\n");
    let held = d.ok(
        "land",
        json!({"folder": folder, "agent": "a1", "motive": "m"}),
    );
    assert_eq!(held["pending"], true, "{held}");

    let error = d.err("project_delete", delete(json!({"expect_head": 1})));
    assert_eq!(error["code"], "Conflict", "{error}");
    assert_eq!(error["details"]["reason"], "pending", "{error}");
    assert_eq!(error["details"]["approvals"], json!(["principal:A1"]));
    assert_eq!(d.tip("demo"), 1);
    d.ok("approval", json!({"project": "demo", "id": "A1"}));

    d.ok(
        "project_delete",
        delete(json!({"expect_head": 1, "force_pending": true})),
    );
}

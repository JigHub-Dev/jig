//! A `graft` of several changes killed midway: the destination keeps all of it or none of it.

mod common;

use std::path::PathBuf;
use std::time::Duration;

use common::{Daemon, send_and_forget, synthetic_project, wait_until, write};
use serde_json::json;

/// A change of `name` on the trunk `trunk`.
fn land_on(d: &Daemon, trunk: &str, name: &str) {
    let started = d.ok(
        "start",
        json!({"project": "p", "trunk": trunk, "task": name, "agent": "a1"}),
    );
    let folder = started["folder"].as_str().unwrap().to_string();
    write(
        &PathBuf::from(started["path"].as_str().unwrap()),
        name,
        "x\n",
    );
    d.ok(
        "land",
        json!({"folder": folder, "agent": "a1", "motive": name}),
    );
    d.ok("release", json!({"folder": folder, "agent": "a1"}));
}

trait StartOn {
    fn start_on(&self, trunk: &str, task: &str) -> (String, PathBuf);
}

impl StartOn for Daemon {
    fn start_on(&self, trunk: &str, task: &str) -> (String, PathBuf) {
        let r = self.ok(
            "start",
            json!({"project": "p", "trunk": trunk, "task": task, "agent": "a1"}),
        );
        (
            r["folder"].as_str().unwrap().to_string(),
            PathBuf::from(r["path"].as_str().unwrap()),
        )
    }
}

fn killed_at(fault: &str) {
    let mut d = Daemon::launch_with_env(&[], &[("JIG_FAULT", fault)]);
    let p = synthetic_project(&[("a.txt", "uno\n")]);
    d.import("p", p.path(), false);
    d.ok(
        "trunk_create",
        json!({"project": "p", "name": "v1", "origin": "principal@1", "purpose": "prueba"}),
    );
    for name in ["b.txt", "c.txt", "d.txt"] {
        land_on(&d, "v1", name);
    }
    let before = d.tip("p");

    let graft =
        json!({"project": "p", "source": "v1@2..v1@4", "motive": "los tres", "agent": "a1"});
    let _stream = send_and_forget(&d.socket(), "graft-1", "graft", graft.clone());
    assert!(
        wait_until(Duration::from_secs(60), || d.has_exited()),
        "the fault {fault} never fired"
    );
    d.clear_env();
    d.restart();

    let tip = d.tip("p");
    assert!(
        tip == before || tip == before + 3,
        "{fault}: the destination holds a part of the graft: @{before} -> @{tip}"
    );
    let copies = tempfile::tempdir().unwrap();
    let report = jig_store::backup(d.home.path(), copies.path(), &Default::default()).unwrap();
    let check = jig_store::verify_backup(&report.dir, false, &[]).unwrap();
    assert!(check.problems.is_empty(), "{fault}: {:?}", check.problems);
    if tip == before {
        let again = d.ok("graft", graft);
        assert_eq!(again["tx"], before + 3, "{fault}: {again}");
    }
    assert_eq!(d.tip("p"), before + 3);
}

#[test]
fn killed_before_the_records_are_written() {
    killed_at("group_intent");
}

#[test]
fn killed_with_some_records_written() {
    killed_at("group_between");
}

#[test]
fn killed_with_every_record_written() {
    killed_at("group_written");
}

/// What makes a graft from a folder take more than one write.
#[derive(Clone, Copy)]
enum Stop {
    /// The third step clashes with the destination.
    Clash,
    /// The third step is held for a person.
    Held,
    /// The destination has a reversion, of something none of the steps brings back.
    Reversion,
}

/// `v1` with three changes to carry over, a folder on principal to graft them from, and the request.
fn folder_graft(d: &Daemon, stop: Stop) -> serde_json::Value {
    let zone = "[[approval.zones]]\nname = \"z\"\npaths = [\"z.txt\"]\n";
    let toml = if matches!(stop, Stop::Held) { zone } else { "" };
    let p = synthetic_project(&[("a.txt", "uno\n"), ("jig.toml", toml)]);
    d.import("p", p.path(), false);
    d.ok(
        "trunk_create",
        json!({"project": "p", "name": "v1", "origin": "principal@1", "purpose": "prueba"}),
    );
    land_on(d, "v1", "b.txt");
    land_on(d, "v1", "c.txt");
    match stop {
        Stop::Held => {
            let (folder, path) = d.start_on("v1", "zone");
            write(&path, "z.txt", "z\n");
            let held = d.ok(
                "land",
                json!({"folder": folder, "agent": "a1", "motive": "z"}),
            );
            d.ok(
                "approve",
                json!({"project": "p", "trunk": "v1", "id": held["approval"], "by": "jefa", "human": "jefa"}),
            );
        }
        _ => land_on(d, "v1", "a.txt"),
    }
    match stop {
        Stop::Clash => {
            let (folder, path) = d.start_on("principal", "other");
            write(&path, "a.txt", "otro\n");
            d.ok(
                "land",
                json!({"folder": folder, "agent": "a1", "motive": "otro"}),
            );
        }
        Stop::Reversion => {
            land_on(d, "principal", "r.txt");
            let of = d.tip("p");
            d.ok("revert", json!({"project": "p", "tx": of, "motive": "r"}));
        }
        Stop::Held => {}
    }
    let (folder, _) = d.start_on("principal", "graft");
    json!({"folder": folder, "agent": "a1", "source": "v1@2..v1@4", "motive": "los tres"})
}

/// Killed while writing the steps that enter: none of them does.
fn folder_graft_killed(stop: Stop) {
    let mut d = Daemon::launch_with_env(&[], &[("JIG_FAULT", "group_between")]);
    let graft = folder_graft(&d, stop);
    let before = d.tip("p");
    let _stream = send_and_forget(&d.socket(), "graft-1", "graft", graft);
    assert!(
        wait_until(Duration::from_secs(60), || d.has_exited()),
        "the steps were not written as one"
    );
    d.clear_env();
    d.restart();
    assert_eq!(d.tip("p"), before);
}

#[test]
fn a_folder_graft_that_clashes_is_killed_and_keeps_no_part() {
    folder_graft_killed(Stop::Clash);
}

#[test]
fn a_folder_graft_with_a_held_step_is_killed_and_keeps_no_part() {
    folder_graft_killed(Stop::Held);
}

#[test]
fn a_folder_graft_over_a_reversion_is_killed_and_keeps_no_part() {
    folder_graft_killed(Stop::Reversion);
}

#[test]
fn a_folder_graft_ends_the_same_as_before() {
    let d = Daemon::launch();
    let graft = folder_graft(&d, Stop::Clash);
    let before = d.tip("p");
    let e = d.err("graft", graft);
    assert_eq!(e["details"]["reason"], "graft_conflict", "{e}");
    assert_eq!(e["details"]["grafted"].as_array().unwrap().len(), 2, "{e}");
    assert_eq!(e["details"]["remaining"], serde_json::Value::Null, "{e}");
    assert_eq!(d.tip("p"), before + 2);

    let d = Daemon::launch();
    let graft = folder_graft(&d, Stop::Held);
    let before = d.tip("p");
    let held = d.ok("graft", graft);
    assert_eq!(held["pending"], true, "{held}");
    assert_eq!(held["grafted"].as_array().unwrap().len(), 2, "{held}");
    assert_eq!(d.tip("p"), before + 2);

    let d = Daemon::launch();
    let graft = folder_graft(&d, Stop::Reversion);
    let before = d.tip("p");
    let done = d.ok("graft", graft);
    assert_eq!(done["grafted"].as_array().unwrap().len(), 3, "{done}");
    assert_eq!(done["tx"], before + 3, "{done}");
}

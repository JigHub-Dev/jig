//! `jigd` killed in the middle of an operation on a folder somebody took with `start`: after the
//! restart the folder is still theirs, holds their work, and the operation can be asked again.

mod common;

use std::path::PathBuf;
use std::time::Duration;

use common::{Daemon, read, send_and_forget, synthetic_project, wait_until, write};
use serde_json::{Value, json};

const BASE: &str = "uno\ndos\ntres\n";

/// A project with two agents' folders, `mine` holding a draft.
fn two_folders(toml: &str) -> (Daemon, (String, PathBuf), (String, PathBuf)) {
    let d = Daemon::launch();
    let p = synthetic_project(&[
        ("jig.toml", toml),
        ("a.txt", BASE),
        ("db/0001_init.sql", "x\n"),
    ]);
    d.import("p", p.path(), false);
    let mine = d.start("p", "mine", "a1");
    let other = d.start("p", "other", "a2");
    (d, mine, other)
}

/// Sends `op` to a server that dies at `point`, then starts it again without the fault.
fn killed_at(d: &mut Daemon, point: &str, id: &str, op: &str, args: Value) {
    d.stop();
    d.set_env("JIG_FAULT", point);
    d.restart();
    let _stream = send_and_forget(&d.socket(), id, op, args);
    assert!(
        wait_until(Duration::from_secs(60), || d.has_exited()),
        "the point {point} was never reached"
    );
    d.clear_env();
    d.restart();
}

fn status(d: &Daemon, folder: &str) -> Value {
    d.ok("status", json!({"folder": folder}))
}

fn busy_with(d: &Daemon, folder: &str, task: &str) {
    let file = d
        .home
        .path()
        .join(format!("projects/p/folders/{folder}.json"));
    let card: Value = serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
    assert_eq!(card["state"], "busy", "{card}");
    assert_eq!(card["task"], task, "{card}");
}

fn land_args(folder: &str) -> Value {
    json!({"folder": folder, "agent": "a1", "motive": "m"})
}

#[test]
fn a_land_killed_before_the_record_keeps_the_draft_and_enters_once() {
    let (mut d, (f, path), _) = two_folders("");
    write(&path, "a.txt", "mio\n");
    let tip = d.tip("p");
    killed_at(&mut d, "land_before_append", "l1", "land", land_args(&f));
    busy_with(&d, &f, "mine");
    assert_eq!(d.tip("p"), tip);
    assert_eq!(read(&path, "a.txt"), "mio\n");
    let again = d.call_with_id("l1", "land", land_args(&f));
    assert_eq!(again["result"]["tx"], tip + 1, "{again}");
    assert_eq!(d.tip("p"), tip + 1);
}

/// A renumbered migration is what would enter twice.
const RENUMBER: &str = "[[merge.sequence]]\npaths = [\"db/*.sql\"]\non_duplicate = \"renumber\"\n";

/// Both folders add migration 0002; the other one lands first, mine is killed after its record.
fn migration_land_killed(point: &str) -> (Daemon, String, PathBuf, u64) {
    let (mut d, (f, path), (o, other)) = two_folders(RENUMBER);
    write(&other, "db/0002_a.sql", "a\n");
    d.ok("land", json!({"folder": o, "agent": "a2", "motive": "a"}));
    write(&path, "db/0002_b.sql", "b\n");
    let tip = d.tip("p") + 1;
    killed_at(&mut d, point, "l1", "land", land_args(&f));
    busy_with(&d, &f, "mine");
    assert_eq!(d.tip("p"), tip);
    (d, f, path, tip)
}

fn the_migration_is_in_once(d: &Daemon, f: &str, path: &std::path::Path, tip: u64) {
    assert_eq!(d.tip("p"), tip);
    assert_eq!(read(path, "db/0003_b.sql"), "b\n");
    assert!(!path.join("db/0002_b.sql").exists());
    assert_eq!(status(d, f)["draft"]["total"], 0);
}

#[test]
fn a_land_killed_after_the_record_is_answered_when_asked_again() {
    for point in ["land_after_append", "apply_intent", "apply_written"] {
        let (d, f, path, tip) = migration_land_killed(point);
        let again = d.call_with_id("l1", "land", land_args(&f));
        assert_eq!(again["result"]["tx"], tip, "{point}: {again}");
        the_migration_is_in_once(&d, &f, &path, tip);
    }
}

/// A client that did not keep the request (another program, a lost file) lands anew.
#[test]
fn a_new_land_after_one_that_entered_enters_nothing_twice() {
    for point in ["land_after_append", "apply_intent", "apply_written"] {
        let (d, f, path, tip) = migration_land_killed(point);
        let next = d.ok("land", land_args(&f));
        assert_eq!(d.tip("p"), tip, "{point}: {next}");
        the_migration_is_in_once(&d, &f, &path, tip);
    }
}

#[test]
fn a_sync_killed_midway_keeps_the_draft_and_can_be_repeated() {
    for point in ["apply_intent", "apply_written"] {
        let (mut d, (f, path), (o, other)) = two_folders("");
        write(&other, "incoming.txt", "nuevo\n");
        write(&other, "src/mod0/file0.rs", "// changed\n");
        d.ok("land", json!({"folder": o, "agent": "a2", "motive": "o"}));
        write(&path, "a.txt", "mio\n");
        write(&path, "draft.txt", "borrador\n");
        killed_at(
            &mut d,
            point,
            "s1",
            "sync",
            json!({"folder": f, "agent": "a1"}),
        );
        busy_with(&d, &f, "mine");
        // Still editing when the server comes back.
        write(&path, "later.txt", "despues\n");
        d.ok("sync", json!({"folder": f, "agent": "a1"}));
        assert_eq!(read(&path, "a.txt"), "mio\n", "{point}");
        assert_eq!(read(&path, "draft.txt"), "borrador\n", "{point}");
        assert_eq!(read(&path, "later.txt"), "despues\n", "{point}");
        assert_eq!(read(&path, "incoming.txt"), "nuevo\n", "{point}");
        assert_eq!(read(&path, "src/mod0/file0.rs"), "// changed\n", "{point}");
        assert_eq!(status(&d, &f)["draft"]["total"], 3, "{point}");
    }
}

fn marks(text: &str) -> usize {
    text.lines().filter(|l| l.starts_with("<<<<<<<")).count()
}

/// The marks a killed `sync` wrote are known as marks: they never enter, and are not nested.
#[test]
fn a_sync_killed_after_writing_marks_still_knows_them() {
    for point in ["marks_written", "apply_intent#2", "apply_written#2"] {
        let (mut d, (f, path), (o, other)) = two_folders("");
        write(&other, "a.txt", "uno\nOTRO\ntres\n");
        d.ok("land", json!({"folder": o, "agent": "a2", "motive": "o"}));
        write(&path, "a.txt", "uno\nMIO\ntres\n");
        let tip = d.tip("p");
        killed_at(
            &mut d,
            point,
            "s1",
            "sync",
            json!({"folder": f, "agent": "a1"}),
        );
        busy_with(&d, &f, "mine");
        let landed = d.call("land", land_args(&f));
        assert_eq!(landed["ok"], false, "{point}: {landed}");
        assert_eq!(d.tip("p"), tip, "{point}");
        d.ok("sync", json!({"folder": f, "agent": "a1"}));
        let text = read(&path, "a.txt");
        assert_eq!(marks(&text), 1, "{point}: {text}");
        assert!(
            text.contains("MIO") && text.contains("OTRO"),
            "{point}: {text}"
        );
    }
}

/// A graft that clashes leaves marks in the folder: killed right there, they never enter the trunk.
#[test]
fn a_graft_killed_after_writing_marks_never_lands_them() {
    for point in ["marks_written", "apply_intent", "apply_written"] {
        let (mut d, (f, path), (o, other)) = two_folders("");
        d.ok("release", json!({"folder": f, "agent": "a1"}));
        d.ok("release", json!({"folder": o, "agent": "a2"}));
        drop((path, other));
        d.ok(
            "trunk_create",
            json!({"project": "p", "name": "v1", "origin": "principal@1", "purpose": "x"}),
        );
        let change = |d: &Daemon, trunk: &str, text: &str| {
            let r = d.ok(
                "start",
                json!({"project": "p", "trunk": trunk, "task": text, "agent": "a2"}),
            );
            let folder = r["folder"].as_str().unwrap().to_string();
            write(&PathBuf::from(r["path"].as_str().unwrap()), "a.txt", text);
            d.ok(
                "land",
                json!({"folder": folder, "agent": "a2", "motive": "c"}),
            );
            d.ok("release", json!({"folder": folder, "agent": "a2"}));
        };
        change(&d, "v1", "uno\nDE V1\ntres\n");
        change(&d, "principal", "uno\nDE PRINCIPAL\ntres\n");
        let (f, path) = d.start("p", "mine", "a1");
        let tip = d.tip("p");
        let graft = json!({"folder": f, "agent": "a1", "source": "v1@2", "motive": "g"});
        killed_at(&mut d, point, "g1", "graft", graft);
        busy_with(&d, &f, "mine");
        let text = read(&path, "a.txt");
        let landed = d.call("land", land_args(&f));
        assert_eq!(d.tip("p"), tip, "{point}: marks entered: {landed} {text}");
        let text = read(&path, "a.txt");
        assert!(
            text.contains("DE V1") && text.contains("DE PRINCIPAL"),
            "{point}: {text}"
        );
    }
}

#[test]
fn a_release_killed_midway_loses_nothing_and_can_be_repeated() {
    for point in ["release_before_save", "release_after_save"] {
        let (mut d, (f, path), _) = two_folders("");
        write(&path, "a.txt", BASE);
        killed_at(
            &mut d,
            point,
            "r1",
            "release",
            json!({"folder": f, "agent": "a1"}),
        );
        let again = d.ok("release", json!({"folder": f, "agent": "a1"}));
        assert_eq!(again["folder"], f.as_str(), "{point}: {again}");
        assert_eq!(read(&path, "a.txt"), BASE, "{point}");
        d.start("p", "next", "a3");
    }
}

#[test]
fn a_partial_land_killed_after_its_record_keeps_what_stayed_as_draft() {
    for point in ["land_after_append", "apply_intent", "apply_written"] {
        let (mut d, (f, path), _) = two_folders("");
        write(&path, "a.txt", "mio\n");
        write(&path, "draft.txt", "borrador\n");
        write(&path, "src/mod0/file0.rs", "// a medias\n");
        let mut args = land_args(&f);
        args["paths"] = json!(["a.txt"]);
        let tip = d.tip("p") + 1;
        killed_at(&mut d, point, "l1", "land", args.clone());
        let again = d.call_with_id("l1", "land", args);
        assert_eq!(again["result"]["tx"], tip, "{point}: {again}");
        assert_eq!(read(&path, "a.txt"), "mio\n", "{point}");
        assert_eq!(read(&path, "draft.txt"), "borrador\n", "{point}");
        assert_eq!(read(&path, "src/mod0/file0.rs"), "// a medias\n", "{point}");
        assert_eq!(status(&d, &f)["draft"]["total"], 2, "{point}");
    }
}

/// A `jigd` that lost its socket is alive and unreachable, and keeps another from starting.
#[test]
fn a_server_that_loses_its_socket_ends() {
    let mut d = Daemon::launch();
    std::fs::remove_file(d.socket()).unwrap();
    assert!(wait_until(Duration::from_secs(30), || d.has_exited()));
    assert!(!d.exit_status().unwrap().success());
    d.stop();
    d.restart();
}

#[test]
fn a_start_killed_midway_is_redone_whole() {
    // A folder of a template is brought up to the tip by an apply; any other is put there at once.
    for (point, template) in [
        ("apply_intent", true),
        ("apply_written", true),
        ("start_placed", false),
        ("start_ready", false),
    ] {
        // The template is the imported directory itself: it has to outlive the starts.
        let source = synthetic_project(&[("a.txt", "old\n")]);
        let mut d = if template {
            let d = Daemon::launch();
            let p = &source;
            d.import("p", p.path(), true);
            let (folder, path) = d.start("p", "mine", "a1");
            // The trunk moves past the template, so that the next start has something to apply.
            write(&path, "a.txt", BASE);
            d.ok("land", land_args(&folder));
            d
        } else {
            two_folders("").0
        };
        let args = json!({"project": "p", "task": "cortada", "agent": "a3"});
        killed_at(&mut d, point, "st1", "start", args.clone());
        let again = d.call_with_id("st1", "start", args);
        assert_eq!(again["ok"], true, "{point}: {again}");
        let path = PathBuf::from(again["result"]["path"].as_str().unwrap());
        assert_eq!(read(&path, "a.txt"), BASE, "{point}");
        let folder = again["result"]["folder"].as_str().unwrap();
        assert_eq!(status(&d, folder)["draft"]["total"], 0, "{point}");
        d.ok("release", json!({"folder": folder, "agent": "a3"}));
    }
}

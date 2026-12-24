//! P16 §3: with `[server] host_only = true` in `jigd.toml`, `jigd` runs no command of any project. Every
//! command of the test projects writes to a witness file that must never appear.

mod common;

use std::path::Path;
use std::time::Duration;

use common::Daemon;
use serde_json::{Value, json};
use tempfile::TempDir;

/// A project whose every command appends its name to `witness`.
fn project(witness: &Path) -> TempDir {
    let w = witness.display();
    let toml = format!(
        r#"[commands]
check = "echo check >> {w}"
relocate = "echo relocate >> {w}"
setup = "echo setup >> {w}"

[[zones]]
name = "dinero"
paths = ["money/**"]
command = "echo zone >> {w}"

[[merge.rules]]
paths = ["lock.txt"]
rule = "regenerate"
command = "echo regenerate >> {w}; cat in/*.txt > lock.txt"

[resolver]
enabled = true
command = "echo resolver >> {w}"
sandbox = false

[verify]
enabled = true
mode = "idle"
idle_load_below = 1000.0
busy_when = "echo busy_when >> {w}; false"
command = "echo verify >> {w}"
"#
    );
    let dir = tempfile::Builder::new().prefix("p").tempdir().unwrap();
    for (path, content) in [
        ("jig.toml", toml.as_str()),
        ("a.txt", "uno\n"),
        ("in/a.txt", "a\n"),
        ("lock.txt", "a\n"),
        ("money/m.txt", "1\n"),
    ] {
        let file = dir.path().join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, content).unwrap();
    }
    dir
}

fn land(d: &Daemon, folder: &str) -> Value {
    d.ok("land", json!({"folder": folder, "motive": "cambio"}))
}

#[test]
fn with_host_only_no_project_command_ever_runs() {
    let out = tempfile::tempdir().unwrap();
    let witness = out.path().join("testigo");
    let config = out.path().join("jigd.toml");
    std::fs::write(&config, "[server]\nhost_only = true\n").unwrap();
    let d = Daemon::launch_with(&["--net-config", config.to_str().unwrap()]);
    let src = project(&witness);
    d.import("demo", src.path(), true);
    // Without a template a new folder would run `setup`.
    d.import("otro", src.path(), false);
    d.start("otro", "preparar", "c");

    let (f1, p1) = d.start("demo", "primero", "a");
    let (f2, p2) = d.start("demo", "segundo", "b");
    let (f3, p3) = d.start("demo", "tercero", "c");
    std::fs::write(p1.join("a.txt"), "de a\n").unwrap();
    std::fs::write(p1.join("lock.txt"), "de a\n").unwrap();
    std::fs::write(p1.join("money/m.txt"), "2\n").unwrap();
    // Joining stays immediate, and says nothing was checked.
    let landed = land(&d, &f1);
    assert_eq!(landed["checked"], false, "{landed}");

    // What needs a command to join is refused with the reason.
    std::fs::write(p2.join("lock.txt"), "de b\n").unwrap();
    std::fs::write(p2.join("in/b.txt"), "b\n").unwrap();
    let refused = d.err("land", json!({"folder": f2, "motive": "lock"}));
    assert_eq!(refused["code"], "Unsupported", "{refused}");
    assert_eq!(refused["details"]["reason"], "host_only", "{refused}");
    // The project's command is never handed to the agent to run.
    let said = refused["message"].as_str().unwrap();
    assert!(said.contains("no la corras por tu cuenta"), "{said}");
    assert!(refused["details"]["commands"].is_null(), "{refused}");
    let synced = d.ok("sync", json!({"folder": f2}));
    // Her own version is still there, as a conflict she closes.
    assert_eq!(synced["conflicts"][0]["path"], "lock.txt", "{synced}");
    assert_eq!(std::fs::read(p2.join("lock.txt")).unwrap(), b"de b\n");
    d.ok(
        "resolve",
        json!({"folder": f2, "path": "lock.txt", "take": "theirs"}),
    );
    land(&d, &f2);

    // A real conflict goes back to the agent: the resolver does not run.
    std::fs::write(p3.join("a.txt"), "de c\n").unwrap();
    let conflict = d.err("land", json!({"folder": f3, "motive": "choque"}));
    assert_eq!(conflict["code"], "Conflict", "{conflict}");

    let repair = d.err("repair", json!({"project": "demo", "tx": 1}));
    assert_eq!(repair["details"]["reason"], "host_only", "{repair}");

    // No runner: the trunk stays untested.
    d.ok("verify_now", json!({"project": "demo"}));
    std::thread::sleep(Duration::from_secs(3));
    let status = d.ok("verify_status", json!({"project": "demo"}));
    assert!(status["green"]["tx"].is_null(), "{status}");

    let ran = std::fs::read_to_string(&witness).unwrap_or_default();
    assert!(ran.is_empty(), "se ejecutó: {ran}");
}

#[test]
fn a_change_of_a_generated_file_alone_is_not_told_it_is_already_there() {
    let out = tempfile::tempdir().unwrap();
    let config = out.path().join("jigd.toml");
    std::fs::write(&config, "[server]\nhost_only = true\n").unwrap();
    let d = Daemon::launch_with(&["--net-config", config.to_str().unwrap()]);
    let src = project(&out.path().join("testigo"));
    d.import("demo", src.path(), true);
    let (f1, p1) = d.start("demo", "primero", "a");
    let (f2, p2) = d.start("demo", "segundo", "b");
    std::fs::write(p1.join("lock.txt"), "de a\n").unwrap();
    land(&d, &f1);
    std::fs::write(p2.join("lock.txt"), "de b\n").unwrap();
    let refused = d.err("land", json!({"folder": f2, "motive": "lock"}));
    assert_eq!(refused["details"]["reason"], "host_only", "{refused}");
    assert_eq!(std::fs::read(p2.join("lock.txt")).unwrap(), b"de b\n");
}

#[test]
fn a_project_cannot_widen_the_filter_of_a_server_that_does_not_let_it() {
    for settings in [
        "[server]\nhost_only = true\nprojects_widen_filter = true\n",
        "[server]\nprojects_widen_filter = false\n",
    ] {
        let out = tempfile::tempdir().unwrap();
        let config = out.path().join("jigd.toml");
        std::fs::write(&config, settings).unwrap();
        let d = Daemon::launch_with(&["--net-config", config.to_str().unwrap()]);
        let src = tempfile::tempdir().unwrap();
        std::fs::write(src.path().join("jig.toml"), "[land]\nallow = [\"**\"]\n").unwrap();
        std::fs::write(src.path().join("tool"), b"\x7fELF\x02\x01").unwrap();
        let imported = d.import("demo", src.path(), false);
        assert_eq!(imported["excluded_count"], 1, "{settings}: {imported}");

        let (folder, path) = d.start("demo", "binario", "a");
        std::fs::write(path.join("other"), b"\x7fELF\x02\x01").unwrap();
        let refused = d.err("land", json!({"folder": folder, "motive": "binario"}));
        assert_eq!(refused["details"]["reason"], "not_source", "{refused}");
    }
}

#[test]
fn without_the_switch_the_same_project_runs_its_commands() {
    let out = tempfile::tempdir().unwrap();
    let witness = out.path().join("testigo");
    let d = Daemon::launch();
    let src = project(&witness);
    d.import("demo", src.path(), true);
    let (f, p) = d.start("demo", "primero", "a");
    std::fs::write(p.join("a.txt"), "de a\n").unwrap();
    let landed = land(&d, &f);
    assert_eq!(landed["checked"], true, "{landed}");
    assert!(landed.get("check_skipped").is_none(), "{landed}");
    let ran = std::fs::read_to_string(&witness).unwrap_or_default();
    assert!(ran.contains("check"), "{ran}");
}

/// A change a person approved that was left half-way enters at the next start. If that start is
/// `host_only`, it enters without a single command, from the first instant.
#[test]
fn an_approved_change_redriven_at_a_host_only_start_runs_nothing() {
    let out = tempfile::tempdir().unwrap();
    let witness = out.path().join("testigo");
    let config = out.path().join("jigd.toml");
    std::fs::write(&config, "[server]\n").unwrap();
    let mut d = Daemon::launch_with(&["--net-config", config.to_str().unwrap()]);
    let toml = format!(
        "[commands]\ncheck = \"echo check >> {}\"\n\n[approval]\ncommands = [\"check\"]\n\n\
         [[approval.zones]]\nname = \"dinero\"\npaths = [\"money/**\"]\n",
        witness.display()
    );
    let src = common::synthetic_project(&[("jig.toml", &toml), ("money/m.txt", "1\n")]);
    d.import("p", src.path(), false);

    // The control: without `host_only` the command does run and leaves its witness.
    let (free, path) = d.start("p", "libre", "a");
    std::fs::write(path.join("README.md"), "otro\n").unwrap();
    land(&d, &free);
    assert!(witness.exists(), "the check writes the witness");

    let (held, path) = d.start("p", "dinero", "b");
    std::fs::write(path.join("money/m.txt"), "2\n").unwrap();
    let pending = land(&d, &held);
    let id = pending["approval"].as_str().unwrap().to_string();
    let tip = d.tip("p");

    // A crash after the decision was saved and before the entry, then a restart that only hosts.
    d.stop();
    let file = d
        .home
        .path()
        .join("projects/p/approvals")
        .join(format!("{id}.json"));
    let mut record: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    record["state"] = json!("approved");
    record["decision"] = json!({"by": "ana", "time": 1});
    std::fs::write(&file, serde_json::to_vec(&record).unwrap()).unwrap();
    std::fs::remove_file(&witness).unwrap();
    std::fs::write(&config, "[server]\nhost_only = true\n").unwrap();
    d.restart();

    assert!(
        common::wait_until(Duration::from_secs(20), || {
            d.ok("approval", json!({"project": "p", "id": id}))["state"] == "landed"
        }),
        "the approved change must enter after the restart"
    );
    assert_eq!(d.tip("p"), tip + 1);
    assert!(!witness.exists(), "no process of the project was started");
}

/// A change that enters a server that runs nothing says it was not tested, in the answer and in the
/// trunk's event.
#[test]
fn a_host_only_land_says_it_entered_unchecked_and_why() {
    let out = tempfile::tempdir().unwrap();
    let config = out.path().join("jigd.toml");
    std::fs::write(&config, "[server]\nhost_only = true\n").unwrap();
    let d = Daemon::launch_with(&["--net-config", config.to_str().unwrap()]);
    let src = project(&out.path().join("testigo"));
    d.import("demo", src.path(), false);
    let plain = common::synthetic_project(&[("a.txt", "uno\n")]);
    d.import("sin-check", plain.path(), false);

    for (name, why) in [("demo", "host_only"), ("sin-check", "no_check_declared")] {
        let (folder, path) = d.start(name, "cambio", "a");
        std::fs::write(path.join("a.txt"), "dos\n").unwrap();
        let landed = land(&d, &folder);
        assert_eq!(landed["checked"], false, "{landed}");
        assert_eq!(landed["check_skipped"], why, "{landed}");
        let diary = d.ok("events", json!({"project": name, "after": 0}));
        let event = diary["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["type"] == "land_entered")
            .unwrap_or_else(|| panic!("{diary}"));
        assert_eq!(event["checked"], false, "{event}");
        assert_eq!(event["check_skipped"], why, "{event}");
    }
}

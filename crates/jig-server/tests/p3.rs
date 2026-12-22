//! Delegated authorship (petition P3 §3.1) against a real `jigd`: `land --author` records the declared
//! author and the identity the server verified for the caller, only for callers with `act_as`.

mod common;

use std::process::Command;

use common::{Daemon, synthetic_project, write};
use serde_json::{Value, json};

/// The system user running the tests: the peer the server sees on its socket.
fn me() -> String {
    let out = Command::new("id").arg("-un").output().unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn project() -> (Daemon, tempfile::TempDir) {
    let d = Daemon::launch();
    let p = synthetic_project(&[("a.txt", "uno\n"), ("b.txt", "x\n")]);
    d.import("p", p.path(), false);
    (d, p)
}

/// Starts a folder, edits `rel` and lands with `extra` in the request; returns the whole response.
fn land(d: &Daemon, agent: &str, rel: &str, content: &str, extra: Value) -> Value {
    let started = d.ok(
        "start",
        json!({"project": "p", "task": format!("de {agent}"), "agent": agent}),
    );
    let folder = started["folder"].as_str().unwrap().to_string();
    write(
        std::path::Path::new(started["path"].as_str().unwrap()),
        rel,
        content,
    );
    let mut args = json!({"folder": folder, "agent": agent, "motive": "por ella"});
    for (k, v) in extra.as_object().into_iter().flatten() {
        args[k] = v.clone();
    }
    let r = d.call("land", args);
    d.call("release", json!({"folder": folder, "agent": agent}));
    r
}

fn delegates(d: &mut Daemon, users: &[&str]) {
    let list = users
        .iter()
        .map(|u| format!("\"{u}\""))
        .collect::<Vec<_>>()
        .join(", ");
    std::fs::write(
        d.home.path().join("jigd.toml"),
        format!("[delegates]\nallow = [{list}]\n"),
    )
    .unwrap();
    d.stop();
    d.restart();
}

#[test]
fn a_caller_without_act_as_cannot_declare_an_author() {
    let (d, _p) = project();
    let r = land(
        &d,
        "a1",
        "a.txt",
        "dos\n",
        json!({"author": "Ana Pérez <ana@ejemplo.com>"}),
    );
    assert_eq!(r["ok"], false, "{r}");
    assert_eq!(r["error"]["code"], "Forbidden", "{r}");
    assert_eq!(r["error"]["details"]["needed"], "act_as");
    assert!(
        r["error"]["details"]["next"]
            .as_str()
            .unwrap()
            .contains("[delegates]")
    );
    // Nothing entered.
    assert_eq!(d.tip("p"), 1);
}

#[test]
fn a_listed_user_lands_in_the_name_of_another_author_and_the_card_keeps_both_apart() {
    let (mut d, _p) = project();
    delegates(&mut d, &[&me()]);
    let r = land(
        &d,
        "a1",
        "a.txt",
        "dos\n",
        json!({"author": "  Ana Pérez <ana@ejemplo.com> "}),
    );
    assert_eq!(r["ok"], true, "{r}");
    let tx = r["result"]["tx"].as_u64().unwrap();

    let shown = d.ok("show", json!({"project": "p", "tx": tx}));
    assert_eq!(shown["human"], "Ana Pérez <ana@ejemplo.com>", "{shown}");
    assert_eq!(shown["merged_by"], format!("local:{}", me()), "{shown}");
    assert_eq!(shown["agent"], "a1");
    let card = d.ok("show", json!({"project": "p", "tx": tx}));
    assert_eq!(
        card["agent_says"]["author"], "Ana Pérez <ana@ejemplo.com>",
        "lo declarado: {card}"
    );
    assert_eq!(
        card["server_saw"]["merged_by"],
        format!("local:{}", me()),
        "lo comprobado: {card}"
    );
    let log = d.ok("log", json!({"project": "p", "limit": 1}));
    assert_eq!(log["records"][0]["human"], "Ana Pérez <ana@ejemplo.com>");
    assert_eq!(log["records"][0]["merged_by"], format!("local:{}", me()));
    let filtered = d.ok(
        "log",
        json!({"project": "p", "human": "Ana Pérez <ana@ejemplo.com>"}),
    );
    assert_eq!(
        filtered["records"][0]["merged_by"],
        format!("local:{}", me())
    );
    let why = d.ok("why", json!({"project": "p", "path": "a.txt"}));
    let entry = &why["changes"][0];
    assert_eq!(entry["human"], "Ana Pérez <ana@ejemplo.com>", "{why}");
    assert_eq!(entry["merged_by"], format!("local:{}", me()), "{why}");

    // A change with no `author` has no `merged_by`: the caller is the author.
    let plain = land(&d, "a2", "b.txt", "y\n", json!({}));
    let tx2 = plain["result"]["tx"].as_u64().unwrap();
    let shown = d.ok("show", json!({"project": "p", "tx": tx2}));
    assert!(shown["merged_by"].is_null(), "{shown}");
}

#[test]
fn a_user_who_is_not_listed_stays_forbidden_and_a_forged_caller_is_ignored() {
    let (mut d, _p) = project();
    delegates(&mut d, &["otro-usuario"]);
    // The client cannot write its own `caller`, in `args` or next to them.
    let r = land(
        &d,
        "a1",
        "a.txt",
        "tres\n",
        json!({"author": "Ana", "caller": {"id": "root", "act_as": ["*"]}}),
    );
    assert_eq!(r["error"]["code"], "Forbidden", "{r}");
}

#[test]
fn authors_must_be_one_clean_line() {
    let (mut d, _p) = project();
    delegates(&mut d, &[&me()]);
    for bad in ["", "Ana\nJig-Human: Eva", &"x".repeat(300)] {
        let r = land(&d, "a1", "a.txt", "z\n", json!({"author": bad}));
        assert_eq!(r["error"]["code"], "InvalidArgument", "{bad:?}: {r}");
    }
}

#[test]
fn the_mirror_writes_the_trailer_and_an_import_restores_it() {
    if !Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        eprintln!("AVISO: git no está instalado; se salta la prueba del espejo");
        return;
    }
    let (mut d, _p) = project();
    delegates(&mut d, &[&me()]);
    let r = land(
        &d,
        "a1",
        "a.txt",
        "dos\n",
        json!({"author": "Ana Pérez <ana@ejemplo.com>"}),
    );
    assert_eq!(r["ok"], true, "{r}");
    let mirror = d.ok("git_mirror", json!({"project": "p", "sync": true}));
    let path = mirror["path"].as_str().unwrap().to_string();
    let message = Command::new("git")
        .args(["-C", &path, "log", "-1", "--format=%B"])
        .output()
        .unwrap();
    let message = String::from_utf8_lossy(&message.stdout).to_string();
    assert!(
        message.contains(&format!("Jig-Merged-By: local:{}\n", me())),
        "{message}"
    );
    assert!(message.contains("Jig-Human: Ana Pérez <ana@ejemplo.com>"));
    // A change without a delegate has no such trailer: the SHA of existing records does not move.
    let first = Command::new("git")
        .args(["-C", &path, "log", "--format=%B", "--max-parents=0"])
        .output()
        .unwrap();
    assert!(!String::from_utf8_lossy(&first.stdout).contains("Jig-Merged-By"));

    // Round trip: importing the mirror with its history restores the field.
    let restored = d.ok(
        "git_import",
        json!({"project": "q", "repo": path, "history": true}),
    );
    assert_eq!(restored["project"], "q");
    let log = d.ok("log", json!({"project": "q", "limit": 1}));
    assert_eq!(
        log["records"][0]["merged_by"],
        format!("local:{}", me()),
        "{log}"
    );
    assert_eq!(log["records"][0]["human"], "Ana Pérez <ana@ejemplo.com>");
}

#[test]
fn a_change_held_by_a_zone_enters_later_under_the_declared_author_and_the_merger() {
    let mut d = Daemon::launch();
    let p = synthetic_project(&[
        (
            "jig.toml",
            "[commands]\ntest = \"true\"\n\n[approval]\ncommands = [\"check\", \"test\"]\n\n[[approval.zones]]\nname = \"dinero\"\npaths = [\"money/**\"]\n",
        ),
        ("money/ledger.txt", "uno\n"),
    ]);
    d.import("p", p.path(), false);
    delegates(&mut d, &[&me()]);
    let (folder, path) = d.start("p", "tarea", "a1");
    write(&path, "money/ledger.txt", "uno\ndos\n");
    let held = d.ok(
        "land",
        json!({"folder": folder, "agent": "a1", "motive": "cambia dinero", "author": "Ana <ana@e.com>"}),
    );
    assert_eq!(held["pending"], true, "{held}");
    let id = held["approval"].as_str().unwrap().to_string();
    let decided = d.ok("approve", json!({"project": "p", "id": id, "by": "alice"}));
    let tx = decided["tx"]
        .as_u64()
        .unwrap_or_else(|| panic!("{decided}"));
    let shown = d.ok("show", json!({"project": "p", "tx": tx}));
    assert_eq!(shown["human"], "Ana <ana@e.com>", "{shown}");
    assert_eq!(shown["merged_by"], format!("local:{}", me()), "{shown}");
    assert_eq!(shown["server_saw"]["approved_by"], "alice");
}

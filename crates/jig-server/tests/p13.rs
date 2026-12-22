//! The party answerable for the agent (petition P13) against a real `jigd`: declared on the socket,
//! recorded in the change, filtered in `log`, written to the mirror and restored by an import.

mod common;

use std::process::Command;

use common::{Daemon, synthetic_project, write};
use serde_json::{Value, json};

fn project(extra: &[(&str, &str)]) -> (Daemon, tempfile::TempDir) {
    let d = Daemon::launch();
    let mut files = vec![("a.txt", "uno\n"), ("b.txt", "x\n")];
    files.extend_from_slice(extra);
    let p = synthetic_project(&files);
    d.import("p", p.path(), false);
    (d, p)
}

fn land(d: &Daemon, agent: &str, rel: &str, content: &str, who: Value) -> Value {
    let mut start = json!({"project": "p", "task": format!("de {agent}"), "agent": agent});
    for (k, v) in who.as_object().into_iter().flatten() {
        start[k] = v.clone();
    }
    let started = d.ok("start", start);
    let folder = started["folder"].as_str().unwrap().to_string();
    write(
        std::path::Path::new(started["path"].as_str().unwrap()),
        rel,
        content,
    );
    let r = d.call(
        "land",
        json!({"folder": folder, "agent": agent, "motive": "m"}),
    );
    d.call("release", json!({"folder": folder, "agent": agent}));
    r
}

#[test]
fn a_declared_responsible_reaches_the_record_the_folders_the_log_and_the_card() {
    let (d, _p) = project(&[]);
    let started = d.ok(
        "start",
        json!({"project": "p", "task": "t", "agent": "a1", "responsible": "r1"}),
    );
    assert_eq!(started["responsible"]["id"], "r1", "{started}");
    assert_eq!(started["responsible"]["kind"], "person");
    assert_eq!(
        started["responsible"]["verified"], false,
        "declarado, no verificado"
    );
    let folder = started["folder"].as_str().unwrap().to_string();
    let status = d.ok("status", json!({"folder": folder, "agent": "a1"}));
    assert_eq!(status["responsible"]["id"], "r1");
    assert_eq!(status["identity"]["responsible"], "declared");
    let folders = d.ok("folders", json!({"project": "p"}));
    assert_eq!(
        folders["folders"][0]["responsible"]["id"], "r1",
        "{folders}"
    );
    let board = d.ok("board", json!({"project": "p"}));
    assert_eq!(board["folders"][0]["responsible"], "r1", "{board}");
    write(
        std::path::Path::new(started["path"].as_str().unwrap()),
        "a.txt",
        "dos\n",
    );
    let landed = d.ok(
        "land",
        json!({"folder": folder, "agent": "a1", "motive": "m"}),
    );
    let tx = landed["tx"].as_u64().unwrap();
    let shown = d.ok("show", json!({"project": "p", "tx": tx}));
    assert_eq!(shown["responsible"]["id"], "r1", "{shown}");
    assert_eq!(shown["agent_says"]["responsible"]["id"], "r1");
    let log = d.ok("log", json!({"project": "p", "limit": 1}));
    assert_eq!(log["records"][0]["responsible"]["id"], "r1");
    // `land` may declare it too, and an organisation has a kind.
    let r = land(
        &d,
        "a2",
        "b.txt",
        "y\n",
        json!({"responsible": "acme", "responsible_kind": "org"}),
    );
    let tx2 = r["result"]["tx"].as_u64().unwrap();
    let shown = d.ok("show", json!({"project": "p", "tx": tx2}));
    assert_eq!(shown["responsible"]["kind"], "org");
    // Filter by responsible; a record with none is not in it.
    let plain = land(&d, "a3", "a.txt", "tres\n", json!({}));
    let tx3 = plain["result"]["tx"].as_u64().unwrap();
    let only = d.ok("log", json!({"project": "p", "responsible": "r1"}));
    let txs: Vec<u64> = only["records"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["tx"].as_u64().unwrap())
        .collect();
    assert_eq!(txs, vec![tx], "{only}");
    let shown = d.ok("show", json!({"project": "p", "tx": tx3}));
    assert!(shown["responsible"].is_null(), "{shown}");
}

#[test]
fn a_malformed_responsible_is_refused() {
    let (d, _p) = project(&[]);
    for (id, kind) in [("a b", None), ("x\ny", None), ("ok", Some("robot"))] {
        let mut a = json!({"project": "p", "task": "t", "agent": "a1", "responsible": id});
        if let Some(k) = kind {
            a["responsible_kind"] = json!(k);
        }
        let e = d.err("start", a);
        assert_eq!(e["code"], "InvalidArgument", "{id:?} {e}");
    }
}

#[test]
fn a_record_without_responsible_is_written_exactly_as_before() {
    let (d, _p) = project(&[]);
    land(&d, "a1", "a.txt", "dos\n", json!({}));
    let log = std::fs::read(d.home.path().join("projects/p/log/trunk.log")).unwrap();
    assert!(
        !String::from_utf8_lossy(&log).contains("responsible"),
        "un registro sin responsable no lleva el campo"
    );
}

#[test]
fn a_project_can_require_a_responsible() {
    let (d, _p) = project(&[("jig.toml", "[project]\nrequire_responsible = true\n")]);
    let started = d.ok("start", json!({"project": "p", "task": "t", "agent": "a1"}));
    assert_eq!(
        started["warnings"][0]["code"], "responsible_required",
        "{started}"
    );
    let folder = started["folder"].as_str().unwrap().to_string();
    write(
        std::path::Path::new(started["path"].as_str().unwrap()),
        "a.txt",
        "dos\n",
    );
    let e = d.err(
        "land",
        json!({"folder": folder, "agent": "a1", "motive": "m"}),
    );
    assert_eq!(e["code"], "Forbidden", "{e}");
    assert_eq!(e["details"]["needed"], "responsible");
    assert_eq!(d.tip("p"), 1);
    let ok = d.ok(
        "land",
        json!({"folder": folder, "agent": "a1", "motive": "m", "responsible": "r1"}),
    );
    assert_eq!(ok["landed"], true, "{ok}");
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
    let (d, _p) = project(&[]);
    land(
        &d,
        "a1",
        "a.txt",
        "dos\n",
        json!({"responsible": "acme", "responsible_kind": "org"}),
    );
    land(&d, "a2", "b.txt", "y\n", json!({}));
    let mirror = d.ok("git_mirror", json!({"project": "p", "sync": true}));
    let path = mirror["path"].as_str().unwrap().to_string();
    let log = |args: &[&str]| {
        let o = Command::new("git")
            .args(["-C", &path, "log"])
            .args(args)
            .output()
            .unwrap();
        String::from_utf8_lossy(&o.stdout).to_string()
    };
    let all = log(&["--format=%B"]);
    assert_eq!(all.matches("Jig-Responsible: acme\n").count(), 1, "{all}");
    assert!(all.contains("Jig-Responsible-Kind: org\n"));
    assert!(
        !all.contains("Jig-Responsible-Verified"),
        "declarado: sin trailer de verificado"
    );
    let restored = d.ok(
        "git_import",
        json!({"project": "q", "repo": path, "history": true}),
    );
    assert_eq!(restored["project"], "q");
    let l = d.ok("log", json!({"project": "q", "limit": 3}));
    let r = &l["records"];
    assert_eq!(r[1]["responsible"]["id"], "acme", "{l}");
    assert_eq!(r[1]["responsible"]["kind"], "org");
    assert!(r[0]["responsible"].is_null());
}

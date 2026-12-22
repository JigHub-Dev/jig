//! Markers of the trunk (petition P2): `@v1.4` and `@produccion` wherever a change goes, fixed and
//! moving, protected, without costing an `@N`, and the Git tags of the fixed ones.

mod common;

use common::{Daemon, synthetic_project, tree, write};
use serde_json::{Value, json};

fn project(extra: &[(&str, &str)]) -> (Daemon, tempfile::TempDir) {
    let d = Daemon::launch();
    let p = synthetic_project(extra);
    d.import("p", p.path(), false);
    (d, p)
}

fn land(d: &Daemon, edits: &[(&str, &str)], motive: &str) -> u64 {
    let started = d.ok(
        "start",
        json!({"project": "p", "task": motive, "agent": "a1"}),
    );
    let folder = started["folder"].as_str().unwrap().to_string();
    let path = std::path::PathBuf::from(started["path"].as_str().unwrap());
    for (rel, content) in edits {
        write(&path, rel, content);
    }
    let landed = d.ok(
        "land",
        json!({"folder": folder, "agent": "a1", "motive": motive}),
    );
    d.ok("release", json!({"folder": folder, "agent": "a1"}));
    landed["tx"].as_u64().unwrap_or_else(|| panic!("{landed}"))
}

fn create(d: &Daemon, name: &str, kind: &str, tx: Value) -> Value {
    d.call(
        "mark_create",
        json!({"project": "p", "name": name, "kind": kind, "tx": tx, "reason": "porque sí", "agent": "ana"}),
    )
}

fn code(response: &Value) -> &str {
    response["error"]["code"]
        .as_str()
        .unwrap_or_else(|| panic!("{response}"))
}

#[test]
fn a_fixed_marker_names_a_change_everywhere_and_never_moves() {
    let (d, _p) = project(&[]);
    let t2 = land(&d, &[("a.txt", "dos\n")], "dos");
    let t3 = land(&d, &[("a.txt", "tres\n")], "tres");
    let before = d.ok("log", json!({"project": "p", "limit": 50}));
    let made = create(&d, "v1.4", "fixed", json!(format!("@{t2}")));
    assert_eq!(made["ok"], true, "{made}");
    assert_eq!(made["result"]["marker"]["tx"], t2);
    // M4: a marker is not a change of the trunk.
    assert_eq!(d.tip("p"), t3);
    assert_eq!(d.ok("log", json!({"project": "p", "limit": 50})), before);
    // M1 and M3: the name stands for the change in every operation that takes one.
    let shown = d.ok("show", json!({"project": "p", "tx": "@v1.4"}));
    assert_eq!(shown["tx"], t2, "{shown}");
    assert_eq!(shown["resolved"]["@v1.4"], t2);
    assert_eq!(shown["markers"][0]["name"], "v1.4");
    let cat = d.ok(
        "cat",
        json!({"project": "p", "tx": "@v1.4", "path": "a.txt"}),
    );
    assert_eq!(cat["tx"], t2);
    let diff = d.ok("diff", json!({"project": "p", "tx": "@v1.4..@punta"}));
    assert_eq!(diff["resolved"]["@punta"], t3, "{diff}");
    let log = d.ok(
        "log",
        json!({"project": "p", "from": "@v1.4", "with_markers": true}),
    );
    let txs: Vec<u64> = log["records"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["tx"].as_u64().unwrap())
        .collect();
    assert!(
        txs.contains(&t2) && txs.contains(&t3) && !txs.contains(&(t2 - 1)),
        "{txs:?}"
    );
    let at2 = log["records"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["tx"] == t2)
        .unwrap();
    assert_eq!(at2["markers"][0]["name"], "v1.4", "{at2}");
    let range = d.ok(
        "log",
        json!({"project": "p", "from": "@v1.4", "to": "@v1.4"}),
    );
    assert_eq!(range["records"].as_array().unwrap().len(), 1);
    // The exported tree is exactly the tree of @2.
    let dest = tempfile::tempdir().unwrap();
    let out = dest.path().join("v");
    d.ok(
        "export",
        json!({"project": "p", "tx": "@v1.4", "dest": out}),
    );
    assert_eq!(std::fs::read_to_string(out.join("a.txt")).unwrap(), "dos\n");
    assert!(tree(&out).iter().any(|(p, _)| p == "README.md"));
    // Fixed: it does not move, it is not recreated, and its name is not reused after a delete.
    let moved = d.call(
        "mark_move",
        json!({"project": "p", "name": "v1.4", "tx": t3, "reason": "x", "agent": "ana"}),
    );
    assert_eq!(code(&moved), "Conflict", "{moved}");
    assert!(moved["error"]["message"].as_str().unwrap().contains("fijo"));
    assert_eq!(code(&create(&d, "v1.4", "fixed", json!(t3))), "Conflict");
    let del = d.ok(
        "mark_delete",
        json!({"project": "p", "name": "v1.4", "reason": "error", "agent": "ana"}),
    );
    assert_eq!(del["deleted"], "v1.4");
    let again = create(&d, "v1.4", "fixed", json!(t3));
    assert!(
        again["error"]["message"]
            .as_str()
            .unwrap()
            .contains("no se reutiliza"),
        "{again}"
    );
    // The history stays in the list of deleted names.
    let list = d.ok("markers", json!({"project": "p"}));
    assert_eq!(list["deleted"][0], "v1.4");
    assert!(list["markers"].as_array().unwrap().is_empty());
}

#[test]
fn moving_markers_move_by_hand_with_their_history_and_the_server_ones_are_reserved() {
    let (d, _p) = project(&[]);
    let t2 = land(&d, &[("a.txt", "dos\n")], "dos");
    let t3 = land(&d, &[("a.txt", "tres\n")], "tres");
    assert_eq!(create(&d, "produccion", "moving", json!(t2))["ok"], true);
    let moved = d.ok("mark_move", json!({"project": "p", "name": "produccion", "tx": "@punta", "reason": "sube", "agent": "beto"}));
    assert_eq!(moved["marker"]["tx"], t3, "{moved}");
    assert_eq!(moved["resolved"]["@punta"], t3);
    let shown = d.ok("markers", json!({"project": "p", "name": "produccion"}));
    let h = shown["marker"]["history"].as_array().unwrap();
    assert_eq!(h.len(), 2);
    assert_eq!(
        (
            h[1]["from"].as_u64(),
            h[1]["tx"].as_u64(),
            h[1]["by"].as_str()
        ),
        (Some(t2), Some(t3), Some("beto"))
    );
    // The move is an event.
    let events = d.ok("events", json!({"project": "p", "after": 0, "limit": 1000}));
    let kinds: Vec<&str> = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["type"].as_str())
        .collect();
    assert!(
        kinds.contains(&"marker_created") && kinds.contains(&"marker_moved"),
        "{kinds:?}"
    );
    // M5: reserved, invalid, missing and unknown.
    for name in ["verde", "verde-completo", "punta"] {
        assert_eq!(
            code(&create(&d, name, "moving", json!(t2))),
            "InvalidArgument",
            "{name}"
        );
    }
    for name in ["12", "Prod", "con espacio"] {
        assert_eq!(
            code(&create(&d, name, "moving", json!(t2))),
            "InvalidArgument",
            "{name}"
        );
    }
    assert_eq!(
        code(&create(&d, "fantasma", "moving", json!(999))),
        "NotFound"
    );
    let unknown = d.call("show", json!({"project": "p", "tx": "@produccon"}));
    assert_eq!(code(&unknown), "NotFound");
    let message = unknown["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("@produccion") && message.contains("@verde"),
        "{message}"
    );
    // No green yet: the reserved name says so instead of guessing.
    let green = d.call("show", json!({"project": "p", "tx": "@verde"}));
    assert_eq!(code(&green), "NotFound", "{green}");
    assert_eq!(
        d.ok("show", json!({"project": "p", "tx": "@punta"}))["tx"],
        t3
    );
}

#[test]
fn a_protected_marker_needs_the_permission_to_move_or_delete() {
    let (d, _p) = project(&[("jig.toml", "[markers.prod]\nprotected = true\n")]);
    let t2 = land(&d, &[("a.txt", "dos\n")], "dos");
    assert_eq!(create(&d, "prod", "moving", json!(1))["ok"], true);
    let denied = d.call(
        "mark_move",
        json!({"project": "p", "name": "prod", "tx": t2, "reason": "x", "agent": "ana"}),
    );
    assert_eq!(code(&denied), "Conflict", "{denied}");
    assert_eq!(denied["error"]["details"]["reason"], "protected");
    let ok = d.call("mark_move", json!({"project": "p", "name": "prod", "tx": t2, "reason": "x", "agent": "ana", "permit_protected": true}));
    assert_eq!(ok["ok"], true, "{ok}");
    let listed = d.ok("markers", json!({"project": "p"}));
    assert_eq!(listed["markers"][0]["protected"], true);
    let denied = d.call(
        "mark_delete",
        json!({"project": "p", "name": "prod", "reason": "x", "agent": "ana"}),
    );
    assert_eq!(code(&denied), "Conflict");
    // A bad [markers] table never enters the trunk.
    let started = d.ok(
        "start",
        json!({"project": "p", "task": "malo", "agent": "a1"}),
    );
    let path = std::path::PathBuf::from(started["path"].as_str().unwrap());
    write(&path, "jig.toml", "[markers.verde]\nfollow = \"punta\"\n");
    let landed = d.call(
        "land",
        json!({"folder": started["folder"], "agent": "a1", "motive": "rompe"}),
    );
    assert_eq!(landed["ok"], false, "{landed}");
}

#[test]
fn fixed_markers_become_git_tags_and_moving_ones_branches_on_request() {
    if !std::process::Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        eprintln!("AVISO: git no está instalado; se salta la prueba de las etiquetas");
        return;
    }
    let (d, _p) = project(&[]);
    let t2 = land(&d, &[("a.txt", "dos\n")], "dos");
    let t3 = land(&d, &[("a.txt", "tres\n")], "tres");
    assert_eq!(create(&d, "v1.4", "fixed", json!(t2))["ok"], true);
    assert_eq!(create(&d, "produccion", "moving", json!(t3))["ok"], true);
    let git = |dir: &std::path::Path, args: &[&str]| -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let one = tempfile::tempdir().unwrap();
    let repo = one.path().join("r");
    let exported = d.ok("git_export", json!({"project": "p", "dest": repo}));
    assert_eq!(exported["markers"], json!(["refs/tags/v1.4"]), "{exported}");
    let commit_of = |n: u64| git(&repo, &["rev-parse", &format!("main~{}", t3 - n)]);
    assert_eq!(
        git(&repo, &["rev-parse", "refs/tags/v1.4^{commit}"]),
        commit_of(t2)
    );
    assert!(
        git(&repo, &["branch", "--list", "marker/*"]).is_empty(),
        "los móviles no se exportan por defecto"
    );
    // From scratch it gives the same commits and the same tag (determinism; no SHA changes).
    let two = tempfile::tempdir().unwrap();
    let repo2 = two.path().join("r");
    d.ok(
        "git_export",
        json!({"project": "p", "dest": repo2, "markers": "all"}),
    );
    assert_eq!(
        git(&repo2, &["rev-parse", "main"]),
        git(&repo, &["rev-parse", "main"])
    );
    assert_eq!(
        git(&repo2, &["rev-parse", "refs/tags/v1.4"]),
        git(&repo, &["rev-parse", "refs/tags/v1.4"])
    );
    assert_eq!(
        git(&repo2, &["rev-parse", "refs/heads/marker/produccion"]),
        git(&repo2, &["rev-parse", "main"])
    );
    // Running it again over the same folder changes nothing.
    d.ok(
        "git_export",
        json!({"project": "p", "dest": repo2, "markers": "all"}),
    );
    assert_eq!(
        git(&repo2, &["rev-parse", "refs/tags/v1.4"]),
        git(&repo, &["rev-parse", "refs/tags/v1.4"])
    );
    let bad = d.call(
        "git_export",
        json!({"project": "p", "dest": one.path().join("x"), "markers": "todos"}),
    );
    assert_eq!(code(&bad), "InvalidArgument");
}

#[test]
fn markers_survive_a_restart() {
    let (mut d, _p) = project(&[]);
    let t2 = land(&d, &[("a.txt", "dos\n")], "dos");
    assert_eq!(create(&d, "v1", "fixed", json!(t2))["ok"], true);
    d.crash_and_restart();
    let shown = d.ok("markers", json!({"project": "p", "name": "v1"}));
    assert_eq!(shown["marker"]["tx"], t2);
    assert_eq!(d.ok("show", json!({"project": "p", "tx": "@v1"}))["tx"], t2);
}

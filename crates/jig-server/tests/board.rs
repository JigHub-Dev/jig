//! F3: the zone board and the notices about zones other folders occupy (docs/F3-CONTRATO.md §B.4).
//! Real `jigd`, real folders.

mod common;

use common::{Daemon, synthetic_project, write};
use serde_json::{Value, json};

fn project() -> (Daemon, tempfile::TempDir) {
    let d = Daemon::launch();
    let p = synthetic_project(&[
        ("crates/a/x.rs", "fn x() {}\n"),
        ("crates/a/y.rs", "fn y() {}\n"),
        ("crates/b/z.rs", "fn z() {}\n"),
        ("docs/d.md", "doc\n"),
    ]);
    d.import("demo", p.path(), true);
    (d, p)
}

fn by_agent<'a>(board: &'a Value, agent: &str) -> &'a Value {
    board["folders"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["agent"] == agent)
        .unwrap_or_else(|| panic!("{agent} is not on the board: {board}"))
}

fn zone_files(folder: &Value) -> Vec<(String, u64)> {
    folder["zones"]
        .as_array()
        .unwrap()
        .iter()
        .map(|z| {
            (
                z["zone"].as_str().unwrap().to_string(),
                z["files"].as_u64().unwrap(),
            )
        })
        .collect()
}

#[test]
fn the_board_reflects_what_each_folder_changed_and_the_notices_never_block() {
    let (d, _p) = project();
    let (f1, p1) = d.start("demo", "tarea de ana", "ana");
    let (f2, p2) = d.start("demo", "tarea de beto", "beto");
    let (f3, p3) = d.start("demo", "tarea de carla", "carla");
    write(&p1, "crates/a/x.rs", "fn x() { 1 }\n");
    write(&p1, "crates/a/y.rs", "fn y() { 1 }\n");
    write(&p1, "docs/d.md", "doc ana\n");
    write(&p2, "crates/a/x.rs", "fn x() { 2 }\n");
    write(&p3, "crates/b/z.rs", "fn z() { 3 }\n");
    for f in [&f1, &f2, &f3] {
        d.ok("photo", json!({"folder": f, "reason": "board"}));
    }

    let board = d.ok("board", json!({"project": "demo"}));
    assert_eq!(board["tip"], d.tip("demo"));
    assert_eq!(board["folders"].as_array().unwrap().len(), 3, "{board}");
    let ana = by_agent(&board, "ana");
    assert_eq!(ana["folder"], f1.as_str());
    assert_eq!(ana["task"], "tarea de ana");
    assert_eq!(ana["files"], 3);
    assert_eq!(
        zone_files(ana),
        vec![("crates/a".to_string(), 2), ("docs".to_string(), 1)]
    );
    assert_eq!(ana["behind"], 0);
    assert!(ana["age_s"].as_u64().unwrap() < 60, "{ana}");
    assert!(ana["idle_s"].as_u64().unwrap() < 60, "{ana}");
    let mut paths: Vec<&str> = ana["paths"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p.as_str().unwrap())
        .collect();
    paths.sort();
    assert_eq!(paths, ["crates/a/x.rs", "crates/a/y.rs", "docs/d.md"]);
    assert_eq!(by_agent(&board, "beto")["files"], 1);
    assert_eq!(
        zone_files(by_agent(&board, "carla")),
        vec![("crates/b".to_string(), 1)]
    );
    // Two folders in `crates/a` at once, and one file both change.
    let hot = board["hot_zones"].as_array().unwrap();
    assert_eq!(hot.len(), 1, "{board}");
    assert_eq!(hot[0]["zone"], "crates/a");
    assert_eq!(hot[0]["folders"].as_array().unwrap().len(), 2);
    assert_eq!(hot[0]["shared_paths"], json!(["crates/a/x.rs"]));

    // The trunk's recent changes by zone.
    let landed = d.ok("land", json!({"folder": f3, "motive": "toca z"}));
    let board = d.ok("board", json!({"project": "demo"}));
    let recent = board["recent"].as_array().unwrap();
    let b = recent.iter().find(|r| r["zone"] == "crates/b").unwrap();
    assert_eq!(b["last_tx"], landed["tx"]);
    assert_eq!(b["last_motive"], "toca z");
    assert_eq!(b["last_agent"], "carla");
    assert!(
        recent.iter().any(|r| r["zone"] == "."),
        "the import's files are recent too: {recent:?}"
    );
    // Carla's draft is now empty; Beto and Ana are one behind.
    assert_eq!(by_agent(&board, "carla")["files"], 0);
    assert_eq!(by_agent(&board, "ana")["behind"], 1);

    // `start` says which zones others occupy; it does not change what it returns or hold anything back.
    let r = d.ok(
        "start",
        json!({"project": "demo", "task": "tarea de dani", "agent": "dani"}),
    );
    let zones = r["occupied_zones"].as_array().unwrap();
    let a = zones.iter().find(|z| z["zone"] == "crates/a").unwrap();
    let mut who: Vec<&str> = a["folders"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["agent"].as_str().unwrap())
        .collect();
    who.sort();
    assert_eq!(who, ["ana", "beto"]);
    assert!(a["folders"][0]["files"].as_u64().unwrap() >= 1);
    assert!(r["path"].as_str().is_some());

    // `sync` and `status` warn Beto that Ana also changes his file; both still work.
    let synced = d.ok("sync", json!({"folder": f2}));
    let overlap = synced["overlaps"].as_array().unwrap();
    assert_eq!(overlap.len(), 1, "{synced}");
    assert_eq!(overlap[0]["zone"], "crates/a");
    assert_eq!(overlap[0]["others"][0]["agent"], "ana");
    assert_eq!(
        overlap[0]["others"][0]["same_paths"],
        json!(["crates/a/x.rs"])
    );
    assert!(overlap[0]["others"][0]["idle_s"].is_number());
    assert_eq!(synced["draft"], 1);
    let status = d.ok("status", json!({"folder": f2}));
    assert_eq!(status["overlaps"][0]["others"][0]["agent"], "ana");
    // Carla touches a zone nobody else touches: no notice.
    write(&p3, "crates/b/z.rs", "fn z() { 4 }\n");
    assert_eq!(d.ok("sync", json!({"folder": f3}))["overlaps"], json!([]));

    // Releasing a folder takes it off the board and cools the zone.
    d.ok("release", json!({"folder": f1, "discard": true}));
    let board = d.ok("board", json!({"project": "demo"}));
    assert!(
        board["folders"]
            .as_array()
            .unwrap()
            .iter()
            .all(|f| f["agent"] != "ana")
    );
    assert!(board["hot_zones"].as_array().unwrap().is_empty(), "{board}");
}

#[test]
fn configured_zones_group_the_paths_the_way_the_project_says() {
    let d = Daemon::launch();
    let p = synthetic_project(&[
        (
            "jig.toml",
            "[board]\nzones = [\"web/app\", \"web/app/admin\"]\nhot_threshold = 2\nrecent = 5\n",
        ),
        ("web/app/admin/a.tsx", "a\n"),
        ("web/app/page.tsx", "p\n"),
        ("web/lib/util.ts", "u\n"),
    ]);
    d.import("demo", p.path(), true);
    let (f1, p1) = d.start("demo", "uno", "uno");
    write(&p1, "web/app/admin/a.tsx", "a2\n");
    write(&p1, "web/app/page.tsx", "p2\n");
    write(&p1, "web/lib/util.ts", "u2\n");
    d.ok("photo", json!({"folder": f1, "reason": "board"}));
    let board = d.ok("board", json!({"project": "demo"}));
    let zones = zone_files(by_agent(&board, "uno"));
    assert_eq!(
        zones,
        vec![
            ("web/app".to_string(), 1),
            ("web/app/admin".to_string(), 1),
            ("web/lib".to_string(), 1)
        ]
    );
}

#[test]
fn an_invalid_board_setting_does_not_enter_the_trunk() {
    let d = Daemon::launch();
    let p = synthetic_project(&[("jig.toml", "[board]\nhot_threshold = 1\n")]);
    let e = d.call(
        "import",
        json!({"project": "demo", "dir": p.path(), "template": true}),
    );
    assert_eq!(e["ok"], false, "{e}");
}

/// F7 §2.5: after `status` counted a draft, `folders` and `board` count the same one.
#[test]
fn folders_and_board_agree_with_status_after_files_are_written() {
    let d = Daemon::launch();
    let p = synthetic_project(&[
        ("jig.toml", "[commands]\ncheck = \"true\"\n"),
        ("a.txt", "1"),
    ]);
    d.import("demo", p.path(), true);
    let (folder, path) = d.start("demo", "muchos archivos", "ana");
    for i in 0..26 {
        write(&path, &format!("nuevo/f{i}.txt"), "x");
    }
    let status = d.ok("status", json!({"folder": folder}));
    let counted = status["draft"]["total"].as_u64().unwrap();
    assert_eq!(counted, 26, "{status}");
    let folders = d.ok("folders", json!({"project": "demo"}));
    let mine = folders["folders"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["folder"] == folder.as_str())
        .unwrap();
    assert_eq!(mine["draft_total"], 26, "{folders}");
    let board = d.ok("board", json!({"project": "demo"}));
    assert_eq!(by_agent(&board, "ana")["files"], 26, "{board}");
}

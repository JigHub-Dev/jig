//! Several trunks per project (petition P1) against a real `jigd`.

mod common;

use std::path::{Path, PathBuf};

use common::{Daemon, synthetic_project, write};
use serde_json::{Value, json};

fn project() -> (Daemon, tempfile::TempDir) {
    let d = Daemon::launch();
    let p = synthetic_project(&[("a.txt", "uno\ndos\ntres\n"), ("b.txt", "x\n")]);
    d.import("p", p.path(), false);
    (d, p)
}

/// Starts a folder (on `trunk` when given), writes `edits` and lands; returns the whole answer.
fn land_on(
    d: &Daemon,
    trunk: Option<&str>,
    agent: &str,
    edits: &[(&str, &str)],
    motive: &str,
) -> Value {
    let mut start = json!({"project": "p", "task": format!("de {agent}"), "agent": agent});
    if let Some(t) = trunk {
        start["trunk"] = json!(t);
    }
    let started = d.ok("start", start);
    let folder = started["folder"].as_str().unwrap().to_string();
    let path = PathBuf::from(started["path"].as_str().unwrap());
    for (rel, content) in edits {
        write(&path, rel, content);
    }
    let r = d.call(
        "land",
        json!({"folder": folder, "agent": agent, "motive": motive}),
    );
    d.call("release", json!({"folder": folder, "agent": agent}));
    r
}

fn landed(r: &Value) -> u64 {
    r["result"]["tx"].as_u64().unwrap_or_else(|| panic!("{r}"))
}

fn create(d: &Daemon, name: &str, origin: &str) -> Value {
    d.ok(
        "trunk_create",
        json!({"project": "p", "name": name, "origin": origin, "purpose": "mantenimiento"}),
    )
}

#[test]
fn a_trunk_is_born_from_a_change_shares_the_contents_and_grows_on_its_own() {
    let (d, _p) = project();
    landed(&land_on(
        &d,
        None,
        "a1",
        &[("a.txt", "uno\ndos\ntres\ncuatro\n")],
        "cuatro",
    ));
    landed(&land_on(&d, None, "a1", &[("b.txt", "x\ny\n")], "y"));
    assert_eq!(d.tip("p"), 3);
    let plan = d.ok("trunks", json!({"project": "p", "plan": true}));
    assert!(
        plan["first_trunk_copy"]["files"].as_u64().unwrap() > 0,
        "{plan}"
    );
    assert!(
        plan["first_trunk_copy"]["bytes"].as_u64().unwrap() > 0,
        "{plan}"
    );
    let blobs = std::fs::read_dir(d.home.path().join("projects/p/blobs"))
        .unwrap()
        .count();

    let made = create(&d, "v1", "principal@2");
    assert_eq!(made["created"], true, "{made}");
    assert_eq!(made["origin"], json!({"trunk": "principal", "tx": 2}));
    let copy = Path::new(
        made["backup"]
            .as_str()
            .expect("the first trunk takes a copy first"),
    );
    assert!(
        jig_store::verify_backup(copy, false, &[])
            .unwrap()
            .problems
            .is_empty()
    );
    let saved = Path::new(made["info_before"].as_str().unwrap());
    let before: Value =
        serde_json::from_slice(&std::fs::read(saved.join("project.json")).unwrap()).unwrap();
    // Saved before the trunk was added: its fichas had already raised the format past trunks'.
    assert_eq!(
        before["format_version"],
        jig_store::FORMAT_VERSION_ZSTD,
        "{before}"
    );
    let plan = d.ok("trunks", json!({"project": "p", "plan": true}));
    assert_eq!(plan["first_trunk_copy"], Value::Null, "{plan}");
    // v1@1 has the tree of principal@2: no copy of contents.
    let v1_log = d.ok("log", json!({"project": "p", "trunk": "v1"}));
    assert_eq!(v1_log["tip"], 1);
    assert_eq!(v1_log["trunk"], "v1");
    assert_eq!(v1_log["records"][0]["kind"]["type"], "origin");
    assert_eq!(v1_log["project"], "p");
    let at_2 = d.ok("cat", json!({"project": "p", "tx": 2, "path": "a.txt"}));
    let at_v1 = d.ok(
        "cat",
        json!({"project": "p", "trunk": "v1", "tx": 1, "path": "a.txt"}),
    );
    assert_eq!(at_2["hash"], at_v1["hash"]);
    assert_eq!(
        std::fs::read_dir(d.home.path().join("projects/p/blobs"))
            .unwrap()
            .count(),
        blobs,
        "a new trunk copies no content"
    );

    // A folder tied to v1 lands there, ids contiguous from 1, and principal does not move.
    let started = d.ok(
        "start",
        json!({"project": "p", "trunk": "v1", "task": "arreglo", "agent": "m1"}),
    );
    let folder = started["folder"].as_str().unwrap().to_string();
    assert!(folder.starts_with("p~v1-"), "{folder}");
    assert_eq!(started["trunk"], "v1");
    write(
        Path::new(started["path"].as_str().unwrap()),
        "a.txt",
        "uno\ndos\nDOS-v1\n",
    );
    let r = d.call(
        "land",
        json!({"folder": folder, "agent": "m1", "motive": "arregla en v1"}),
    );
    assert_eq!(landed(&r), 2, "{r}");
    assert_eq!(r["result"]["trunk"], "v1");
    assert_eq!(d.tip("p"), 3, "principal did not move");
    // Reads with `trunk@N` in the reference and with the `trunk` argument agree.
    let a = d.ok("show", json!({"project": "p", "tx": "v1@2"}));
    let b = d.ok("show", json!({"project": "p", "trunk": "v1", "tx": 2}));
    assert_eq!(a["motive"], "arregla en v1");
    assert_eq!(a["trunk"], "v1");
    assert_eq!(a["motive"], b["motive"]);
    // The same number in principal is another change.
    assert_eq!(
        d.ok("show", json!({"project": "p", "tx": "@2"}))["motive"],
        "cuatro"
    );
    assert_eq!(
        d.ok("show", json!({"project": "p", "tx": 2}))["trunk"],
        "principal"
    );
    // The list says what each trunk is.
    let list = d.ok("trunks", json!({"project": "p"}));
    let names: Vec<&str> = list["trunks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["principal", "v1"]);
    assert_eq!(list["trunks"][1]["tip"], 2);
    assert_eq!(
        list["trunks"][1]["origin"],
        json!({"trunk": "principal", "tx": 2})
    );
    assert_eq!(list["trunks"][0]["tip"], 3);
    // The project listing has no trunk instances.
    assert_eq!(d.ok("projects", json!({}))["projects"], json!(["p"]));
}

/// principal: @1 import, @2 `cuatro`, @3 b.txt `x y`; v1 born at principal@2.
fn with_v1(d: &Daemon) {
    landed(&land_on(
        d,
        None,
        "a1",
        &[("a.txt", "uno\ndos\ntres\ncuatro\n")],
        "cuatro",
    ));
    landed(&land_on(d, None, "a1", &[("b.txt", "x\ny\n")], "y"));
    create(d, "v1", "principal@2");
}

#[test]
fn a_clean_graft_enters_in_the_destination_with_both_links_and_is_not_repeated() {
    let (d, _p) = project();
    with_v1(&d);
    let r = land_on(
        &d,
        Some("v1"),
        "m1",
        &[("a.txt", "UNO\ndos\ntres\ncuatro\n")],
        "mayúsculas en v1",
    );
    assert_eq!(landed(&r), 2);
    // Graft v1@2 to principal, from a folder of principal.
    let started = d.ok(
        "start",
        json!({"project": "p", "task": "injerto", "agent": "g1"}),
    );
    let folder = started["folder"].as_str().unwrap().to_string();
    let grafted = d.ok(
        "graft",
        json!({"folder": folder, "agent": "g1", "source": "v1@2", "motive": "lleva las mayúsculas"}),
    );
    assert_eq!(grafted["landed"], true, "{grafted}");
    assert_eq!(grafted["exact"], true);
    let tx = grafted["tx"].as_u64().unwrap();
    assert_eq!(tx, 4);
    assert_eq!(
        read_tree(&d, "principal", tx, "a.txt"),
        "UNO\ndos\ntres\ncuatro\n"
    );
    assert_eq!(
        read_tree(&d, "principal", tx, "b.txt"),
        "x\ny\n",
        "the rest of principal is as it was"
    );
    // The diff of the destination is the diff of the origin.
    let there = d.ok("diff", json!({"project": "p", "tx": tx}));
    let here = d.ok("diff", json!({"project": "p", "tx": "v1@2"}));
    let paths = |v: &Value| {
        v["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| (f["path"].clone(), f["added"].clone(), f["removed"].clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(paths(&there), paths(&here));
    // Both sides of the card say it.
    let dest = d.ok("show", json!({"project": "p", "tx": tx}));
    assert_eq!(dest["server_saw"]["grafted_from"]["trunk"], "v1", "{dest}");
    assert_eq!(dest["server_saw"]["grafted_from"]["exact"], true);
    let origin = d.ok("show", json!({"project": "p", "tx": "v1@2"}));
    assert_eq!(
        origin["server_saw"]["grafted_to"][0]["trunk"], "principal",
        "{origin}"
    );
    assert_eq!(origin["server_saw"]["grafted_to"][0]["tx"], tx);
    assert_eq!(origin["server_saw"]["grafted_to"][0]["from"], 2);
    assert_eq!(origin["server_saw"]["grafted_to"][0]["to"], 2);
    // Grafting it again is refused, `again` forces it.
    d.ok("release", json!({"folder": folder, "agent": "g1"}));
    let started = d.ok(
        "start",
        json!({"project": "p", "task": "otra vez", "agent": "g1"}),
    );
    let folder = started["folder"].as_str().unwrap().to_string();
    let e = d.err(
        "graft",
        json!({"folder": folder, "agent": "g1", "source": "v1@2", "motive": "otra vez"}),
    );
    assert_eq!(e["code"], "InvalidArgument");
    assert_eq!(e["details"]["reason"], "already_grafted", "{e}");
    // What is left to graft is the trunk's own business.
    let show = d.ok(
        "trunks",
        json!({"project": "p", "name": "v1", "to": "principal"}),
    );
    assert_eq!(show["pending_graft"]["count"], 0, "{show}");
    assert_eq!(show["grafted_to"][0]["tx"], tx);
}

fn read_tree(d: &Daemon, trunk: &str, tx: u64, path: &str) -> String {
    let r = d.ok(
        "cat",
        json!({"project": "p", "trunk": trunk, "tx": tx, "path": path, "inline": true}),
    );
    r["content"].as_str().unwrap().to_string()
}

#[test]
fn a_graft_that_clashes_leaves_marks_and_resolve_plus_land_closes_it_as_not_exact() {
    let (d, _p) = project();
    with_v1(&d);
    // v1 changes b.txt one way; principal already changed it another way (principal@3: `x y`).
    landed(&land_on(
        &d,
        Some("v1"),
        "m1",
        &[("b.txt", "x\nZ\n")],
        "z en v1",
    ));
    let started = d.ok(
        "start",
        json!({"project": "p", "task": "injerto", "agent": "g1"}),
    );
    let folder = started["folder"].as_str().unwrap().to_string();
    let path = PathBuf::from(started["path"].as_str().unwrap());
    let e = d.err(
        "graft",
        json!({"folder": folder, "agent": "g1", "source": "v1@2", "motive": "lleva la z"}),
    );
    assert_eq!(e["code"], "Conflict", "{e}");
    assert_eq!(e["details"]["reason"], "graft_conflict");
    assert_eq!(e["details"]["conflicts"][0]["path"], "b.txt");
    assert_eq!(d.tip("p"), 3, "nothing entered");
    let marked = std::fs::read_to_string(path.join("b.txt")).unwrap();
    assert!(
        marked.contains("<<<<<<< mine") && marked.contains(">>>>>>> theirs"),
        "{marked}"
    );
    // Landing with the marks still there is refused.
    let refused = d.err(
        "land",
        json!({"folder": folder, "agent": "g1", "motive": "ya"}),
    );
    assert_eq!(refused["code"], "Conflict", "{refused}");
    // The agent settles it by hand and closes the path.
    write(&path, "b.txt", "x\ny\nZ\n");
    let resolved = d.ok(
        "resolve",
        json!({"folder": folder, "agent": "g1", "path": "b.txt", "take": "edited"}),
    );
    assert_eq!(resolved["path"], "b.txt", "{resolved}");
    let r = d.call(
        "land",
        json!({"folder": folder, "agent": "g1", "motive": "lleva la z, a mano"}),
    );
    let tx = landed(&r);
    assert_eq!(read_tree(&d, "principal", tx, "b.txt"), "x\ny\nZ\n");
    let card = d.ok("show", json!({"project": "p", "tx": tx}));
    assert_eq!(card["server_saw"]["grafted_from"]["trunk"], "v1", "{card}");
    assert_eq!(card["server_saw"]["grafted_from"]["exact"], false);
    // The graft is closed: the same folder takes the next one.
    let next = landed(&land_on(
        &d,
        Some("v1"),
        "m1",
        &[("a.txt", "UNO\ndos\ntres\ncuatro\n")],
        "mayúsculas en v1",
    ));
    let grafted = d.ok(
        "graft",
        json!({"folder": folder, "agent": "g1", "source": format!("v1@{next}"), "motive": "lleva las mayúsculas"}),
    );
    assert_eq!(grafted["landed"], true, "{grafted}");
}

#[test]
fn after_a_clashing_graft_lands_in_a_folder_of_a_trunk_the_next_land_and_graft_are_their_own() {
    let (d, _p) = project();
    with_v1(&d);
    landed(&land_on(
        &d,
        Some("v1"),
        "m1",
        &[("b.txt", "x\nZ\n")],
        "z en v1",
    ));
    let started = d.ok(
        "start",
        json!({"project": "p", "trunk": "v1", "task": "injerto", "agent": "g1"}),
    );
    let folder = started["folder"].as_str().unwrap().to_string();
    let path = PathBuf::from(started["path"].as_str().unwrap());
    let e = d.err(
        "graft",
        json!({"folder": folder, "agent": "g1", "source": "principal@3", "motive": "lleva la y"}),
    );
    assert_eq!(e["details"]["reason"], "graft_conflict", "{e}");
    write(&path, "b.txt", "x\ny\nZ\n");
    d.ok(
        "resolve",
        json!({"folder": folder, "agent": "g1", "path": "b.txt", "take": "edited"}),
    );
    landed(&d.call(
        "land",
        json!({"folder": folder, "agent": "g1", "motive": "a mano"}),
    ));
    // What came from principal, clashes and all, is not pending to go back: only v1's own change.
    let show = d.ok("trunks", json!({"project": "p", "name": "v1"}));
    assert_eq!(
        show["pending_graft"]["ranges"],
        json!([{"from": 2, "to": 2}]),
        "{show}"
    );
    write(&path, "c.txt", "aparte\n");
    let own = landed(&d.call(
        "land",
        json!({"folder": folder, "agent": "g1", "motive": "trabajo propio"}),
    ));
    let card = d.ok("show", json!({"project": "p", "tx": format!("v1@{own}")}));
    assert!(card["server_saw"]["grafted_from"].is_null(), "{card}");
    let next = landed(&land_on(
        &d,
        None,
        "a1",
        &[("a.txt", "uno\ndos\ntres\nCUATRO\n")],
        "cuatro grande",
    ));
    let grafted = d.ok(
        "graft",
        json!({"folder": folder, "agent": "g1", "source": format!("principal@{next}"), "motive": "lleva CUATRO"}),
    );
    assert_eq!(grafted["landed"], true, "{grafted}");
    let show = d.ok("trunks", json!({"project": "p", "name": "v1"}));
    assert_eq!(
        show["pending_graft"]["ranges"],
        json!([{"from": 2, "to": 2}, {"from": 4, "to": 4}]),
        "{show}"
    );
}

#[test]
fn a_range_grafts_one_change_at_a_time_or_squashed() {
    let (d, _p) = project();
    with_v1(&d);
    landed(&land_on(
        &d,
        Some("v1"),
        "m1",
        &[("a.txt", "UNO\ndos\ntres\ncuatro\n")],
        "uno",
    ));
    landed(&land_on(
        &d,
        Some("v1"),
        "m1",
        &[("a.txt", "UNO\nDOS\ntres\ncuatro\n")],
        "dos",
    ));
    landed(&land_on(
        &d,
        Some("v1"),
        "m1",
        &[("a.txt", "UNO\nDOS\nTRES\ncuatro\n")],
        "tres",
    ));
    // One by one: three changes in the destination.
    let started = d.ok(
        "start",
        json!({"project": "p", "task": "rango", "agent": "g1"}),
    );
    let folder = started["folder"].as_str().unwrap().to_string();
    let g = d.ok(
        "graft",
        json!({"folder": folder, "agent": "g1", "source": "v1@2..v1@3", "motive": "uno y dos"}),
    );
    assert_eq!(g["grafted"].as_array().unwrap().len(), 2, "{g}");
    assert_eq!(d.tip("p"), 5);
    d.ok("release", json!({"folder": folder, "agent": "g1"}));
    // Squashed: one change for the last one alone is fine too.
    let started = d.ok(
        "start",
        json!({"project": "p", "task": "resto", "agent": "g1"}),
    );
    let folder = started["folder"].as_str().unwrap().to_string();
    let g = d.ok("graft", json!({"folder": folder, "agent": "g1", "source": "v1@4", "motive": "tres", "squash": true}));
    assert_eq!(d.tip("p"), 6, "{g}");
    assert_eq!(
        read_tree(&d, "principal", 6, "a.txt"),
        "UNO\nDOS\nTRES\ncuatro\n"
    );
    let none = d.ok("trunks", json!({"project": "p", "name": "v1"}));
    assert_eq!(none["pending_graft"]["count"], 0, "{none}");
}

#[test]
fn a_closed_trunk_answers_reads_and_refuses_changes() {
    let (d, _p) = project();
    with_v1(&d);
    let busy = d.ok(
        "start",
        json!({"project": "p", "trunk": "v1", "task": "abierta", "agent": "m1"}),
    );
    let folder = busy["folder"].as_str().unwrap().to_string();
    let closed = d.ok(
        "trunk_close",
        json!({"project": "p", "name": "v1", "reason": "done"}),
    );
    assert_eq!(closed["closed"], true, "{closed}");
    assert_eq!(
        closed["freed_folders"][0]["folder"],
        folder.as_str(),
        "the folder bound to it is freed"
    );
    for (op, args) in [
        (
            "start",
            json!({"project": "p", "trunk": "v1", "task": "x", "agent": "m1"}),
        ),
        (
            "land",
            json!({"folder": folder, "agent": "m1", "motive": "x"}),
        ),
        ("sync", json!({"folder": folder, "agent": "m1"})),
    ] {
        let e = d.err(op, args);
        assert_eq!(e["code"], "Closed", "{op}: {e}");
        assert_eq!(e["details"]["trunk"], "v1");
    }
    // Reads keep working, and the state is on the list.
    assert_eq!(
        d.ok("log", json!({"project": "p", "trunk": "v1"}))["tip"],
        1
    );
    assert_eq!(
        d.ok("show", json!({"project": "p", "tx": "v1@1"}))["trunk"],
        "v1"
    );
    let list = d.ok("trunks", json!({"project": "p"}));
    assert_eq!(list["trunks"][1]["state"], "cerrado");
    // It stays closed across a restart, and principal cannot be closed.
    let mut d = d;
    d.stop();
    d.restart();
    assert_eq!(
        d.err(
            "start",
            json!({"project": "p", "trunk": "v1", "task": "x", "agent": "m1"})
        )["code"],
        "Closed"
    );
    assert_eq!(
        d.err("trunk_close", json!({"project": "p", "name": "principal"}))["code"],
        "InvalidArgument"
    );
    // Closing again is an error, and no marker is written on a closed trunk.
    assert_eq!(
        d.err("trunk_close", json!({"project": "p", "name": "v1"}))["code"],
        "Closed"
    );
    let mark = json!({"project": "p", "trunk": "v1", "name": "x", "tx": 1, "kind": "fixed", "reason": "r"});
    assert_eq!(d.err("mark_create", mark)["code"], "Closed");
}

#[test]
fn names_origins_and_the_limit_are_checked_with_the_next_step() {
    let (d, _p) = project();
    with_v1(&d);
    for bad in ["V1", "12", "a..b", "principal", "con espacio"] {
        let e = d.err(
            "trunk_create",
            json!({"project": "p", "name": bad, "origin": "principal@2", "purpose": "x"}),
        );
        assert_eq!(e["code"], "InvalidArgument", "{bad}: {e}");
    }
    let e = d.err(
        "trunk_create",
        json!({"project": "p", "name": "v1", "origin": "principal@2", "purpose": "x"}),
    );
    assert_eq!(e["code"], "Conflict", "{e}");
    let e = d.err(
        "trunk_create",
        json!({"project": "p", "name": "v2", "origin": "principal@99", "purpose": "x"}),
    );
    assert_eq!(e["code"], "NotFound", "{e}");
    let e = d.err(
        "trunk_create",
        json!({"project": "p", "name": "v2", "origin": "principal@2"}),
    );
    assert_eq!(e["code"], "InvalidArgument", "a trunk needs a purpose: {e}");
    let e = d.err("log", json!({"project": "p", "trunk": "nope"}));
    assert_eq!(e["code"], "NotFound");
    let e = d.err("log", json!({"project": "p~v1"}));
    assert_eq!(e["code"], "InvalidArgument", "one way to name a trunk: {e}");
    // A trunk born from another trunk.
    let sub = d.ok("trunk_create", json!({"project": "p", "name": "propuesta/ana-12", "origin": "v1@1", "purpose": "propuesta de Ana"}));
    assert_eq!(sub["origin"], json!({"trunk": "v1", "tx": 1}));
    assert_eq!(
        d.ok("log", json!({"project": "p", "trunk": "propuesta/ana-12"}))["tip"],
        1
    );
    let by_ref = d.ok(
        "log",
        json!({"project": "p", "to": "propuesta/ana-12@1", "limit": 1}),
    );
    assert_eq!(by_ref["trunk"], "propuesta/ana-12", "{by_ref}");
}

#[test]
fn the_limit_of_open_trunks_says_which_can_be_closed() {
    let d = Daemon::launch();
    let p = synthetic_project(&[("a.txt", "uno\n"), ("jig.toml", "[trunks]\nmax = 3\n")]);
    d.import("p", p.path(), false);
    create(&d, "v1", "principal@1");
    create(&d, "v2", "principal@1");
    let e = d.err(
        "trunk_create",
        json!({"project": "p", "name": "v3", "origin": "principal@1", "purpose": "x"}),
    );
    assert_eq!(e["code"], "TrunkLimit", "{e}");
    assert_eq!(e["details"]["max"], 3);
    assert_eq!(e["details"]["closable"], json!(["v1", "v2"]));
    d.ok("trunk_close", json!({"project": "p", "name": "v1"}));
    create(&d, "v3", "principal@1");
}

#[test]
fn a_trunk_nobody_works_on_closes_by_itself_and_one_with_a_folder_does_not() {
    let d = Daemon::launch_with_env(&[], &[("JIG_TRUNK_IDLE_CHECK_MS", "50")]);
    let p = synthetic_project(&[
        ("a.txt", "uno\n"),
        (
            "jig.toml",
            "[trunks]\nidle_close = \"1s\"\nidle_close_for = [\"propuesta/*\", \"external\"]\n",
        ),
    ]);
    d.import("p", p.path(), false);
    create(&d, "propuesta/ana-1", "principal@1");
    create(&d, "propuesta/ana-2", "principal@1");
    create(&d, "v1", "principal@1");
    let busy = d.ok(
        "start",
        json!({"project": "p", "trunk": "propuesta/ana-2", "task": "t", "agent": "m1"}),
    );
    std::thread::sleep(std::time::Duration::from_millis(1600));
    let list = d.ok("trunks", json!({"project": "p"}));
    let state = |name: &str| {
        list["trunks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == name)
            .unwrap()["state"]
            .clone()
    };
    assert_eq!(state("propuesta/ana-1"), "cerrado", "{list}");
    assert_eq!(
        state("propuesta/ana-2"),
        "abierto",
        "a folder is work in progress: {list}"
    );
    assert_eq!(state("v1"), "abierto", "only the trunks the config names");
    assert_eq!(list["trunks"][1]["closed_reason"], "idle");
    let events = d.ok("events", json!({"project": "p", "after": 0}));
    assert!(
        events["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["type"] == "trunk_closed" && e["reason"] == "idle"),
        "{events}"
    );
    // It can be replaced by another born from its tip.
    create(&d, "propuesta/ana-3", "propuesta/ana-1@1");
    let _ = busy;
}

#[test]
fn why_from_a_trunk_goes_through_its_birth_to_the_change_that_wrote_the_line() {
    let (d, _p) = project();
    with_v1(&d);
    // Line 4 of a.txt was written by principal@2; v1 adds nothing to it.
    landed(&land_on(
        &d,
        Some("v1"),
        "m1",
        &[("b.txt", "x\nw\n")],
        "w en v1",
    ));
    let from_v1 = d.ok(
        "why",
        json!({"project": "p", "trunk": "v1", "path": "a.txt", "line": 4}),
    );
    assert_eq!(from_v1["line"]["tx"], 2, "{from_v1}");
    assert_eq!(from_v1["line"]["trunk"], "principal", "{from_v1}");
    assert_eq!(from_v1["line"]["motive"], "cuatro");
    // A line v1 wrote itself is attributed to v1.
    landed(&land_on(
        &d,
        Some("v1"),
        "m1",
        &[("a.txt", "uno\ndos\ntres\ncuatro\ncinco-v1\n")],
        "cinco en v1",
    ));
    let own = d.ok(
        "why",
        json!({"project": "p", "trunk": "v1", "path": "a.txt", "line": 5}),
    );
    assert_eq!(own["line"]["trunk"], "v1", "{own}");
    assert_eq!(own["line"]["motive"], "cinco en v1");
}

#[test]
fn markers_belong_to_the_trunk_they_are_made_in() {
    let (d, _p) = project();
    with_v1(&d);
    landed(&land_on(
        &d,
        Some("v1"),
        "m1",
        &[("b.txt", "x\nw\n")],
        "w en v1",
    ));
    let made = d.ok(
        "mark_create",
        json!({"project": "p", "trunk": "v1", "name": "v1.0", "tx": "@2", "kind": "fixed", "reason": "primera 1.x", "agent": "m1"}),
    );
    assert_eq!(made["marker"]["tx"], 2, "{made}");
    let shown = d.ok("show", json!({"project": "p", "tx": "v1@v1.0"}));
    assert_eq!(shown["tx"], 2, "{shown}");
    assert_eq!(shown["trunk"], "v1");
    // principal has no such marker.
    let e = d.err("show", json!({"project": "p", "tx": "@v1.0"}));
    assert_eq!(e["code"], "NotFound", "{e}");
}

#[test]
fn idle_close_can_differ_by_the_prefix_of_the_trunk_name() {
    let d = Daemon::launch_with_env(&[], &[("JIG_TRUNK_IDLE_CHECK_MS", "50")]);
    let p = synthetic_project(&[
        ("a.txt", "uno\n"),
        (
            "jig.toml",
            "[trunks]\nidle_close = \"1s\"\nidle_close_by = { \"propuesta/*\" = \"44d\", \"propuesta/corta-*\" = \"1s\" }\n",
        ),
    ]);
    d.import("p", p.path(), false);
    create(&d, "propuesta/larga", "principal@1");
    create(&d, "propuesta/corta-1", "principal@1");
    create(&d, "external", "principal@1");
    std::thread::sleep(std::time::Duration::from_millis(1600));
    let list = d.ok("trunks", json!({"project": "p"}));
    let state = |name: &str| {
        list["trunks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == name)
            .unwrap()["state"]
            .clone()
    };
    assert_eq!(state("propuesta/larga"), "abierto", "{list}");
    assert_eq!(state("propuesta/corta-1"), "cerrado", "{list}");
    assert_eq!(state("external"), "cerrado", "{list}");
}

#[test]
fn a_graft_dry_run_says_whether_it_clashes_and_touches_nothing() {
    let (d, _p) = project();
    with_v1(&d);
    landed(&land_on(
        &d,
        Some("v1"),
        "m1",
        &[("b.txt", "x\nZ\n")],
        "z en v1",
    ));
    landed(&land_on(
        &d,
        Some("v1"),
        "m1",
        &[("a.txt", "UNO\ndos\ntres\ncuatro\n")],
        "mayúsculas",
    ));
    let started = d.ok(
        "start",
        json!({"project": "p", "task": "injerto", "agent": "g1"}),
    );
    let folder = started["folder"].as_str().unwrap().to_string();
    let path = PathBuf::from(started["path"].as_str().unwrap());
    let before = std::fs::read_to_string(path.join("b.txt")).unwrap();
    let preview = |source: &str| {
        d.ok(
            "graft",
            json!({"folder": folder, "agent": "g1", "source": source, "motive": "prueba", "dry_run": true}),
        )
    };
    let clash = preview("v1@2");
    assert_eq!(clash["clean"], false, "{clash}");
    assert_eq!(clash["conflicts"][0]["path"], "b.txt", "{clash}");
    let clean = preview("v1@3");
    assert_eq!(clean["clean"], true, "{clean}");
    assert_eq!(d.tip("p"), 3, "nothing entered");
    assert_eq!(std::fs::read_to_string(path.join("b.txt")).unwrap(), before);
    let grafted = d.ok(
        "graft",
        json!({"folder": folder, "agent": "g1", "source": "v1@3", "motive": "con notas", "notes": "el porqué largo"}),
    );
    let shown = d.ok("show", json!({"project": "p", "tx": grafted["tx"]}));
    assert!(shown.to_string().contains("el porqué largo"), "{shown}");
}

/// A18 and A19: the list alone says when each trunk closes by itself and what it has left to graft.
#[test]
fn the_list_says_when_a_trunk_closes_and_what_it_has_left_to_graft() {
    let d = Daemon::launch();
    let p = synthetic_project(&[
        ("a.txt", "uno\n"),
        (
            "jig.toml",
            "[trunks]\nidle_close = \"44d\"\nidle_close_for = [\"propuesta/*\"]\n",
        ),
    ]);
    d.import("p", p.path(), false);
    create(&d, "propuesta/ana-1", "principal@1");
    create(&d, "v1", "principal@1");
    landed(&land_on(
        &d,
        Some("propuesta/ana-1"),
        "m1",
        &[("a.txt", "dos\n")],
        "dos",
    ));
    let row = |name: &str| {
        let list = d.ok("trunks", json!({"project": "p"}));
        list["trunks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == name)
            .cloned()
            .unwrap_or_else(|| panic!("{name} in {list}"))
    };
    let ana = row("propuesta/ana-1");
    let limit = 44 * 86_400_000u64;
    assert_eq!(ana["idle_close_ms"], limit, "{ana}");
    assert_eq!(
        ana["closes_at_ms"].as_u64().unwrap(),
        ana["last_land_ms"].as_u64().unwrap() + limit,
        "{ana}"
    );
    assert_eq!(ana["pending_graft"]["to"], "principal", "{ana}");
    assert_eq!(ana["pending_graft"]["count"], 1, "{ana}");
    assert_eq!(ana["grafted_changes"], json!([]), "{ana}");
    for name in ["principal", "v1"] {
        let other = row(name);
        assert_eq!(other["idle_close_ms"], Value::Null, "{other}");
        assert_eq!(other["closes_at_ms"], Value::Null, "{other}");
    }
    // With a folder on it the deadline is not running.
    let busy = d.ok(
        "start",
        json!({"project": "p", "trunk": "propuesta/ana-1", "task": "t", "agent": "m2"}),
    );
    let held = row("propuesta/ana-1");
    assert_eq!(held["idle_close_ms"], limit, "{held}");
    assert_eq!(held["closes_at_ms"], Value::Null, "{held}");
    d.ok("release", json!({"folder": busy["folder"], "agent": "m2"}));
    let started = d.ok(
        "start",
        json!({"project": "p", "task": "injerto", "agent": "g1"}),
    );
    d.ok(
        "graft",
        json!({"folder": started["folder"], "agent": "g1", "source": "propuesta/ana-1@2", "motive": "traer"}),
    );
    let grafted = row("propuesta/ana-1");
    assert_eq!(grafted["pending_graft"]["count"], 0, "{grafted}");
    assert_eq!(grafted["grafted_changes"][0]["trunk"], "principal");
    assert_eq!(grafted["grafted_changes"][0]["from"], 2, "{grafted}");
}

/// A20: each trunk has its own diary, so it can be indexed on its own.
#[test]
fn each_trunk_has_its_own_events() {
    let (d, _p) = project();
    create(&d, "v1", "principal@1");
    landed(&land_on(&d, Some("v1"), "m1", &[("b.txt", "z\n")], "en v1"));
    landed(&land_on(
        &d,
        None,
        "a1",
        &[("a.txt", "A\n")],
        "en principal",
    ));
    landed(&land_on(
        &d,
        Some("v1"),
        "m1",
        &[("b.txt", "zz\n")],
        "otra en v1",
    ));
    let entered = |args: Value| {
        let page = d.ok("events", args);
        let txs: Vec<(String, u64)> = page["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["type"] == "land_entered")
            .map(|e| {
                (
                    e["trunk"].as_str().unwrap().to_string(),
                    e["tx"].as_u64().unwrap(),
                )
            })
            .collect();
        (page, txs)
    };
    let (page, txs) = entered(json!({"project": "p", "trunk": "v1", "after": 0}));
    assert_eq!(
        txs,
        [("v1".to_string(), 2), ("v1".to_string(), 3)],
        "{page}"
    );
    assert_eq!(page["project"], "p", "{page}");
    assert_eq!(page["trunk"], "v1", "{page}");
    assert_eq!(page["tip"], 3, "{page}");
    let (_, main) = entered(json!({"project": "p", "after": 0}));
    assert_eq!(main, [("principal".to_string(), 2)]);
    // The cursor belongs to the trunk, and a closed trunk is still read.
    let next = d.ok(
        "events",
        json!({"project": "p", "trunk": "v1", "after": page["cursor"]}),
    );
    assert_eq!(next["events"], json!([]), "{next}");
    d.ok("trunk_close", json!({"project": "p", "name": "v1"}));
    let (_, closed) = entered(json!({"project": "p", "trunk": "v1", "after": 0}));
    assert_eq!(closed.len(), 2);
}

/// P16 R1: a graft between two trunks of the server, with no folder and no file moved.
#[test]
fn a_graft_without_folder_enters_whole_or_not_at_all() {
    let (d, _p) = project();
    with_v1(&d);
    landed(&land_on(
        &d,
        Some("v1"),
        "m1",
        &[("a.txt", "UNO\ndos\ntres\ncuatro\n")],
        "mayúsculas",
    ));
    landed(&land_on(
        &d,
        Some("v1"),
        "m1",
        &[("b.txt", "x\nZ\n")],
        "z en v1",
    ));
    let graft = |more: Value| {
        let mut args = json!({"project": "p", "motive": "lleva", "agent": "g1"});
        for (k, v) in more.as_object().unwrap() {
            args[k] = v.clone();
        }
        d.call("graft", args)
    };

    // The second step of the range clashes (principal@3 wrote b.txt): nothing enters.
    let dry = graft(json!({"source": "v1@2..v1@3", "dry_run": true}));
    assert_eq!(dry["result"]["clean"], false, "{dry}");
    assert_eq!(dry["result"]["clashes_at"], "v1@3", "{dry}");
    let e = graft(json!({"source": "v1@2..v1@3"}));
    assert_eq!(e["error"]["code"], "Conflict", "{e}");
    let details = &e["error"]["details"];
    assert_eq!(details["reason"], "merge", "{e}");
    assert_eq!(details["clashes_at"], "v1@3");
    let clash = &details["conflicts"][0];
    assert_eq!(clash["path"], "b.txt", "{e}");
    for key in ["base_hash", "mine_hash", "theirs_hash"] {
        assert!(clash[key].is_string(), "{key}: {e}");
    }
    assert_eq!(clash["txs"], json!([3]), "{e}");
    assert_eq!(d.tip("p"), 3, "all or nothing");

    // A delegated author needs `act_as`, in a dry run too.
    let e = graft(json!({"source": "v1@2", "author": "Eva", "dry_run": true}));
    assert_eq!(e["error"]["code"], "Forbidden", "{e}");

    // The clean one enters; the same request id answers the same.
    let args = json!({"project": "p", "source": "v1@2", "motive": "lleva", "agent": "g1"});
    let first = d.call_with_id("graft-1", "graft", args.clone());
    assert_eq!(first["result"]["tx"], 4, "{first}");
    assert_eq!(first["result"]["exact"], true, "{first}");
    assert_eq!(first["result"]["grafted"][0]["from"], "v1@2", "{first}");
    let again = d.call_with_id("graft-1", "graft", args);
    assert_eq!(again["result"]["tx"], 4, "{again}");
    assert_eq!(d.tip("p"), 4);
    assert_eq!(
        read_tree(&d, "principal", 4, "a.txt"),
        "UNO\ndos\ntres\ncuatro\n"
    );
    let e = graft(json!({"source": "v1@2"}));
    assert_eq!(e["error"]["details"]["reason"], "already_grafted", "{e}");
}

#[test]
fn a_range_without_folder_enters_as_consecutive_changes_and_a_held_one_asks_for_squash() {
    let d = Daemon::launch();
    let p = synthetic_project(&[
        ("a.txt", "uno\n"),
        (
            "jig.toml",
            "[[approval.zones]]\nname = \"z\"\npaths = [\"z.txt\"]\n",
        ),
    ]);
    d.import("p", p.path(), false);
    create(&d, "v1", "principal@1");
    landed(&land_on(&d, Some("v1"), "m1", &[("c.txt", "c\n")], "c"));
    landed(&land_on(&d, Some("v1"), "m1", &[("e.txt", "e\n")], "e"));
    let g = d.ok(
        "graft",
        json!({"project": "p", "source": "v1@2..v1@3", "motive": "los dos"}),
    );
    assert_eq!(g["grafted"].as_array().unwrap().len(), 2, "{g}");
    assert_eq!(
        (g["grafted"][0]["tx"].as_u64(), g["tx"].as_u64()),
        (Some(2), Some(3)),
        "{g}"
    );

    // A held change of v1, approved there, is held again on the way to principal.
    let held = land_on(&d, Some("v1"), "m1", &[("z.txt", "z\n")], "zona");
    let id = held["result"]["approval"].clone();
    d.ok(
        "approve",
        json!({"project": "p", "trunk": "v1", "id": id, "by": "jefa", "human": "jefa"}),
    );
    landed(&land_on(&d, Some("v1"), "m1", &[("f.txt", "f\n")], "f"));
    let e = d.err(
        "graft",
        json!({"project": "p", "source": "v1@4..v1@5", "motive": "con zona"}),
    );
    assert_eq!(e["details"]["reason"], "needs_squash", "{e}");
    let dry = d.ok(
        "graft",
        json!({"project": "p", "source": "v1@4..v1@5", "motive": "con zona", "squash": true, "dry_run": true}),
    );
    assert_eq!(dry["zones"], json!(["z"]), "{dry}");
    let pending = d.ok(
        "graft",
        json!({"project": "p", "source": "v1@4..v1@5", "motive": "con zona", "squash": true}),
    );
    assert_eq!(pending["pending"], true, "{pending}");
    let done = d.ok(
        "approve",
        json!({"project": "p", "id": pending["approval"], "by": "jefa", "human": "jefa"}),
    );
    assert_eq!(done["state"], "landed", "{done}");
    let shown = d.ok("show", json!({"project": "p", "tx": done["tx"]}));
    assert_eq!(shown["server_saw"]["grafted_from"]["from"], 4, "{shown}");
}

/// The held change `id` as `approvals` and `approval` give it; both must say the same.
fn held_row(d: &Daemon, id: &Value) -> Value {
    let all = d.ok("approvals", json!({"project": "p"}));
    let row = all["approvals"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == *id)
        .unwrap_or_else(|| panic!("{all}"))
        .clone();
    let one = d.ok("approval", json!({"project": "p", "id": id}));
    for key in ["provenance_v", "grafted_from", "reverts"] {
        assert_eq!(row.get(key), one.get(key), "{key}");
    }
    row
}

#[test]
fn held_changes_record_where_they_come_from() {
    let d = Daemon::launch();
    let p = synthetic_project(&[
        ("a.txt", "uno\n"),
        (
            "jig.toml",
            "[[approval.zones]]\nname = \"z\"\npaths = [\"z*.txt\"]\n",
        ),
    ]);
    d.import("p", p.path(), false);
    create(&d, "v1", "principal@1");
    let approve = |id: &Value, trunk: &str| -> Value {
        d.ok(
            "approve",
            json!({"project": "p", "trunk": trunk, "id": id, "by": "jefa", "human": "jefa"}),
        )
    };
    for file in ["z1.txt", "z2.txt"] {
        let held = land_on(&d, Some("v1"), "m1", &[(file, "z\n")], file);
        approve(&held["result"]["approval"], "v1");
    }

    // A plain change keeps its own words, whatever they claim.
    let plain = land_on(
        &d,
        None,
        "a1",
        &[("z0.txt", "0\n")],
        "injerto de v1@2; revierte @1",
    );
    let row = held_row(&d, &plain["result"]["approval"]);
    assert_eq!(row["provenance_v"], 1, "{row}");
    assert_eq!(row.get("grafted_from"), Some(&Value::Null), "{row}");
    assert_eq!(row.get("reverts"), Some(&Value::Null), "{row}");
    let tx = approve(&plain["result"]["approval"], "principal")["tx"].clone();

    let grafted = d.ok(
        "graft",
        json!({"project": "p", "source": "v1@2", "motive": "lleva", "agent": "g1"}),
    );
    let row = held_row(&d, &grafted["approval"]);
    assert_eq!(
        (&row["grafted_from"]["trunk"], &row["grafted_from"]["from"]),
        (&json!("v1"), &json!(2)),
        "{row}"
    );
    assert_eq!(row["grafted_from"]["to"], 2, "{row}");
    assert_eq!(row["reverts"], Value::Null, "{row}");

    // The same from inside a folder.
    let started = d.ok(
        "start",
        json!({"project": "p", "task": "trae", "agent": "g2"}),
    );
    let folder = started["folder"].clone();
    let inside = d.ok(
        "graft",
        json!({"folder": folder, "agent": "g2", "source": "v1@3", "motive": "dentro"}),
    );
    let listed = d.ok("approvals", json!({"project": "p"}));
    let row = &listed["approvals"][0];
    assert_eq!(row["grafted_from"]["from"], 3, "{inside} {listed}");

    let reverted = d.ok(
        "revert",
        json!({"project": "p", "tx": tx, "motive": "quita", "agent": "r1"}),
    );
    let row = held_row(&d, &reverted["approval"]);
    assert_eq!(row["reverts"], tx, "{row}");
    assert_eq!(row["grafted_from"], Value::Null, "{row}");

    // A record written before these fields says nothing, not `null`.
    let id = reverted["approval"].as_str().unwrap();
    let file = d
        .home
        .path()
        .join(format!("projects/p/approvals/{id}.json"));
    let mut old: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    for key in ["provenance_v", "grafted_from", "reverts"] {
        old.as_object_mut().unwrap().remove(key);
    }
    std::fs::write(&file, serde_json::to_vec(&old).unwrap()).unwrap();
    let row = held_row(&d, &reverted["approval"]);
    for key in ["provenance_v", "grafted_from", "reverts"] {
        assert_eq!(row.get(key), None, "{row}");
    }
}

#[test]
fn reclaimed_changes_keep_where_they_come_from() {
    let d = Daemon::launch();
    let p = synthetic_project(&[
        ("a.txt", "uno\n"),
        (
            "jig.toml",
            "[[approval.zones]]\nname = \"z\"\npaths = [\"z*.txt\"]\n",
        ),
    ]);
    d.import("p", p.path(), false);
    create(&d, "v1", "principal@1");
    let decide = |op: &str, id: &Value, trunk: &str| -> Value {
        d.ok(
            op,
            json!({"project": "p", "trunk": trunk, "id": id, "by": "jefa", "human": "jefa", "reason": "otra vez"}),
        )
    };
    for file in ["z1.txt", "z2.txt", "z3.txt"] {
        let held = land_on(&d, Some("v1"), "m1", &[(file, "de v1\n")], file);
        decide("approve", &held["result"]["approval"], "v1");
    }
    let held = land_on(&d, None, "r1", &[("z9.txt", "nueve\n")], "nueve");
    let tx = decide("approve", &held["result"]["approval"], "principal")["tx"].clone();

    let folder = |agent: &str| -> (Value, PathBuf) {
        let s = d.ok(
            "start",
            json!({"project": "p", "task": format!("de {agent}"), "agent": agent}),
        );
        (
            s["folder"].clone(),
            PathBuf::from(s["path"].as_str().unwrap()),
        )
    };
    let land = |f: &Value, agent: &str| -> Value {
        d.ok(
            "land",
            json!({"folder": f, "agent": agent, "motive": "otra vez"}),
        )["approval"]
            .clone()
    };
    // Rejects `id`, reclaims it into a new folder of `agent` and lands it again.
    let again = |id: &Value, agent: &str| -> Value {
        decide("reject", id, "principal");
        let (f, _) = folder(agent);
        d.ok("reclaim", json!({"folder": f, "agent": agent, "id": id}));
        land(&f, agent)
    };
    let row = |id: &Value| held_row(&d, id);
    let graft = |source: &str| -> Value {
        d.ok(
            "graft",
            json!({"project": "p", "source": source, "motive": "lleva", "agent": "g1"}),
        )["approval"]
            .clone()
    };
    let strip = |id: &Value, keys: &[&str]| {
        let id = id.as_str().unwrap();
        let file = d
            .home
            .path()
            .join(format!("projects/p/approvals/{id}.json"));
        let mut r: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        for key in keys {
            r.as_object_mut().unwrap().remove(*key);
        }
        std::fs::write(&file, serde_json::to_vec(&r).unwrap()).unwrap();
    };
    let unknown = |id: &Value| {
        let r = row(id);
        assert_eq!(r["provenance_v"], 1, "{r}");
        assert_eq!(r["provenance_unknown"], true, "{r}");
        assert_eq!(
            (r.get("grafted_from"), r.get("reverts")),
            (None, None),
            "{r}"
        );
    };
    let ordinary = |id: &Value| {
        let r = row(id);
        assert_eq!(r.get("provenance_unknown"), None, "{r}");
        assert_eq!(r.get("grafted_from"), Some(&Value::Null), "{r}");
        assert_eq!(r.get("reverts"), Some(&Value::Null), "{r}");
    };

    // Reclaimed grafts and reverts keep their origin, more than once in a row.
    let first = graft("v1@2");
    let second = again(&first, "g1");
    assert_eq!(row(&second)["grafted_from"]["from"], 2, "{second}");
    let third = again(&second, "g1");
    assert_eq!(row(&third)["grafted_from"], row(&first)["grafted_from"]);
    let undo = d.ok(
        "revert",
        json!({"project": "p", "tx": tx, "motive": "quita", "agent": "r2"}),
    )["approval"]
        .clone();
    assert_eq!(row(&again(&undo, "r2"))["reverts"], tx);

    // An ordinary change stays ordinary, whatever the folder says about itself.
    let plain =
        land_on(&d, None, "n1", &[("z4.txt", "cuatro\n")], "x")["result"]["approval"].clone();
    ordinary(&plain);
    decide("reject", &plain, "principal");
    let (f, path) = folder("n1");
    d.ok("reclaim", json!({"folder": f, "agent": "n1", "id": plain}));
    let claim = "{\"provenance_v\":1,\"grafted_from\":{\"trunk\":\"v1\",\"from\":2,\"to\":2},\"reverts\":1}";
    write(&path, ".jig/approvals/A1.json", claim);
    write(&path, ".jig/pending.json", claim);
    ordinary(&land(&f, "n1"));

    // The same content, from a folder or sent with its files.
    let held = graft("v1@3");
    decide("reject", &held, "principal");
    let copy = land_on(&d, None, "otro", &[("z2.txt", "de v1\n")], "copia");
    assert_eq!(row(&copy["result"]["approval"])["grafted_from"]["from"], 3);
    let sent = d.ok(
        "land",
        json!({"project": "p", "agent": "g1", "motive": "enviado", "files": [{"path": "z2.txt", "content": "de v1\n"}]}),
    );
    assert_eq!(row(&sent["approval"])["grafted_from"]["from"], 3, "{sent}");
    // Part of it with more on top.
    let more = land_on(
        &d,
        None,
        "g1",
        &[("z2.txt", "de v1\n"), ("z5.txt", "5\n")],
        "y más",
    );
    unknown(&more["result"]["approval"]);
    // Another content of the same path is another change.
    let other = land_on(&d, None, "g1", &[("z2.txt", "distinto\n")], "otro");
    ordinary(&other["result"]["approval"]);

    // A reclaim the record does not note (an earlier engine's), then edited.
    let held = graft("v1@4");
    decide("reject", &held, "principal");
    let (f, path) = folder("g1");
    d.ok("reclaim", json!({"folder": f, "agent": "g1", "id": held}));
    strip(&held, &["reclaimed_into"]);
    write(&path, "z3.txt", "retocado\n");
    let after = land(&f, "g1");
    unknown(&after);
    // And what comes out of an unknown one is unknown too.
    unknown(&again(&after, "g1"));

    // A record from before the mark, ordinary or not.
    let old = land_on(&d, None, "v", &[("z6.txt", "6\n")], "viejo")["result"]["approval"].clone();
    decide("reject", &old, "principal");
    strip(&old, &["provenance_v"]);
    let (f, _) = folder("v");
    d.ok("reclaim", json!({"folder": f, "agent": "v", "id": old}));
    unknown(&land(&f, "v"));
}

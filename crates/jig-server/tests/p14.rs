//! P14: one folder per agent. A sub-agent gets a sibling folder cloned from its parent's, with the parent's draft as
//! its base; what it lands is only its own work; the others cannot touch it; `split` and `land --paths` enter a
//! mixed draft as separate changes. Against a real `jigd`.

mod common;

use common::{Daemon, read, synthetic_project, write};
use serde_json::{Value, json};

fn setup() -> (Daemon, tempfile::TempDir) {
    let d = Daemon::launch();
    let p = synthetic_project(&[("jig.toml", "[subagents]\nenabled = true\n")]);
    d.import("p", p.path(), false);
    (d, p)
}

fn child(d: &Daemon, parent: &str, root: &str, path: &str, extra: Value) -> Value {
    let mut args = json!({"action": "start", "folder": parent, "agent": root, "agent_path": path,
        "agent_parent": root, "session": "3f9a2c"});
    if let (Some(a), Some(e)) = (args.as_object_mut(), extra.as_object()) {
        a.extend(e.clone());
    }
    d.ok("child", args)
}

fn show(d: &Daemon, tx: u64) -> String {
    d.ok("show", json!({"project": "p", "tx": tx})).to_string()
}

#[test]
fn a_child_folder_is_a_sibling_that_starts_from_the_parents_draft_and_lands_only_its_own_work() {
    let (d, _p) = setup();
    let (pf, ppath) = d.start("p", "tarea", "claude-aa");
    write(&ppath, "parent-only.txt", "del padre\n");
    let c = child(
        &d,
        &pf,
        "claude-aa",
        "claude-aa/gp-1",
        json!({"subtask": "hacer b"}),
    );
    assert_eq!(c["status"], "created", "{c}");
    assert_eq!(c["baseline"], true);
    let cpath = std::path::PathBuf::from(c["path"].as_str().unwrap());
    assert_eq!(cpath.parent(), ppath.parent(), "sibling, not nested");
    assert_ne!(cpath, ppath);
    // It sees the parent's draft, but its own draft is empty.
    assert_eq!(read(&cpath, "parent-only.txt"), "del padre\n");
    let cf = c["folder"].as_str().unwrap();
    let st = d.ok("status", json!({"folder": cf, "agent": "claude-aa/gp-1"}));
    assert_eq!(st["draft"]["total"], 0, "{st}");
    assert_eq!(st["lineage"]["parent"], pf.as_str());
    // A retry is the same folder.
    let again = child(&d, &pf, "claude-aa", "claude-aa/gp-1", json!({}));
    assert_eq!(again["folder"], c["folder"]);
    assert_eq!(again["status"], "existing");
    // Its folder names its agent: the folder is the identity.
    let marker: Value = serde_json::from_str(&read(&cpath, ".jig/folder.json")).unwrap();
    assert_eq!(marker["agent"], "claude-aa/gp-1");

    write(&cpath, "b.txt", "del hijo\n");
    let landed = d.ok(
        "land",
        json!({"folder": cf, "agent": "claude-aa/gp-1", "motive": "b"}),
    );
    assert_eq!(landed["landed"], true, "{landed}");
    let card = show(&d, landed["tx"].as_u64().unwrap());
    assert!(
        card.contains("b.txt") && !card.contains("parent-only.txt"),
        "{card}"
    );
    assert!(
        card.contains("claude-aa/gp-1") && card.contains("hacer b") && card.contains("3f9a2c"),
        "{card}"
    );
    // The parent's draft did not go with it, and the parent can still land its own.
    let pst = d.ok("status", json!({"folder": pf, "agent": "claude-aa"}));
    let paths: Vec<String> = pst["draft"]["paths"].as_array().map_or_else(Vec::new, |a| {
        a.iter()
            .map(|p| p.as_str().unwrap_or("").to_string())
            .collect()
    });
    assert!(
        pst.to_string().contains("parent-only.txt"),
        "{pst} {paths:?}"
    );
    let mine = d.ok(
        "land",
        json!({"folder": pf, "agent": "claude-aa", "motive": "a"}),
    );
    assert_eq!(mine["landed"], true, "{mine}");
    let card = show(&d, mine["tx"].as_u64().unwrap());
    assert!(
        card.contains("parent-only.txt") && !card.contains("b.txt"),
        "{card}"
    );
}

#[test]
fn only_the_owner_and_its_ancestors_may_operate_a_child_folder() {
    let (d, _p) = setup();
    let (pf, _) = d.start("p", "tarea", "claude-aa");
    let c1 = child(&d, &pf, "claude-aa", "claude-aa/gp-1", json!({}));
    let c2 = child(&d, &pf, "claude-aa", "claude-aa/gp-2", json!({}));
    assert_ne!(c1["folder"], c2["folder"]);
    let f1 = c1["folder"].as_str().unwrap();
    let e = d.err("status", json!({"folder": f1, "agent": "claude-aa/gp-2"}));
    assert_eq!(e["details"]["reason"], "not_owner", "{e}");
    assert_eq!(e["details"]["owner"], "claude-aa/gp-1");
    assert!(e["message"].as_str().unwrap().contains("claude-aa/gp-2"));
    d.err(
        "land",
        json!({"folder": f1, "agent": "claude-aa/gp-2", "motive": "x"}),
    );
    // The child cannot reach into its parent's folder either.
    d.err("status", json!({"folder": pf, "agent": "claude-aa/gp-1"}));
    // The ancestor can.
    d.ok("status", json!({"folder": f1, "agent": "claude-aa"}));
    // `child list` shows both children without a photo.
    let list = d.ok(
        "child",
        json!({"action": "list", "folder": pf, "agent_path": ""}),
    );
    assert_eq!(list["children"].as_array().unwrap().len(), 2, "{list}");
}

#[test]
fn finishing_a_child_releases_it_when_clean_and_adopt_takes_its_draft() {
    let (d, _p) = setup();
    let (pf, ppath) = d.start("p", "tarea", "claude-aa");
    let c = child(&d, &pf, "claude-aa", "claude-aa/gp-1", json!({}));
    let done = d.ok(
        "child",
        json!({"action": "finish", "project": "p", "agent_path": "claude-aa/gp-1"}),
    );
    assert_eq!(done["released"], true, "{done}");
    // The folder is free and is reused for the next child.
    let c2 = child(&d, &pf, "claude-aa", "claude-aa/gp-2", json!({}));
    assert_eq!(c2["folder"], c["folder"]);
    assert_eq!(c2["status"], "reused");
    let cpath = std::path::PathBuf::from(c2["path"].as_str().unwrap());
    write(&cpath, "hijo.txt", "x\n");
    let found = d.ok(
        "child",
        json!({"action": "find", "project": "p", "agent_path": "claude-aa/gp-2"}),
    );
    assert_eq!(found["draft_total"], 1, "{found}");
    let kept = d.ok(
        "child",
        json!({"action": "finish", "project": "p", "agent_path": "claude-aa/gp-2"}),
    );
    assert_eq!(kept["released"], false);
    let st = d.ok("status", json!({"folder": pf, "agent": "claude-aa"}));
    assert_eq!(st["children"].as_array().unwrap().len(), 1, "{st}");
    // The parent adopts it: the draft is its own now and the child folder is free.
    let a = d.ok(
        "adopt",
        json!({"folder": pf, "child": c2["folder"], "agent": "claude-aa"}),
    );
    assert_eq!(a["into"], pf.as_str());
    assert_eq!(read(&ppath, "hijo.txt"), "x\n");
    let st = d.ok("status", json!({"folder": pf, "agent": "claude-aa"}));
    assert_eq!(st["children"].as_array().unwrap().len(), 0, "{st}");
    let landed = d.ok(
        "land",
        json!({"folder": pf, "agent": "claude-aa", "motive": "con lo adoptado"}),
    );
    assert!(show(&d, landed["tx"].as_u64().unwrap()).contains("hijo.txt"));
}

#[test]
fn a_tip_child_starts_clean() {
    let (d, _p) = setup();
    let (pf, ppath) = d.start("p", "tarea", "claude-aa");
    write(&ppath, "parent-only.txt", "x\n");
    let c = child(
        &d,
        &pf,
        "claude-aa",
        "claude-aa/gp-1",
        json!({"inherit": "tip"}),
    );
    assert_eq!(c["baseline"], false, "{c}");
    assert!(
        !std::path::Path::new(c["path"].as_str().unwrap())
            .join("parent-only.txt")
            .exists()
    );
}

#[test]
fn split_and_land_paths_enter_a_mixed_draft_as_separate_changes() {
    let (d, _p) = setup();
    let (f, path) = d.start("p", "tarea A", "ana");
    write(&path, "a/uno.txt", "1\n");
    write(&path, "b/dos.txt", "2\n");
    write(&path, "c/tres.txt", "3\n");
    let tip = d.tip("p");
    let groups = json!([
        {"paths": ["a"], "motive": "lo de A"},
        {"paths": ["b/*.txt"], "task": "tarea B", "motive": "lo de B"},
    ]);
    // A rehearsal changes nothing.
    let dry = d.ok(
        "split",
        json!({"folder": f, "agent": "ana", "groups": groups, "dry_run": true}),
    );
    assert_eq!(dry["groups"].as_array().unwrap().len(), 2, "{dry}");
    assert_eq!(d.tip("p"), tip);
    // A file in two groups, or a path that matches nothing, fails before anything enters.
    let both = json!([{"paths": ["a"], "motive": "x"}, {"paths": ["a/uno.txt"], "motive": "y"}]);
    assert_eq!(
        d.err(
            "split",
            json!({"folder": f, "agent": "ana", "groups": both})
        )["details"]["reason"],
        "split_overlap"
    );
    let none = json!([{"paths": ["nada"], "motive": "x"}]);
    assert_eq!(
        d.err(
            "split",
            json!({"folder": f, "agent": "ana", "groups": none})
        )["details"]["reason"],
        "split_unknown_path"
    );
    assert_eq!(d.tip("p"), tip);
    let r = d.ok(
        "split",
        json!({"folder": f, "agent": "ana", "groups": groups}),
    );
    assert_eq!(r["entered"].as_array().unwrap().len(), 2, "{r}");
    assert_eq!(d.tip("p"), tip + 2);
    let (a, b) = (
        r["entered"][0]["tx"].as_u64().unwrap(),
        r["entered"][1]["tx"].as_u64().unwrap(),
    );
    assert!(show(&d, a).contains("uno.txt") && !show(&d, a).contains("dos.txt"));
    let card_b = d.ok("log", json!({"project": "p", "limit": 2})).to_string();
    assert!(
        card_b.contains("tarea B") && card_b.contains("tarea A"),
        "{card_b}"
    );
    assert!(show(&d, b).contains("dos.txt"));
    // What no group took is still a draft, and still enters with a plain land.
    let st = d.ok("status", json!({"folder": f, "agent": "ana"}));
    assert_eq!(st["draft"]["total"], 1, "{st}");
    assert_eq!(read(&path, "c/tres.txt"), "3\n");
    let last = d.ok(
        "land",
        json!({"folder": f, "agent": "ana", "motive": "el resto"}),
    );
    assert!(show(&d, last["tx"].as_u64().unwrap()).contains("tres.txt"));
}

#[test]
fn land_with_paths_keeps_the_rest_and_warns_about_a_foreign_task() {
    let (d, _p) = setup();
    let (f, path) = d.start("p", "tarea A", "ana");
    write(&path, "uno.txt", "1\n");
    write(&path, "dos.txt", "2\n");
    let dry = d.ok(
        "land",
        json!({"folder": f, "agent": "ana", "motive": "x", "paths": ["uno.txt"], "dry_run": true}),
    );
    assert_eq!(dry["would_land"], json!(["uno.txt"]), "{dry}");
    assert_eq!(dry["stays_as_draft"], json!(["dos.txt"]));
    let r = d.ok("land", json!({"folder": f, "agent": "ana", "motive": "solo uno", "paths": ["uno.txt"], "task": "otra tarea"}));
    assert_eq!(r["landed"], true, "{r}");
    assert_eq!(r["stays_as_draft"], json!(["dos.txt"]));
    assert_eq!(r["warnings"][0]["code"], "task_mismatch", "{r}");
    assert!(show(&d, r["tx"].as_u64().unwrap()).contains("task_mismatch"));
    assert_eq!(
        d.ok("status", json!({"folder": f, "agent": "ana"}))["draft"]["total"],
        1
    );
}

#[test]
fn start_warns_when_the_same_identity_already_holds_another_task() {
    let (d, _p) = setup();
    let (fa, _) = d.start("p", "tarea A", "ana");
    let r = d.ok(
        "start",
        json!({"project": "p", "task": "tarea B", "agent": "ana"}),
    );
    assert_ne!(r["folder"], json!(fa));
    assert_eq!(r["other_busy_folders"][0]["folder"], json!(fa), "{r}");
    assert_eq!(r["warnings"][0]["code"], "identity_busy");
    // The same task again is the same folder and no warning.
    let again = d.ok(
        "start",
        json!({"project": "p", "task": "tarea B", "agent": "ana"}),
    );
    assert_eq!(again["status"], "existing");
}

#[test]
fn start_refuses_when_the_project_asks_for_one_busy_folder_per_identity() {
    let d = Daemon::launch();
    let p = synthetic_project(&[("jig.toml", "[start]\none_busy_per_identity = \"refuse\"\n")]);
    d.import("p", p.path(), false);
    d.start("p", "tarea A", "ana");
    let e = d.err(
        "start",
        json!({"project": "p", "task": "tarea B", "agent": "ana"}),
    );
    assert_eq!(e["details"]["reason"], "identity_busy", "{e}");
    d.ok(
        "start",
        json!({"project": "p", "task": "tarea A", "agent": "ana"}),
    );
}

#[test]
fn require_identity_refuses_calls_without_an_agent() {
    let d = Daemon::launch();
    let p = synthetic_project(&[("jig.toml", "[agent_kit]\nrequire_identity = true\n")]);
    d.import("p", p.path(), false);
    let (f, _) = d.start("p", "tarea", "ana");
    let e = d.err("status", json!({"folder": f}));
    assert_eq!(e["details"]["reason"], "identity_required", "{e}");
    d.ok("status", json!({"folder": f, "agent": "ana"}));
}

#[test]
fn in_shared_mode_land_mine_enters_only_what_each_agent_alone_wrote() {
    let d = Daemon::launch();
    let p = synthetic_project(&[(
        "jig.toml",
        "[subagents]\nenabled = true\nmode = \"shared\"\n",
    )]);
    d.import("p", p.path(), false);
    let (f, path) = d.start("p", "tarea", "claude-aa");
    for (name, text) in [
        ("a.txt", "de a\n"),
        ("b.txt", "de b\n"),
        ("ab.txt", "de los dos\n"),
        ("bash.txt", "escrito por un comando\n"),
    ] {
        write(&path, name, text);
    }
    let record = |agent: &str, paths: Value| {
        d.ok(
            "authorship",
            json!({"folder": f, "action": "record", "agent_path": agent, "paths": paths}),
        )
    };
    record("claude-aa/x-1", json!(["a.txt", "ab.txt"]));
    let second = record("claude-aa/y-2", json!(["b.txt", "ab.txt"]));
    assert_eq!(second["foreign"][0]["path"], "ab.txt", "{second}");
    // Before editing, an agent is told who has the file.
    let checked = d.ok(
        "authorship",
        json!({"folder": f, "action": "check", "agent_path": "claude-aa/y-2", "paths": ["a.txt"]}),
    );
    assert_eq!(checked["foreign"][0]["owner"], "claude-aa/x-1", "{checked}");

    let land = |who: &str, motive: &str, extra: Value| {
        let mut args =
            json!({"folder": f, "agent": "claude-aa", "motive": motive, "mine": true, "as": who});
        if let (Some(a), Some(e)) = (args.as_object_mut(), extra.as_object()) {
            a.extend(e.clone());
        }
        d.ok("land", args)
    };
    let dry = land("claude-aa/x-1", "a", json!({"dry_run": true}));
    assert_eq!(dry["would_land"], json!(["a.txt"]), "{dry}");
    assert_eq!(dry["authorship"]["shared"][0]["path"], "ab.txt", "{dry}");
    assert_eq!(
        dry["authorship"]["unattributed"],
        json!(["bash.txt"]),
        "{dry}"
    );

    let first = land("claude-aa/x-1", "a", json!({}));
    assert_eq!(first["landed"], true, "{first}");
    let card = show(&d, first["tx"].as_u64().unwrap());
    assert!(
        card.contains("a.txt") && !card.contains("b.txt") && card.contains("claude-aa/x-1"),
        "{card}"
    );

    let own = land("claude-aa/y-2", "b", json!({}));
    assert_eq!(own["landed"], true, "{own}");
    assert_eq!(own["authorship"]["shared"][0]["path"], "ab.txt", "{own}");
    let both = land("claude-aa/y-2", "ab", json!({"with_shared": true}));
    assert_eq!(both["landed"], true, "{both}");
    assert!(show(&d, both["tx"].as_u64().unwrap()).contains("ab.txt"));

    // What no hook saw is never guessed: it stays as draft, and nothing is attributable to a stranger.
    let st = d.ok("status", json!({"folder": f, "agent": "claude-aa"}));
    assert_eq!(
        st["draft"]["changes"],
        json!([{"op": "add", "path": "bash.txt"}]),
        "{st}"
    );
    let nothing = d.err(
        "land",
        json!({"folder": f, "agent": "claude-aa", "motive": "x", "mine": true, "as": "claude-aa/z-3"}),
    );
    assert_eq!(nothing["details"]["reason"], "nothing_mine", "{nothing}");
}

/// Petitions S1 to S3: `folders` shows the lineage, and the diary says when a sub-agent started and finished,
/// how long it took and what it entered.
#[test]
fn folders_and_events_tell_the_life_of_a_subagent() {
    let (d, _p) = setup();
    let (pf, _) = d.start("p", "tarea", "claude-aa");
    let c = child(
        &d,
        &pf,
        "claude-aa",
        "claude-aa/gp-1",
        json!({"subtask": "hacer b"}),
    );
    let cf = c["folder"].as_str().unwrap();
    let folders = d.ok("folders", json!({"project": "p"}));
    let row = folders["folders"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["folder"] == cf)
        .unwrap()
        .clone();
    assert_eq!(row["agent_parent"], "claude-aa", "{row}");
    assert_eq!(row["session"], "3f9a2c", "{row}");
    assert_eq!(row["parent_folder"], pf.as_str(), "{row}");

    write(
        std::path::Path::new(c["path"].as_str().unwrap()),
        "hijo.txt",
        "x\n",
    );
    let found = d.ok(
        "child",
        json!({"action": "find", "project": "p", "agent_path": "claude-aa/gp-1"}),
    );
    assert_eq!(found["draft_total"], 1, "{found}");
    let landed = d.ok(
        "land",
        json!({"folder": cf, "agent": "claude-aa/gp-1", "motive": "lo del hijo"}),
    );
    let done = d.ok(
        "child",
        json!({"action": "finish", "project": "p", "agent_path": "claude-aa/gp-1"}),
    );
    assert_eq!(done["released"], true, "{done}");

    let events = d.ok("events", json!({"project": "p", "after": 0}));
    let of = |kind: &str| {
        events["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["type"] == kind)
            .unwrap_or_else(|| panic!("no {kind}: {events}"))
            .clone()
    };
    let started = of("child_started");
    assert_eq!(started["agent"], "claude-aa/gp-1", "{started}");
    assert_eq!(started["subtask"], "hacer b", "{started}");
    let finished = of("child_finished");
    assert_eq!(finished["folder"], cf, "{finished}");
    assert_eq!(finished["parent_folder"], pf.as_str(), "{finished}");
    assert_eq!(finished["entered"], json!([landed["tx"]]), "{finished}");
    assert!(finished["duration_ms"].is_u64(), "{finished}");
}

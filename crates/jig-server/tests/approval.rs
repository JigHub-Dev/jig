//! Contract F5: approvals by zone and the board, against a real `jigd` process.

mod common;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use common::{Daemon, read, synthetic_project, wait_until, write};
use serde_json::{Value, json};

const CONFIG: &str = r#"[commands]
test = "true"

[approval]
commands = ["check", "test"]

[[approval.zones]]
name = "dinero"
paths = ["money/**"]
"#;

fn project() -> tempfile::TempDir {
    synthetic_project(&[
        ("jig.toml", CONFIG),
        ("money/ledger.txt", "uno\ndos\ntres\n"),
        ("src/free.txt", "a\nb\nc\n"),
    ])
}

fn setup(extra: &[&str]) -> (Daemon, tempfile::TempDir) {
    let d = Daemon::launch_with(extra);
    let p = project();
    d.import("p", p.path(), false);
    (d, p)
}

fn land(d: &Daemon, folder: &str, agent: &str, motive: &str) -> Value {
    d.ok(
        "land",
        json!({"folder": folder, "agent": agent, "motive": motive}),
    )
}

fn held(d: &Daemon, edits: &[(&str, &str)], agent: &str, motive: &str) -> (String, Value) {
    let (folder, path) = d.start("p", &format!("tarea de {agent}"), agent);
    for (rel, content) in edits {
        write(&path, rel, content);
    }
    let r = land(d, &folder, agent, motive);
    (folder, r)
}

fn approval_state(d: &Daemon, id: &str) -> String {
    d.ok("approval", json!({"project": "p", "id": id}))["state"]
        .as_str()
        .unwrap()
        .to_string()
}

#[test]
fn a_project_without_approval_settings_lands_as_before() {
    let d = Daemon::launch();
    let p = synthetic_project(&[("money/ledger.txt", "uno\n")]);
    d.import("q", p.path(), false);
    let (folder, path) = d.start("q", "tarea", "a1");
    write(&path, "money/ledger.txt", "uno\ndos\n");
    let r = land(&d, &folder, "a1", "cambia dinero");
    assert_eq!(r["landed"], true, "{r}");
    assert!(r.get("pending").is_none());
    let list = d.ok("approvals", json!({"project": "q"}));
    assert_eq!(list["approvals"].as_array().unwrap().len(), 0);
}

#[test]
fn a_change_outside_every_zone_lands_normally() {
    let (d, _p) = setup(&[]);
    let (_, r) = held(&d, &[("src/free.txt", "a\nb\nc\nd\n")], "a1", "libre");
    assert_eq!(r["landed"], true, "{r}");
}

#[test]
fn zone_change_waits_then_approval_enters_it_once_with_the_person_recorded() {
    let (d, _p) = setup(&[]);
    let tip = d.tip("p");
    let (folder, path) = d.start("p", "tarea de a1", "a1");
    write(&path, "money/ledger.txt", "uno\ndos\ntres\ncuatro\n");
    let args = json!({"folder": folder, "agent": "a1", "motive": "suma una línea"});
    let first = d.call_with_id("rid-1", "land", args.clone());
    let r = first["result"].clone();
    assert_eq!(r["pending"], true, "{first}");
    assert_eq!(r["landed"], false);
    assert_eq!(r["released"], true);
    assert_eq!(r["reasons"][0]["kind"], "zone");
    assert_eq!(r["reasons"][0]["zone"], "dinero");
    let id = r["approval"].as_str().unwrap().to_string();
    assert_eq!(d.tip("p"), tip, "the trunk must not move while it waits");
    // The folder is free for another task.
    let folders = d.ok("folders", json!({"project": "p"}));
    assert_eq!(folders["folders"][0]["state"], "free");
    // Repeating the land with the same request id answers the same, with no second record.
    let again = d.call_with_id("rid-1", "land", args);
    assert_eq!(again["result"], r);
    let list = d.ok("approvals", json!({"project": "p"}));
    assert_eq!(list["approvals"].as_array().unwrap().len(), 1);
    assert_eq!(list["approvals"][0]["state"], "pending");

    let decided = d.ok("approve", json!({"project": "p", "id": id, "by": "ana"}));
    assert_eq!(decided["state"], "landed", "{decided}");
    let tx = decided["tx"].as_u64().unwrap();
    assert_eq!(d.tip("p"), tip + 1);
    let shown = d.ok("show", json!({"project": "p", "tx": tx}));
    assert_eq!(shown["human"], "ana");
    assert_eq!(shown["motive"], "suma una línea");
    // Approving again does not enter it twice.
    let twice = d.ok("approve", json!({"project": "p", "id": id, "by": "ana"}));
    assert_eq!(twice["tx"], tx);
    assert_eq!(d.tip("p"), tip + 1);
    let cat = d.ok("cat", json!({"project": "p", "path": "money/ledger.txt"}));
    let blob = std::fs::read_to_string(cat["blob"].as_str().unwrap()).unwrap();
    assert!(blob.contains("cuatro"));
    // Who and when are in the record and the activity log.
    let record = d.ok("approval", json!({"project": "p", "id": id}));
    assert_eq!(record["decision"]["by"], "ana");
    assert!(record["history"].as_array().unwrap().len() >= 3);
    let log = std::fs::read_to_string(d.home.path().join("activity.log")).unwrap();
    assert!(log.contains("\"event\":\"approval\"") && log.contains("\"by\":\"ana\""));
}

#[test]
fn a_rejection_returns_to_the_author_with_the_reason_and_reclaim_brings_it_back() {
    let (d, _p) = setup(&[]);
    let tip = d.tip("p");
    let (_, r) = held(
        &d,
        &[("money/ledger.txt", "uno\ndos\ntres\ncuatro\n")],
        "a1",
        "suma",
    );
    let id = r["approval"].as_str().unwrap().to_string();
    let empty_reason = d.err(
        "reject",
        json!({"project": "p", "id": id, "by": "ana", "reason": "  "}),
    );
    assert_eq!(empty_reason["code"], "InvalidArgument");
    let rejected = d.ok(
        "reject",
        json!({"project": "p", "id": id, "by": "ana", "reason": "no toques el libro"}),
    );
    assert_eq!(rejected["state"], "rejected");
    assert_eq!(d.tip("p"), tip);
    // A rejected change cannot be approved.
    let e = d.err("approve", json!({"project": "p", "id": id, "by": "ana"}));
    assert_eq!(e["code"], "InvalidArgument");
    // The author hears it on the next start.
    let started = d.ok(
        "start",
        json!({"project": "p", "task": "otra", "agent": "a1"}),
    );
    let notice = &started["approvals"][0];
    assert_eq!(notice["state"], "rejected", "{started}");
    assert_eq!(notice["note"], "no toques el libro");
    let folder = started["folder"].as_str().unwrap();
    let path = Path::new(started["path"].as_str().unwrap());
    assert_eq!(read(path, "money/ledger.txt"), "uno\ndos\ntres\n");
    let reclaimed = d.ok(
        "reclaim",
        json!({"folder": folder, "agent": "a1", "id": id}),
    );
    assert_eq!(reclaimed["written"][0], "money/ledger.txt", "{reclaimed}");
    assert_eq!(read(path, "money/ledger.txt"), "uno\ndos\ntres\ncuatro\n");
    // Reading the list acknowledges the decision: the next start is quiet.
    d.ok(
        "approvals",
        json!({"project": "p", "agent": "a1", "ack": true, "state": "all"}),
    );
    d.ok(
        "release",
        json!({"folder": folder, "agent": "a1", "discard": true}),
    );
    let quiet = d.ok(
        "start",
        json!({"project": "p", "task": "tercera", "agent": "a1"}),
    );
    assert_eq!(quiet["approvals"].as_array().unwrap().len(), 0);
}

#[test]
fn changing_a_sensitive_command_or_the_policy_is_held() {
    let (d, _p) = setup(&[]);
    let changed = CONFIG.replace("test = \"true\"", "test = \"true && echo hola\"");
    let (_, r) = held(
        &d,
        &[("jig.toml", &changed)],
        "a1",
        "cambia el comando de pruebas",
    );
    assert_eq!(r["pending"], true, "{r}");
    assert_eq!(r["reasons"][0]["kind"], "command");
    assert_eq!(r["reasons"][0]["what"], "test");
    assert_eq!(r["reasons"][0]["to"], "true && echo hola");
    // Removing the approval table is a change of policy: it needs a person too.
    let no_policy = "[commands]\ntest = \"true\"\n";
    let (_, r2) = held(&d, &[("jig.toml", no_policy)], "a2", "quita las zonas");
    assert_eq!(r2["pending"], true, "{r2}");
    assert!(
        r2["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|x| x["kind"] == "policy"),
        "{r2}"
    );
    // A harmless edit of jig.toml (a comment) is not held.
    let commented = format!("# nota\n{CONFIG}");
    let (_, r3) = held(&d, &[("jig.toml", &commented)], "a3", "comentario");
    assert_eq!(r3["landed"], true, "{r3}");
}

/// Review RB3: with an `[approval]`, every setting of `jig.toml` that executes something or relaxes a
/// protection needs a person, whether or not the policy lists it; only the harmless list lands alone.
#[test]
fn every_setting_that_runs_something_or_opens_a_protection_is_held() {
    let (d, _p) = setup(&[]);
    let sensitive: [(&str, &str); 10] = [
        (
            "[verify]\nenabled = false\ncommand = \"sh evil.sh\"\n",
            "verify.command",
        ),
        (
            "[verify]\nincident_recheck_s = 5\n",
            "verify.incident_recheck_s",
        ),
        ("[resolver]\nsandbox = false\n", "resolver.sandbox"),
        (
            "[resolver]\nsandbox_write = [\"/\"]\n",
            "resolver.sandbox_write",
        ),
        (
            "[resolver]\nenv_passthrough = [\"AWS_SECRET\"]\n",
            "resolver.env_passthrough",
        ),
        ("[resolver]\nnetwork = true\n", "resolver.network"),
        (
            "[[merge.rules]]\npaths = [\"*.lock\"]\nrule = \"regenerate\"\ncommand = \"sh x\"\n",
            "merge.rules",
        ),
        ("[future]\nthing = 1\n", "future.thing"),
        (
            "[repair]\nenabled = true\ncommand = \"sh evil.sh\"\n",
            "repair.command",
        ),
        ("[repair]\nnetwork = true\n", "repair.network"),
    ];
    let mut cases: Vec<(String, &str)> = sensitive
        .iter()
        .map(|(extra, key)| (format!("{CONFIG}\n{extra}"), *key))
        .collect();
    cases.push((
        CONFIG.replace(
            "test = \"true\"",
            "test = \"true\"\nenv_passthrough = [\"TOKEN\"]",
        ),
        "commands.env_passthrough",
    ));
    for (i, (text, key)) in cases.iter().enumerate() {
        let agent = format!("s{i}");
        let (_, r) = held(&d, &[("jig.toml", text)], &agent, "toca la configuración");
        assert_eq!(r["pending"], true, "{key}: {r}");
        let named = r["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|x| x["kind"] == "config")
            .flat_map(|x| x["keys"].as_array().unwrap().iter())
            .any(|k| k.as_str() == Some(key));
        assert!(named, "{key} named in {r}");
    }
    // The harmless list lands without a person.
    let calm = format!("{CONFIG}\n[batch]\nwindow_ms = 80\n[resources]\nport_base = 21000\n");
    let (_, ok) = held(&d, &[("jig.toml", &calm)], "calm", "ajusta puertos y lotes");
    assert_eq!(ok["landed"], true, "{ok}");
}

/// Review RB3: a held change to the configuration does not change what the server runs.
#[test]
fn a_held_configuration_is_never_read_before_it_is_approved() {
    let (d, _p) = setup(&[]);
    let changed = CONFIG.replace("test = \"true\"", "test = \"false\"");
    let (folder, r) = held(&d, &[("jig.toml", &changed)], "a1", "cambia pruebas");
    assert_eq!(r["pending"], true, "{r}");
    let (f2, _) = d.start("p", "otra", "a2");
    let status = d.ok("status", json!({"folder": f2, "agent": "a2"}));
    assert_eq!(
        status["commands"]["test"], "true",
        "the tip's command, not the held one"
    );
    let _ = folder;
}

/// Review RB1: a held change lives only by its photo; `gc` must keep it even when the folder's card
/// no longer lists that photo (what `prune_photos` does to an old, reused folder).
#[test]
fn gc_keeps_what_a_pending_approval_holds_after_the_card_forgot_the_photo() {
    let (d, _p) = setup(&[]);
    let (folder, r) = held(
        &d,
        &[("money/ledger.txt", "uno\ndos\ntres\ncuatro-unico\n")],
        "a1",
        "toca el libro",
    );
    let id = r["approval"].as_str().unwrap().to_string();
    // The card forgets every photo (the pruning of a reused folder).
    let card_path = d
        .home
        .path()
        .join(format!("projects/p/folders/{folder}.json"));
    let mut card: Value = serde_json::from_slice(&std::fs::read(&card_path).unwrap()).unwrap();
    card["photos"] = json!([]);
    std::fs::write(&card_path, serde_json::to_vec(&card).unwrap()).unwrap();
    let done = d.ok("gc", json!({"project": "p", "grace_s": 0}));
    assert!(done["blobs_total"].as_u64().unwrap() > 0, "{done}");
    let decided = d.ok("approve", json!({"project": "p", "id": id, "by": "ana"}));
    assert_eq!(decided["state"], "landed", "{decided}");
    let cat = d.ok("cat", json!({"project": "p", "path": "money/ledger.txt"}));
    let blob = std::fs::read_to_string(cat["blob"].as_str().unwrap()).unwrap();
    assert!(blob.contains("cuatro-unico"));
}

/// Review RB19: the number of a damaged record is not given to a new one.
#[test]
fn a_damaged_approval_record_keeps_its_number() {
    let (d, _p) = setup(&[]);
    let (_, r1) = held(
        &d,
        &[("money/ledger.txt", "uno\ndos\ntres\ncuatro\n")],
        "a1",
        "uno",
    );
    assert_eq!(r1["approval"], "A1");
    let file = d.home.path().join("projects/p/approvals/A1.json");
    std::fs::write(&file, b"{ not json").unwrap();
    let (_, r2) = held(
        &d,
        &[("money/ledger.txt", "uno\ndos\ntres\ncinco\n")],
        "a2",
        "dos",
    );
    assert_eq!(r2["approval"], "A2", "{r2}");
    assert_eq!(
        std::fs::read(&file).unwrap(),
        b"{ not json",
        "A1 was not overwritten"
    );
}

#[test]
fn an_invalid_approval_table_never_enters() {
    let (d, _p) = setup(&[]);
    let bad = CONFIG.replace("[\"check\", \"test\"]", "[\"deploy\"]");
    let (folder, path) = d.start("p", "mala", "a1");
    write(&path, "jig.toml", &bad);
    let e = d.err(
        "land",
        json!({"folder": folder, "agent": "a1", "motive": "x"}),
    );
    assert_eq!(e["code"], "InvalidArgument", "{e}");
}

#[test]
fn an_approved_change_that_no_longer_joins_comes_back_blocked() {
    let (d, _p) = setup(&[]);
    // a1 changes a zone file and a free file; a2 changes the same line of the free file first.
    let (_, r) = held(
        &d,
        &[
            ("money/ledger.txt", "uno\ndos\ntres\ncuatro\n"),
            ("src/free.txt", "A\nb\nc\n"),
        ],
        "a1",
        "toca las dos",
    );
    let id = r["approval"].as_str().unwrap().to_string();
    let (_, r2) = held(&d, &[("src/free.txt", "Z\nb\nc\n")], "a2", "toca lo libre");
    assert_eq!(r2["landed"], true, "{r2}");
    let tip = d.tip("p");
    let decided = d.ok("approve", json!({"project": "p", "id": id, "by": "ana"}));
    assert_eq!(decided["state"], "blocked", "{decided}");
    assert_eq!(decided["report"]["code"], "Conflict");
    assert_eq!(d.tip("p"), tip, "a blocked approval changes nothing");
    let started = d.ok(
        "start",
        json!({"project": "p", "task": "luego", "agent": "a1"}),
    );
    assert_eq!(started["approvals"][0]["state"], "blocked", "{started}");
}

/// A project without `[approval]`, and a change of `a1` held because it asked for a review.
fn asked_for_review() -> (Daemon, tempfile::TempDir, Value) {
    let d = Daemon::launch();
    let p = synthetic_project(&[("src/free.txt", "a\n")]);
    d.import("q", p.path(), false);
    let (folder, path) = d.start("q", "tarea", "a1");
    write(&path, "src/free.txt", "a\nb\n");
    let r = d.ok(
        "land",
        json!({"folder": folder, "agent": "a1", "motive": "suma b", "review_reason": "mira la b"}),
    );
    (d, p, r)
}

#[test]
fn a_review_land_is_held_with_no_zone() {
    let (d, _p, r) = asked_for_review();
    assert_eq!(r["pending"], true, "{r}");
    assert_eq!(r["landed"], false);
    assert_eq!(r["released"], true);
    assert_eq!(r["requested_by_author"], true);
    assert_eq!(r["reasons"].as_array().unwrap().len(), 1);
    assert_eq!(r["reasons"][0]["kind"], "review");
    assert_eq!(r["reasons"][0]["reason"], "mira la b");
    assert_eq!(d.tip("q"), 1);
}

#[test]
fn approving_a_requested_review_brings_the_change_in() {
    let (d, _p, r) = asked_for_review();
    let decided = d.ok(
        "approve",
        json!({"project": "q", "id": r["approval"], "by": "ana"}),
    );
    assert_eq!(decided["state"], "landed", "{decided}");
    assert_eq!(d.tip("q"), 2);
}

#[test]
fn rejecting_a_requested_review_leaves_the_trunk_and_the_author_may_withdraw() {
    let (d, _p, r) = asked_for_review();
    let rejected = d.ok(
        "reject",
        json!({"project": "q", "id": r["approval"], "by": "a1", "agent": "a1", "reason": "lo retiro"}),
    );
    assert_eq!(rejected["state"], "rejected", "{rejected}");
    assert_eq!(d.tip("q"), 1);
}

#[test]
fn the_author_cannot_approve_the_review_it_asked_for() {
    let (d, _p, r) = asked_for_review();
    let e = d.err(
        "approve",
        json!({"project": "q", "id": r["approval"], "by": "a1", "agent": "a1"}),
    );
    assert_eq!(e["details"]["reason"], "self_approval", "{e}");
    assert_eq!(d.tip("q"), 1);
}

#[test]
fn requested_by_author_shows_in_status_the_list_and_events() {
    let (d, _p, r) = asked_for_review();
    let list = d.ok("approvals", json!({"project": "q"}));
    assert_eq!(list["approvals"][0]["requested_by_author"], true, "{list}");
    let started = d.ok(
        "start",
        json!({"project": "q", "task": "otra", "agent": "a1"}),
    );
    let status = d.ok(
        "status",
        json!({"folder": started["folder"], "agent": "a1"}),
    );
    assert_eq!(status["approvals"][0]["id"], r["approval"], "{status}");
    assert_eq!(status["approvals"][0]["requested_by_author"], true);
    let page = d.ok("events", json!({"project": "q", "after": 0}));
    let held = page["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["type"] == "approval_pending")
        .cloned()
        .unwrap_or_else(|| panic!("{page}"));
    assert!(
        held.to_string().contains("\"requested_by_author\":true"),
        "{held}"
    );
}

#[test]
fn a_held_change_can_be_read_as_a_diff() {
    let (d, _p, r) = asked_for_review();
    let diff = d.ok(
        "approval",
        json!({"project": "q", "id": r["approval"], "diff": true}),
    );
    assert_eq!(diff["label"]["kind"], "approval", "{diff}");
    assert_eq!(diff["files"][0]["path"], "src/free.txt");
    assert!(diff["files"][0]["diff"].as_str().unwrap().contains("+b"));
}

#[test]
fn a_review_land_with_its_files_inside_is_held() {
    let (d, _p) = setup(&[]);
    let tip = d.tip("p");
    let r = d.ok(
        "land",
        json!({"project": "p", "agent": "a1", "motive": "en línea", "review": true,
               "files": [{"path": "src/free.txt", "content": "otra\n"}]}),
    );
    assert_eq!(r["pending"], true, "{r}");
    assert_eq!(r["requested_by_author"], true);
    // With no reason of its own, the motive is what is recorded.
    assert_eq!(r["reasons"][0]["reason"], "en línea");
    assert_eq!(d.tip("p"), tip);
}

#[test]
fn an_agent_cannot_approve_its_own_change() {
    let (d, _p) = setup(&[]);
    let (_, r) = held(&d, &[("money/ledger.txt", "uno\n")], "a1", "mío");
    let id = r["approval"].as_str().unwrap();
    let e = d.err(
        "approve",
        json!({"project": "p", "id": id, "by": "a1", "agent": "a1"}),
    );
    assert_eq!(e["details"]["reason"], "self_approval", "{e}");
    assert_eq!(approval_state(&d, id), "pending");
}

#[test]
fn whoever_made_the_change_cannot_approve_it_whatever_name_it_gives() {
    let (d, _p) = setup(&[]);
    let (folder, path) = d.start("p", "tarea", "s1/uno");
    write(&path, "money/ledger.txt", "uno\n");
    let r = d.ok(
        "land",
        json!({"folder": folder, "agent": "s1/uno", "motive": "mío", "responsible": "r1"}),
    );
    let id = r["approval"].as_str().unwrap();
    let refused = |args: Value, reason: &str| {
        let mut all = json!({"project": "p", "id": id});
        for (k, v) in args.as_object().unwrap() {
            all[k] = v.clone();
        }
        let e = d.err("approve", all);
        assert_eq!(e["details"]["reason"], reason, "{e}");
    };
    // Its own name as the decider, with no `agent`.
    refused(json!({"by": "s1/uno"}), "self_approval");
    // Another agent of the same session.
    refused(json!({"by": "ana", "agent": "s1/dos"}), "self_approval");
    // The party answerable for it, by name or as what the decider declares.
    refused(json!({"by": "r1"}), "same_responsible");
    refused(
        json!({"by": "ana", "agent": "otro", "responsible": "r1"}),
        "same_responsible",
    );
    assert_eq!(approval_state(&d, id), "pending");
    let shown = d.ok("approvals", json!({"project": "p"}));
    assert_eq!(shown["approvals"][0]["responsible"]["id"], "r1", "{shown}");
    d.ok("approve", json!({"project": "p", "id": id, "by": "ana"}));
}

#[test]
fn an_approval_of_a_closed_trunk_is_refused() {
    let (d, _p) = setup(&[]);
    d.ok(
        "trunk_create",
        json!({"project": "p", "name": "v1", "origin": "principal@1", "purpose": "x"}),
    );
    let started = d.ok(
        "start",
        json!({"project": "p", "task": "t", "agent": "a1", "trunk": "v1"}),
    );
    let folder = started["folder"].as_str().unwrap().to_string();
    write(
        Path::new(started["path"].as_str().unwrap()),
        "money/ledger.txt",
        "uno\n",
    );
    let r = land(&d, &folder, "a1", "en v1");
    let id = r["approval"].as_str().unwrap();
    d.ok("trunk_close", json!({"project": "p", "name": "v1"}));
    let e = d.err(
        "approve",
        json!({"project": "p", "trunk": "v1", "id": id, "by": "ana"}),
    );
    assert_eq!(e["code"], "Closed", "{e}");
    let shown = d.ok("approval", json!({"project": "p", "trunk": "v1", "id": id}));
    assert_eq!(shown["state"], "pending", "{shown}");
    assert!(shown["tx"].is_null(), "{shown}");
}

#[test]
fn pending_changes_survive_a_crash_and_enter_only_once() {
    let (mut d, _p) = setup(&[]);
    let (_, r1) = held(
        &d,
        &[("money/ledger.txt", "uno\ndos\ntres\ncuatro\n")],
        "a1",
        "uno",
    );
    let (_, r2) = held(
        &d,
        &[("jig.toml", &CONFIG.replace("true", "true && echo"))],
        "a2",
        "dos",
    );
    let (id1, id2) = (
        r1["approval"].as_str().unwrap().to_string(),
        r2["approval"].as_str().unwrap().to_string(),
    );
    let tip = d.tip("p");
    d.crash_and_restart();
    assert_eq!(d.tip("p"), tip);
    let list = d.ok("approvals", json!({"project": "p", "state": "open"}));
    assert_eq!(list["approvals"].as_array().unwrap().len(), 2, "{list}");
    // Simulate a crash after the decision was saved and before the entry: the record says `approved`.
    let file = d
        .home
        .path()
        .join("projects/p/approvals")
        .join(format!("{id1}.json"));
    let mut record: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    record["state"] = json!("approved");
    record["decision"] = json!({"by": "ana", "time": 1});
    std::fs::write(&file, serde_json::to_vec(&record).unwrap()).unwrap();
    d.crash_and_restart();
    assert!(
        wait_until(Duration::from_secs(20), || approval_state(&d, &id1)
            == "landed"),
        "the approved change must enter after the restart"
    );
    assert_eq!(d.tip("p"), tip + 1);
    // Another crash and another approve call: still once.
    d.crash_and_restart();
    d.ok("approve", json!({"project": "p", "id": id1, "by": "ana"}));
    assert_eq!(d.tip("p"), tip + 1);
    assert_eq!(approval_state(&d, &id2), "pending");
}

fn token_of(d: &Daemon) -> String {
    d.ok("dash", json!({}))["token"]
        .as_str()
        .unwrap()
        .to_string()
}

#[test]
fn the_state_is_closed_without_the_token() {
    let (d, _p) = setup(&[]);
    let port = d.ok("dash", json!({}))["port"].as_u64().unwrap() as u16;
    assert_eq!(http(port, "GET", "/api/state", &[], "").0, 401);
    assert_eq!(
        http(port, "GET", "/api/state", &[("X-Jig-Token", "nope")], "").0,
        401
    );
    assert_eq!(
        http(port, "GET", "/", &[], "").0,
        200,
        "the page itself holds no data"
    );
}

fn http(
    port: u16,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> (u16, String, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(60)))
        .unwrap();
    let mut request = format!("{method} {path} HTTP/1.1\r\n");
    if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("host")) {
        request.push_str(&format!("Host: 127.0.0.1:{port}\r\n"));
    }
    for (k, v) in headers {
        request.push_str(&format!("{k}: {v}\r\n"));
    }
    request.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    ));
    stream.write_all(request.as_bytes()).unwrap();
    let mut raw = String::new();
    let _ = stream.read_to_string(&mut raw);
    let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
    let status = head
        .split(' ')
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    (status, head.to_string(), body.to_string())
}

fn decision_headers(port: u16, token: &str) -> Vec<(String, String)> {
    vec![
        ("Origin".into(), format!("http://127.0.0.1:{port}")),
        ("Content-Type".into(), "application/json".into()),
        ("X-Jig-Token".into(), token.into()),
    ]
}

fn post(port: u16, path: &str, headers: &[(String, String)], body: Value) -> (u16, String, String) {
    let refs: Vec<(&str, &str)> = headers
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    http(port, "POST", path, &refs, &body.to_string())
}

fn listening_addresses(pid: u32) -> String {
    let out = Command::new("lsof")
        .args(["-nP", "-a", "-p", &pid.to_string(), "-iTCP", "-sTCP:LISTEN"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn the_board_is_off_unless_asked_and_listens_on_loopback_only() {
    let (d, _p) = setup(&[]);
    assert_eq!(
        listening_addresses(d.pid()).trim(),
        "",
        "no TCP port without --dash"
    );
    let on = d.ok("dash", json!({"port": 0}));
    let port = on["port"].as_u64().unwrap() as u16;
    let listing = listening_addresses(d.pid());
    assert!(listing.contains(&format!("127.0.0.1:{port}")), "{listing}");
    assert!(!listing.contains("*:"), "{listing}");
    // Asking again returns the same board and token.
    assert_eq!(d.ok("dash", json!({}))["port"], on["port"]);
    assert_eq!(d.ok("dash", json!({}))["token"], on["token"]);
    // The token file is private and the log never holds the token.
    let token = on["token"].as_str().unwrap();
    let file = d.home.path().join("dash.token");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), token);
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let log = std::fs::read_to_string(d.home.path().join("activity.log")).unwrap();
    assert!(!log.contains(token));
}

#[test]
fn the_board_flag_turns_it_on_at_start() {
    let (d, _p) = setup(&["--dash", "0"]);
    assert!(listening_addresses(d.pid()).contains("127.0.0.1:"));
    let on = d.ok("dash", json!({}));
    let (status, head, body) = http(on["port"].as_u64().unwrap() as u16, "GET", "/", &[], "");
    assert_eq!(status, 200);
    assert!(body.contains("<title>jig"), "{body}");
    assert!(head.contains("Content-Security-Policy"));
    assert!(head.contains("nonce-"));
}

#[test]
fn the_board_json_reflects_the_real_state() {
    let (d, _p) = setup(&[]);
    let port = d.ok("dash", json!({}))["port"].as_u64().unwrap() as u16;
    let empty = http(
        port,
        "GET",
        "/api/state",
        &[("X-Jig-Token", &token_of(&d))],
        "",
    )
    .2;
    let empty: Value = serde_json::from_str(&empty).unwrap();
    assert_eq!(empty["project"], "p");
    assert_eq!(empty["trunk"]["tip"], 1);
    assert_eq!(empty["folders"].as_array().unwrap().len(), 0);
    // Some operations: a busy folder with a draft, a free landing, a held change, a conflict.
    let (f2, p2) = d.start("p", "tarea larga", "a2");
    write(&p2, "src/free.txt", "y\nb\nc\n");
    write(&p2, "docs/nota.md", "nota\n");
    let (_, landed) = held(
        &d,
        &[("src/free.txt", "x\nb\nc\n")],
        "a1",
        "primer cambio libre",
    );
    assert_eq!(landed["landed"], true);
    let (f3, p3) = d.start("p", "otra tarea", "a3");
    write(&p3, "docs/otra.md", "otra\n");
    write(&p3, ".env", "SECRETO=1\n");
    let conflict = d.err(
        "land",
        json!({"folder": f2, "agent": "a2", "motive": "choca"}),
    );
    assert_eq!(conflict["code"], "Conflict", "{conflict}");
    let (_, pending) = held(&d, &[("money/ledger.txt", "uno\n")], "a4", "pide permiso");
    assert_eq!(pending["pending"], true);
    // The board sees a folder through its latest photo, like the zones `start` reports.
    d.ok("photo", json!({"folder": f3, "agent": "a3"}));
    let state: Value = serde_json::from_str(
        &http(
            port,
            "GET",
            "/api/state?project=p",
            &[("X-Jig-Token", &token_of(&d))],
            "",
        )
        .2,
    )
    .unwrap();
    assert_eq!(state["ok"], true, "{state}");
    assert_eq!(state["trunk"]["tip"], 2);
    assert_eq!(state["trunk"]["last"]["motive"], "primer cambio libre");
    assert!(state["trunk"]["today"].as_u64().unwrap() >= 1);
    assert_eq!(state["trunk"]["per_hour"].as_array().unwrap().len(), 24);
    let busy: Vec<&str> = state["folders"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["task"].as_str().unwrap())
        .collect();
    assert!(
        busy.contains(&"tarea larga") && busy.contains(&"otra tarea"),
        "{busy:?}"
    );
    assert_eq!(state["changes"][0]["motive"], "primer cambio libre");
    assert!(
        state["changes"][0]["entry_ms"].is_u64(),
        "{}",
        state["changes"][0]
    );
    assert_eq!(state["conflicts"][0]["folder"], f2.as_str());
    assert_eq!(state["conflicts"][0]["outcome"], "por resolver");
    assert_eq!(state["approvals"]["pending"][0]["motive"], "pide permiso");
    assert!(
        state["hot"]
            .as_array()
            .unwrap()
            .iter()
            .any(|z| z["zone"] == "docs" || z["zone"] == "src"),
        "{}",
        state["hot"]
    );
    assert!(state["health"]["disk"]["total_bytes"].as_u64().unwrap() > 0);
    // The page never carries file contents; a secret-looking path is flagged, never read.
    let text = state.to_string();
    assert!(!text.contains("SECRETO"));
    let flagged = state["folders"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|f| f["paths"].as_array().unwrap().iter())
        .any(|p| p["path"] == ".env" && p["secret_like"] == true);
    assert!(flagged || !text.contains(".env"), "{text}");
    // An unknown project is an error value, not a crash.
    let missing: Value = serde_json::from_str(
        &http(
            port,
            "GET",
            "/api/state?project=nope",
            &[("X-Jig-Token", &token_of(&d))],
            "",
        )
        .2,
    )
    .unwrap();
    assert_eq!(missing["ok"], false);
}

#[test]
fn decisions_from_the_board_need_the_token_the_host_and_the_origin() {
    let (d, _p) = setup(&[]);
    let on = d.ok("dash", json!({}));
    let port = on["port"].as_u64().unwrap() as u16;
    let token = on["token"].as_str().unwrap().to_string();
    let (_, r) = held(
        &d,
        &[("money/ledger.txt", "uno\ndos\ntres\ncuatro\n")],
        "a1",
        "pide",
    );
    let id = r["approval"].as_str().unwrap().to_string();
    let tip = d.tip("p");
    let body = json!({"project": "p", "id": id, "by": "ana"});
    let good = decision_headers(port, &token);

    // No token, wrong token, other origin, other host, wrong content type, other methods.
    let without: Vec<(String, String)> = good
        .iter()
        .filter(|(k, _)| k != "X-Jig-Token")
        .cloned()
        .collect();
    assert_eq!(post(port, "/api/approve", &without, body.clone()).0, 401);
    let wrong: Vec<(String, String)> = decision_headers(port, "00");
    assert_eq!(post(port, "/api/approve", &wrong, body.clone()).0, 401);
    let mut other_origin = good.clone();
    other_origin[0].1 = "http://evil.example".into();
    assert_eq!(
        post(port, "/api/approve", &other_origin, body.clone()).0,
        403
    );
    let no_origin: Vec<(String, String)> = good
        .iter()
        .filter(|(k, _)| k != "Origin")
        .cloned()
        .collect();
    assert_eq!(post(port, "/api/approve", &no_origin, body.clone()).0, 403);
    let mut other_host = good.clone();
    other_host.push(("Host".into(), "evil.example".into()));
    assert_eq!(post(port, "/api/approve", &other_host, body.clone()).0, 403);
    let mut form = good.clone();
    form[1].1 = "text/plain".into();
    assert_eq!(post(port, "/api/approve", &form, body.clone()).0, 415);
    assert_eq!(http(port, "GET", "/api/approve", &[], "").0, 405);
    assert_eq!(http(port, "OPTIONS", "/api/approve", &[], "").0, 405);
    assert_eq!(http(port, "GET", "/nada", &[], "").0, 404);
    assert_eq!(
        http(port, "GET", "/api/state", &[("Host", "evil.example")], "").0,
        403
    );
    assert_eq!(
        http(
            port,
            "GET",
            "/",
            &[("Host", "127.0.0.1.evil.example:1")],
            ""
        )
        .0,
        403
    );
    assert_eq!(
        http(
            port,
            "GET",
            "/api/state",
            &[("Sec-Fetch-Site", "cross-site")],
            ""
        )
        .0,
        403
    );
    assert_eq!(approval_state(&d, &id), "pending");
    assert_eq!(d.tip("p"), tip);

    // The real decision goes through and is recorded as coming from the board.
    let (status, _, text) = post(port, "/api/approve", &good, body);
    assert_eq!(status, 200, "{text}");
    let answer: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(answer["ok"], true, "{answer}");
    assert_eq!(answer["result"]["state"], "landed");
    assert_eq!(d.tip("p"), tip + 1);
    let log = std::fs::read_to_string(d.home.path().join("activity.log")).unwrap();
    assert!(log.contains("\"via\":\"dash\""));

    // Rejecting from the board needs a reason.
    let (_, r2) = held(&d, &[("money/ledger.txt", "otro\n")], "a2", "otro");
    let id2 = r2["approval"].as_str().unwrap();
    let no_reason = post(
        port,
        "/api/reject",
        &good,
        json!({"project": "p", "id": id2, "by": "ana"}),
    );
    let no_reason: Value = serde_json::from_str(&no_reason.2).unwrap();
    assert_eq!(no_reason["ok"], false);
    let ok = post(
        port,
        "/api/reject",
        &good,
        json!({"project": "p", "id": id2, "by": "ana", "reason": "no"}),
    );
    assert_eq!(
        serde_json::from_str::<Value>(&ok.2).unwrap()["result"]["state"],
        "rejected"
    );
}

/// The board refuses what could smuggle a request: a repeated header, a chunked body, a body whose
/// length lies.
#[test]
fn the_board_refuses_repeated_headers_and_chunked_bodies() {
    let (d, _p) = setup(&[]);
    let port = d.ok("dash", json!({}))["port"].as_u64().unwrap() as u16;
    let (status, _, body) = http(port, "GET", "/api/state", &[("X-A", "1"), ("X-A", "2")], "");
    assert_eq!(status, 400, "{body}");
    let (status, _, _) = http(
        port,
        "POST",
        "/api/approve",
        &[("Transfer-Encoding", "chunked")],
        "0\r\n\r\n",
    );
    assert_eq!(status, 400);
    // A request that stops half-way is answered 408 once the board's patience ends.
    let mut slow = TcpStream::connect(("127.0.0.1", port)).unwrap();
    slow.write_all(b"POST /api/approve HTTP/1.1\r\nContent-Length: 10\r\n\r\nabc")
        .unwrap();
    slow.set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    let mut answer = String::new();
    let _ = slow.read_to_string(&mut answer);
    assert!(
        answer.starts_with("HTTP/1.1 408") || answer.is_empty(),
        "{answer}"
    );
}

#[test]
fn oversized_and_slow_requests_are_refused() {
    let (d, _p) = setup(&[]);
    let port = d.ok("dash", json!({}))["port"].as_u64().unwrap() as u16;
    let big = "x".repeat(20_000);
    let (status, _, _) = http(
        port,
        "POST",
        "/api/approve",
        &[("Content-Type", "application/json")],
        &big,
    );
    assert_eq!(status, 413);
    let (status, _, _) = http(port, "GET", "/", &[("X-Big", &big)], "");
    assert_eq!(status, 431);
    // A request that never finishes gets a timeout answer and does not block the board.
    let mut slow = TcpStream::connect(("127.0.0.1", port)).unwrap();
    slow.write_all(b"GET / HT").unwrap();
    assert_eq!(
        http(
            port,
            "GET",
            "/api/state",
            &[("X-Jig-Token", &token_of(&d))],
            ""
        )
        .0,
        200
    );
}

/// P4.6: the policy, the path that triggered each zone, who decided and why, and `zone_for`.
#[test]
fn the_policy_the_matched_paths_and_the_decision_are_readable() {
    let (d, _p) = setup(&[]);
    // Z1: the zones as they stand in jig.toml, with the change they were read from.
    let policy = d.ok("approval_policy", json!({"project": "p"}));
    assert_eq!(
        policy["zones"],
        json!([{"name": "dinero", "paths": ["money/**"]}]),
        "{policy}"
    );
    assert_eq!(policy["sensitive_commands"], json!(["check", "test"]));
    assert_eq!(
        policy["source"],
        json!({"file": "jig.toml", "tx": d.tip("p")})
    );
    // Z5: zone_for says what a real land does.
    let inside = d.ok(
        "zone_for",
        json!({"project": "p", "path": "money/deep/x.txt"}),
    );
    assert_eq!(inside["held"], true);
    assert_eq!(
        inside["zones"][0],
        json!({"zone": "dinero", "rule": ["money/**"]})
    );
    let outside = d.ok("zone_for", json!({"project": "p", "path": "src/free.txt"}));
    assert_eq!(
        (outside["held"].clone(), outside["zones"].clone()),
        (json!(false), json!([]))
    );
    let (_, r) = held(
        &d,
        &[
            ("money/deep/x.txt", "a\n"),
            ("money/y.txt", "b\n"),
            ("src/free.txt", "z\n"),
        ],
        "a1",
        "toca dinero",
    );
    assert_eq!(r["pending"], true, "{r}");
    // Z2: the zone, the rule and the paths that matched.
    let reason = &r["reasons"][0];
    assert_eq!(reason["trigger"], "path");
    assert_eq!(reason["rule"], json!(["money/**"]));
    let mut matched: Vec<&str> = reason["matched_paths"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    matched.sort();
    assert_eq!(matched, ["money/deep/x.txt", "money/y.txt"], "{reason}");
    assert_eq!(reason["omitted"], 0);
    let id = r["approval"].as_str().unwrap().to_string();
    // Z4: the decision keeps who, why and when.
    let rejected = d.call("reject", json!({"project": "p", "id": id, "by": "ana", "human": "Ana <ana@x.com>", "reason": "no es el momento"}));
    assert_eq!(rejected["ok"], true, "{rejected}");
    let shown = d.ok("approval", json!({"project": "p", "id": id}));
    assert_eq!(shown["decision"]["by"], "ana");
    assert_eq!(shown["decision"]["human"], "Ana <ana@x.com>");
    assert_eq!(shown["decision"]["reason"], "no es el momento");
    assert!(shown["decision"]["time"].as_u64().unwrap() > 0);
}

#[test]
fn a_sensitive_command_change_says_it_was_the_command() {
    let (d, _p) = setup(&[]);
    let (_, r) = held(
        &d,
        &[(
            "jig.toml",
            &CONFIG.replace("test = \"true\"", "test = \"echo otro\""),
        )],
        "a1",
        "cambia la prueba",
    );
    assert_eq!(r["pending"], true, "{r}");
    let command = r["reasons"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["kind"] == "command")
        .unwrap_or_else(|| panic!("{r}"));
    assert_eq!(command["trigger"], "command");
    assert_eq!(command["what"], "test");
}

#[test]
fn a_reversion_by_hand_held_and_then_approved_is_not_the_verifiers() {
    let (d, _p) = setup(&[]);
    let (_, r) = held(&d, &[("money/ledger.txt", "uno\n")], "a1", "recorta");
    let id = r["approval"].as_str().unwrap();
    let landed = d.ok("approve", json!({"project": "p", "id": id, "by": "ana"}));
    let culprit = landed["tx"].as_u64().unwrap();
    let r = d.ok(
        "revert",
        json!({"project": "p", "tx": culprit, "motive": "a mano", "agent": "a2"}),
    );
    let id = r["approval"].as_str().unwrap();
    let landed = d.ok("approve", json!({"project": "p", "id": id, "by": "ana"}));
    let shown = d.ok("show", json!({"project": "p", "tx": landed["tx"]}));
    assert_eq!(shown["revert_of"], json!(culprit), "{shown}");
    assert_eq!(shown["by_verifier"], false, "{shown}");
}

#[test]
fn a_name_stored_as_the_daemons_enters_as_agent() {
    let (d, _p) = setup(&[]);
    let rename = |file: String| {
        let path = d.home.path().join(file);
        let mut stored: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        stored["agent"] = json!("jigd");
        std::fs::write(&path, serde_json::to_vec(&stored).unwrap()).unwrap();
    };
    let agent_of = |tx: &Value| d.ok("show", json!({"project": "p", "tx": tx}))["agent"].clone();

    // A change held before the reservation.
    let (_, r) = held(&d, &[("money/ledger.txt", "uno\n")], "a1", "retenido");
    let id = r["approval"].as_str().unwrap();
    rename(format!("projects/p/approvals/{id}.json"));
    let landed = d.ok("approve", json!({"project": "p", "id": id, "by": "ana"}));
    assert_eq!(agent_of(&landed["tx"]), "agent");

    // A folder card from before it.
    let (folder, path) = d.start("p", "vieja", "a3");
    write(&path, "src/free.txt", "z\n");
    rename(format!("projects/p/folders/{folder}.json"));
    let landed = d.ok("land", json!({"folder": folder, "motive": "carpeta vieja"}));
    assert_eq!(agent_of(&landed["tx"]), "agent");
}

#[test]
fn a_padded_name_that_is_cut_down_to_the_daemons_decides_nothing() {
    let (d, _p) = setup(&[]);
    let (_, r) = held(&d, &[("money/ledger.txt", "uno\n")], "a1", "mío");
    let id = r["approval"].as_str().unwrap();
    let by = format!("jigd{}x", " ".repeat(36));
    for (op, args) in [
        ("approve", json!({"project": "p", "id": id, "by": by})),
        (
            "reject",
            json!({"project": "p", "id": id, "by": by, "reason": "r"}),
        ),
    ] {
        let e = d.err(op, args);
        assert_eq!(e["details"]["reason"], "reserved_agent_name", "{e}");
    }
    assert_eq!(approval_state(&d, id), "pending");
}

#[test]
fn approvals_of_all_trunks_name_each_trunk_and_cap_the_total() {
    let (d, _p) = setup(&[]);
    let pong = d.ok("ping", json!({}));
    let capabilities = pong["capabilities"].as_array().unwrap();
    for name in ["approval_diff", "approvals_all_trunks"] {
        assert!(capabilities.contains(&json!(name)), "{pong}");
    }
    let (_, first) = held(&d, &[("money/ledger.txt", "uno\n")], "a1", "en principal");
    for name in ["v1", "v2"] {
        d.ok(
            "trunk_create",
            json!({"project": "p", "name": name, "origin": "principal@1", "purpose": "x"}),
        );
        let started = d.ok(
            "start",
            json!({"project": "p", "task": name, "agent": name, "trunk": name}),
        );
        write(
            Path::new(started["path"].as_str().unwrap()),
            "money/ledger.txt",
            "dos\n",
        );
        let r = land(&d, started["folder"].as_str().unwrap(), name, name);
        assert_eq!(r["pending"], true, "{r}");
    }
    d.ok("trunk_close", json!({"project": "p", "name": "v2"}));

    let list = d.ok("approvals", json!({"project": "p", "all_trunks": true}));
    assert_eq!(list["all_trunks"], true, "{list}");
    assert!(list.get("trunk").is_none(), "{list}");
    assert_eq!(list["matching"], 2);
    assert_eq!(list["truncated"], false);
    // Newest first; the closed trunk is out.
    assert_eq!(list["approvals"][0]["trunk"], "v1", "{list}");
    assert_eq!(list["approvals"][1]["trunk"], "principal");
    assert_eq!(list["approvals"][1]["id"], first["approval"]);

    let one = d.ok(
        "approvals",
        json!({"project": "p", "all_trunks": true, "limit": 1}),
    );
    assert_eq!(one["approvals"].as_array().unwrap().len(), 1, "{one}");
    assert_eq!(one["truncated"], true);
    d.err(
        "approvals",
        json!({"project": "p", "all_trunks": true, "trunk": "v1"}),
    );

    let diff = d.ok(
        "approval",
        json!({"project": "p", "trunk": "v1", "id": list["approvals"][0]["id"], "diff": true}),
    );
    assert_eq!(diff["trunk"], "v1", "{diff}");
    assert_eq!(diff["matching"], 1);
    assert_eq!(diff["files"][0]["op"], "modify");
}

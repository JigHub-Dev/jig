//! F6: the agent kit installed in folders, and the rich cards of changes (notes, links, evidence, notes
//! added afterwards, `why`), against a real `jigd`.

mod common;

use std::path::Path;
use std::sync::{Arc, Barrier};
use std::time::Duration;

use common::{Daemon, read, synthetic_project, tree, write};
use serde_json::{Value, json};

fn setup(extra: &[(&str, &str)]) -> (Daemon, tempfile::TempDir) {
    let d = Daemon::launch();
    let p = synthetic_project(extra);
    d.import("p", p.path(), false);
    (d, p)
}

fn land(d: &Daemon, folder: &str, agent: &str, motive: &str, extra: Value) -> Value {
    let mut args = json!({"folder": folder, "agent": agent, "motive": motive});
    if let (Some(a), Some(e)) = (args.as_object_mut(), extra.as_object()) {
        a.extend(e.clone());
    }
    d.ok("land", args)
}

fn land_one(d: &Daemon, agent: &str, edits: &[(&str, &str)], motive: &str, extra: Value) -> u64 {
    let (folder, path) = d.start("p", &format!("tarea de {agent}"), agent);
    for (rel, text) in edits {
        write(&path, rel, text);
    }
    let r = land(d, &folder, agent, motive, extra);
    assert_eq!(r["landed"], true, "{r}");
    d.ok("release", json!({"folder": folder, "agent": agent}));
    r["tx"].as_u64().unwrap()
}

fn show(d: &Daemon, tx: u64) -> Value {
    d.ok("show", json!({"project": "p", "tx": tx}))
}

fn draft_total(d: &Daemon, folder: &str, agent: &str) -> u64 {
    d.ok("status", json!({"folder": folder, "agent": agent}))["draft"]["total"]
        .as_u64()
        .unwrap()
}

// ---- the kit ----

#[test]
fn start_installs_the_kit_outside_the_trunk_and_a_reused_folder_renews_it() {
    let (d, _p) = setup(&[]);
    let (folder, path) = d.start("p", "primera", "ana");
    assert!(read(&path, ".claude/rules/jig-agent-kit.md").contains("<!-- jig:begin -->"));
    assert!(read(&path, ".claude/rules/jig-agent-kit.md").contains("jig land"));
    assert!(read(&path, ".claude/skills/jig-agent-kit/SKILL.md").contains("name: jig"));
    assert!(read(&path, "AGENTS.md").contains("<!-- jig:end -->"));
    let settings: Value =
        serde_json::from_str(&read(&path, ".claude/settings.local.json")).unwrap();
    for event in ["PreToolUse", "SessionStart", "Stop"] {
        let cmd = settings["hooks"][event][0]["hooks"][0]["command"]
            .as_str()
            .unwrap();
        assert!(cmd.contains(" hook "), "{event}: {cmd}");
        assert_eq!(settings["hooks"][event][0]["hooks"][0]["timeout"], 5);
    }
    assert_eq!(settings["hooks"]["PreToolUse"][0]["matcher"], "Bash");
    let listed = read(&path, ".jig/generated-ignore");
    for p in [
        ".claude/rules/jig-agent-kit.md",
        ".claude/settings.local.json",
        "AGENTS.md",
        ".claude/skills/jig-agent-kit/",
    ] {
        assert!(listed.lines().any(|l| l == p), "{p} in {listed}");
    }
    // Not changes: the draft is empty, a photo does not list them, and a landed change does not carry them.
    assert_eq!(draft_total(&d, &folder, "ana"), 0);
    write(&path, "src/new.txt", "x\n");
    let status = d.ok("status", json!({"folder": folder, "agent": "ana"}));
    assert_eq!(
        status["draft"]["total"], 1,
        "only the agent's file: {status}"
    );
    let landed = land(&d, &folder, "ana", "uno", json!({}));
    let paths: Vec<&str> = landed["changes"]["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, ["src/new.txt"]);
    let exported = tempfile::tempdir().unwrap();
    d.ok(
        "export",
        json!({"project": "p", "dest": exported.path().join("out")}),
    );
    assert!(
        !exported.path().join("out/.claude").exists()
            && !exported.path().join("out/AGENTS.md").exists()
    );
    // Released and reassigned: the pieces are renewed (a damaged one is rewritten).
    d.ok("release", json!({"folder": folder, "agent": "ana"}));
    std::fs::write(path.join(".claude/rules/jig-agent-kit.md"), "roto").unwrap();
    let (again, path2) = d.start("p", "segunda", "ana");
    assert_eq!((again, path2.clone()), (folder.clone(), path));
    assert!(read(&path2, ".claude/rules/jig-agent-kit.md").contains("<!-- jig:begin -->"));
    assert_eq!(draft_total(&d, &folder, "ana"), 0);
}

#[test]
fn the_main_folder_gets_only_the_hooks_and_keeps_what_the_person_has() {
    let (d, _p) = setup(&[]);
    let person = tempfile::tempdir().unwrap();
    let path = person.path().join("p");
    let settings = r#"{"permissions":{"allow":["Bash(ls)"]},"hooks":{"Stop":[{"hooks":[{"type":"command","command":"./mine.sh"}]}]}}"#;
    write(&path, ".claude/settings.local.json", settings);
    write(&path, ".claude/skills/mine/SKILL.md", "mine\n");
    d.ok("main_folder", json!({"project": "p", "dir": path}));
    let now: Value = serde_json::from_str(&read(&path, ".claude/settings.local.json")).unwrap();
    assert_eq!(now["permissions"]["allow"][0], "Bash(ls)");
    assert_eq!(now["hooks"]["Stop"][0]["hooks"][0]["command"], "./mine.sh");
    assert_eq!(
        now["hooks"]["PreToolUse"][0]["matcher"],
        "Bash|Edit|Write|NotebookEdit"
    );
    assert_eq!(read(&path, ".claude/skills/mine/SKILL.md"), "mine\n");
    for rel in [
        "AGENTS.md",
        "AGENTS.jig.md",
        ".claude/rules/jig-agent-kit.md",
        ".claude/skills/jig-agent-kit",
        ".cursor",
    ] {
        assert!(!path.join(rel).exists(), "{rel}");
    }
    let info: Value = serde_json::from_str(&read(&path, ".jig/agent-kit.json")).unwrap();
    assert_eq!(info["main"], true);
}

#[test]
fn the_projects_own_instruction_files_and_settings_are_never_touched() {
    let (d, _p) = setup(&[
        ("AGENTS.md", "# Del proyecto\nreglas\n"),
        ("CLAUDE.md", "# Claude del proyecto\n"),
        (
            ".claude/settings.json",
            "{\"permissions\":{\"allow\":[\"Bash(ls)\"]}}\n",
        ),
        (".claude/rules/mia.md", "regla propia\n"),
    ]);
    let (folder, path) = d.start("p", "t", "ana");
    assert_eq!(read(&path, "AGENTS.md"), "# Del proyecto\nreglas\n");
    assert_eq!(read(&path, "CLAUDE.md"), "# Claude del proyecto\n");
    assert_eq!(
        read(&path, ".claude/settings.json"),
        "{\"permissions\":{\"allow\":[\"Bash(ls)\"]}}\n"
    );
    assert_eq!(read(&path, ".claude/rules/mia.md"), "regla propia\n");
    assert!(
        read(&path, "AGENTS.jig.md").contains("jig:begin"),
        "a separate file beside the project's AGENTS.md"
    );
    assert!(!read(&path, ".jig/generated-ignore").contains("\nAGENTS.md\n"));
    assert_eq!(draft_total(&d, &folder, "ana"), 0);
}

#[test]
fn an_existing_settings_file_keeps_its_content_and_an_unreadable_one_is_left_alone() {
    let (d, p) = setup(&[]);
    let (folder, path) = d.start("p", "t", "ana");
    // The agent (or Claude Code) keeps its own rules in the local settings: renewing keeps them.
    let mut v: Value = serde_json::from_str(&read(&path, ".claude/settings.local.json")).unwrap();
    v["permissions"] = json!({"allow": ["Bash(ls)"]});
    std::fs::write(path.join(".claude/settings.local.json"), v.to_string()).unwrap();
    d.ok("release", json!({"folder": folder, "agent": "ana"}));
    let (_, path) = d.start("p", "t2", "ana");
    let v: Value = serde_json::from_str(&read(&path, ".claude/settings.local.json")).unwrap();
    assert_eq!(v["permissions"]["allow"][0], "Bash(ls)");
    assert_eq!(
        v["hooks"]["Stop"].as_array().unwrap().len(),
        1,
        "no duplicates after renewing"
    );
    // Broken JSON in another project's folder: untouched, and `start` still works.
    let d2 = Daemon::launch();
    d2.import("q", p.path(), false);
    let (f2, p2) = d2.start("q", "t", "bea");
    d2.ok("release", json!({"folder": f2, "agent": "bea"}));
    std::fs::write(p2.join(".claude/settings.local.json"), "{no json").unwrap();
    let (_, p2) = d2.start("q", "t2", "bea");
    assert_eq!(read(&p2, ".claude/settings.local.json"), "{no json");
}

#[test]
fn the_kit_is_configurable_and_can_be_switched_off() {
    let toml = "[agent_kit]\nlanguage = \"en\"\npieces = [\"instructions\", \"hooks\"]\nblock_test_commands = [\"make test\"]\n";
    let (d, _p) = setup(&[("jig.toml", toml)]);
    let (_, path) = d.start("p", "t", "ana");
    let rules = read(&path, ".claude/rules/jig-agent-kit.md");
    assert!(rules.contains("Version control: jig") && rules.contains("`make test`"));
    assert!(
        !path.join(".claude/skills").exists(),
        "the skill piece is off"
    );
    let info: Value = serde_json::from_str(&read(&path, ".jig/agent-kit.json")).unwrap();
    assert_eq!(
        (
            info["language"].as_str(),
            info["block_test_commands"][0].as_str()
        ),
        (Some("en"), Some("make test"))
    );
    // Off for the project: nothing is installed, and a folder that had it loses what jig generated.
    let (d, _p) = setup(&[]);
    let (folder, path) = d.start("p", "t", "ana");
    assert!(path.join(".claude/rules/jig-agent-kit.md").exists());
    d.ok("release", json!({"folder": folder, "agent": "ana"}));
    let (f2, p2) = d.start("p", "cambiar config", "bea");
    write(&p2, "jig.toml", "[agent_kit]\nenabled = false\n");
    assert_eq!(
        land(&d, &f2, "bea", "apagar el kit", json!({}))["landed"],
        true
    );
    let (f3, path3) = d.start("p", "otra", "ana");
    assert!(!path3.join(".claude/rules/jig-agent-kit.md").exists());
    assert!(!path3.join(".claude/skills").exists() && !path3.join("AGENTS.md").exists());
    assert_eq!(draft_total(&d, &f3, "ana"), 0);
    // Bad values do not enter the trunk.
    let (f4, p4) = d.start("p", "mala config", "cris");
    write(&p4, "jig.toml", "[agent_kit]\nlanguage = \"fr\"\n");
    let e = d.err(
        "land",
        json!({"folder": f4, "agent": "cris", "motive": "idioma"}),
    );
    assert_eq!(e["code"], "InvalidArgument");
    assert!(e["message"].as_str().unwrap().contains("language"));
}

// ---- Cursor ----

const CURSOR_RULE: &str = ".cursor/rules/jig.mdc";

fn kit(d: &Daemon, folder: &str, extra: Value) -> Value {
    let mut args = json!({"folder": folder, "agent": "ana"});
    if let (Some(a), Some(e)) = (args.as_object_mut(), extra.as_object()) {
        a.extend(e.clone());
    }
    d.ok("kit", args)
}

#[test]
fn the_cursor_rule_is_written_when_the_folder_has_a_cursor_directory() {
    let (d, _p) = setup(&[]);
    let (folder, path) = d.start("p", "t", "ana");
    assert!(!path.join(".cursor").exists(), "nobody asked");
    std::fs::create_dir(path.join(".cursor")).unwrap();
    kit(&d, &folder, json!({}));
    let rule = read(&path, CURSOR_RULE);
    assert!(rule.contains("alwaysApply: true") && rule.contains("jig land"));
    assert!(read(&path, ".cursor/hooks.json").contains("hook session-start"));
    assert_eq!(draft_total(&d, &folder, "ana"), 0);
}

#[test]
fn an_edited_cursor_rule_and_a_hooks_file_of_the_person_are_not_overwritten() {
    let (d, _p) = setup(&[]);
    let (folder, path) = d.start("p", "t", "ana");
    kit(&d, &folder, json!({"cursor": true}));
    let mine = format!("{}mi regla\n", read(&path, CURSOR_RULE));
    write(&path, CURSOR_RULE, &mine);
    let r = kit(&d, &folder, json!({}));
    assert!(
        r["refused"][0].as_str().unwrap().contains(CURSOR_RULE),
        "{r}"
    );
    // What the person wrote is all there, now theirs: without the kit's marks, and in the draft.
    let kept = read(&path, CURSOR_RULE);
    let unmarked: String = mine
        .split_inclusive('\n')
        .filter(|l| !l.starts_with("<!-- jig:"))
        .collect();
    assert_eq!(kept, unmarked);
    assert!(
        kept.ends_with("mi regla\n") && !kept.contains("<!-- jig:"),
        "{kept}"
    );
    assert_eq!(draft_total(&d, &folder, "ana"), 1);
    let (d, _p) = setup(&[]);
    let (folder, path) = d.start("p", "otra", "ana");
    write(&path, ".cursor/hooks.json", "{\"version\":1,\"hooks\":{}}");
    let r = kit(&d, &folder, json!({}));
    assert!(
        r["refused"][0].as_str().unwrap().contains("hooks.json"),
        "{r}"
    );
    assert_eq!(
        read(&path, ".cursor/hooks.json"),
        "{\"version\":1,\"hooks\":{}}"
    );
}

#[test]
fn the_cursor_rule_follows_the_project_language() {
    let (d, _p) = setup(&[("jig.toml", "[agent_kit]\nlanguage = \"en\"\n")]);
    let (folder, path) = d.start("p", "t", "ana");
    kit(&d, &folder, json!({"cursor": true}));
    let rule = read(&path, CURSOR_RULE);
    assert!(rule.contains("Version control with jig") && !rule.contains("Control de versiones"));
}

#[test]
fn uninstall_removes_only_what_carries_the_mark_and_was_not_changed() {
    let (d, _p) = setup(&[]);
    let (folder, path) = d.start("p", "t", "ana");
    kit(&d, &folder, json!({"cursor": true}));
    write(&path, ".cursor/rules/mine.mdc", "mía\n");
    let agents = format!("{}\nmis notas\n", read(&path, "AGENTS.md"));
    write(&path, "AGENTS.md", &agents);
    let r = kit(&d, &folder, json!({"uninstall": true}));
    for gone in [
        CURSOR_RULE,
        ".cursor/hooks.json",
        ".claude/rules/jig-agent-kit.md",
        ".claude/skills/jig-agent-kit/SKILL.md",
        ".claude/settings.local.json",
    ] {
        assert!(!path.join(gone).exists(), "{gone}: {r}");
    }
    assert_eq!(read(&path, ".cursor/rules/mine.mdc"), "mía\n");
    assert_eq!(read(&path, "AGENTS.md"), agents);
    assert_eq!(r["kept"], json!(["AGENTS.md"]));
}

// ---- cards ----

#[test]
fn notes_and_links_are_kept_with_the_change_and_read_both_ways() {
    let (d, _p) = setup(&[]);
    let a = land_one(&d, "ana", &[("src/a.txt", "a\n")], "primero", json!({}));
    let notes = "# Por qué\n- porque sí\n- medí 12 ms\n";
    let b = land_one(
        &d,
        "ben",
        &[("src/b.txt", "b\n")],
        "segundo",
        json!({"notes": notes, "links": [{"kind": "follows", "to": a}, {"kind": "relates", "to": 1}]}),
    );
    let card = show(&d, b);
    assert_eq!(card["agent_says"]["notes"]["text"], notes);
    assert_eq!(card["agent_says"]["notes"]["bytes"], notes.len());
    assert_eq!(card["agent_says"]["motive"], "segundo");
    let out: Vec<(&str, u64)> = card["links"]["out"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| (l["kind"].as_str().unwrap(), l["tx"].as_u64().unwrap()))
        .collect();
    assert!(
        out.contains(&("follows", a)) && out.contains(&("relates", 1)),
        "{out:?}"
    );
    let target = show(&d, a);
    let into: Vec<(&str, u64)> = target["links"]["in"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| (l["kind"].as_str().unwrap(), l["tx"].as_u64().unwrap()))
        .collect();
    assert_eq!(into, [("follows", b)]);
    assert_eq!(target["links"]["in"][0]["motive"], "segundo");
    let one = show(&d, 1);
    assert!(
        one["links"]["in"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["kind"] == "relates" && l["tx"] == b)
    );
    // The change that has no card still reads: no notes, no links, nothing declared.
    assert!(
        target["agent_says"]["notes"].is_null()
            && target["links"]["out"].as_array().unwrap().is_empty()
    );
    // The log marks the cards.
    let log = d.ok("log", json!({"project": "p"}));
    let by_tx = |tx: u64| {
        log["records"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["tx"] == tx)
            .unwrap()
            .clone()
    };
    assert_eq!(
        (by_tx(b)["has_notes"].clone(), by_tx(b)["links"].clone()),
        (json!(true), json!(2))
    );
    assert_eq!(by_tx(a)["has_notes"], false);
}

#[test]
fn links_and_notes_are_validated_before_anything_enters() {
    let (d, _p) = setup(&[]);
    let (folder, path) = d.start("p", "t", "ana");
    write(&path, "src/x.txt", "x\n");
    let tip = d.tip("p");
    let missing = d.err("land", json!({"folder": folder, "agent": "ana", "motive": "m", "links": [{"kind": "fixes", "to": tip + 5}]}));
    assert_eq!(missing["code"], "NotFound");
    assert_eq!(missing["details"]["reason"], "link_target");
    let zero = d.err("land", json!({"folder": folder, "agent": "ana", "motive": "m", "links": [{"kind": "follows", "to": 0}]}));
    assert_eq!(zero["code"], "NotFound");
    for kind in [
        "reverts",
        "reapplies",
        "batch_with",
        "resolves_conflict_with",
        "nope",
    ] {
        let e = d.err("land", json!({"folder": folder, "agent": "ana", "motive": "m", "links": [{"kind": kind, "to": 1}]}));
        assert_eq!(e["code"], "InvalidArgument", "{kind} cannot be declared");
    }
    let big = "x".repeat(256 * 1024 + 1);
    let e = d.err(
        "land",
        json!({"folder": folder, "agent": "ana", "motive": "m", "notes": big}),
    );
    assert_eq!(e["details"]["reason"], "notes_too_large");
    let many: Vec<Value> = (0..33)
        .map(|_| json!({"kind": "relates", "to": 1}))
        .collect();
    assert_eq!(
        d.err(
            "land",
            json!({"folder": folder, "agent": "ana", "motive": "m", "links": many})
        )["code"],
        "InvalidArgument"
    );
    assert_eq!(d.tip("p"), tip, "nothing entered");
    // The same request with valid extras goes through, and a repeated link counts once.
    let ok = land(
        &d,
        &folder,
        "ana",
        "m",
        json!({"links": [{"kind": "relates", "to": 1}, {"kind": "relates", "to": 1}]}),
    );
    assert_eq!(
        show(&d, ok["tx"].as_u64().unwrap())["links"]["out"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn the_server_records_what_it_saw_apart_from_what_the_agent_says() {
    let (d, _p) = setup(&[(
        "jig.toml",
        "[commands]\ncheck = \"true\"\ntest = \"true\"\n",
    )]);
    let (folder, path) = d.start("p", "con prueba", "ana");
    write(&path, "src/a.txt", "a\n");
    // The client's own `jig test`: a receipt for the photo's tree.
    let before = d.ok(
        "photo",
        json!({"folder": folder, "agent": "ana", "reason": "test"}),
    );
    let after = d.ok(
        "photo",
        json!({"folder": folder, "agent": "ana", "reason": "test"}),
    );
    d.ok("test_result", json!({"folder": folder, "agent": "ana", "command": "cargo test -p x", "exit_code": 0, "duration_ms": 1234,
        "manifest_before": before["manifest"], "manifest_after": after["manifest"]}));
    let r = land(
        &d,
        &folder,
        "ana",
        "con evidencia",
        json!({"notes": "digo que probé todo"}),
    );
    let tx = r["tx"].as_u64().unwrap();
    let card = show(&d, tx);
    let saw = &card["server_saw"];
    assert_eq!(
        saw["check"]["command"], "true",
        "the server ran check: {saw}"
    );
    assert!(saw["check"]["duration_ms"].is_u64());
    assert_eq!(saw["batch_size"], 1);
    assert_eq!(saw["agent_test"]["command"], "cargo test -p x");
    assert_eq!(saw["agent_test"]["exit_code"], 0);
    assert!(
        saw["agent_test"]["source"]
            .as_str()
            .unwrap()
            .contains("cliente")
    );
    assert!(saw["verified"].is_null() || saw["verified"].is_object());
    assert_eq!(card["agent_says"]["notes"]["text"], "digo que probé todo");
    assert!(
        card["agent_says"].get("check").is_none(),
        "what the agent says carries nothing the server saw"
    );
    // Nothing the client sends can forge the server's block.
    let (f2, p2) = d.start("p", "falsificar", "ben");
    write(&p2, "src/b.txt", "b\n");
    let r2 = d.ok("land", json!({"folder": f2, "agent": "ben", "motive": "x", "evidence": {"check": {"command": "forjado", "duration_ms": 1}},
        "server_saw": {"approved_by": "alguien"}}));
    let saw2 = show(&d, r2["tx"].as_u64().unwrap())["server_saw"].clone();
    assert_eq!(saw2["check"]["command"], "true");
    assert!(saw2["approved_by"].is_null() && saw2["agent_test"].is_null());
}

#[test]
fn changes_that_entered_together_are_linked_and_a_reapplied_one_points_to_the_original() {
    let d = Daemon::launch();
    let p = synthetic_project(&[(
        "jig.toml",
        "[commands]\ncheck = \"true\"\n[batch]\nwindow_ms = 600\n",
    )]);
    d.import("p", p.path(), false);
    let d = Arc::new(d);
    let folders: Vec<(String, std::path::PathBuf)> = ["a", "b", "c"]
        .iter()
        .map(|n| d.start("p", &format!("t-{n}"), n))
        .collect();
    for (i, (_, path)) in folders.iter().enumerate() {
        write(path, &format!("src/batch{i}.txt"), "x\n");
    }
    let barrier = Arc::new(Barrier::new(3));
    let handles: Vec<_> = folders
        .iter()
        .zip(["a", "b", "c"])
        .map(|((f, _), agent)| {
            let (d, b, f) = (Arc::clone(&d), Arc::clone(&barrier), f.clone());
            std::thread::spawn(move || {
                b.wait();
                d.ok(
                    "land",
                    json!({"folder": f, "agent": agent, "motive": "lote"}),
                )
            })
        })
        .collect();
    let txs: Vec<u64> = handles
        .into_iter()
        .map(|h| h.join().unwrap()["tx"].as_u64().unwrap())
        .collect();
    let sizes: Vec<u64> = txs
        .iter()
        .map(|t| show(&d, *t)["server_saw"]["batch_size"].as_u64().unwrap())
        .collect();
    assert!(
        sizes.iter().any(|s| *s > 1),
        "at least two entered together: {sizes:?} (window is a timing assumption)"
    );
    let together = txs
        .iter()
        .copied()
        .find(|t| show(&d, *t)["server_saw"]["batch_size"].as_u64().unwrap() > 1)
        .unwrap();
    let links = show(&d, together)["links"]["out"].clone();
    let kinds: Vec<&str> = links
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["kind"].as_str().unwrap())
        .collect();
    assert!(kinds.contains(&"batch_with"), "{links}");
    let other = links[0]["tx"].as_u64().unwrap();
    assert!(
        show(&d, other)["links"]["out"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["kind"] == "batch_with" && l["tx"] == together)
    );
}

// ---- notes added afterwards ----

#[test]
fn a_review_concern_stays_open_until_closed_and_never_rewrites_the_change() {
    let (mut d, _p) = setup(&[]);
    let tx = land_one(
        &d,
        "ana",
        &[("src/a.txt", "a\n")],
        "mi cambio",
        json!({"notes": "porque sí"}),
    );
    let before = show(&d, tx);
    let n = d.ok("note", json!({"project": "p", "tx": tx, "text": "falta una prueba del caso vacío", "kind": "review-concern", "agent": "rev"}));
    assert_eq!(n["id"], "N1");
    d.ok("note", json!({"project": "p", "tx": format!("@{tx}"), "text": "bien nombrado", "kind": "review-ok", "agent": "rev2"}));
    let after = show(&d, tx);
    for key in ["manifest", "motive", "task", "agent", "time_unix_ms"] {
        assert_eq!(before[key], after[key], "{key}");
    }
    assert_eq!(before["agent_says"], after["agent_says"]);
    assert_eq!(after["post_notes"].as_array().unwrap().len(), 2);
    assert_eq!(after["post_notes"][0]["kind"], "review-concern");
    assert!(after["post_notes"][0]["closed_by"].is_null());
    // The author sees it in status and start; the board lists it.
    let (folder, _) = d.start("p", "otra", "ana");
    let status = d.ok("status", json!({"folder": folder, "agent": "ana"}));
    assert_eq!(status["concerns"][0]["id"], "N1");
    assert_eq!(status["concerns"][0]["tx"], tx);
    let (f2, _) = d.start("p", "ajena", "otro");
    assert!(
        d.ok("status", json!({"folder": f2, "agent": "otro"}))
            .get("concerns")
            .is_none()
    );
    assert_eq!(
        d.ok("board", json!({"project": "p"}))["concerns"][0]["id"],
        "N1"
    );
    // Survives a crash of the server.
    d.crash_and_restart();
    assert_eq!(
        d.ok("status", json!({"folder": folder, "agent": "ana"}))["concerns"][0]["id"],
        "N1"
    );
    // Closing: once, and only concerns.
    let closed = d.ok(
        "note",
        json!({"project": "p", "tx": tx, "resolve": "N1", "agent": "ana"}),
    );
    assert_eq!(closed["resolved"], "N1");
    assert_eq!(
        d.ok(
            "note",
            json!({"project": "p", "tx": tx, "resolve": "N1", "agent": "ana"})
        )["already_closed"],
        true
    );
    assert_eq!(
        d.err(
            "note",
            json!({"project": "p", "tx": tx, "resolve": "N2", "agent": "ana"})
        )["code"],
        "InvalidArgument"
    );
    assert_eq!(
        d.err(
            "note",
            json!({"project": "p", "tx": tx, "resolve": "N99", "agent": "ana"})
        )["code"],
        "NotFound"
    );
    assert!(
        d.ok("status", json!({"folder": folder, "agent": "ana"}))
            .get("concerns")
            .is_none()
    );
    assert!(
        d.ok("board", json!({"project": "p"}))
            .get("concerns")
            .is_none()
    );
    assert_eq!(show(&d, tx)["post_notes"][0]["closed_by"], "ana");
    // Bad notes.
    assert_eq!(
        d.err(
            "note",
            json!({"project": "p", "tx": tx, "text": "  ", "agent": "a"})
        )["code"],
        "InvalidArgument"
    );
    assert_eq!(
        d.err(
            "note",
            json!({"project": "p", "tx": tx, "text": "x", "kind": "gritar", "agent": "a"})
        )["code"],
        "InvalidArgument"
    );
    assert_eq!(
        d.err(
            "note",
            json!({"project": "p", "tx": 999, "text": "x", "agent": "a"})
        )["code"],
        "NotFound"
    );
}

#[test]
fn a_note_shows_the_verified_person_and_ignores_the_one_in_the_body() {
    let (mut d, _p) = setup(&[]);
    let tx = land_one(&d, "ana", &[("src/a.txt", "a\n")], "mi cambio", json!({}));
    let out = std::process::Command::new("id")
        .arg("-un")
        .output()
        .unwrap();
    let user = String::from_utf8(out.stdout).unwrap().trim().to_string();
    let forged = json!({"issuer": null, "id": "eva", "name": "eva"});
    let n = d.ok(
        "note",
        json!({"project": "p", "tx": tx, "text": "falta", "kind": "review-concern", "agent": "web",
               "human": "eva", "person": forged, "caller": {"id": "root", "person": forged}}),
    );
    assert_eq!(n["human"], user.as_str());
    assert_eq!(
        d.ok("concerns", json!({"project": "p"}))["concerns"][0]["human"],
        user.as_str()
    );
    d.ok(
        "note",
        json!({"project": "p", "tx": tx, "resolve": "N1", "agent": "web", "human": "luis"}),
    );
    d.crash_and_restart();
    let post = show(&d, tx)["post_notes"].clone();
    assert_eq!(post[0]["agent"], "web");
    assert_eq!(post[0]["human"], user.as_str());
    assert_eq!(
        post[0]["person"],
        json!({"issuer": null, "id": user, "name": user})
    );
    assert_eq!(post[0]["closed_by_human"], user.as_str());
    assert_eq!(post[0]["closed_by_person"]["id"], user.as_str());
    assert!(post[0]["closed_time_unix_ms"].is_u64());
}

// ---- consulting ----

#[test]
fn log_filters_by_path_agent_and_time() {
    let (d, _p) = setup(&[]);
    let a = land_one(&d, "ana", &[("src/a.txt", "a\n")], "uno", json!({}));
    let b = land_one(
        &d,
        "ben",
        &[("src/b.txt", "b\n"), ("src/a.txt", "a2\n")],
        "dos",
        json!({}),
    );
    let c = land_one(&d, "ana", &[("src/c.txt", "c\n")], "tres", json!({}));
    let txs = |v: Value| -> Vec<u64> {
        v["records"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["tx"].as_u64().unwrap())
            .collect()
    };
    assert_eq!(
        txs(d.ok("log", json!({"project": "p", "path": "src/a.txt"}))),
        [b, a]
    );
    assert_eq!(
        txs(d.ok("log", json!({"project": "p", "agent": "ana"}))),
        [c, a]
    );
    assert_eq!(
        txs(d.ok(
            "log",
            json!({"project": "p", "agent": "ana", "path": "src/a.txt"})
        )),
        [a]
    );
    assert_eq!(
        txs(d.ok("log", json!({"project": "p", "since": format!("@{b}")}))),
        [c, b]
    );
    assert_eq!(
        txs(d.ok(
            "log",
            json!({"project": "p", "since": "1h", "agent": "ben"})
        )),
        [b]
    );
    assert!(txs(d.ok("log", json!({"project": "p", "since": "4000000000000"}))).is_empty());
    assert!(txs(d.ok("log", json!({"project": "p", "path": "nada/de/esto"}))).is_empty());
    assert_eq!(
        d.err("log", json!({"project": "p", "since": "pronto"}))["code"],
        "InvalidArgument"
    );
    assert_eq!(
        txs(d.ok("log", json!({"project": "p", "agent": "ana", "limit": 1}))),
        [c]
    );
}

#[test]
fn why_attributes_each_line_to_the_change_that_wrote_it() {
    let (d, _p) = setup(&[]);
    // @2 creates the file; @3 inserts a line at the top; @4 rewrites the middle line; @5 deletes the last.
    let t2 = land_one(
        &d,
        "ana",
        &[("src/w.txt", "uno\ndos\ntres\ncuatro\n")],
        "crea",
        json!({"notes": "# Creación\nel porqué"}),
    );
    let t3 = land_one(
        &d,
        "ben",
        &[("src/w.txt", "cero\nuno\ndos\ntres\ncuatro\n")],
        "inserta cero",
        json!({"links": [{"kind": "follows", "to": t2}]}),
    );
    let t4 = land_one(
        &d,
        "cris",
        &[("src/w.txt", "cero\nuno\nDOS\ntres\ncuatro\n")],
        "mayúsculas",
        json!({}),
    );
    let t5 = land_one(
        &d,
        "ana",
        &[("src/w.txt", "cero\nuno\nDOS\ntres\n")],
        "quita cuatro",
        json!({}),
    );
    let who = |line: u64| {
        d.ok(
            "why",
            json!({"project": "p", "path": "src/w.txt", "line": line}),
        )["line"]
            .clone()
    };
    assert_eq!(who(1)["tx"], t3, "cero came with the insertion");
    assert_eq!(who(2)["tx"], t2);
    assert_eq!(who(3)["tx"], t4);
    assert_eq!(who(3)["motive"], "mayúsculas");
    assert_eq!(who(3)["agent"], "cris");
    assert_eq!(who(4)["tx"], t2);
    assert_eq!(who(2)["note"], "el porqué");
    assert_eq!(who(1)["links"][0], json!({"kind": "follows", "to": t2}));
    let all = d.ok("why", json!({"project": "p", "path": "src/w.txt"}));
    let seen: Vec<u64> = all["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["tx"].as_u64().unwrap())
        .collect();
    assert_eq!(seen, [t5, t4, t3, t2]);
    assert_eq!(all["touched_by"], 4);
    assert_eq!(
        d.err(
            "why",
            json!({"project": "p", "path": "src/w.txt", "line": 5})
        )["code"],
        "InvalidArgument"
    );
    assert_eq!(
        d.err(
            "why",
            json!({"project": "p", "path": "src/w.txt", "line": 0})
        )["code"],
        "InvalidArgument"
    );
    assert_eq!(
        d.err("why", json!({"project": "p", "path": "no/existe.txt"}))["code"],
        "NotFound"
    );
    // A file untouched since the import belongs to @1.
    assert_eq!(
        d.ok(
            "why",
            json!({"project": "p", "path": "README.md", "line": 1})
        )["line"]["tx"],
        1
    );
    // Deleted and created again: the history starts over at the new creation.
    let (f, path) = d.start("p", "borrar", "ana");
    std::fs::remove_file(path.join("src/w.txt")).unwrap();
    let del = land(&d, &f, "ana", "borra", json!({}))["tx"]
        .as_u64()
        .unwrap();
    assert_eq!(
        d.err(
            "why",
            json!({"project": "p", "path": "src/w.txt", "line": 1})
        )["code"],
        "NotFound"
    );
    d.ok("release", json!({"folder": f, "agent": "ana"}));
    let again = land_one(
        &d,
        "ben",
        &[("src/w.txt", "cero\nnuevo\n")],
        "vuelve",
        json!({}),
    );
    assert_eq!(
        d.ok(
            "why",
            json!({"project": "p", "path": "src/w.txt", "line": 1})
        )["line"]["tx"],
        again
    );
    let _ = del;
}

#[test]
fn the_conflict_report_names_the_other_changes_motive_and_short_note() {
    let (d, _p) = setup(&[("src/shared.txt", "linea\n")]);
    let (fa, pa) = d.start("p", "a", "ana");
    let (fb, pb) = d.start("p", "b", "ben");
    write(&pa, "src/shared.txt", "version de ana\n");
    write(&pb, "src/shared.txt", "version de ben\n");
    let t = land(
        &d,
        &fa,
        "ana",
        "cambio de ana",
        json!({"notes": "\n# Título\nPorque ana necesitaba esto en el cálculo\nmás detalle"}),
    );
    assert_eq!(t["landed"], true);
    let e = d.err(
        "land",
        json!({"folder": fb, "agent": "ben", "motive": "cambio de ben"}),
    );
    assert_eq!(e["code"], "Conflict");
    let c = &e["details"]["conflicts"][0]["theirs_change"];
    assert_eq!(c["motive"], "cambio de ana");
    assert_eq!(c["note"], "Porque ana necesitaba esto en el cálculo");
    let status = d.ok("status", json!({"folder": fb, "agent": "ben"}));
    assert_eq!(
        status["conflicts"][0]["theirs_change"]["note"],
        "Porque ana necesitaba esto en el cálculo"
    );
}

#[test]
fn gc_keeps_the_notes_of_every_change() {
    let (d, _p) = setup(&[]);
    let tx = land_one(
        &d,
        "ana",
        &[("src/a.txt", "a\n")],
        "con notas",
        json!({"notes": "notas que no se pueden perder"}),
    );
    d.ok("gc", json!({"project": "p", "grace_s": 0}));
    assert_eq!(
        show(&d, tx)["agent_says"]["notes"]["text"],
        "notas que no se pueden perder"
    );
}

#[test]
fn a_restart_keeps_cards_and_the_index_rebuilds() {
    let (mut d, _p) = setup(&[]);
    let a = land_one(
        &d,
        "ana",
        &[("src/a.txt", "a\n")],
        "uno",
        json!({"notes": "n1"}),
    );
    let b = land_one(
        &d,
        "ben",
        &[("src/b.txt", "b\n")],
        "dos",
        json!({"links": [{"kind": "fixes", "to": a}]}),
    );
    d.crash_and_restart();
    assert_eq!(show(&d, a)["agent_says"]["notes"]["text"], "n1");
    assert_eq!(show(&d, a)["links"]["in"][0]["tx"], b);
    assert_eq!(
        d.ok("log", json!({"project": "p", "agent": "ben"}))["records"][0]["tx"],
        b
    );
}

/// A folder's tree equals the trunk's: the kit files are generated and listed, so they are not part of it.
#[test]
fn a_folder_tree_equals_the_trunk_apart_from_the_generated_files() {
    let (d, p) = setup(&[]);
    let (_, path) = d.start("p", "t", "ana");
    assert!(path.join(".claude/settings.local.json").exists());
    assert_eq!(tree(&path), tree(p.path()));
}

#[test]
fn a_change_held_for_approval_enters_with_its_notes_links_and_the_approver() {
    let toml = "[commands]\ntest = \"true\"\n[approval]\ncommands = []\n[[approval.zones]]\nname = \"dinero\"\npaths = [\"money/**\"]\n";
    let (d, _p) = setup(&[("jig.toml", toml), ("money/ledger.txt", "uno\n")]);
    let (folder, path) = d.start("p", "dinero", "ana");
    write(&path, "money/ledger.txt", "uno\ndos\n");
    let held = land(
        &d,
        &folder,
        "ana",
        "toca dinero",
        json!({"notes": "explicación para la persona", "links": [{"kind": "relates", "to": 1}]}),
    );
    assert_eq!(held["pending"], true, "{held}");
    let id = held["approval"].as_str().unwrap();
    d.ok("approve", json!({"project": "p", "id": id, "by": "owner"}));
    let tx = d.tip("p");
    let card = show(&d, tx);
    assert_eq!(
        card["agent_says"]["notes"]["text"],
        "explicación para la persona"
    );
    assert_eq!(card["links"]["out"][0]["kind"], "relates");
    assert_eq!(card["server_saw"]["approved_by"], "owner");
}

// ---- when the battery runs ----

fn battery_project(scratch: &Path, verify: &str) -> tempfile::TempDir {
    let log = scratch.join("battery.log");
    let toml = format!(
        "[commands]\ntest = \"echo nice=$(ps -o nice= -p $$ | tr -d ' ') >> {}\"\n[verify]\npoll_ms = 50\n{verify}",
        log.display()
    );
    synthetic_project(&[("jig.toml", &toml)])
}

/// The priority the test's own server runs at (the test run itself may be niced): what a normal run gets.
fn base_nice(d: &Daemon) -> i32 {
    let out = std::process::Command::new("ps")
        .args(["-o", "nice=", "-p", &d.pid().to_string()])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().parse().unwrap()
}

fn battery_runs(scratch: &Path) -> Vec<String> {
    std::fs::read_to_string(scratch.join("battery.log"))
        .map(|t| t.lines().map(str::to_string).collect())
        .unwrap_or_default()
}

fn green_tx(d: &Daemon) -> Value {
    d.ok("verify_status", json!({"project": "p"}))["green"]["tx"].clone()
}

#[test]
fn manual_mode_waits_to_be_asked_and_the_ask_runs_at_normal_priority() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Daemon::launch();
    let p = battery_project(scratch.path(), "");
    d.import("p", p.path(), false);
    land_one(&d, "ana", &[("src/a.txt", "a\n")], "uno", json!({}));
    std::thread::sleep(Duration::from_millis(1500));
    assert!(
        battery_runs(scratch.path()).is_empty(),
        "manual: nothing runs by itself"
    );
    let st = d.ok("verify_status", json!({"project": "p"}));
    assert_eq!(
        (st["mode"].as_str(), st["unverified"].as_u64()),
        (Some("manual"), Some(2))
    );
    d.ok("verify_now", json!({"project": "p"}));
    assert!(common::wait_until(Duration::from_secs(60), || {
        !battery_runs(scratch.path()).is_empty()
    }));
    assert_eq!(
        battery_runs(scratch.path())[0],
        format!("nice={}", base_nice(&d))
    );
    assert!(common::wait_until(Duration::from_secs(30), || green_tx(&d) == 2));
}

#[test]
fn idle_mode_runs_by_itself_at_low_priority_when_the_machine_is_quiet() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Daemon::launch();
    // A threshold nobody reaches: the machine always counts as quiet, so the test does not depend on the load.
    let p = battery_project(
        scratch.path(),
        "mode = \"idle\"\nidle_load_below = 1000.0\n",
    );
    d.import("p", p.path(), false);
    land_one(&d, "ana", &[("src/a.txt", "a\n")], "uno", json!({}));
    assert!(common::wait_until(Duration::from_secs(40), || green_tx(&d) == 2));
    let runs = battery_runs(scratch.path());
    let low = format!("nice={}", (base_nice(&d) + 15).min(20));
    assert!(
        !runs.is_empty() && runs.iter().all(|l| *l == low),
        "{runs:?} want {low}"
    );
    assert_eq!(
        d.ok("verify_status", json!({"project": "p"}))["mode"],
        "idle"
    );
}

#[test]
fn continuous_mode_is_what_enabled_true_always_meant() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Daemon::launch();
    let p = battery_project(scratch.path(), "enabled = true\n");
    d.import("p", p.path(), false);
    assert!(common::wait_until(Duration::from_secs(40), || green_tx(&d) == 1));
    assert_eq!(
        d.ok("verify_status", json!({"project": "p"}))["mode"],
        "continuous"
    );
    assert_eq!(
        battery_runs(scratch.path())[0],
        format!("nice={}", base_nice(&d))
    );
}

#[test]
fn the_export_gate_verifies_the_tip_and_refuses_a_tip_that_fails() {
    let scratch = tempfile::tempdir().unwrap();
    let d = Daemon::launch();
    let toml = format!(
        "[commands]\ntest = \"! grep -q BREAK src/a.txt && echo run >> {}\"\n[verify]\nauto_revert = false\npoll_ms = 50\n",
        scratch.path().join("battery.log").display()
    );
    let p = synthetic_project(&[("jig.toml", &toml), ("src/a.txt", "fine\n")]);
    d.import("p", p.path(), false);
    let dest = scratch.path().join("out");
    let ok = d.ok(
        "export",
        json!({"project": "p", "green": true, "verify": true, "dest": dest}),
    );
    assert_eq!(ok["tx"], 1);
    assert!(dest.join("src/a.txt").exists());
    land_one(&d, "ana", &[("src/a.txt", "BREAK\n")], "rompe", json!({}));
    let refused = d.err(
        "export",
        json!({"project": "p", "green": true, "verify": true, "dest": scratch.path().join("out2")}),
    );
    assert_eq!(refused["code"], "CheckFailed");
    assert_eq!(refused["details"]["reason"], "not_verified");
    assert!(!scratch.path().join("out2").exists());
    // Without --verify the old behaviour stands: the last green, even if the tip is newer.
    let old = d.ok(
        "export",
        json!({"project": "p", "green": true, "dest": scratch.path().join("out3")}),
    );
    assert_eq!(old["tx"], 1);
    // With the verifier off there is nothing to verify with.
    let d2 = Daemon::launch();
    let p2 = synthetic_project(&[(
        "jig.toml",
        "[commands]\ntest = \"true\"\n[verify]\nenabled = false\n",
    )]);
    d2.import("p", p2.path(), false);
    let e = d2.err(
        "export",
        json!({"project": "p", "green": true, "verify": true, "dest": scratch.path().join("out4")}),
    );
    assert_eq!(e["details"]["reason"], "verify_unavailable");
}

/// `gc --repack` stores versions of a file as deltas; everything that reads blobs keeps working.
#[test]
fn gc_repack_packs_versions_as_deltas_and_everything_still_reads_them() {
    let (d, _p) = setup(&[]);
    let mut text = String::new();
    for i in 0..400 {
        text.push_str(&format!(
            "line {i}: some text that repeats itself across versions\n"
        ));
    }
    let mut txs = Vec::new();
    let mut texts = Vec::new();
    for v in 0..12 {
        text.push_str(&format!("added in version {v}\n"));
        txs.push(land_one(
            &d,
            "ana",
            &[("src/big.txt", &text)],
            &format!("v{v}"),
            json!({}),
        ));
        texts.push(text.clone());
    }
    let export = |d: &Daemon, tx: u64| {
        let dest = d.work.path().join(format!("exp-{}", common::unique_id()));
        d.ok("export", json!({"project": "p", "tx": tx, "dest": dest}));
        tree(&dest)
    };
    let before: Vec<_> = txs.iter().map(|t| export(&d, *t)).collect();
    let dry = d.ok(
        "gc",
        json!({"project": "p", "grace_s": 0, "repack": true, "dry_run": true}),
    );
    assert!(dry["repack"]["deltas"].as_u64().unwrap() >= 10, "{dry}");
    assert_eq!(dry["packs"]["packs"], 0, "a dry run publishes nothing");
    let done = d.ok(
        "gc",
        json!({"project": "p", "grace_s": 0, "repack": true, "verify": true}),
    );
    assert!(done["repack"]["deltas"].as_u64().unwrap() >= 10, "{done}");
    assert_eq!(done["packs"]["packs"], 1, "{done}");
    assert_eq!(done["pack_check"]["problems"], json!([]), "{done}");
    assert!(
        done["repack"]["pack_bytes"].as_u64().unwrap()
            < done["repack"]["loose_bytes"].as_u64().unwrap() / 3,
        "{done}"
    );
    // The same trees come out of the pack, and `cat`, `diff` and a new folder read it.
    for (tx, want) in txs.iter().zip(&before) {
        assert_eq!(
            &export(&d, *tx),
            want,
            "export of @{tx} changed after the repack"
        );
    }
    for (tx, want) in txs.iter().zip(&texts) {
        let cat = d.ok(
            "cat",
            json!({"project": "p", "tx": tx, "path": "src/big.txt"}),
        );
        assert_eq!(
            &std::fs::read_to_string(cat["blob"].as_str().unwrap()).unwrap(),
            want
        );
    }
    let diff = d.ok(
        "diff",
        json!({"project": "p", "tx": format!("@{}..@{}", txs[0], txs[11])}),
    );
    assert!(diff.to_string().contains("added in version 11"), "{diff}");
    let (folder, path) = d.start("p", "después del repack", "ben");
    assert_eq!(read(&path, "src/big.txt"), texts[11]);
    write(&path, "src/big.txt", &format!("{}one more\n", texts[11]));
    let landed = land(&d, &folder, "ben", "sobre un paquete", json!({}));
    assert_eq!(landed["landed"], true, "{landed}");
    // A second repack merges the new loose blobs into the pack and changes nothing visible.
    let again = d.ok("gc", json!({"project": "p", "grace_s": 0, "repack": true}));
    assert_eq!(again["packs"]["packs"], 1, "{again}");
    assert_eq!(&export(&d, txs[5]), &before[5]);
    // A restart finds the pack.
    let mut d = d;
    d.crash_and_restart();
    assert_eq!(&export(&d, txs[11]), &before[11]);
}

#[test]
fn a_generated_file_somebody_changed_enters_without_the_kits_marks() {
    let (d, _p) = setup(&[]);
    let (folder, path) = d.start("p", "t", "ana");
    let changed = [
        ".claude/rules/jig-agent-kit.md",
        ".claude/skills/jig-agent-kit/SKILL.md",
        "AGENTS.md",
    ];
    for rel in changed {
        let text = read(&path, rel);
        write(&path, rel, &format!("{text}mi regla\n"));
    }
    let landed = land(&d, &folder, "ana", "mías", json!({}));
    assert_eq!(landed["landed"], true, "{landed}");
    let out = tempfile::tempdir().unwrap();
    let dest = out.path().join("out");
    d.ok("export", json!({"project": "p", "dest": dest}));
    for rel in changed {
        let text = read(&dest, rel);
        assert!(text.ends_with("mi regla\n"), "{rel}: {text}");
        assert!(!text.contains("<!-- jig:"), "{rel}: {text}");
    }
}

#[test]
fn settings_and_hooks_of_a_folder_never_enter_by_themselves() {
    let (d, _p) = setup(&[("jig.toml", "[agent_kit]\npieces = [\"instructions\"]\n")]);
    let (folder, path) = d.start("p", "t", "ana");
    write(
        &path,
        ".claude/settings.local.json",
        "{\"permissions\":{}}\n",
    );
    write(&path, ".cursor/hooks.json", "{\"version\":1}\n");
    assert_eq!(draft_total(&d, &folder, "ana"), 0);
}

#[test]
fn a_sync_puts_the_trunks_file_where_an_untouched_generated_one_was() {
    let (d, _p) = setup(&[]);
    let (folder, path) = d.start("p", "t", "ana");
    land_one(
        &d,
        "bea",
        &[("AGENTS.md", "del proyecto\n")],
        "guía",
        json!({}),
    );
    d.ok("sync", json!({"folder": folder, "agent": "ana"}));
    assert_eq!(read(&path, "AGENTS.md"), "del proyecto\n");
    assert_eq!(draft_total(&d, &folder, "ana"), 0);
}

#[test]
fn a_changed_generated_file_the_trunk_also_gets_is_a_conflict() {
    let (d, _p) = setup(&[]);
    let (folder, path) = d.start("p", "t", "ana");
    write(&path, "AGENTS.md", "de ana\n");
    land_one(
        &d,
        "bea",
        &[("AGENTS.md", "del proyecto\n")],
        "guía",
        json!({}),
    );
    let synced = d.ok("sync", json!({"folder": folder, "agent": "ana"}));
    assert_eq!(synced["conflicts"][0]["path"], "AGENTS.md", "{synced}");
}

#[test]
fn a_skill_from_before_the_fingerprint_does_not_enter_and_gets_one_when_renewed() {
    let (d, _p) = setup(&[]);
    let (folder, path) = d.start("p", "t", "ana");
    let skill = ".claude/skills/jig-agent-kit/SKILL.md";
    write(
        &path,
        skill,
        "---\nname: jig\n---\nel texto de otra versión\n",
    );
    assert_eq!(draft_total(&d, &folder, "ana"), 0);
    d.ok("release", json!({"folder": folder, "agent": "ana"}));
    let (_, path) = d.start("p", "t2", "ana");
    let renewed = read(&path, skill);
    assert!(renewed.contains("<!-- jig:sum "), "{renewed}");
}

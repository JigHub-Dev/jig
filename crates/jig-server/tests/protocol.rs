//! End-to-end tests of `jigd` over its socket: real processes, real files, temporary homes.

mod common;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;

use common::{Daemon, read, synthetic_project, tree, unique_id, write};
use serde_json::json;

fn paths(v: &serde_json::Value) -> Vec<String> {
    v["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["path"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn round_trip_import_start_edit_status_land_log_show_cat_export() {
    let d = Daemon::launch();
    let project = synthetic_project(&[]);
    let imported = d.import("demo", project.path(), true);
    assert_eq!(imported["tx"], 1);
    assert_eq!(imported["files"], 35);
    assert!(
        !project.path().join(".jig").exists(),
        "import must not write into the imported directory"
    );

    let (folder, path) = d.start("demo", "añadir un módulo", "claude");
    assert_eq!(folder, "demo-01");
    assert!(path.starts_with(d.work.path()));
    assert_eq!(read(&path, "README.md"), "# Synthetic\n");
    write(&path, "README.md", "# Synthetic\nmore\n");
    write(&path, "src/new.rs", "pub fn new() {}\n");
    std::fs::remove_file(path.join("src/mod1/file1.rs")).unwrap();

    let status = d.ok("status", json!({"folder": folder}));
    assert_eq!(status["draft"]["total"], 3);
    assert_eq!(status["draft"]["added"], 1);
    assert_eq!(status["draft"]["deleted"], 1);
    assert_eq!(status["tip"], 1);
    assert_eq!(status["state"], "busy");

    let landed = d.ok("land", json!({"folder": folder, "motive": "módulo nuevo"}));
    assert_eq!(landed["landed"], true);
    assert_eq!(landed["tx"], 2);
    assert_eq!(d.tip("demo"), 2);

    let log = d.ok("log", json!({"project": "demo"}));
    assert_eq!(log["records"][0]["tx"], 2);
    assert_eq!(log["records"][0]["motive"], "módulo nuevo");
    assert_eq!(log["records"][0]["agent"], "claude");
    assert_eq!(log["records"][0]["folder"], "demo-01");
    assert_eq!(log["records"][1]["kind"]["type"], "import");

    let show = d.ok("show", json!({"project": "demo", "tx": "@2"}));
    assert_eq!(show["task"], "añadir un módulo");
    let mut changed = paths(&show);
    changed.sort();
    assert_eq!(changed, ["README.md", "src/mod1/file1.rs", "src/new.rs"]);
    for change in show["changes"].as_array().unwrap() {
        if change["op"] == "delete" {
            assert!(change["hash"].is_null(), "{change}");
            continue;
        }
        let at = json!({"project": "demo", "tx": 2, "path": change["path"]});
        assert_eq!(change["hash"], d.ok("cat", at)["hash"], "{change}");
    }

    let cat = d.ok(
        "cat",
        json!({"project": "demo", "tx": 2, "path": "src/new.rs"}),
    );
    assert_eq!(
        std::fs::read(cat["blob"].as_str().unwrap()).unwrap(),
        b"pub fn new() {}\n"
    );
    let old = d.ok(
        "cat",
        json!({"project": "demo", "tx": 1, "path": "README.md"}),
    );
    assert_eq!(
        std::fs::read(old["blob"].as_str().unwrap()).unwrap(),
        b"# Synthetic\n"
    );
    let missing = d.err("cat", json!({"project": "demo", "tx": 2, "path": "nope"}));
    assert_eq!(missing["code"], "NotFound");

    let dest = d.work.path().join("exported");
    let exported = d.ok("export", json!({"project": "demo", "tx": 2, "dest": dest}));
    assert_eq!(exported["files"], 35);
    assert_eq!(tree(&dest), tree(&path));
    #[cfg(unix)]
    {
        let mode = std::fs::metadata(dest.join("tools/run.sh"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o111, 0o111, "the executable bit survives export");
    }
    let args = json!({"project": "demo", "tx": 2, "dest": dest});
    assert_eq!(
        d.ok("export", args.clone()),
        exported,
        "repeating an export that already finished gives the same answer"
    );
    write(&dest, "README.md", "changed since\n");
    assert_eq!(d.err("export", args)["code"], "Conflict");
}

#[test]
fn two_folders_landing_disjoint_files_both_succeed_and_see_each_other_after_sync() {
    let d = Daemon::launch();
    let project = synthetic_project(&[]);
    d.import("demo", project.path(), true);
    let (f1, p1) = d.start("demo", "uno", "a1");
    let (f2, p2) = d.start("demo", "dos", "a2");
    assert_ne!(f1, f2);
    write(&p1, "src/mod0/file0.rs", "// changed by one\n");
    write(&p2, "src/mod7/file3.rs", "// changed by two\n");

    let zones = d.ok(
        "start",
        json!({"project": "demo", "task": "tres", "agent": "a3"}),
    );
    let busy: Vec<&str> = zones["busy_zones"]
        .as_array()
        .unwrap()
        .iter()
        .map(|z| z["folder"].as_str().unwrap())
        .collect();
    assert!(
        busy.is_empty(),
        "photos not taken yet, so no zones: {busy:?}"
    );

    d.ok("photo", json!({"folder": f1}));
    d.ok("photo", json!({"folder": f2}));
    let (_, _p3) = d.start("demo", "cuatro", "a4");
    let zones = d.ok(
        "start",
        json!({"project": "demo", "task": "cinco", "agent": "a5"}),
    );
    let listed: Vec<String> = zones["busy_zones"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|z| {
            z["paths"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| p.as_str().unwrap().to_string())
        })
        .collect();
    assert!(listed.contains(&"src/mod0/file0.rs".to_string()));
    assert!(listed.contains(&"src/mod7/file3.rs".to_string()));

    let l1 = d.ok("land", json!({"folder": f1, "motive": "uno"}));
    let l2 = d.ok("land", json!({"folder": f2, "motive": "dos"}));
    assert_eq!((l1["tx"].as_u64(), l2["tx"].as_u64()), (Some(2), Some(3)));
    assert_eq!(
        l2["entered"]["total"], 1,
        "the second land saw the first change enter"
    );
    assert_eq!(read(&p2, "src/mod0/file0.rs"), "// changed by one\n");

    let s1 = d.ok("sync", json!({"folder": f1}));
    assert_eq!(s1["entered"]["total"], 1);
    assert_eq!(read(&p1, "src/mod7/file3.rs"), "// changed by two\n");
    assert_eq!(s1["conflicts"], json!([]));
    assert_eq!(d.ok("status", json!({"folder": f1}))["draft"]["total"], 0);
}

#[test]
fn same_file_conflict_leaves_the_trunk_alone_and_resolve_works_both_ways() {
    let d = Daemon::launch();
    let project = synthetic_project(&[]);
    d.import("demo", project.path(), true);
    let (f1, p1) = d.start("demo", "uno", "a1");
    let (f2, p2) = d.start("demo", "dos", "a2");
    write(&p1, "src/mod0/file0.rs", "// one\n");
    write(&p2, "src/mod0/file0.rs", "// two\n");
    write(&p2, "src/other.rs", "// only two\n");
    d.ok("land", json!({"folder": f1, "motive": "uno"}));

    let e = d.err("land", json!({"folder": f2, "motive": "dos"}));
    assert_eq!(e["code"], "Conflict");
    assert_eq!(e["details"]["reason"], "file_conflict");
    assert_eq!(e["details"]["conflicts"][0]["path"], "src/mod0/file0.rs");
    assert_eq!(e["details"]["conflicts"][0]["kind"], "modify_modify");
    assert_eq!(d.tip("demo"), 2, "the trunk did not change");
    assert!(
        read(&p2, "src/mod0/file0.rs").starts_with("<<<<<<< mine\n// two\n"),
        "the clashing file carries the marks"
    );
    assert_eq!(read(&p2, "src/other.rs"), "// only two\n");

    let sync = d.ok("sync", json!({"folder": f2}));
    assert_eq!(sync["conflicts"].as_array().unwrap().len(), 1);

    let not_conflicted = d.err(
        "resolve",
        json!({"folder": f2, "path": "src/other.rs", "take": "mine"}),
    );
    assert_eq!(not_conflicted["code"], "InvalidArgument");

    let resolved = d.ok(
        "resolve",
        json!({"folder": f2, "path": "src/mod0/file0.rs", "take": "mine"}),
    );
    assert_eq!(resolved["conflicts"], json!([]));
    let landed = d.ok(
        "land",
        json!({"folder": f2, "motive": "dos, con mi versión"}),
    );
    assert_eq!(landed["tx"], 3);
    let cat = d.ok(
        "cat",
        json!({"project": "demo", "path": "src/mod0/file0.rs"}),
    );
    assert_eq!(
        std::fs::read(cat["blob"].as_str().unwrap()).unwrap(),
        b"// two\n"
    );

    // Second round: now the trunk's version wins.
    write(&p1, "src/mod1/file1.rs", "// one again\n");
    write(&p2, "src/mod1/file1.rs", "// two again\n");
    d.ok("land", json!({"folder": f1, "motive": "uno otra vez"}));
    assert_eq!(
        d.err("land", json!({"folder": f2, "motive": "x"}))["code"],
        "Conflict"
    );
    d.ok(
        "resolve",
        json!({"folder": f2, "path": "src/mod1/file1.rs", "take": "theirs"}),
    );
    assert_eq!(read(&p2, "src/mod1/file1.rs"), "// one again\n");
    let nothing = d.ok("land", json!({"folder": f2, "motive": "nada"}));
    assert_eq!(nothing["landed"], false);
    assert_eq!(d.tip("demo"), 4);
}

#[test]
fn a_failing_check_rejects_the_land_and_leaves_the_trunk_unchanged() {
    let d = Daemon::launch();
    let project = synthetic_project(&[(
        "jig.toml",
        "[commands]\ncheck = \"echo compilando; test ! -e BROKEN || { echo 'error: roto' >&2; exit 7; }\"\n",
    )]);
    d.import("demo", project.path(), true);
    let (f, p) = d.start("demo", "romper", "a1");
    write(&p, "BROKEN", "x");
    let e = d.err("land", json!({"folder": f, "motive": "rompe"}));
    assert_eq!(e["code"], "CheckFailed");
    assert_eq!(e["details"]["exit_code"], 7);
    assert!(
        e["details"]["output"]
            .as_str()
            .unwrap()
            .contains("error: roto")
    );
    assert_eq!(d.tip("demo"), 1);

    std::fs::remove_file(p.join("BROKEN")).unwrap();
    write(&p, "ok.txt", "fine");
    let landed = d.ok("land", json!({"folder": f, "motive": "arreglado"}));
    assert_eq!(landed["tx"], 2);
    assert_eq!(landed["checked"], true);
}

#[test]
fn a_land_refused_by_the_check_does_not_turn_the_trunks_files_into_the_folders_draft() {
    let d = Daemon::launch();
    let project = synthetic_project(&[("jig.toml", "[commands]\ncheck = \"test ! -e BROKEN\"\n")]);
    d.import("demo", project.path(), true);
    let (fa, pa) = d.start("demo", "a", "a1");
    let (fb, pb) = d.start("demo", "b", "a2");

    write(&pb, "src/mod0/file0.rs", "// b, first\n");
    d.ok("land", json!({"folder": fb, "motive": "b uno"}));

    write(&pa, "a.txt", "mine");
    write(&pa, "BROKEN", "x");
    let refused = d.err("land", json!({"folder": fa, "motive": "a roto"}));
    assert_eq!(refused["code"], "CheckFailed");
    assert_eq!(
        read(&pa, "src/mod0/file0.rs"),
        "// b, first\n",
        "the check ran on the trunk plus the change"
    );
    let status = d.ok("status", json!({"folder": fa}));
    assert_eq!(
        paths(&status["draft"]),
        ["BROKEN", "a.txt"],
        "only what the agent wrote is its draft, not what came from the trunk"
    );

    write(&pb, "src/mod0/file0.rs", "// b, second\n");
    d.ok("land", json!({"folder": fb, "motive": "b dos"}));
    std::fs::remove_file(pa.join("BROKEN")).unwrap();
    let landed = d.ok("land", json!({"folder": fa, "motive": "a arreglado"}));
    assert_eq!(landed["tx"], 4);
    assert_eq!(landed["changes"]["total"], 1);
    assert_eq!(read(&pa, "src/mod0/file0.rs"), "// b, second\n");
}

#[test]
fn a_check_that_exceeds_its_timeout_is_killed_and_rejects_the_land() {
    let d = Daemon::launch();
    let project = synthetic_project(&[(
        "jig.toml",
        "[commands]\ncheck = \"sleep 5\"\ncheck_timeout_s = 1\n",
    )]);
    d.import("demo", project.path(), true);
    let (f, p) = d.start("demo", "lento", "a1");
    write(&p, "a.txt", "a");
    let started = std::time::Instant::now();
    let e = d.err("land", json!({"folder": f, "motive": "lento"}));
    assert!(
        started.elapsed() < std::time::Duration::from_secs(4),
        "the check must be killed at its limit, not run to completion"
    );
    assert_eq!(e["code"], "CheckFailed");
    assert_eq!(e["details"]["timed_out"], true);
    assert!(e["message"].as_str().unwrap().contains("1 s"));
    assert_eq!(d.tip("demo"), 1);
}

#[test]
fn retrying_a_land_with_the_same_request_id_returns_the_same_transaction() {
    let mut d = Daemon::launch();
    let project = synthetic_project(&[]);
    d.import("demo", project.path(), true);
    let (f, p) = d.start("demo", "idem", "a1");
    write(&p, "a.txt", "a");
    let id = unique_id();
    let args = json!({"folder": f, "motive": "una vez"});
    let first = d.call_with_id(&id, "land", args.clone());
    let second = d.call_with_id(&id, "land", args.clone());
    assert_eq!(first["ok"], true);
    assert_eq!(first["result"]["tx"], 2);
    assert_eq!(second, first);
    assert_eq!(d.tip("demo"), 2, "no second transaction");

    d.crash_and_restart();
    let third = d.call_with_id(&id, "land", args);
    assert_eq!(third["result"]["tx"], 2);
    assert_eq!(d.tip("demo"), 2);

    // The same id asking for something else is another request, never this answer.
    let other_op = d.call_with_id(&id, "start", json!({"project": "demo", "task": "x"}));
    assert_eq!(other_op["ok"], true, "{other_op}");
    assert!(other_op["result"]["folder"].is_string(), "{other_op}");
}

#[test]
fn a_concern_carries_who_answers_and_its_closing_is_an_event() {
    let d = Daemon::launch();
    let project = synthetic_project(&[]);
    d.import("demo", project.path(), true);
    let (f, p) = d.start("demo", "t", "a1");
    write(&p, "a.txt", "a");
    d.ok(
        "land",
        json!({"folder": f, "motive": "m", "responsible": "r1"}),
    );
    let note = d.ok(
        "note",
        json!({"project": "demo", "tx": 2, "text": "falta", "kind": "review-concern", "agent": "r"}),
    );
    let open = d.ok("concerns", json!({"project": "demo"}));
    assert_eq!(open["concerns"][0]["responsible"]["id"], "r1", "{open}");
    d.ok(
        "note",
        json!({"project": "demo", "resolve": note["id"], "agent": "a1"}),
    );
    let events = d.ok("events", json!({"project": "demo", "after": 0}));
    assert!(
        events["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["type"] == "concern_resolved" && e["id"] == note["id"]),
        "{events}"
    );
    let folders = d.ok("folders", json!({"project": "demo"}));
    assert!(!folders["trunk"].is_string(), "{folders}");
    assert_eq!(folders["trunk_name"], "principal", "{folders}");
}

#[test]
fn two_clients_using_the_same_request_id_do_not_share_answers() {
    let d = Daemon::launch();
    let project = synthetic_project(&[]);
    d.import("demo", project.path(), true);
    let start =
        |task: &str| d.call_with_id("same", "start", json!({"project": "demo", "task": task}));
    let (one, two) = (start("uno"), start("dos"));
    assert_ne!(
        one["result"]["folder"], two["result"]["folder"],
        "{one} {two}"
    );
    assert_eq!(start("uno"), one, "a retry still gets its own answer");
}

#[test]
fn undo_restores_a_previous_photo_and_keeps_a_safety_photo() {
    let d = Daemon::launch();
    let project = synthetic_project(&[]);
    d.import("demo", project.path(), true);
    let (f, p) = d.start("demo", "deshacer", "a1");
    write(&p, "a.txt", "version 1");
    let p1 = d.ok("photo", json!({"folder": f}))["photo"]
        .as_u64()
        .unwrap();
    write(&p, "a.txt", "version 2");
    write(&p, "b.txt", "extra");
    std::fs::remove_file(p.join("README.md")).unwrap();

    let undone = d.ok("undo", json!({"folder": f, "photo": p1}));
    assert_eq!(undone["restored"], p1);
    assert_eq!(read(&p, "a.txt"), "version 1");
    assert!(!p.join("b.txt").exists());
    assert_eq!(read(&p, "README.md"), "# Synthetic\n");

    let safety = undone["safety_photo"].as_u64().unwrap();
    d.ok("undo", json!({"folder": f, "photo": safety}));
    assert_eq!(read(&p, "a.txt"), "version 2");
    assert_eq!(read(&p, "b.txt"), "extra");
    assert!(!p.join("README.md").exists());

    assert_eq!(
        d.err("undo", json!({"folder": f, "photo": 999}))["code"],
        "NotFound"
    );
}

#[test]
fn release_then_start_reuses_the_folder_and_it_equals_the_trunk() {
    let d = Daemon::launch();
    let project = synthetic_project(&[]);
    d.import("demo", project.path(), true);
    let (f, p) = d.start("demo", "primera", "a1");
    write(&p, "kept.txt", "landed");
    d.ok("land", json!({"folder": f, "motive": "algo"}));
    write(&p, "scratch.txt", "never landed");
    write(&p, "README.md", "edited but not landed");
    let released = d.ok("release", json!({"folder": f, "discard": true}));
    assert_eq!(released["unlanded"]["total"], 2);
    let folders = d.ok("folders", json!({"project": "demo"}));
    assert_eq!(folders["folders"][0]["state"], "free");

    let again = d.ok(
        "start",
        json!({"project": "demo", "task": "segunda", "agent": "a2"}),
    );
    assert_eq!(again["folder"], f.as_str());
    assert_eq!(again["status"], "reused");
    assert_eq!(again["path"], p.to_str().unwrap());
    let dest = d.work.path().join("trunk");
    d.ok("export", json!({"project": "demo", "dest": dest}));
    assert_eq!(tree(&dest), tree(&p));
    assert!(!p.join("scratch.txt").exists());

    // The abandoned work is still recoverable from the release photo.
    let photo = released["photo"].as_u64().unwrap();
    d.ok("undo", json!({"folder": f, "photo": photo}));
    assert_eq!(read(&p, "scratch.txt"), "never landed");

    // The same task with the same agent gets the folder it already has.
    let same = d.ok(
        "start",
        json!({"project": "demo", "task": "segunda", "agent": "a2"}),
    );
    assert_eq!(same["status"], "existing");
    assert_eq!(same["folder"], f.as_str());
}

#[test]
fn a_blocked_path_that_is_not_ignored_is_rejected() {
    let d = Daemon::launch();
    let bad = tempfile::tempdir().unwrap();
    write(bad.path(), "src/a.rs", "x");
    write(bad.path(), ".env", "SECRET=hunter2-value");
    // A new project takes it and says so; its own `[scan]` keeps it out, naming path and rule.
    let r = d.import("open", bad.path(), false);
    assert_eq!(r["secrets_entered"], json!([".env"]), "{r}");
    assert!(!r.to_string().contains("hunter2-value"), "{r}");
    write(bad.path(), "jig.toml", "[scan]\nenv = \"block\"\n");
    let r = d.import("kept", bad.path(), false);
    assert_eq!(r["excluded"][0]["path"], ".env", "{r}");
    assert!(
        r["excluded"][0]["why"].as_str().unwrap().contains("[scan]"),
        "{r}"
    );
    assert!(!r.to_string().contains("hunter2-value"), "{r}");
    std::fs::remove_file(bad.path().join("jig.toml")).unwrap();

    // Ignored, the same file is fine; and inside a folder a new blocked file is refused.
    write(bad.path(), ".gitignore", ".env\n");
    d.import("good", bad.path(), false);
    // Without `[scan]` a key file enters.
    let (f, p) = d.start("good", "secretos", "a1");
    assert!(
        !p.join(".env").exists(),
        "a folder materialized from the trunk has no ignored files"
    );
    write(&p, "keys/server.pem", "-----BEGIN-----");
    d.ok("photo", json!({"folder": f}));
    d.ok("land", json!({"folder": f, "motive": "con llave"}));
    assert_eq!(d.tip("good"), 2);
}

#[test]
fn the_server_restarts_in_the_middle_and_keeps_everything() {
    let mut d = Daemon::launch();
    let project = synthetic_project(&[]);
    d.import("demo", project.path(), true);
    let (f, p) = d.start("demo", "antes del corte", "a1");
    write(&p, "a.txt", "one");
    d.ok("land", json!({"folder": f, "motive": "uno"}));
    write(&p, "draft.txt", "unlanded draft");
    d.ok("photo", json!({"folder": f}));
    let before = d.ok("log", json!({"project": "demo"}));

    d.crash_and_restart();
    assert_eq!(d.ok("log", json!({"project": "demo"})), before);
    let status = d.ok("status", json!({"folder": f}));
    assert_eq!(status["task"], "antes del corte");
    assert_eq!(status["draft"]["total"], 1);
    assert_eq!(status["base_tx"], 2);
    let landed = d.ok("land", json!({"folder": f, "motive": "dos"}));
    assert_eq!(landed["tx"], 3);
    assert_eq!(read(&p, "draft.txt"), "unlanded draft");
    let (g, _) = d.start("demo", "después", "a2");
    assert_eq!(g, "demo-02", "slots keep counting after a restart");
}

#[test]
fn a_write_into_a_folder_cut_short_by_a_crash_is_finished_before_the_next_operation() {
    let mut d = Daemon::launch();
    let project = synthetic_project(&[]);
    d.import("demo", project.path(), true);
    let (fa, pa) = d.start("demo", "a", "a1");
    let (fb, pb) = d.start("demo", "b", "a2");
    write(&pb, "from_b.txt", "b");
    d.ok("land", json!({"folder": fb, "motive": "b"}));
    let first = d.ok("show", json!({"project": "demo", "tx": 1}))["manifest"].clone();
    let second = d.ok("show", json!({"project": "demo", "tx": 2}))["manifest"].clone();
    assert!(!pa.join("from_b.txt").exists());

    // The server died right after saving the intent to bring folder A to @2, before touching a file.
    d.stop();
    let card_path = d
        .home
        .path()
        .join(format!("projects/demo/folders/{fa}.json"));
    let mut card: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&card_path).unwrap()).unwrap();
    card["pending"] = json!({"from": first, "to": second, "base": second, "base_tx": 2});
    std::fs::write(&card_path, serde_json::to_vec_pretty(&card).unwrap()).unwrap();
    d.restart();

    let status = d.ok("status", json!({"folder": fa}));
    assert_eq!(
        read(&pa, "from_b.txt"),
        "b",
        "the interrupted write was finished"
    );
    assert_eq!(status["base_tx"], 2);
    assert_eq!(
        status["draft"]["total"], 0,
        "what came from the trunk is not a draft"
    );
    let card: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&card_path).unwrap()).unwrap();
    assert!(card["pending"].is_null());
}

#[test]
fn an_export_cut_short_leaves_no_partial_destination_and_can_be_repeated() {
    let d = Daemon::launch();
    let project = synthetic_project(&[]);
    d.import("demo", project.path(), true);
    let out = d.work.path().join("out");
    // What a server killed in the middle of writing the tree leaves beside the destination.
    write(d.work.path(), ".out.jig-export/src/half.rs", "partial");
    let args = json!({"project": "demo", "dest": out});
    let done = d.ok("export", args.clone());
    assert_eq!(done["files"], 35);
    assert!(!out.join("src/half.rs").exists());
    assert_eq!(read(&out, "README.md"), "# Synthetic\n");
    assert!(!d.work.path().join(".out.jig-export").exists());
    write(&out, "src/half.rs", "something else\n");
    assert_eq!(
        d.err("export", args)["code"],
        "Conflict",
        "a destination that holds something else is refused"
    );
    let empty = d.work.path().join("empty");
    std::fs::create_dir(&empty).unwrap();
    d.ok("export", json!({"project": "demo", "dest": empty}));
    assert_eq!(read(&empty, "README.md"), "# Synthetic\n");
}

#[test]
fn a_creation_interrupted_by_a_crash_is_cleaned_up_at_startup() {
    let mut d = Daemon::launch();
    let project = synthetic_project(&[]);
    d.import("demo", project.path(), true);
    let (f, p) = d.start("demo", "uno", "a1");
    d.stop();
    let card_path = d
        .home
        .path()
        .join(format!("projects/demo/folders/{f}.json"));
    let mut card: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&card_path).unwrap()).unwrap();
    card["state"] = json!("creating");
    std::fs::write(&card_path, serde_json::to_vec(&card).unwrap()).unwrap();
    d.crash_and_restart();
    assert!(!p.exists());
    assert_eq!(
        d.ok("folders", json!({"project": "demo"}))["folders"],
        json!([])
    );
    let (again, _) = d.start("demo", "dos", "a1");
    assert_eq!(again, "demo-01");
}

#[test]
fn the_folder_env_file_and_marker_have_the_expected_variables() {
    let d = Daemon::launch();
    let project = synthetic_project(&[(
        "jig.toml",
        "[resources]\nport_base = 31000\nport_step = 20\n",
    )]);
    d.import("demo", project.path(), true);
    let (_, p1) = d.start("demo", "uno", "a1");
    let (_, p2) = d.start("demo", "dos", "a2");
    let env = read(&p2, ".jig/env");
    let lines: Vec<&str> = env.lines().collect();
    assert!(lines.contains(&"JIG_PROJECT=demo"));
    assert!(lines.contains(&"JIG_FOLDER=demo-02"));
    assert!(lines.contains(&"JIG_SLOT=2"));
    assert!(lines.contains(&"JIG_PORT_BASE=31040"));
    assert!(lines.contains(&"GOFLAGS=-trimpath"));
    let home_line = format!("JIG_HOME={}", d.home.path().display());
    assert!(lines.contains(&home_line.as_str()));
    assert!(read(&p1, ".jig/env").contains("JIG_PORT_BASE=31020"));

    let marker: serde_json::Value = serde_json::from_str(&read(&p1, ".jig/folder.json")).unwrap();
    assert_eq!(marker["folder"], "demo-01");
    assert_eq!(marker["project"], "demo");
    assert_eq!(marker["socket"], d.socket().to_str().unwrap());

    let ignore = read(&p1, ".ignore");
    assert!(ignore.contains("/.ignore"));
    // Neither `.jig` nor the generated `.ignore` ever reach the trunk.
    write(&p1, "x.txt", "x");
    d.ok("land", json!({"folder": "demo-01", "motive": "x"}));
    let show = d.ok("show", json!({"project": "demo"}));
    assert_eq!(paths(&show), ["x.txt"]);
}

#[test]
fn the_socket_is_private_and_the_activity_log_has_no_contents() {
    let d = Daemon::launch();
    let project = synthetic_project(&[]);
    d.import("demo", project.path(), true);
    let (f, p) = d.start("demo", "secreta", "a1");
    write(&p, "a.txt", "TOP-SECRET-CONTENT");
    d.ok("land", json!({"folder": f, "motive": "motivo visible"}));
    let meta = std::fs::metadata(d.socket()).unwrap();
    assert!(jig_fs::os::has_mode(&meta, 0o600));
    let log = std::fs::read_to_string(d.home.path().join("activity.log")).unwrap();
    assert!(
        log.lines()
            .all(|l| serde_json::from_str::<serde_json::Value>(l).is_ok())
    );
    assert!(log.contains("\"op\":\"land\""));
    assert!(!log.contains("TOP-SECRET-CONTENT"));
    assert!(!log.contains("JIG_PORT_BASE"));
}

#[test]
fn a_test_receipt_is_stored_only_when_the_folder_did_not_change() {
    let d = Daemon::launch();
    let project = synthetic_project(&[]);
    d.import("demo", project.path(), true);
    let (f, p) = d.start("demo", "pruebas", "a1");
    write(&p, "a.txt", "1");
    let m1 = d.ok("photo", json!({"folder": f}))["manifest"]
        .as_str()
        .unwrap()
        .to_string();
    write(&p, "a.txt", "2");
    let m2 = d.ok("photo", json!({"folder": f}))["manifest"]
        .as_str()
        .unwrap()
        .to_string();
    let args = |a: &str, b: &str| {
        json!({"folder": f, "command": "cargo test", "exit_code": 0, "duration_ms": 12,
               "manifest_before": a, "manifest_after": b})
    };
    assert_eq!(d.ok("test_result", args(&m1, &m2))["stored"], false);
    // Declared twice but not what the folder holds now (review RB2): the server looks at the folder.
    let other = d.ok("test_result", args(&m1, &m1));
    assert_eq!(other["stored"], false, "{other}");
    assert_eq!(other["reason"], "folder_changed");
    assert_eq!(d.ok("test_result", args(&m2, &m2))["stored"], true);
    let dir = d.home.path().join(format!("projects/demo/receipts/{m2}"));
    let mut files: Vec<_> = std::fs::read_dir(dir).unwrap().flatten().collect();
    assert_eq!(files.len(), 1);
    let receipt: serde_json::Value =
        serde_json::from_slice(&std::fs::read(files.remove(0).path()).unwrap()).unwrap();
    assert_eq!(
        receipt["source"], "agent",
        "an agent's receipt says whose word it is"
    );
}

#[test]
fn bad_requests_get_structured_errors() {
    let d = Daemon::launch();
    let project = synthetic_project(&[]);
    d.import("demo", project.path(), true);
    let (f, _) = d.start("demo", "errores", "a1");
    assert_eq!(
        d.err("land", json!({"folder": f, "motive": "  "}))["code"],
        "InvalidArgument"
    );
    assert_eq!(
        d.err("land", json!({"folder": f}))["code"],
        "InvalidArgument"
    );
    assert_eq!(
        d.err("start", json!({"project": "demo", "task": ""}))["code"],
        "InvalidArgument"
    );
    assert_eq!(
        d.err("start", json!({"project": "nope", "task": "x"}))["code"],
        "NotFound"
    );
    assert_eq!(
        d.err("status", json!({"folder": "demo-77"}))["code"],
        "NotFound"
    );
    assert_eq!(
        d.err("status", json!({"folder": "../etc"}))["code"],
        "InvalidArgument"
    );
    assert_eq!(d.err("frobnicate", json!({}))["code"], "InvalidArgument");
    assert_eq!(
        d.err("show", json!({"project": "demo", "tx": 99}))["code"],
        "NotFound"
    );
    assert_eq!(
        d.err("import", json!({"project": "demo", "dir": "/tmp"}))["code"],
        "Conflict"
    );
}

#[test]
fn many_folders_landing_at_once_get_contiguous_transactions_and_lose_nothing() {
    let d = Arc::new(Daemon::launch());
    let project = synthetic_project(&[]);
    d.import("demo", project.path(), true);
    let folders: Vec<_> = (0..8)
        .map(|i| d.start("demo", &format!("tarea {i}"), &format!("agente{i}")))
        .collect();
    let handles: Vec<_> = folders
        .into_iter()
        .enumerate()
        .map(|(i, (folder, path))| {
            let d = Arc::clone(&d);
            std::thread::spawn(move || {
                let mut txs = Vec::new();
                for round in 0..3 {
                    write(
                        &path,
                        &format!("agent{i}/round{round}.txt"),
                        &format!("{i}-{round}"),
                    );
                    let r = d.ok(
                        "land",
                        json!({"folder": folder, "motive": format!("{i}/{round}")}),
                    );
                    txs.push(r["tx"].as_u64().unwrap());
                }
                txs
            })
        })
        .collect();
    let mut all: Vec<u64> = handles
        .into_iter()
        .flat_map(|h| h.join().unwrap())
        .collect();
    all.sort();
    assert_eq!(all, (2..=25).collect::<Vec<u64>>());
    assert_eq!(d.tip("demo"), 25);
    let dest = d.work.path().join("final");
    d.ok("export", json!({"project": "demo", "dest": dest}));
    for i in 0..8 {
        for round in 0..3 {
            assert_eq!(
                read(&dest, &format!("agent{i}/round{round}.txt")),
                format!("{i}-{round}")
            );
        }
    }
    let show = d.ok("show", json!({"project": "demo", "tx": 25}));
    assert_eq!(show["parent"], 24);
}

#[test]
fn new_folders_clone_the_template_without_excluded_paths_and_run_relocate() {
    let d = Daemon::launch();
    let project = synthetic_project(&[
        (".gitignore", ".env\ndeps/\ncache/\n"),
        (
            "jig.toml",
            "[commands]\nrelocate = \"echo $JIG_FOLDER > deps/where\"\n[folders]\ntemplate_exclude = [\"cache\"]\n",
        ),
        ("deps/lib.txt", "installed dependency"),
        ("cache/entry", "stale cache"),
    ]);
    d.import("demo", project.path(), true);
    let (f, p) = d.start("demo", "clonar", "a1");
    assert_eq!(
        read(&p, "deps/lib.txt"),
        "installed dependency",
        "ignored dependencies come with the clone"
    );
    assert!(!p.join("cache").exists(), "excluded paths are not cloned");
    assert_eq!(read(&p, "deps/where").trim(), f);
    assert_eq!(d.ok("status", json!({"folder": f}))["draft"]["total"], 0);
    assert_eq!(read(&p, ".ignore").matches("/cache").count(), 1);

    // The template is used only for new folders: the trunk wins over a stale template.
    let (_, p2) = d.start("demo", "otra", "a2");
    assert_eq!(read(&p2, "README.md"), "# Synthetic\n");
}

#[test]
fn a_project_without_a_template_materializes_folders_from_the_trunk_and_runs_setup() {
    let d = Daemon::launch();
    let project = synthetic_project(&[(
        "jig.toml",
        "[commands]\nsetup = \"echo ready > .jig/setup-done\"\n",
    )]);
    d.import("demo", project.path(), false);
    let (_, p) = d.start("demo", "sin plantilla", "a1");
    assert_eq!(
        read(&p, "src/mod3/file2.rs"),
        "// module 3 file 2\nfn f2() {}\n"
    );
    assert_eq!(read(&p, ".jig/setup-done").trim(), "ready");
    #[cfg(unix)]
    {
        let mode = std::fs::metadata(p.join("tools/run.sh"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o100, 0o100);
    }
}

#[cfg(unix)]
#[test]
fn export_keeps_empty_directories_and_exact_permissions() {
    let d = Daemon::launch();
    let project = synthetic_project(&[]);
    let root = project.path();
    std::fs::create_dir_all(root.join("vacio/hondo")).unwrap();
    write(root, "bin/run.sh", "#!/bin/sh\n");
    write(root, "secreto.txt", "s\n");
    write(root, "solo-lectura.txt", "r\n");
    write(root, "grupo.txt", "g\n");
    // Each mode is set, so that the umask here decides none of what is compared. The group may write
    // one and not the other: an export that left either to a umask would differ.
    let modes = [
        ("bin/run.sh", 0o750),
        ("secreto.txt", 0o600),
        ("solo-lectura.txt", 0o444),
        ("grupo.txt", 0o664),
        ("README.md", 0o644),
    ];
    for (rel, mode) in modes {
        std::fs::set_permissions(root.join(rel), std::fs::Permissions::from_mode(mode)).unwrap();
    }
    d.import("demo", root, true);

    let dest = d.work.path().join("exportado");
    let r = d.ok("export", json!({"project": "demo", "dest": dest}));
    assert_eq!(r["tx"], 1);
    assert!(dest.join("vacio/hondo").is_dir());
    for (rel, mode) in modes {
        let got = std::fs::metadata(dest.join(rel))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(got, mode, "{rel}");
    }
    // The same export asked again is recognised as already done (it checks directories and modes too).
    assert_eq!(
        d.ok("export", json!({"project": "demo", "dest": dest}))["tx"],
        1
    );
    std::fs::set_permissions(
        dest.join("secreto.txt"),
        std::fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    assert_eq!(
        d.err("export", json!({"project": "demo", "dest": dest}))["code"],
        "Conflict"
    );
    let cat = d.ok("cat", json!({"project": "demo", "path": "secreto.txt"}));
    assert_eq!(cat["mode"], "0600");
}

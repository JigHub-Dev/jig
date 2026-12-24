//! `[scan]` and the per-project default (jig 309): who is born without brakes, who keeps them, and
//! what `project_info` says.

mod common;

use common::{Daemon, read, synthetic_project, write};
use serde_json::{Value, json};

fn info(d: &Daemon, project: &str) -> Value {
    d.ok("project_info", json!({"project": project}))
}

fn default_file(d: &Daemon, project: &str) -> std::path::PathBuf {
    d.home
        .path()
        .join("projects")
        .join(project)
        .join("scan_default.json")
}

#[test]
fn new_projects_are_born_without_brakes() {
    let d = Daemon::launch();
    let source = synthetic_project(&[]);
    d.import("imported", source.path(), false);
    d.ok("project_create", json!({"project": "created"}));
    for project in ["imported", "created"] {
        assert!(default_file(&d, project).is_file(), "{project}");
        let info = info(&d, project);
        assert_eq!(info["scan_default"], "none", "{info}");
        assert_eq!(info["scan"]["source"], "none", "{info}");
        assert_eq!(info["scan"]["env"], "off", "{info}");
        assert_eq!(info["scan"]["keys"], "off", "{info}");
    }
}

#[test]
fn a_project_without_the_file_or_with_a_broken_one_keeps_todays_brakes() {
    let d = Daemon::launch();
    d.ok("project_create", json!({"project": "old"}));
    for broken in [None, Some("{"), Some(r#"{"default":"other"}"#)] {
        match broken {
            None => std::fs::remove_file(default_file(&d, "old")).unwrap(),
            Some(text) => std::fs::write(default_file(&d, "old"), text).unwrap(),
        }
        let info = info(&d, "old");
        assert_eq!(info["scan_default"], "today", "{broken:?}: {info}");
        assert_eq!(info["scan"]["source"], "today", "{info}");
        assert_eq!(info["scan"]["env"], "block", "{info}");
        assert_eq!(info["scan"]["keys"], "block", "{info}");
        assert_eq!(info["scan"]["keys_content"], "off", "{info}");
    }
}

#[test]
fn a_copy_inherits_the_default_of_its_source() {
    let d = Daemon::launch();
    let source = synthetic_project(&[]);
    d.import("demo", source.path(), false);
    d.ok("project_copy", json!({"project": "demo", "as": "of-new"}));
    assert_eq!(info(&d, "of-new")["scan_default"], "none");
    std::fs::remove_file(default_file(&d, "demo")).unwrap();
    d.ok("project_copy", json!({"project": "demo", "as": "of-old"}));
    assert_eq!(info(&d, "of-old")["scan_default"], "today");
}

#[test]
fn the_backup_keeps_the_default() {
    let d = Daemon::launch();
    d.ok("project_create", json!({"project": "gone"}));
    let gone = d.ok(
        "project_delete",
        json!({"project": "gone", "confirm": "gone"}),
    );
    let backup = std::path::Path::new(gone["backup"]["path"].as_str().unwrap());
    assert!(
        backup.join("projects/gone/scan_default.json").is_file(),
        "{gone}"
    );
}

#[test]
fn the_section_of_the_trunk_wins_whole_and_a_bad_one_never_enters() {
    let d = Daemon::launch();
    let source = synthetic_project(&[]);
    d.import("demo", source.path(), false);
    std::fs::remove_file(default_file(&d, "demo")).unwrap();

    let (folder, dir) = d.start("demo", "rules", "ana");
    write(&dir, "jig.toml", "[scan]\nenv = \"warn\"\n");
    d.ok("land", json!({"folder": folder, "motive": "rules"}));
    let found = info(&d, "demo");
    assert_eq!(found["scan_default"], "today", "{found}");
    assert_eq!(found["scan"]["source"], "jig.toml", "{found}");
    assert_eq!(found["scan"]["env"], "warn", "{found}");
    assert_eq!(found["scan"]["keys"], "off", "{found}");

    let tip = d.tip("demo");
    let (folder, dir) = d.start("demo", "typo", "beto");
    write(&dir, "jig.toml", "[scan]\nenv = \"yes\"\n");
    let e = d.err("land", json!({"folder": folder, "motive": "typo"}));
    assert_eq!(e["code"], "InvalidArgument", "{e}");
    assert!(e["message"].as_str().unwrap().contains("jig.toml"), "{e}");
    write(
        &dir,
        "jig.toml",
        "[[scan.allow]]\nclass = \"nope\"\npath = \"a\"\nreason = \"x\"\n",
    );
    let e = d.err("land", json!({"folder": folder, "motive": "typo"}));
    assert!(e["message"].as_str().unwrap().contains("scan.allow"), "{e}");
    assert_eq!(d.tip("demo"), tip);
}

#[test]
fn only_an_old_project_stops_a_dot_env_on_its_own_and_a_public_one_is_warned() {
    let d = Daemon::launch();
    d.ok("project_create", json!({"project": "demo"}));
    d.ok("project_access", json!({"project": "demo", "public": true}));
    let (folder, dir) = d.start("demo", "env", "ana");
    write(&dir, ".env", "A=1\n");
    let landed = d.ok("land", json!({"folder": folder, "motive": "env"}));
    assert_eq!(landed["warnings"][0]["code"], "public_secret", "{landed}");
    assert_eq!(landed["warnings"][0]["type"], "env", "{landed}");

    write(&dir, "jig.toml", "[scan]\npublic_warning = false\n");
    d.ok("land", json!({"folder": folder, "motive": "no warning"}));
    write(&dir, "web/.env", "A=1\n");
    let landed = d.ok("land", json!({"folder": folder, "motive": "quiet"}));
    assert_eq!(landed["warnings"], Value::Null, "{landed}");

    write(&dir, "jig.toml", "[scan]\nenv = \"block\"\n");
    d.ok("land", json!({"folder": folder, "motive": "rules"}));
    write(&dir, "api/.env", "A=1\n");
    let e = d.err("land", json!({"folder": folder, "motive": "blocked"}));
    assert_eq!(e["code"], "BlockedPath", "{e}");
    assert_eq!(e["details"]["reason"], "scan", "{e}");

    std::fs::remove_file(default_file(&d, "demo")).unwrap();
    d.ok("project_create", json!({"project": "old"}));
    std::fs::remove_file(default_file(&d, "old")).unwrap();
    let (folder, dir) = d.start("old", "env", "ana");
    write(&dir, ".env", "A=1\n");
    let e = d.err("land", json!({"folder": folder, "motive": "env"}));
    assert_eq!(e["code"], "BlockedPath", "{e}");
}

#[test]
fn a_key_inside_a_file_warns_in_public_and_blocks_when_the_project_says_so() {
    let d = Daemon::launch();
    d.ok("project_create", json!({"project": "demo"}));
    d.ok("project_access", json!({"project": "demo", "public": true}));
    // Split so that this file carries no token shape.
    let key = concat!("ghp", "_0123456789abcdefghijABCDEFGHIJ012345");
    let (folder, dir) = d.start("demo", "key", "ana");
    write(&dir, "a.txt", &format!("one\n{key}\n"));
    let landed = d.ok("land", json!({"folder": folder, "motive": "key"}));
    let warning = &landed["warnings"][0];
    assert_eq!(warning["code"], "public_secret", "{landed}");
    assert_eq!(
        (&warning["type"], &warning["line"]),
        (&json!("key"), &json!(2))
    );
    assert!(!landed.to_string().contains(key), "{landed}");

    write(&dir, "jig.toml", "[scan]\nkeys = \"block\"\n");
    d.ok("land", json!({"folder": folder, "motive": "rules"}));
    write(&dir, "b.txt", &format!("{key}\n"));
    let e = d.err("land", json!({"folder": folder, "motive": "blocked"}));
    assert_eq!(e["code"], "BlockedPath", "{e}");
    assert_eq!(e["details"]["findings"][0]["line"], 1, "{e}");
    assert!(!e.to_string().contains(key), "{e}");
}

#[test]
fn a_project_said_public_warns_without_opening_anonymous_reading() {
    let d = Daemon::launch();
    d.ok("project_create", json!({"project": "demo"}));
    let said = d.ok(
        "project_access",
        json!({"project": "demo", "public_project": true}),
    );
    assert_eq!(
        (&said["public"], &said["public_project"]),
        (&json!(false), &json!(true))
    );
    let found = info(&d, "demo");
    assert_eq!(
        (&found["public"], &found["public_project"]),
        (&json!(false), &json!(true))
    );
    let (folder, dir) = d.start("demo", "env", "ana");
    write(&dir, ".env", "A=1\n");
    let landed = d.ok("land", json!({"folder": folder, "motive": "env"}));
    assert_eq!(landed["warnings"][0]["code"], "public_secret", "{landed}");
}

#[test]
fn a_refusal_names_the_rule_and_how_to_allow_it() {
    let d = Daemon::launch();
    d.ok("project_create", json!({"project": "old"}));
    std::fs::remove_file(default_file(&d, "old")).unwrap();
    let (folder, dir) = d.start("old", "env", "ana");
    write(&dir, "web/.env", "A=secreto-largo\n");
    let e = d.err("land", json!({"folder": folder, "motive": "env"}));
    let said = e["message"].as_str().unwrap();
    for part in [
        "scan_default",
        "[[scan.allow]]",
        "class = \"env\"",
        "web/.env",
    ] {
        assert!(said.contains(part), "{part}: {e}");
    }
    assert!(!said.contains("secreto-largo"), "{e}");
}

#[test]
fn a_graft_obeys_the_scan_of_the_trunk_it_enters() {
    let d = Daemon::launch();
    d.ok(
        "project_create",
        json!({"project": "demo", "files": [{"path": "a.txt", "content": "a\n"}]}),
    );
    d.ok(
        "trunk_create",
        json!({"project": "demo", "name": "t", "origin": "principal@1", "purpose": "prueba"}),
    );
    let started = d.ok(
        "start",
        json!({"project": "demo", "task": "clave", "agent": "ana", "trunk": "t"}),
    );
    let dir = std::path::PathBuf::from(started["path"].as_str().unwrap());
    write(&dir, "k/server.pem", "x\n");
    write(
        &dir,
        "b.txt",
        concat!("ghp", "_0123456789abcdefghijABCDEFGHIJ012345\n"),
    );
    d.ok(
        "land",
        json!({"folder": started["folder"], "motive": "en t", "agent": "ana"}),
    );

    let (folder, dir) = d.start("demo", "reglas", "beto");
    write(&dir, "jig.toml", "[scan]\nkeys = \"block\"\n");
    d.ok(
        "land",
        json!({"folder": folder, "motive": "reglas", "agent": "beto"}),
    );
    let tip = d.tip("demo");
    let graft = json!({"folder": folder, "agent": "beto", "source": "t@2", "motive": "trae"});
    let e = d.err("graft", graft.clone());
    assert_eq!(e["code"], "BlockedPath", "{e}");
    assert_eq!(d.tip("demo"), tip, "{e}");

    write(&dir, "jig.toml", "[scan]\nkeys = \"warn\"\n");
    d.ok(
        "land",
        json!({"folder": folder, "motive": "avisa", "agent": "beto"}),
    );
    let grafted = d.ok("graft", graft);
    let said = grafted["warnings"].to_string();
    assert!(
        said.contains("scan_warn") && said.contains("k/server.pem"),
        "{grafted}"
    );
    assert!(said.contains("b.txt"), "{grafted}");
    assert!(!said.contains("0123456789abcdefghij"), "{grafted}");
    let shown = d.ok("show", json!({"project": "demo", "tx": d.tip("demo")}));
    assert!(
        shown.to_string().contains("scan_warn: k/server.pem"),
        "{shown}"
    );
}

#[test]
fn a_revert_of_a_revert_obeys_the_scan_in_force() {
    let d = Daemon::launch();
    d.ok(
        "project_create",
        json!({"project": "demo", "files": [{"path": "a.txt", "content": "a\n"}]}),
    );
    let (folder, dir) = d.start("demo", "clave", "ana");
    write(&dir, "k/server.pem", "x\n");
    d.ok(
        "land",
        json!({"folder": folder, "motive": "entra", "agent": "ana"}),
    );
    let landed = d.tip("demo");
    let undone = d.ok(
        "revert",
        json!({"project": "demo", "tx": landed, "motive": "fuera", "agent": "ana"}),
    );
    let (folder, dir) = d.start("demo", "reglas", "beto");
    write(&dir, "jig.toml", "[scan]\nkeys = \"block\"\n");
    d.ok(
        "land",
        json!({"folder": folder, "motive": "reglas", "agent": "beto"}),
    );
    let tip = d.tip("demo");
    let e = d.err(
        "revert",
        json!({"project": "demo", "tx": undone["tx"], "motive": "vuelve", "agent": "ana"}),
    );
    assert_eq!(e["code"], "BlockedPath", "{e}");
    assert_eq!(d.tip("demo"), tip, "{e}");
}

#[test]
fn personal_data_patterns_and_kept_out_paths_follow_their_rules() {
    let d = Daemon::launch();
    d.ok("project_create", json!({"project": "demo"}));
    let (folder, dir) = d.start("demo", "rules", "ana");
    write(
        &dir,
        "jig.toml",
        "[scan]\nemail = \"block\"\nip = \"warn\"\nhome = \"warn\"\nout = [\"notes/**\"]\n\n\
         [[scan.pattern]]\nname = \"ticket\"\nregex = \"ACME-[0-9]+\"\naction = \"block\"\n\n\
         [[scan.allow]]\nclass = \"ticket\"\npath = \"docs/**\"\nreason = \"public numbers\"\n",
    );
    d.ok("land", json!({"folder": folder, "motive": "rules"}));
    // Split so that this file carries no personal data.
    let mail = concat!("marta", "@", "correo.net");
    let ip = concat!("8.8", ".4.4");
    let home = concat!("/Us", "ers/marta/x");
    write(&dir, "a.txt", &format!("one\n{ip}\n{home}\n"));
    write(&dir, "docs/a.md", "ACME-12\n");
    let landed = d.ok("land", json!({"folder": folder, "motive": "warned"}));
    let found: Vec<(&str, u64)> = (landed["warnings"].as_array().unwrap().iter())
        .filter(|w| w["code"] == "scan_warn")
        .map(|w| (w["type"].as_str().unwrap(), w["line"].as_u64().unwrap()))
        .collect();
    assert_eq!(found, [("ip", 2), ("home", 3)], "{landed}");

    write(&dir, "b.txt", &format!("{mail} ACME-7\n"));
    write(&dir, "notes/c.txt", "hello\n");
    let e = d.err("land", json!({"folder": folder, "motive": "blocked"}));
    assert_eq!(e["code"], "BlockedPath", "{e}");
    let kinds: Vec<&str> = (e["details"]["findings"].as_array().unwrap().iter())
        .map(|f| f["type"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["email", "ticket", "out"], "{e}");
    assert!(!e.to_string().contains(mail), "{e}");
}

#[test]
fn the_texts_of_a_land_follow_the_rules_too() {
    let d = Daemon::launch();
    d.ok("project_create", json!({"project": "demo"}));
    let (folder, dir) = d.start("demo", "texts", "ana");
    write(
        &dir,
        "jig.toml",
        "[scan]\nemail = \"warn\"\nip = \"block\"\n",
    );
    d.ok("land", json!({"folder": folder, "motive": "rules"}));
    // Split so that this file carries no personal data.
    let mail = concat!("marta", "@", "correo.net");
    let ip = concat!("8.8", ".4.4");
    write(&dir, "a.txt", "one\n");
    let e = d.err(
        "land",
        json!({"folder": folder, "motive": format!("see {ip}")}),
    );
    assert_eq!(e["code"], "BlockedPath", "{e}");
    assert_eq!(e["details"]["findings"][0]["field"], "motivo", "{e}");
    assert!(!e.to_string().contains(ip), "{e}");
    let landed = d.ok(
        "land",
        json!({"folder": folder, "motive": format!("ask {mail}")}),
    );
    let warning = &landed["warnings"][0];
    assert_eq!(
        (&warning["code"], &warning["field"], &warning["type"]),
        (&json!("scan_warn"), &json!("motivo"), &json!("email")),
        "{landed}"
    );
    assert!(!warning.to_string().contains(mail), "{landed}");
}

#[test]
fn the_private_words_of_the_machine_stop_a_land_without_being_said() {
    let d = Daemon::launch();
    d.ok("project_create", json!({"project": "demo"}));
    std::fs::create_dir_all(d.home.path().join("private")).unwrap();
    let list = d.home.path().join("private").join("words");
    std::fs::write(&list, "# mine\nzarzamora\n").unwrap();
    let (folder, dir) = d.start("demo", "words", "ana");
    write(&dir, "a.txt", "one\nthe Zarzamora plan\n");
    let e = d.err("land", json!({"folder": folder, "motive": "plan"}));
    assert_eq!(e["code"], "BlockedPath", "{e}");
    assert_eq!(e["details"]["findings"][0]["line"], 2, "{e}");
    assert!(!e.to_string().to_lowercase().contains("zarzamora"), "{e}");
    std::fs::write(&list, "!warn\nzarzamora\n").unwrap();
    let landed = d.ok("land", json!({"folder": folder, "motive": "plan"}));
    assert_eq!(landed["warnings"][0]["type"], "private", "{landed}");
    assert!(
        !landed["warnings"].to_string().contains("zarzamora"),
        "{landed}"
    );
}

#[test]
fn a_graft_scans_its_reason_and_notes() {
    let d = Daemon::launch();
    d.ok(
        "project_create",
        json!({"project": "demo", "files": [{"path": "a.txt", "content": "a\n"}]}),
    );
    d.ok(
        "trunk_create",
        json!({"project": "demo", "name": "t", "origin": "principal@1", "purpose": "prueba"}),
    );
    let started = d.ok(
        "start",
        json!({"project": "demo", "task": "cambio", "agent": "ana", "trunk": "t"}),
    );
    let dir = std::path::PathBuf::from(started["path"].as_str().unwrap());
    write(&dir, "b.txt", "b\n");
    d.ok(
        "land",
        json!({"folder": started["folder"], "motive": "en t", "agent": "ana"}),
    );
    let (folder, dir) = d.start("demo", "reglas", "beto");
    write(&dir, "jig.toml", "[scan]\nkeys = \"block\"\n");
    d.ok(
        "land",
        json!({"folder": folder, "motive": "reglas", "agent": "beto"}),
    );
    let tip = d.tip("demo");
    let token = concat!("ghp", "_0123456789abcdefghijABCDEFGHIJ012345");
    let graft = |motive: &str, notes: &str| json!({"project": "demo", "agent": "beto", "source": "t@2", "motive": motive, "notes": notes});
    for (field, args) in [
        ("motivo", graft(token, "bien")),
        ("notas", graft("trae", token)),
    ] {
        let e = d.err("graft", args);
        assert_eq!(e["code"], "BlockedPath", "{e}");
        assert_eq!(e["details"]["findings"][0]["field"], field, "{e}");
        assert!(!e.to_string().contains("0123456789abcdefghij"), "{e}");
        assert_eq!(d.tip("demo"), tip, "{e}");
    }

    write(&dir, "jig.toml", "[scan]\nkeys = \"warn\"\n");
    d.ok(
        "land",
        json!({"folder": folder, "motive": "avisa", "agent": "beto"}),
    );
    let grafted = d.ok("graft", graft("trae", token));
    let said = grafted["warnings"].to_string();
    assert!(
        said.contains("scan_warn") && said.contains("notas"),
        "{grafted}"
    );
    assert!(!said.contains("0123456789abcdefghij"), "{grafted}");
    let shown = d.ok("show", json!({"project": "demo", "tx": d.tip("demo")}));
    assert!(
        shown.to_string().contains("scan_warn: campo:notas"),
        "{shown}"
    );
}

#[test]
fn what_the_trunk_already_holds_never_stops_a_folder() {
    let d = Daemon::launch();
    let source = synthetic_project(&[]);
    write(source.path(), ".gitignore", "target/\n");
    write(source.path(), ".env", "A=1\n");
    write(source.path(), "certs/dev.pem", "not a real one\n");
    d.import("demo", source.path(), false);
    // A second folder, made before the trunk gets one more `.env`.
    let (behind, behind_dir) = d.start("demo", "behind", "beto");
    let (first, first_dir) = d.start("demo", "more", "ana");
    write(&first_dir, "web/.env", "B=2\n");
    d.ok("land", json!({"folder": first, "motive": "more"}));
    // The project is now one from before `[scan]`, which stops these names.
    std::fs::remove_file(default_file(&d, "demo")).unwrap();

    d.ok("sync", json!({"folder": behind}));
    assert_eq!(read(&behind_dir, "web/.env"), "B=2\n");
    let (folder, dir) = d.start("demo", "one", "caro");
    for (path, text) in [(".env", "A=1\n"), ("web/.env", "B=2\n")] {
        assert_eq!(read(&dir, path), text);
    }
    assert_eq!(read(&dir, "certs/dev.pem"), "not a real one\n");
    write(&dir, "note.txt", "x\n");
    d.ok("land", json!({"folder": folder, "motive": "beside them"}));

    // What would enter is still stopped: a changed one and a new one.
    write(&dir, ".env", "A=2\n");
    let e = d.err("land", json!({"folder": folder, "motive": "changed"}));
    assert_eq!(e["code"], "BlockedPath", "{e}");
    write(&dir, ".env", "A=1\n");
    write(&dir, "api/.env", "C=3\n");
    let e = d.err("land", json!({"folder": folder, "motive": "new"}));
    assert_eq!(e["code"], "BlockedPath", "{e}");
    assert_eq!(e["details"]["paths"], json!(["api/.env"]), "{e}");
}

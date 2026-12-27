//! What a power cut leaves behind: files of zeros. Real `jigd`, real files.

mod common;

use common::{Daemon, synthetic_project, write};
use serde_json::json;

/// Overwrites the file with as many NUL bytes as it has: what a rename that outran its data leaves.
fn zero(file: &std::path::Path) {
    let len = std::fs::metadata(file).unwrap().len() as usize;
    std::fs::write(file, vec![0; len]).unwrap();
}

#[test]
fn zeroed_folder_cards_are_set_aside_and_jigd_starts() {
    let mut d = Daemon::launch();
    let project = synthetic_project(&[]);
    d.import("demo", project.path(), true);
    let (kept, kept_dir) = d.start("demo", "queda", "a1");
    let (lost, lost_dir) = d.start("demo", "se pierde", "a2");
    d.ok(
        "trunk_create",
        json!({"project": "demo", "name": "v1", "origin": "principal@1", "purpose": "x"}),
    );
    let other = d.ok(
        "start",
        json!({"project": "demo", "task": "t", "agent": "a3", "trunk": "v1"}),
    );
    let other = other["folder"].as_str().unwrap().to_string();
    write(&kept_dir, "README.md", "borrador que sigue");
    write(&lost_dir, "README.md", "borrador suelto");
    let tip = d.tip("demo");
    d.stop();
    let store = d.home.path().join("projects/demo");
    let card = store.join(format!("folders/{lost}.json"));
    zero(&card);
    zero(&store.join(format!("trunks/v1/folders/{other}.json")));

    d.restart();

    assert_eq!(d.tip("demo"), tip);
    d.ok("status", json!({"folder": kept}));
    let health = d.ok("health", json!({}))["problems"].to_string();
    assert!(
        health.contains(&lost) && health.contains(&other),
        "{health}"
    );
    assert!(!card.exists());
    let aside = std::fs::read_dir(store.join("folders"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| {
            p.to_string_lossy()
                .contains(&format!("{lost}.json.corrupt-"))
        })
        .expect("the card is kept");
    assert!(std::fs::read(aside).unwrap().iter().all(|b| *b == 0));
    let moved = std::fs::read_dir(lost_dir.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.to_string_lossy().contains(&format!("{lost}.corrupt-")))
        .expect("the files of the folder are kept");
    assert_eq!(common::read(&moved, "README.md"), "borrador suelto");
    // The slot is free again and nothing of the old folder is in the way.
    d.start("demo", "otra vez", "a4");
    d.ok("land", json!({"folder": kept, "motive": "entra"}));
}

#[test]
fn a_project_copied_without_its_empty_directories_opens() {
    let mut d = Daemon::launch();
    let project = synthetic_project(&[]);
    d.import("demo", project.path(), true);
    d.ok(
        "trunk_create",
        json!({"project": "demo", "name": "v1", "origin": "principal@1", "purpose": "x"}),
    );
    d.stop();
    let store = d.home.path().join("projects/demo");
    for empty in ["folders", "trunks/v1/folders"] {
        std::fs::remove_dir(store.join(empty)).unwrap();
    }

    d.restart();

    assert_eq!(d.tip("demo"), 1);
    let (folder, dir) = d.start("demo", "sigue", "a1");
    write(&dir, "README.md", "nuevo");
    d.ok("land", json!({"folder": folder, "motive": "entra"}));
    d.ok(
        "start",
        json!({"project": "demo", "task": "t", "agent": "a2", "trunk": "v1"}),
    );
}

#[test]
fn a_project_that_cannot_recover_does_not_take_the_server_down() {
    let mut d = Daemon::launch();
    let project = synthetic_project(&[]);
    d.import("demo", project.path(), true);
    d.import("sano", project.path(), true);
    d.import("falta", project.path(), true);
    d.stop();
    zero(&d.home.path().join("projects/demo/project.json"));
    std::fs::remove_file(d.home.path().join("projects/falta/log/trunk.log")).unwrap();

    d.restart();

    d.ok("log", json!({"project": "sano"}));
    d.err("log", json!({"project": "demo"}));
    // Still there: whoever asks must not take it for deleted.
    let missing = d.err("log", json!({"project": "falta"}));
    assert_ne!(missing["code"], "NotFound", "{missing}");
    assert_eq!(missing["details"]["reason"], "project_failed", "{missing}");
    let health = d.ok("health", json!({}))["problems"].to_string();
    assert!(health.contains("demo"), "{health}");
}

/// The same for a card that fails to read, not to parse (a bad sector; here a directory in its place).
#[test]
fn a_folder_card_that_cannot_be_read_is_set_aside_and_the_project_is_served() {
    let mut d = Daemon::launch();
    let project = synthetic_project(&[]);
    d.import("demo", project.path(), true);
    let (kept, _) = d.start("demo", "queda", "a1");
    d.stop();
    let cards = d.home.path().join("projects/demo/folders");
    std::fs::create_dir(cards.join("demo-07.json")).unwrap();

    d.restart();

    d.ok("status", json!({"folder": kept}));
    let health = d.ok("health", json!({}))["problems"].to_string();
    assert!(health.contains("demo-07.json.corrupt-"), "{health}");
    assert!(!cards.join("demo-07.json").exists());
}

#[test]
fn gc_verify_finds_a_content_of_zeros_that_has_the_right_length() {
    let mut d = Daemon::launch();
    let project = synthetic_project(&[]);
    d.import("demo", project.path(), true);
    let sound = d.ok(
        "gc",
        json!({"project": "demo", "dry_run": true, "verify": true}),
    );
    assert_eq!(sound["pack_check"]["problems"], json!([]), "{sound}");
    assert!(
        sound["pack_check"]["loose"].as_u64().unwrap() > 0,
        "{sound}"
    );
    d.stop();
    let text = std::fs::read(project.path().join("README.md")).unwrap();
    let hex = jig_types::Hash::of(&text).to_hex();
    let blob = d
        .home
        .path()
        .join(format!("projects/demo/blobs/{}/{}", &hex[..2], &hex[2..]));
    jig_fs::os::set_mode(&blob, 0o644).unwrap();
    zero(&blob);

    d.restart();

    let found = d.ok(
        "gc",
        json!({"project": "demo", "dry_run": true, "verify": true}),
    );
    let problems = found["pack_check"]["problems"].to_string();
    assert!(
        problems.contains(&hex) && problems.contains("README.md"),
        "{found}"
    );
}

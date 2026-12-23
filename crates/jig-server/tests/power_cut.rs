//! What a power cut leaves behind: folder cards of zeros. Real `jigd`, real files.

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
fn a_project_that_cannot_recover_does_not_take_the_server_down() {
    let mut d = Daemon::launch();
    let project = synthetic_project(&[]);
    d.import("demo", project.path(), true);
    d.import("sano", project.path(), true);
    d.stop();
    // A card that cannot be read at all: not ours to move, so the project says why it is not served.
    std::fs::create_dir_all(d.home.path().join("projects/demo/folders/demo-07.json")).unwrap();

    d.restart();

    d.ok("log", json!({"project": "sano"}));
    d.err("log", json!({"project": "demo"}));
    let health = d.ok("health", json!({}))["problems"].to_string();
    assert!(health.contains("demo"), "{health}");
}

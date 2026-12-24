//! A folder without a template shares its blocks with the store: the contents of the tip keep a loose
//! copy to be cloned from, before and after `gc --repack`.

mod common;

use common::*;
use serde_json::{Value, json};

fn start(d: &Daemon, agent: &str) -> Value {
    d.ok(
        "start",
        json!({"project": "p", "task": agent, "agent": agent}),
    )
}

/// The `clone_mode` jigd reports where its home is: `copy` on a filesystem without reflinks (ext4).
fn mode(d: &Daemon) -> &'static str {
    let (from, to) = (d.home.path().join("probe"), d.home.path().join("probe-2"));
    std::fs::write(&from, "x").unwrap();
    let clones = jig_fs::clone_file(&from, &to).is_ok();
    let _ = std::fs::remove_file(&to);
    std::fs::remove_file(&from).unwrap();
    if clones { "clone" } else { "copy" }
}

#[test]
fn folders_without_a_template_clone_before_and_after_a_repack() {
    let d = Daemon::launch();
    let project = synthetic_project(&[]);
    d.import("p", project.path(), false);
    let mut text = "a line that every version keeps\n".repeat(200);
    for v in 0..5 {
        let (folder, path) = d.start("p", &format!("v{v}"), "ana");
        text.push_str(&format!("version {v}\n"));
        write(&path, "src/big.txt", &text);
        let landed = d.ok(
            "land",
            json!({"folder": folder, "agent": "ana", "motive": format!("v{v}")}),
        );
        assert_eq!(landed["landed"], true, "{landed}");
        d.ok("release", json!({"folder": folder, "agent": "ana"}));
    }
    // The released folder is reused, so each start below takes another agent and so another folder.
    start(&d, "uno");
    let second = start(&d, "dos");
    assert_eq!(second["clone_mode"], mode(&d), "{second}");

    let done = d.ok(
        "gc",
        json!({"project": "p", "grace_s": 0, "repack": true, "verify": true}),
    );
    assert_eq!(done["pack_check"]["problems"], json!([]), "{done}");
    let third = start(&d, "tres");
    assert_eq!(third["clone_mode"], mode(&d), "{third}");
    let folder = std::path::PathBuf::from(third["path"].as_str().unwrap());
    assert_eq!(read(&folder, "src/big.txt"), text);
}

/// Whether the store of the daemon has a loose file for `content`.
fn loose(d: &Daemon, content: &str) -> bool {
    fn walk(dir: &std::path::Path, tail: &std::path::Path) -> bool {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .any(|e| {
                let path = e.path();
                path.ends_with(tail) || (path.is_dir() && walk(&path, tail))
            })
    }
    let hex = jig_types::Hash::of(content.as_bytes()).to_hex();
    let tail = std::path::Path::new("blobs")
        .join(&hex[..2])
        .join(&hex[2..]);
    walk(d.home.path(), &tail)
}

/// A project whose contents are all in packs before its first folder (an uploaded history): where
/// folders share blocks, the first one writes the loose copies and the next ones clone them, until the
/// content leaves the tip; elsewhere the store stays packed.
#[test]
fn a_packed_project_gets_its_cache_with_the_first_folder_and_loses_it_with_the_tip() {
    let d = Daemon::launch();
    let project = synthetic_project(&[]);
    d.import("p", project.path(), false);
    let readme = "# Synthetic\n";
    let repack = json!({"project": "p", "grace_s": 0, "repack": true, "verify": true});
    d.ok("gc", repack.clone());
    assert!(!loose(&d, readme), "with no folder everything is packed");

    let cached = mode(&d) == "clone";
    assert_eq!(start(&d, "uno")["clone_mode"], mode(&d));
    assert_eq!(loose(&d, readme), cached);
    let second = start(&d, "dos");
    assert_eq!(second["clone_mode"], mode(&d), "{second}");

    let folder = second["folder"].as_str().unwrap();
    let path = std::path::PathBuf::from(second["path"].as_str().unwrap());
    assert_eq!(read(&path, "README.md"), readme);
    write(&path, "README.md", "# Changed\n");
    let landed = d.ok(
        "land",
        json!({"folder": folder, "agent": "dos", "motive": "readme"}),
    );
    assert_eq!(landed["landed"], true, "{landed}");
    let done = d.ok("gc", repack);
    assert_eq!(done["pack_check"]["problems"], json!([]), "{done}");
    let files = done["tip_cache"]["files"].as_u64().unwrap();
    assert_eq!(files > 0, cached, "{done}");
    assert!(
        !loose(&d, readme),
        "it left the tip: only the pack keeps it"
    );
    assert_eq!(loose(&d, "# Changed\n"), cached);
}

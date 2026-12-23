//! `leftovers`: what refused uploads leave behind is counted without naming it, and left there.

mod common;

use std::path::{Path, PathBuf};

use base64::Engine as _;
use common::{Daemon, synthetic_project, write};
use jig_types::Hash;
use serde_json::{Value, json};

fn blob(home: &Path, hash: &Hash) -> PathBuf {
    let hex = hash.to_hex();
    home.join("projects/demo/blobs")
        .join(&hex[..2])
        .join(&hex[2..])
}

fn put(path: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

fn of<'a>(result: &'a Value, project: &str) -> &'a Value {
    result["projects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["project"] == project)
        .unwrap_or_else(|| panic!("no {project} in {result}"))
}

#[test]
fn what_a_refused_upload_left_is_counted_and_left_there() {
    let d = Daemon::launch();
    let source = synthetic_project(&[]);
    d.import("demo", source.path(), true);
    let (folder, path) = d.start("demo", "uno", "a1");
    write(&path, "draft.txt", "only the draft has this\n");
    d.ok("photo", json!({"folder": folder, "agent": "a1"}));
    let home = d.home.path();
    let drafted = blob(home, &Hash::of(b"only the draft has this\n"));
    let landed = blob(home, &Hash::of(b"# Synthetic\n"));
    assert!(drafted.is_file() && landed.is_file());

    let orphan = Hash::of(b"nothing names me\n");
    put(&blob(home, &orphan), b"nothing names me\n");
    let sent = b"sent and never landed\n";
    let sent_hash = Hash::of(sent).to_hex();
    d.ok(
        "blob_put",
        json!({"project": "demo", "hash": sent_hash, "offset": 0, "last": true,
               "data": base64::engine::general_purpose::STANDARD.encode(sent)}),
    );
    let waiting = home.join("uploads/demo").join(&sent_hash);
    let owner = "a".repeat(32);
    let fresh = home
        .join("uploads/.new")
        .join(format!("{owner}.not.yet.{}", "b".repeat(64)));
    put(&fresh, b"bundle");
    let room = home
        .join("uploads/.history")
        .join(format!("{owner}.demo"))
        .join("c".repeat(64));
    put(&room, b"history");
    let all = [blob(home, &orphan), waiting, fresh, room];

    // What was just written may still be in use.
    let recent = d.ok("leftovers", json!({}));
    assert_eq!(recent["blobs"], 0, "{recent}");
    assert_eq!(recent["bundles"], 0, "{recent}");

    let counted = d.ok("leftovers", json!({"grace_s": 0}));
    assert_eq!(of(&counted, "demo")["blobs"], 1, "{counted}");
    assert_eq!(of(&counted, "demo")["blob_bytes"], 17);
    assert_eq!(of(&counted, "demo")["bundles"], 2);
    assert_eq!(of(&counted, "demo")["bundle_bytes"], sent.len() + 7);
    assert_eq!(of(&counted, "not.yet")["bundles"], 1);
    assert_eq!(counted["bundles"], 3);
    let said = counted.to_string();
    for name in [&orphan.to_hex()[2..], &sent_hash, &owner] {
        assert!(!said.contains(name), "a file is named: {said}");
    }
    assert!(all.iter().all(|p| p.is_file()), "counting changes nothing");

    // Asking again, even to delete, is still only a count.
    let again = d.ok("leftovers", json!({"grace_s": 0, "delete": true}));
    assert_eq!(
        (&again["blobs"], &again["bundles"]),
        (&json!(1), &json!(3)),
        "{again}"
    );
    assert!(all.iter().all(|p| p.is_file()), "nothing is ever removed");
    assert!(drafted.is_file() && landed.is_file());
}

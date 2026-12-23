//! A project that receives pushes stays receive-only: after `jigd` starts again and after a backup
//! is restored.

mod common;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use common::Daemon;
use jig_store::{BackupOptions, RestoreOptions, backup, manifest_record, restore};
use jig_types::{Entry, EntryKind, Hash, Manifest, RelPath};
use serde_json::{Value, json};

const ORIGIN: &str = "11111111-1111-4111-8111-111111111111";

/// A `jigd` with the project `p` made by a push of one change.
fn pushed() -> Daemon {
    let d = Daemon::launch();
    let content = b"uno\n";
    let mut tree = Manifest::new();
    tree.entries.insert(
        RelPath::new("a.txt").unwrap(),
        Entry {
            kind: EntryKind::File { executable: false },
            hash: Hash::of(content),
            size: content.len() as u64,
            mode: None,
        },
    );
    let record = manifest_record(&tree, None).unwrap();
    let ficha = json!({"n": 1, "parent": 0, "kind": {"type": "import"}, "date": 1_700_000_000_000u64,
        "agent": "ana", "model": null, "task": "tarea", "reason": "motivo", "links": [],
        "notes": null, "omitted": [], "declared_origin": {"project_id": ORIGIN, "check": null,
        "zones": [], "agent_test": null, "green": null},
        "manifest": record.hash.to_hex(), "manifest_record": STANDARD.encode(&record.bytes)});
    let fichas = format!("{ficha}\n").into_bytes();
    for bytes in [&content[..], &fichas] {
        d.ok(
            "history_put",
            json!({"project": "p", "new": true, "hash": Hash::of(bytes).to_hex(), "offset": 0,
                   "last": true, "data": STANDARD.encode(bytes)}),
        );
    }
    d.ok(
        "push_apply",
        json!({"project": "p", "new": true, "hash": Hash::of(&fichas).to_hex(),
               "linked_origin": ORIGIN, "expect_pushed_up_to": 0, "rules": "huella"}),
    );
    d
}

fn still_receive_only(d: &Daemon, when: &str) {
    let state: Value = d.ok("push_state", json!({"project": "p"}));
    assert_eq!(state["linked_origin"], ORIGIN, "{when}: {state}");
    assert_eq!(state["pushed_up_to"], 1, "{when}: {state}");
    let refused = d.err("start", json!({"project": "p", "task": "t", "agent": "a"}));
    assert!(
        refused.to_string().contains("linked_receive_only"),
        "{when}: {refused}"
    );
}

#[test]
fn a_linked_project_only_receives_after_a_restart() {
    let mut d = pushed();
    still_receive_only(&d, "before");
    d.stop();
    d.restart();
    still_receive_only(&d, "after the restart");
}

#[test]
fn a_linked_project_only_receives_after_backup_and_restore() {
    let mut d = pushed();
    d.stop();
    let kept = tempfile::tempdir().unwrap();
    let report = backup(d.home.path(), kept.path(), &BackupOptions::default()).unwrap();
    let home = tempfile::Builder::new().prefix("r").tempdir().unwrap();
    restore(&report.dir, home.path(), &RestoreOptions::default()).unwrap();
    d.home = home;
    d.restart();
    still_receive_only(&d, "after the restore");
}

//! `[intake]` limits on what uploads leave waiting: none enters while the disk is marked full, and
//! what one identity has waiting is bounded across its projects.

mod common;

use std::path::Path;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use common::Daemon;
use jig_types::Hash;
use serde_json::{Value, json};

fn configured(intake: &str) -> Daemon {
    let mut d = Daemon::launch();
    d.stop();
    std::fs::write(d.home.path().join("jigd.toml"), intake).unwrap();
    d.restart();
    d
}

fn bytes_below(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| match e.metadata() {
            Ok(m) if m.is_dir() => bytes_below(&e.path()),
            Ok(m) => m.len(),
            Err(_) => 0,
        })
        .sum()
}

fn put(d: &Daemon, op: &str, project: &str, content: &[u8]) -> Value {
    d.call(
        op,
        json!({"project": project, "hash": Hash::of(content).to_hex(), "offset": 0,
            "data": STANDARD.encode(content), "last": true}),
    )
}

#[test]
fn no_upload_enters_while_the_disk_is_marked_full() {
    let marks = tempfile::tempdir().unwrap();
    let mark = marks.path().join("lleno");
    let d = configured(&format!("[intake]\ndisk_full_file = {mark:?}\n"));
    d.ok("project_create", json!({"project": "p"}));
    let rooms = d.home.path().join("uploads");
    std::fs::write(&mark, "").unwrap();
    let before = bytes_below(&rooms);
    let hash = Hash::of(b"uno").to_hex();
    for reply in [
        put(&d, "history_put", "p", b"uno"),
        d.call(
            "history_put",
            json!({"project": "nuevo", "new": true, "hash": hash, "offset": 0,
                "data": STANDARD.encode(b"uno"), "last": true}),
        ),
        put(&d, "blob_put", "p", b"uno"),
        put(&d, "git_bundle_put", "p", b"uno"),
        d.call("history_missing", json!({"project": "p", "hashes": [hash]})),
        d.call("history_pack", json!({"project": "p", "data": ""})),
    ] {
        assert_eq!(reply["error"]["code"], "QuotaExceeded", "{reply}");
        assert_eq!(reply["error"]["details"]["reason"], "disk_full", "{reply}");
    }
    assert_eq!(bytes_below(&rooms), before);
    std::fs::remove_file(&mark).unwrap();
    let reply = put(&d, "history_put", "p", b"uno");
    assert_eq!(reply["ok"], true, "{reply}");
}

#[test]
fn what_waits_in_all_the_rooms_of_one_identity_is_bounded() {
    let d = configured("[intake]\nstaging_slack_mb = 1\nhistory_pending_per_identity_mb = 2\n");
    for name in ["a", "b", "c"] {
        d.ok("project_create", json!({"project": name}));
        d.ok(
            "project_quota",
            json!({"project": name, "quota_bytes": 100_000}),
        );
    }
    let content = |n: u8| vec![n; 900_000];
    for (name, n) in [("a", 1), ("b", 2)] {
        let reply = put(&d, "history_put", name, &content(n));
        assert_eq!(reply["ok"], true, "{name}: {reply}");
    }
    let reply = put(&d, "history_put", "c", &content(3));
    assert_eq!(reply["error"]["code"], "QuotaExceeded", "{reply}");
    assert_eq!(
        reply["error"]["details"]["reason"], "pending_uploads",
        "{reply}"
    );
}

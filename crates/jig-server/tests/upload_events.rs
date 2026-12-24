//! What a watcher of the server reads instead of asking on a clock: the start and the end of an
//! upload in the diary, and how far each diary reaches in `projects`.

mod common;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use common::*;
use serde_json::{Value, json};

fn daemon() -> Daemon {
    let d = Daemon::launch();
    let project = synthetic_project(&[]);
    d.import("p", project.path(), false);
    d
}

fn uploads(d: &Daemon) -> Vec<Value> {
    let page = d.ok("events", json!({"project": "p", "after": 0}));
    let all = page["events"].as_array().unwrap().iter();
    all.filter(|e| e["type"].as_str().unwrap().starts_with("upload_"))
        .cloned()
        .collect()
}

#[test]
fn an_upload_of_several_parts_says_when_it_starts_and_how_it_ends() {
    let d = daemon();
    let content = "a part of a content\n".repeat(100);
    let hash = jig_types::Hash::of(content.as_bytes()).to_hex();
    let part = |from: usize, to: usize| {
        json!({"project": "p", "hash": hash, "offset": from, "last": to == content.len(),
            "data": STANDARD.encode(&content.as_bytes()[from..to])})
    };
    d.ok("blob_put", part(0, 1000));
    let started = uploads(&d);
    assert_eq!(started.len(), 1, "{started:?}");
    assert_eq!(started[0]["type"], "upload_started");
    assert_eq!(started[0]["op"], "blob_put");
    assert!(started[0]["sub"].is_string(), "{started:?}");

    d.ok("blob_put", part(1000, content.len()));
    let all = uploads(&d);
    assert_eq!(all.len(), 2, "{all:?}");
    assert_eq!(all[1]["type"], "upload_ended");
    assert_eq!(all[1]["upload"], started[0]["upload"]);
    assert_eq!(all[1]["outcome"], "stored");
    assert_eq!(all[1]["bytes"], content.len());
}

#[test]
fn projects_says_how_far_each_diary_reaches_only_when_asked() {
    let d = daemon();
    // What a client of before asks, and all it gets.
    let plain = d.ok("projects", json!({}));
    let mut keys: Vec<&String> = plain.as_object().unwrap().keys().collect();
    keys.sort();
    assert_eq!(keys, ["ids", "origins", "projects", "public"]);

    let mark = || {
        let view = d.ok("projects", json!({"diaries": true}));
        view["diaries"]["p"]["principal"].clone()
    };
    let before = mark();
    d.start("p", "one", "ana");
    let after = mark();
    assert!(
        after["seq"].as_u64().unwrap() > before["seq"].as_u64().unwrap(),
        "{before} {after}"
    );
    let page = d.ok("events", json!({"project": "p", "after": 0}));
    let changed = (page["events"].as_array().unwrap().iter())
        .rfind(|e| e["type"] != "access" && e["type"] != "folder_photo")
        .unwrap();
    assert_eq!(after["seq"], changed["seq"]);
    assert!(!after["epoch"].as_str().unwrap().is_empty(), "{after}");
}

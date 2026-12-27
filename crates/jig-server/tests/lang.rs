//! What jig stores does not depend on the language of who asked: the hosting server reads the
//! suffixes it adds to a motive.

use jig_server::Server;
use serde_json::{Value, json};

#[test]
fn the_suffixes_added_to_a_motive_are_the_same_in_english() {
    let dirs = [(); 3].map(|()| tempfile::tempdir().unwrap());
    let [home, work, src] = &dirs;
    std::fs::write(src.path().join("a.txt"), "uno\n").unwrap();
    let server = Server::open_with(home.path(), work.path(), Default::default()).unwrap();
    let mut asked = 0;
    let mut ok = |op: &str, args: Value| -> Value {
        asked += 1;
        let reply = server.handle_value(
            json!({"id": format!("en{asked}"), "op": op, "args": args, "lang": "en"}),
        );
        assert_eq!(reply["ok"], true, "{op}: {reply}");
        reply["result"].clone()
    };
    ok("import", json!({"project": "p", "dir": src.path()}));
    ok(
        "trunk_create",
        json!({"project": "p", "name": "v1", "origin": "principal@1", "purpose": "m"}),
    );
    ok(
        "land",
        json!({"project": "p", "trunk": "v1", "motive": "fix", "agent": "a",
            "files": [{"path": "b.txt", "content": "b\n"}]}),
    );
    ok(
        "graft",
        json!({"project": "p", "source": "v1@2", "motive": "take", "agent": "a"}),
    );
    let grafted = ok("show", json!({"project": "p", "tx": 2}));
    assert_eq!(grafted["motive"], "take (injerto de v1@2)", "{grafted}");
    ok(
        "revert",
        json!({"project": "p", "tx": 2, "motive": "undo", "agent": "a"}),
    );
    let reverted = ok("show", json!({"project": "p", "tx": 3}));
    assert_eq!(reverted["motive"], "undo (revierte @2)", "{reverted}");
}

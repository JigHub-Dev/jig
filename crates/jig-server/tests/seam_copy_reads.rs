//! `[net.limits] copy_reads_per_identity` for a network layer outside this crate.

use jig_server::{CopyReadTurn, EngineConfig, Server};
use serde_json::{Value, json};

/// A `trunk_blobs` of a copy, as a transport sends it: the person goes in `caller.reads`.
fn blobs(server: &Server, id: &str, who: &str, how_many: usize) -> Value {
    server.handle_value(json!({"id": id, "op": "trunk_blobs",
        "args": {"project": "demo", "tx": 1, "hashes": vec!["0".repeat(64); how_many]},
        "caller": {"id": "hub", "act_as": [], "reads": who}}))
}

#[test]
fn a_person_is_capped_in_the_reads_of_a_copy() {
    let (home, work) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let cfg = EngineConfig::new(home.path().to_path_buf(), work.path().to_path_buf());
    let server = Server::open_hosting(cfg).unwrap();
    server.start();
    let made = server.handle_value(json!({"id": "seam-create", "op": "project_create",
        "args": {"project": "demo", "files": [{"path": "a.txt", "content": "uno\n"}]}}));
    assert_eq!(made["ok"], true, "{made}");
    server.set_copy_reads_per_identity(Some(1));

    let held: CopyReadTurn<'_> = server.copy_read("ana", false).unwrap();
    assert!(server.copy_read("ana", false).is_err());
    let refused = blobs(&server, "seam-1", "ana", 100);
    assert_eq!(refused["error"]["code"], "Busy", "{refused}");
    let other = blobs(&server, "seam-2", "bob", 100);
    assert_ne!(other["error"]["code"], "Busy", "{other}");
    let small = blobs(&server, "seam-3", "ana", 1);
    assert_ne!(
        small["error"]["code"], "Busy",
        "a sync is not capped: {small}"
    );

    drop(held);
    let after = blobs(&server, "seam-4", "ana", 100);
    assert_ne!(after["error"]["code"], "Busy", "{after}");
}

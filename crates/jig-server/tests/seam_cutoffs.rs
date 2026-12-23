//! `Server::token_cutoffs`, for a network layer outside this crate.

use std::sync::Arc;

use jig_server::{EngineConfig, Server};
use serde_json::{Value, json};

fn hosting(home: &tempfile::TempDir, work: &tempfile::TempDir) -> Arc<Server> {
    let cfg = EngineConfig::new(home.path().to_path_buf(), work.path().to_path_buf());
    let server = Server::open_hosting(cfg).unwrap();
    server.start();
    server
}

#[test]
fn what_token_revoke_refuses_is_seen_outside() {
    let (home, work) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let server = hosting(&home, &work);
    let cutoffs = server.token_cutoffs();
    assert!(!cutoffs.refuses("bot", 5));
    let done: Value = server.handle_value(json!({"id": "seam-revoke", "op": "token_revoke",
        "args": {"sub": "bot", "before": 10}}));
    assert_eq!(done["ok"], true, "{done}");
    assert!(cutoffs.refuses("bot", 5) && !cutoffs.refuses("bot", 10));
}

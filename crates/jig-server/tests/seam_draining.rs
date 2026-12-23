//! `Server::draining`, for a transport outside this crate.

use std::sync::Arc;

use jig_server::{EngineConfig, Server};

fn hosting(home: &tempfile::TempDir, work: &tempfile::TempDir) -> Arc<Server> {
    let cfg = EngineConfig::new(home.path().to_path_buf(), work.path().to_path_buf());
    let server = Server::open_hosting(cfg).unwrap();
    server.start();
    server
}

#[test]
fn a_server_says_when_it_is_stopping() {
    let (home, work) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let server = hosting(&home, &work);
    assert!(!server.draining());
    server.drain(std::time::Duration::from_secs(5));
    assert!(server.draining());
}

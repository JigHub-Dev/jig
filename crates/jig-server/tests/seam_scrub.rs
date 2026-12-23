//! `error_value`, `Server::scrub_kept` and `Server::scrub_result`, for a transport outside this crate.

use std::sync::Arc;

use jig_server::{EngineConfig, Server, error_value};
use jig_types::JigError;
use serde_json::json;

fn hosting(home: &tempfile::TempDir, work: &tempfile::TempDir) -> Arc<Server> {
    let cfg = EngineConfig::new(home.path().to_path_buf(), work.path().to_path_buf());
    let server = Server::open_hosting(cfg).unwrap();
    server.start();
    server
}

#[test]
fn a_path_the_engine_marked_does_not_leave() {
    let (home, work) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let server = hosting(&home, &work);
    let file = home.path().join("x");
    let file_text = file.display().to_string();
    let error = JigError::not_found(format!("{file_text} no está")).server_path(&file);
    let mut kept = json!({"items": [error_value(&error)]});
    server.scrub_kept(&mut kept);
    assert_eq!(kept["items"][0]["message"], "<home>/x no está", "{kept}");

    let mut result = json!({"warnings": [format!("queda {file_text}")]});
    server.scrub_result("project_delete", &mut result);
    assert_eq!(result["warnings"][0], "queda <home>/x", "{result}");
}

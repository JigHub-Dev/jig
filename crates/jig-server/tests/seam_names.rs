//! `Server::canonical_*`, for a transport outside this crate.

use std::sync::Arc;

use jig_server::{EngineConfig, Server};
use serde_json::{Value, json};

fn hosting(home: &tempfile::TempDir, work: &tempfile::TempDir) -> Arc<Server> {
    let cfg = EngineConfig::new(home.path().to_path_buf(), work.path().to_path_buf());
    let server = Server::open_hosting(cfg).unwrap();
    server.start();
    server
}

fn create(server: &Server, project: &str, files: Value) {
    let made = server.handle_value(json!({"id": "seam-create", "op": "project_create",
        "args": {"project": project, "files": files}}));
    assert_eq!(made["ok"], true, "{made}");
}

#[test]
fn a_project_is_written_as_it_is_stored() {
    let (home, work) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let server = hosting(&home, &work);
    create(
        &server,
        "Demo",
        json!([{"path": "a.txt", "content": "uno\n"}]),
    );

    let mut args = json!({"project": "demo"});
    server.canonical_project(&mut args);
    assert_eq!(args["project"], "Demo");

    let mut params = [("project".to_string(), "DEMO".to_string())];
    server.canonical_params(&mut params);
    assert_eq!(params[0].1, "Demo");

    let mut scopes = [
        "project:demo:read".to_string(),
        "project:new:land".to_string(),
    ];
    server.canonical_scopes(&mut scopes, Some("New"));
    assert_eq!(scopes, ["project:Demo:read", "project:New:land"]);
}

#[test]
fn an_outside_transport_can_keep_the_name_as_typed_for_who_may_not_know_it() {
    let (home, work) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let server = hosting(&home, &work);
    create(
        &server,
        "Demo",
        json!([{"path": "a.txt", "content": "uno\n"}]),
    );

    for (may, stored) in [(false, "demo"), (true, "Demo")] {
        let mut args = json!({"project": "demo"});
        server.canonical_project_for(&mut args, |p| may && p == "Demo");
        assert_eq!(args["project"], stored);
        let mut params = [("project".to_string(), "demo".to_string())];
        server.canonical_params_for(&mut params, |p| may && p == "Demo");
        assert_eq!(params[0].1, stored);
    }
}

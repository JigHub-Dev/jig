//! `Project::hidden` and `Hidden`, for a transport outside this crate.

use std::sync::Arc;

use jig_server::Hidden;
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
fn the_private_paths_of_a_project() {
    let (home, work) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let server = hosting(&home, &work);
    create(
        &server,
        "demo",
        json!([
            {"path": "jig.toml", "content": "[export]\nprivate = [\"secreto/**\"]\n"},
            {"path": "secreto/a.txt", "content": "uno\n"},
        ]),
    );
    let hidden: Hidden = server.project("demo").unwrap().hidden(&[]).unwrap();
    assert!(!hidden.is_empty());
    assert!(hidden.hides("secreto/a.txt") && !hidden.hides("jig.toml"));
}

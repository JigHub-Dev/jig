//! `server_exec` at birth: off under `Server::open_hosting`, and on a plain `jigd` as in 302 (on
//! over the local socket, off over the network).

use std::sync::Arc;

use jig_server::{EngineConfig, Server};
use serde_json::{Value, json};

fn call(server: &Server, id: usize, op: &str, args: Value) -> Value {
    server.handle_value(json!({"id": format!("seam-{id}"), "op": op, "args": args}))
}

fn hosting(home: &tempfile::TempDir, work: &tempfile::TempDir) -> Arc<Server> {
    let cfg = EngineConfig::new(home.path().to_path_buf(), work.path().to_path_buf());
    let server = Server::open_hosting(cfg).unwrap();
    server.start();
    server
}

fn born(server: &Server, home: &tempfile::TempDir, op: &str, args: Value, name: &str) -> bool {
    let made = call(server, 0, op, args);
    assert_eq!(made["ok"], true, "{made}");
    let dir = home.path().join("projects").join(name);
    jig_store::read_server_exec(&dir).unwrap()
}

fn births(server: &Server, home: &tempfile::TempDir) -> [bool; 3] {
    let files = json!([{"path": "a.txt", "content": "uno\n"}]);
    [
        born(
            server,
            home,
            "project_create",
            json!({"project": "local", "files": files}),
            "local",
        ),
        born(
            server,
            home,
            "project_create",
            json!({"project": "red", "files": files, "over_network": true}),
            "red",
        ),
        born(
            server,
            home,
            "project_copy",
            json!({"project": "local", "as": "copia"}),
            "copia",
        ),
    ]
}

#[test]
fn a_hosting_server_allows_nothing_at_birth() {
    let (home, work) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let server = hosting(&home, &work);
    assert_eq!(births(&server, &home), [false, false, false]);
}

#[test]
fn a_plain_jigd_is_as_in_302() {
    let (home, work) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let server = Arc::new(Server::open(home.path(), work.path()).unwrap());
    server.start();
    assert_eq!(births(&server, &home), [true, false, true]);
}

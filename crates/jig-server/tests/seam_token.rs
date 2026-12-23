//! `jig_server::with_token`, for a transport outside this crate.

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

#[test]
fn a_write_is_cut_once_the_token_is_no_longer_good() {
    let (home, work) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let server = hosting(&home, &work);
    let file = json!([{"path": "a.txt", "content": "uno\n"}]);
    let made = call(
        &server,
        0,
        "project_create",
        json!({"project": "demo", "files": file}),
    );
    assert_eq!(made["ok"], true, "{made}");

    let land = |content: &str| {
        json!({"project": "demo", "motive": "cambio",
               "files": [{"path": "a.txt", "content": content}]})
    };
    let refused = jig_server::with_token(
        || Some("token_revoked"),
        || call(&server, 1, "land", land("dos\n")),
    );
    assert_eq!(refused["ok"], false, "{refused}");
    assert_eq!(
        refused["error"]["details"]["reason"], "token_revoked",
        "{refused}"
    );

    let good = jig_server::with_token(|| None, || call(&server, 2, "land", land("tres\n")));
    assert_eq!(good["ok"], true, "{good}");
}

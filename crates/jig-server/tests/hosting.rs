//! A server opened with `Server::open_hosting` makes no working folder and runs no command of any
//! project, whatever its policy and the project say. What it may launch of its own, `git` and `df`,
//! is checked in the sources by `boundary.rs`.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use jig_server::{EngineConfig, OPERATIONS, Server};
use serde_json::{Value, json};

fn call(server: &Arc<Server>, id: usize, op: &str, args: Value) -> Value {
    server.handle_value(json!({"id": format!("hosting-{id}"), "op": op, "args": args}))
}

/// Every command of the project appends its name to `witness`.
fn jig_toml(witness: &Path) -> String {
    let w = witness.display();
    format!(
        r#"[commands]
check = "echo check >> {w}"
relocate = "echo relocate >> {w}"
setup = "echo setup >> {w}"

[resolver]
enabled = true
command = "echo resolver >> {w}"
sandbox = false

[verify]
enabled = true
mode = "idle"
idle_load_below = 1000.0
busy_when = "echo busy_when >> {w}; false"
command = "echo verify >> {w}"
"#
    )
}

/// Files, and anything that looks like a folder of the project, under `dir`.
fn made_in(dir: &Path) -> Vec<String> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !entry.path().is_dir() || name.starts_with("demo-") {
            found.push(name);
        } else {
            found.extend(made_in(&entry.path()));
        }
    }
    found
}

#[test]
fn a_hosting_server_makes_no_folder_and_runs_no_project_command() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let out = tempfile::tempdir().unwrap();
    let witness = out.path().join("testigo");
    let mut config = EngineConfig::new(home.path().to_path_buf(), work.path().to_path_buf());
    // What the policy says is overruled.
    config.policy.host_only = false;
    let server = Server::open_hosting(config).unwrap();
    assert!(server.hosts_only());
    server.start();

    let made = call(
        &server,
        0,
        "project_create",
        json!({"project": "demo", "files": [
            {"path": "jig.toml", "content": jig_toml(&witness)},
            {"path": "a.txt", "content": "uno\n"},
        ]}),
    );
    assert_eq!(made["ok"], true, "{made}");
    let landed = call(
        &server,
        1,
        "land",
        json!({"project": "demo", "motive": "cambio",
               "files": [{"path": "a.txt", "content": "dos\n"}]}),
    );
    assert_eq!(landed["ok"], true, "{landed}");

    for (n, (op, args)) in [
        (
            "start",
            json!({"project": "demo", "task": "t", "agent": "a"}),
        ),
        ("import", json!({"project": "otro", "dir": out.path()})),
        ("land", json!({"folder": "demo-01", "motive": "x"})),
    ]
    .into_iter()
    .enumerate()
    {
        let refused = call(&server, 10 + n, op, args);
        assert_eq!(
            refused["error"]["details"]["reason"], "no_folders",
            "{op}: {refused}"
        );
    }

    // Every operation, `project_delete` last so the others find the project.
    let mut ops: Vec<&str> = OPERATIONS.to_vec();
    ops.sort_by_key(|op| *op == "project_delete");
    for (n, op) in ops.into_iter().enumerate() {
        call(&server, 100 + n, op, json!({"project": "demo"}));
    }
    std::thread::sleep(Duration::from_secs(3));

    assert!(!witness.exists(), "a command of the project ran");
    assert_eq!(made_in(work.path()), Vec::<String>::new());
    server.shutdown();
}

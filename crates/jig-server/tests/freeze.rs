//! Freeze windows: `jigd` keeps them and no write gets through, also over the socket.

mod common;

use common::*;
use serde_json::{Value, json};

fn setup() -> (Daemon, tempfile::TempDir) {
    let d = Daemon::launch();
    let source = tempfile::tempdir().unwrap();
    write(source.path(), "a.txt", "a\n");
    d.ok(
        "import",
        json!({"project": "demo", "dir": source.path().to_string_lossy()}),
    );
    (d, source)
}

/// A window from now to in an hour.
fn window(extra: Value) -> Value {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let mut args = json!({"project": "demo", "until_ms": now + 3_600_000});
    args.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    args
}

#[test]
fn a_frozen_trunk_takes_no_land_until_the_window_is_removed() {
    let (d, _source) = setup();
    let capabilities = d.ok("ping", json!({}))["capabilities"].clone();
    assert!(
        capabilities
            .as_array()
            .unwrap()
            .contains(&json!("freeze_windows")),
        "{capabilities}"
    );
    let (folder, dir) = d.start("demo", "tarea", "a1");
    write(&dir, "b.txt", "b\n");
    let set = d.ok(
        "freeze_set",
        window(json!({"trunk": "principal", "reason": "corte"})),
    );
    let id = set["freeze"]["id"].clone();
    let error = d.err("land", json!({"folder": folder, "motive": "m"}));
    assert_eq!(error["code"], "Forbidden", "{error}");
    assert_eq!(error["details"]["reason"], "frozen", "{error}");
    assert_eq!(error["details"]["trunk"], "principal");
    assert_eq!(error["details"]["freeze"], id);
    assert_eq!(d.tip("demo"), 1);
    let listed = d.ok("freezes", json!({"project": "demo"}));
    assert_eq!(listed["freezes"][0]["id"], id, "{listed}");
    d.ok("freeze_remove", json!({"project": "demo", "id": id}));
    d.ok("land", json!({"folder": folder, "motive": "m"}));
    assert_eq!(d.tip("demo"), 2);
}

#[test]
fn an_exempt_identity_and_another_trunk_get_through() {
    let (d, _source) = setup();
    // The answer says who the socket's caller is.
    let probe = d.ok("freeze_set", window(json!({})));
    let me = probe["freeze"]["by"].clone();
    d.ok(
        "freeze_remove",
        json!({"project": "demo", "id": probe["freeze"]["id"]}),
    );
    d.ok(
        "trunk_create",
        json!({"project": "demo", "name": "v1", "from": "principal@1", "purpose": "congelar"}),
    );
    let only_v1 = d.ok("freeze_set", window(json!({"trunk": "v1"})));
    let (folder, dir) = d.start("demo", "tarea", "a1");
    write(&dir, "b.txt", "b\n");
    d.ok("land", json!({"folder": folder, "motive": "m"}));
    d.ok(
        "freeze_remove",
        json!({"project": "demo", "id": only_v1["freeze"]["id"]}),
    );
    d.ok("freeze_set", window(json!({"exempt": [me]})));
    write(&dir, "c.txt", "c\n");
    d.ok("land", json!({"folder": folder, "motive": "exceptuado"}));
    assert_eq!(d.tip("demo"), 3);
}

#[test]
fn a_project_window_leaves_out_the_trunks_its_except_patterns_match() {
    let (d, _source) = setup();
    let capabilities = d.ok("ping", json!({}))["capabilities"].clone();
    assert!(
        capabilities
            .as_array()
            .unwrap()
            .contains(&json!("freeze_except")),
        "{capabilities}"
    );
    let (folder, dir) = d.start("demo", "tarea", "a1");
    write(&dir, "b.txt", "b\n");
    d.ok("land", json!({"folder": folder, "motive": "m"}));
    for name in ["v1", "propuesta/x"] {
        d.ok(
            "trunk_create",
            json!({"project": "demo", "name": name, "from": "principal@2", "purpose": "congelar"}),
        );
    }
    d.err(
        "freeze_set",
        window(json!({"trunk": "v1", "except": ["propuesta/*"]})),
    );
    d.err("freeze_set", window(json!({"except": ["Propuesta/*"]})));
    d.ok("freeze_set", window(json!({"except": ["propuesta/*"]})));
    let listed = d.ok("freezes", json!({"project": "demo"}));
    assert_eq!(listed["freezes"][0]["except"], json!(["propuesta/*"]));
    let land = |trunk: &str| json!({"project": "demo", "trunk": trunk, "motive": "m", "files": [{"path": "n.txt", "content": "n\n"}]});
    for trunk in ["principal", "v1"] {
        let error = d.err("land", land(trunk));
        assert_eq!(error["details"]["reason"], "frozen", "{error}");
        assert_eq!(error["details"]["trunk"], trunk);
    }
    let error = d.err("revert", json!({"project": "demo", "tx": 2, "motive": "r"}));
    assert_eq!(error["details"]["reason"], "frozen", "{error}");
    d.ok("land", land("propuesta/x"));
}

#[test]
fn a_frozen_project_refuses_graft_and_revert_but_not_their_previews() {
    let (d, _source) = setup();
    let (folder, dir) = d.start("demo", "tarea", "a1");
    write(&dir, "b.txt", "b\n");
    d.ok("land", json!({"folder": folder, "motive": "m"}));
    d.ok(
        "trunk_create",
        json!({"project": "demo", "name": "v1", "from": "principal@2", "purpose": "injerto"}),
    );
    d.ok(
        "land",
        json!({"project": "demo", "trunk": "v1", "motive": "en v1", "files": [{"path": "v.txt", "content": "v\n"}]}),
    );
    d.ok("freeze_set", window(json!({})));
    let revert = |dry: bool| json!({"project": "demo", "tx": 2, "motive": "r", "dry_run": dry});
    d.ok("revert", revert(true));
    let error = d.err("revert", revert(false));
    assert_eq!(error["details"]["reason"], "frozen", "{error}");
    let error = d.err(
        "graft",
        json!({"project": "demo", "source": "v1@2", "motive": "g"}),
    );
    assert_eq!(error["details"]["reason"], "frozen", "{error}");
    assert_eq!(d.tip("demo"), 2);
}

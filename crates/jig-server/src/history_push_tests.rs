use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use jig_store::manifest_record;
use jig_types::{Entry, EntryKind, Hash, Manifest, RelPath};
use serde_json::{Value, json};

use crate::gitupload::{Fixture, fixture};

const ORIGIN: &str = "11111111-1111-4111-8111-111111111111";

fn put(fx: &Fixture, bytes: &[u8]) -> String {
    let hash = Hash::of(bytes).to_hex();
    fx.ok(
        "history_put",
        json!({"project": "p", "new": false, "hash": hash, "offset": 0, "last": true,
               "data": STANDARD.encode(bytes)}),
    );
    hash
}

#[test]
fn a_push_replaces_the_first_change_of_a_project_just_created_and_shows_what_was_omitted() {
    let fx = fixture();
    fx.ok("project_create", json!({"project": "p"}));
    let content = b"uno\n";
    let mut tree = Manifest::new();
    tree.entries.insert(
        RelPath::new("a.txt").unwrap(),
        Entry {
            kind: EntryKind::File { executable: false },
            hash: Hash::of(content),
            size: content.len() as u64,
            mode: None,
        },
    );
    let record = manifest_record(&tree, None).unwrap();
    let origin = json!({"project_id": ORIGIN, "check": null, "zones": [], "agent_test": true,
                        "green": "full"});
    let ficha = json!({"n": 1, "parent": 0, "kind": {"type": "import"}, "date": 1_700_000_000_000u64,
        "agent": "ana", "model": "m", "task": "tarea", "reason": null, "links": [], "notes": null,
        "omitted": ["reason", "notes"], "declared_origin": origin,
        "manifest": record.hash.to_hex(), "manifest_record": STANDARD.encode(&record.bytes)});
    put(&fx, content);
    let hash = put(&fx, format!("{ficha}\n").as_bytes());
    let done = fx.ok(
        "push_apply",
        json!({"project": "p", "new": false, "replace_initial": true, "hash": hash,
               "linked_origin": ORIGIN, "expect_pushed_up_to": 0, "rules": "huella"}),
    );
    assert_eq!(done["pushed_up_to"], 1, "{done}");
    let shown: Value = fx.ok("show", json!({"project": "p", "tx": 1}));
    // The whole answer, as a caller reads it: `omitted` beside `declared_origin`, not inside.
    let expected: Value = serde_json::from_str(r#"{"agent":"ana","agent_says":{"agent":"ana","author":null,"claimed":null,"links":[],"motive":"motivo no publicado","notes":{"bytes":17,"hash":"d5d153472b58cf8b96e6b4aef442645b7641ef71dcace7d9c1d7455a555ca914","text":"nota no publicada"},"notes_redacted":null,"responsible":null,"task":"tarea"},"batch_id":null,"changes":[{"op":"add","path":"a.txt","size":4}],"claimed":null,"declared_origin":{"agent_test":true,"check":null,"green":"full","project_id":"11111111-1111-4111-8111-111111111111","zones":[]},"files":1,"folder":null,"git_commit":null,"git_exported":false,"has_notes":true,"human":null,"kind":{"type":"import"},"links":{"in":[],"out":[]},"manifest":"50dc0947d0e5fb170c5b94c99d23530cc8eedae512d46b3eb77056fcc73155b0","markers":[],"merged_by":null,"model":"m","motive":"motivo no publicado","omitted":["reason","notes"],"parent":0,"post_notes":[],"responsible":null,"server_saw":{"agent_test":null,"approval":null,"approved_by":null,"batch_id":null,"batch_size":0,"born_from":null,"check":null,"grafted_from":null,"grafted_to":[],"merged_by":null,"origin":null,"repair":null,"resolver":null,"reverted_by":null,"truncated":null,"verified":null,"warnings":[],"zones":[]},"task":"tarea","time_unix_ms":1700000000000,"trunk":"principal","tx":1,"verification":null}"#).unwrap();
    assert_eq!(shown, expected, "{shown}");
    let logged = fx.ok("log", json!({"project": "p"}));
    let first = &logged["records"][0];
    for field in ["declared_origin", "omitted"] {
        assert_eq!(first[field], expected[field], "{logged}");
    }
}

/// Pushes `@n` of the origin, which adds `n.txt`, over the `n - 1` before it.
fn push_nth(fx: &Fixture, project: &str, new: bool, n: u64, send_content: bool) -> Value {
    let put = |bytes: &[u8]| {
        let hash = Hash::of(bytes).to_hex();
        fx.ok(
            "history_put",
            json!({"project": project, "new": new, "hash": hash, "offset": 0, "last": true,
                   "data": STANDARD.encode(bytes)}),
        );
        hash
    };
    let mut tree = Manifest::new();
    for at in 1..=n {
        let content = format!("{project} {at}\n");
        tree.entries.insert(
            RelPath::new(&format!("{at}.txt")).unwrap(),
            Entry {
                kind: EntryKind::File { executable: false },
                hash: Hash::of(content.as_bytes()),
                size: content.len() as u64,
                mode: None,
            },
        );
        if at == n && send_content {
            put(content.as_bytes());
        }
    }
    let record = manifest_record(&tree, None).unwrap();
    let origin = json!({"project_id": ORIGIN, "check": null, "zones": [], "agent_test": true,
                        "green": "full"});
    let ficha = json!({"n": n, "parent": n - 1, "kind": {"type": "import"},
        "date": 1_700_000_000_000u64, "agent": "ana", "model": "m", "task": "tarea",
        "reason": null, "links": [], "notes": null, "omitted": ["reason"], "declared_origin": origin,
        "manifest": record.hash.to_hex(), "manifest_record": STANDARD.encode(&record.bytes)});
    let hash = put(format!("{ficha}\n").as_bytes());
    fx.call(
        "push_apply",
        json!({"project": project, "new": new, "replace_initial": !new && n == 1, "hash": hash,
               "linked_origin": ORIGIN, "expect_pushed_up_to": n - 1, "rules": "huella"}),
    )
}

fn runs_commands(fx: &Fixture, project: &str) -> bool {
    let project = fx.server.project(project).unwrap();
    jig_store::read_server_exec(&super::dir_of(&project)) == Some(true)
}

/// With no notes and no links, what the origin declared is all there is of the card: it has to be
/// in the log, not only in memory.
#[test]
fn a_pushed_change_with_no_notes_or_links_keeps_what_the_origin_declared() {
    let mut fx = fixture();
    fx.ok("project_create", json!({"project": "p"}));
    let first = push_nth(&fx, "p", false, 1, true);
    assert_eq!(first["ok"], true, "{first}");
    fx.restart();
    let shown = fx.ok("show", json!({"project": "p", "tx": 1}));
    assert_eq!(shown["declared_origin"]["project_id"], ORIGIN, "{shown}");
    assert_eq!(shown["declared_origin"]["green"], "full", "{shown}");
    assert_eq!(shown["omitted"], json!(["reason"]), "{shown}");
}

/// The fixture only hosts, as a jigd with `host_only` does.
#[test]
fn the_first_push_to_a_new_project_enters_and_leaves_server_exec_off() {
    let fx = fixture();
    fx.ok("project_create", json!({"project": "p"}));
    assert!(runs_commands(&fx, "p"));
    let first = push_nth(&fx, "p", false, 1, true);
    assert_eq!(first["result"]["server_exec_disabled"], true, "{first}");
    assert!(!runs_commands(&fx, "p"));
}

#[test]
fn a_linked_project_still_only_receives_after_a_restart() {
    let mut fx = fixture();
    fx.ok("project_create", json!({"project": "p"}));
    let first = push_nth(&fx, "p", false, 1, true);
    assert_eq!(first["ok"], true, "{first}");
    fx.restart();
    let reply = fx.call(
        "trunk_create",
        json!({"project": "p", "name": "otro", "purpose": "probar"}),
    );
    assert_eq!(
        reply["error"]["details"]["reason"], "linked_receive_only",
        "{reply}"
    );
}

#[test]
fn a_push_to_one_project_changes_nothing_in_another() {
    let fx = fixture();
    fx.ok("project_create", json!({"project": "a"}));
    fx.ok("project_create", json!({"project": "b"}));
    let state = |fx: &Fixture| {
        let tip = fx.server.project("b").unwrap().store.tip();
        (
            fx.ok("push_state", json!({"project": "b"})),
            runs_commands(fx, "b"),
            tip,
        )
    };
    let before = state(&fx);
    let done = push_nth(&fx, "a", false, 1, true);
    assert_eq!(done["ok"], true, "{done}");
    let created = push_nth(&fx, "c", true, 1, true);
    assert_eq!(created["result"]["server_exec_disabled"], true, "{created}");
    assert!(!runs_commands(&fx, "c"));
    assert_eq!(state(&fx), before);
    // It takes changes of its own still.
    fx.ok(
        "trunk_create",
        json!({"project": "b", "name": "otro", "purpose": "probar"}),
    );
}

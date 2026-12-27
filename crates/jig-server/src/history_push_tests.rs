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
    let expected: Value = serde_json::from_str(r#"{"agent":"ana","agent_says":{"agent":"ana","author":null,"claimed":null,"links":[],"motive":"motivo no publicado","notes":{"bytes":17,"hash":"d5d153472b58cf8b96e6b4aef442645b7641ef71dcace7d9c1d7455a555ca914","text":"nota no publicada"},"notes_redacted":null,"responsible":null,"task":"tarea"},"batch_id":null,"changes":[{"hash":"5ab4aaa6200f3e0c1edda17af52a58e24e012fa1d136631b0cfb9fd331f68ce1","op":"add","path":"a.txt","size":4}],"claimed":null,"declared_origin":{"agent_test":true,"check":null,"green":"full","project_id":"11111111-1111-4111-8111-111111111111","zones":[]},"files":1,"folder":null,"git_commit":null,"git_exported":false,"has_notes":true,"human":null,"kind":{"type":"import"},"links":{"in":[],"out":[]},"manifest":"50dc0947d0e5fb170c5b94c99d23530cc8eedae512d46b3eb77056fcc73155b0","markers":[],"merged_by":null,"model":"m","motive":"motivo no publicado","omitted":["reason","notes"],"parent":0,"post_notes":[],"responsible":null,"server_saw":{"agent_test":null,"approval":null,"approved_by":null,"batch_id":null,"batch_size":0,"born_from":null,"check":null,"grafted_from":null,"grafted_to":[],"merged_by":null,"origin":null,"repair":null,"resolver":null,"reverted_by":null,"truncated":null,"verified":null,"warnings":[],"zones":[]},"task":"tarea","time_unix_ms":1700000000000,"trunk":"principal","tx":1,"verification":null}"#).unwrap();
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

/// The tree with `files`, each one holding its own name.
fn tree_of(files: &[&str]) -> Manifest {
    let mut tree = Manifest::new();
    for name in files {
        tree.entries.insert(
            RelPath::new(name).unwrap(),
            Entry {
                kind: EntryKind::File { executable: false },
                hash: Hash::of(name.as_bytes()),
                size: name.len() as u64,
                mode: None,
            },
        );
    }
    tree
}

/// The ficha of `@n`, whose tree is `tree`.
fn ficha_of(n: u64, kind: Value, links: Value, tree: &Manifest) -> Value {
    let record = manifest_record(tree, None).unwrap();
    json!({"n": n, "parent": n - 1, "kind": kind, "date": 1_700_000_000_000u64, "agent": "ana",
        "model": null, "task": "tarea", "reason": "motivo", "links": links, "notes": null,
        "omitted": [], "declared_origin": null, "manifest": record.hash.to_hex(),
        "manifest_record": STANDARD.encode(&record.bytes)})
}

/// Pushes `fichas` after `after`, with the contents `a`, `b` and `c`.
fn push_all(fx: &Fixture, project: &str, new: bool, after: u64, fichas: &[Value]) -> Value {
    let put = |bytes: &[u8]| {
        let hash = Hash::of(bytes).to_hex();
        fx.ok(
            "history_put",
            json!({"project": project, "new": new, "hash": hash, "offset": 0, "last": true,
                   "data": STANDARD.encode(bytes)}),
        );
        hash
    };
    for content in ["a", "b", "c"] {
        put(content.as_bytes());
    }
    let text: String = fichas.iter().map(|f| format!("{f}\n")).collect();
    let hash = put(text.as_bytes());
    fx.call(
        "push_apply",
        json!({"project": project, "new": new, "replace_initial": !new && after == 0,
               "hash": hash, "linked_origin": ORIGIN, "expect_pushed_up_to": after,
               "rules": "huella"}),
    )
}

/// A change may revert, or link to, one that enters in the same push.
#[test]
fn a_revert_may_name_a_change_of_its_own_push() {
    let fx = fixture();
    fx.ok("project_create", json!({"project": "p"}));
    let land = json!({"type": "land"});
    let revert = |of: u64| json!({"type": "revert", "of": of});
    let link = |to: u64| json!([{"kind": "fixes", "to": to}]);
    let first = [
        ficha_of(1, json!({"type": "import"}), json!([]), &tree_of(&["a"])),
        ficha_of(2, land.clone(), json!([]), &tree_of(&["a", "b"])),
        ficha_of(3, revert(2), link(2), &tree_of(&["a"])),
    ];
    // Over a project just created (`@1` is replaced), and into one the push creates.
    for (project, new) in [("p", false), ("nuevo", true)] {
        let done = push_all(&fx, project, new, 0, &first);
        assert_eq!(done["ok"], true, "{done}");
    }
    // Over what is linked already, with a revert of a revert.
    let next = [
        ficha_of(4, land, json!([]), &tree_of(&["a", "c"])),
        ficha_of(5, revert(4), link(4), &tree_of(&["a"])),
        ficha_of(6, revert(5), link(1), &tree_of(&["a", "c"])),
    ];
    let done = push_all(&fx, "p", false, 3, &next);
    assert_eq!(done["ok"], true, "{done}");
    let shown = fx.ok("show", json!({"project": "p", "tx": 5}));
    assert_eq!(shown["kind"], revert(4), "{shown}");
}

/// What is wrong with a manifest says in which change, why and, when there is one, at which path.
#[test]
fn a_manifest_mismatch_says_the_change_the_reason_and_the_path() {
    let fx = fixture();
    fx.ok("project_create", json!({"project": "p"}));
    let kind = json!({"type": "import"});
    let mut other = ficha_of(1, kind.clone(), json!([]), &tree_of(&["a"]));
    other["manifest"] = json!(tree_of(&["b"]).hash().to_hex());
    let done = push_all(&fx, "p", false, 0, &[other]);
    let details = &done["error"]["details"];
    assert_eq!(details["reason"], "manifest_mismatch", "{done}");
    assert_eq!(details["tx"], 1, "{done}");
    assert!(
        details["cause"].as_str().is_some_and(|c| !c.is_empty()),
        "{done}"
    );

    let mut tree = tree_of(&["a"]);
    for entry in tree.entries.values_mut() {
        entry.size = 9;
    }
    let done = push_all(&fx, "p", false, 0, &[ficha_of(1, kind, json!([]), &tree)]);
    let details = &done["error"]["details"];
    assert_eq!(details["reason"], "manifest_mismatch", "{done}");
    assert_eq!(details["tx"], 1, "{done}");
    assert_eq!(details["path"], "a", "{done}");
}

#[test]
fn an_unlinked_project_takes_changes_and_no_push_also_after_a_restart_and_a_restore() {
    let mut fx = fixture();
    fx.ok("project_create", json!({"project": "p"}));
    assert_eq!(push_nth(&fx, "p", false, 1, true)["ok"], true);
    let land = json!({"project": "p", "motive": "propio", "agent": "a",
                      "files": [{"path": "mio.txt", "content": "mio\n"}]});
    let refused = fx.call("land", land.clone());
    assert_eq!(
        refused["error"]["details"]["reason"], "linked_receive_only",
        "{refused}"
    );
    let unasked = fx.call("push_unlink", json!({"project": "p"}));
    assert_eq!(
        unasked["error"]["details"]["reason"], "confirm_required",
        "{unasked}"
    );

    let ask = json!({"project": "p", "confirm": "p"});
    let done = fx.ok("push_unlink", ask.clone());
    assert_eq!(
        (&done["tip"], &done["last_origin_tx"]),
        (&json!(1), &json!(1)),
        "{done}"
    );
    assert_eq!(fx.ok("push_unlink", ask), done);
    assert!(!runs_commands(&fx, "p"));

    fx.restart();
    assert_eq!(fx.ok("land", land)["tx"], 2);
    let pushed = push_nth(&fx, "p", false, 2, true);
    assert_eq!(pushed["error"]["details"]["reason"], "unlinked", "{pushed}");
    assert_eq!(
        fx.ok("push_state", json!({"project": "p"}))["unlinked"],
        true
    );

    let kept = fx.ok("push_state", json!({"project": "p"}));
    let out = tempfile::tempdir().unwrap();
    let project = fx.server.project("p").unwrap();
    let report = jig_store::backup(
        &project.home,
        &out.path().join("b"),
        &jig_store::BackupOptions {
            projects: vec!["p".into()],
            quick: false,
            keep: None,
            full: false,
        },
    )
    .unwrap();
    let restored = out.path().join("h");
    let options = jig_store::RestoreOptions {
        folders: false,
        ..Default::default()
    };
    jig_store::restore(&report.dir, &restored, &options).unwrap();
    let dir = jig_store::project_dir(&restored, "p");
    assert!(super::push_link::is_unlinked(&dir).unwrap(), "{kept}");
}

#[test]
fn a_project_that_never_received_a_push_cannot_be_unlinked() {
    let fx = fixture();
    fx.ok("project_create", json!({"project": "p"}));
    let reply = fx.call("push_unlink", json!({"project": "p", "confirm": "p"}));
    assert_eq!(reply["error"]["details"]["reason"], "not_linked", "{reply}");
}

/// A symlink that stays inside the project travels; one that leaves it is refused, as in a `land`.
#[test]
fn a_push_takes_a_link_inside_and_refuses_one_that_leaves() {
    let fx = fixture();
    fx.ok("project_create", json!({"project": "p"}));
    for (target, taken) in [("a", true), ("../a", false), ("/etc/hosts", false)] {
        let mut tree = tree_of(&["a"]);
        tree.entries.insert(
            RelPath::new("in").unwrap(),
            Entry {
                kind: EntryKind::Symlink,
                hash: Hash::of(target.as_bytes()),
                size: target.len() as u64,
                mode: None,
            },
        );
        put(&fx, target.as_bytes());
        let ficha = ficha_of(1, json!({"type": "import"}), json!([]), &tree);
        let done = push_all(&fx, "p", false, 0, &[ficha]);
        assert_eq!(done["ok"], taken, "{target}: {done}");
        if taken {
            fx.ok(
                "project_delete",
                json!({"project": "p", "confirm": "p", "force_pending": true}),
            );
            fx.ok("project_create", json!({"project": "p"}));
        }
    }
}

/// The first push replaces `@1`: what had been read of the old one is not answered again.
#[test]
fn blame_names_the_first_change_of_a_push_without_a_restart() {
    let fx = fixture();
    fx.ok("project_create", json!({"project": "p"}));
    // Reads by path before the push, so that the index is in memory.
    fx.call("why", json!({"project": "p", "path": "a.txt"}));
    let ficha = ficha_of(1, json!({"type": "import"}), json!([]), &tree_of(&["a"]));
    let done = push_all(&fx, "p", false, 0, &[ficha]);
    assert_eq!(done["ok"], true, "{done}");
    let path = tree_of(&["a"]).entries.keys().next().unwrap().clone();
    let blamed = fx.ok("blame", json!({"project": "p", "path": path.as_str()}));
    let range = &blamed["ranges"][0];
    assert_eq!(range["tx"], 1, "{blamed}");
}

#[test]
fn a_push_is_held_to_the_keys_rule_of_what_arrives_at_a_project_with_nothing() {
    let fx = fixture();
    fx.ok("project_create", json!({"project": "p"}));
    let rules = b"[scan]\nkeys = \"block\"\n".to_vec();
    let marker = ("-----BEGIN ".to_string() + "PRIVATE KEY-----\nAAAAprueba\n").into_bytes();
    let mut tree = Manifest::new();
    for (name, content) in [("jig.toml", &rules), ("notas.txt", &marker)] {
        put(&fx, content);
        tree.entries.insert(
            RelPath::new(name).unwrap(),
            Entry {
                kind: EntryKind::File { executable: false },
                hash: Hash::of(content),
                size: content.len() as u64,
                mode: None,
            },
        );
    }
    let ficha = ficha_of(1, json!({"type": "import"}), json!([]), &tree);
    let refused = push_all(&fx, "p", false, 0, &[ficha]);
    assert_eq!(refused["error"]["code"], "BlockedPath", "{refused}");
    assert!(refused.to_string().contains("notas.txt"), "{refused}");
    assert!(!refused.to_string().contains("AAAAprueba"), "{refused}");
    let project = fx.server.project("p").unwrap();
    assert!(!project.store.blobs().contains(&Hash::of(&marker)));
}

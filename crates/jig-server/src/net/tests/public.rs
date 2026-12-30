//! P11, against a real listener: reading without a token. A project is private until an administrator
//! says otherwise; an anonymous reader gets a closed list of reads, never a write or an operation of
//! administration, and nothing that belongs to the swarm; the limits apply.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};

use super::e2e::{Client, Fixture, Reply};
use super::{now_s, proof, unique};
use crate::net::hold::Hold;

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

async fn anon(fx: &Fixture, op: &str, args: Value) -> Reply {
    let body = json!({"id": "anon", "op": op, "args": args})
        .to_string()
        .into_bytes();
    fx.exec(
        false,
        Fixture::request("POST", &format!("/v1/{op}"), None, None, body),
    )
    .await
}

fn keys(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::Object(m) => {
            for (k, v) in m {
                out.push(k.clone());
                keys(v, out);
            }
        }
        Value::Array(a) => a.iter().for_each(|v| keys(v, out)),
        _ => {}
    }
}

/// `demo` with a change that has long notes, a review note and a working folder held by an agent.
fn with_swarm_traces(fx: &Fixture) {
    let s = fx.local(
        "start",
        json!({"project": "demo", "task": "t", "agent": "agente-a"}),
    );
    let path = std::path::PathBuf::from(s["path"].as_str().unwrap());
    std::fs::write(path.join("nuevo.txt"), "hola\n").unwrap();
    fx.local(
        "land",
        json!({"folder": s["folder"], "agent": "agente-a", "motive": "con notas", "notes": "notas largas"}),
    );
    fx.local("note", json!({"project": "demo", "tx": 2, "text": "revisión interna", "kind": "review-concern", "agent": "r"}));
    fx.local(
        "start",
        json!({"project": "demo", "task": "otra", "agent": "agente-b"}),
    );
}

#[test]
fn p11_a_private_project_answers_a_stranger_like_one_that_does_not_exist() {
    let fx = Fixture::start("", "");
    runtime().block_on(async {
        let private = anon(&fx, "log", json!({"project": "demo"})).await;
        let missing = anon(&fx, "log", json!({"project": "no-existe"})).await;
        assert_eq!((private.status, missing.status), (401, 401));
        assert_eq!(private.json(), missing.json());
        assert!(private.headers.contains_key("www-authenticate"));
        // With nothing public there is no list either: the same answer as without a token.
        let list = anon(&fx, "projects", json!({})).await;
        assert_eq!(list.status, 401);
        assert_eq!(list.json(), private.json());
        assert!(list.headers.contains_key("www-authenticate"));
        // Turned on and off again, the list comes and goes with it.
        fx.local("project_access", json!({"project": "demo", "public": true}));
        let demo_id = fx.local("project_info", json!({"project": "demo"}))["project_id"].clone();
        let list = anon(&fx, "projects", json!({})).await;
        assert_eq!(
            list.json()["result"],
            json!({"projects": ["demo"], "ids": {"demo": demo_id}})
        );
        fx.local(
            "project_access",
            json!({"project": "demo", "public": false}),
        );
        assert_eq!(anon(&fx, "projects", json!({})).await.status, 401);
        // A project that is private is not read with a token that lacks its scope either.
        let other = Client::new("project:otro:read");
        let r = fx
            .call(&other, false, "log", json!({"project": "demo"}))
            .await;
        assert_eq!(r.status, 403);
    });
}

#[test]
fn p11_the_three_trunk_reads_of_a_public_project_need_no_token() {
    let fx = Fixture::start("", "");
    with_swarm_traces(&fx);
    fx.local("project_access", json!({"project": "demo", "public": true}));
    runtime().block_on(async {
        let tree = anon(&fx, "trunk_tree", json!({"project": "demo"})).await;
        assert_eq!(tree.status, 200, "{:?}", tree.json());
        let records = anon(&fx, "trunk_records", json!({"project": "demo", "from": 1})).await;
        assert_eq!(records.status, 200, "{:?}", records.json());
        let blobs = anon(
            &fx,
            "trunk_blobs",
            json!({"project": "demo", "tx": 1, "hashes": []}),
        )
        .await;
        assert_eq!(blobs.status, 200, "{:?}", blobs.json());
        // Asking for the members' view changes nothing.
        let forged = anon(
            &fx,
            "trunk_records",
            json!({"project": "demo", "from": 1, "public_view": false}),
        )
        .await;
        assert_eq!(forged.json()["result"], records.json()["result"]);
    });
}

#[test]
fn p11_a_trunk_read_without_a_token_of_a_private_project_answers_like_a_missing_one() {
    let fx = Fixture::start("", "");
    runtime().block_on(async {
        for (op, rest) in [
            ("trunk_tree", json!({})),
            ("trunk_records", json!({"from": 1})),
            ("trunk_blobs", json!({"tx": 1, "hashes": []})),
        ] {
            let mut answers = Vec::new();
            for name in ["demo", "no-existe"] {
                let mut args = rest.clone();
                args["project"] = json!(name);
                let r = anon(&fx, op, args).await;
                answers.push((r.status, r.json()));
            }
            assert_eq!(answers[0], answers[1], "{op}");
            assert_eq!(answers[0].0, 401, "{op}");
        }
    });
}

#[test]
fn p11_trunk_reads_without_a_token_spend_the_rate_limit() {
    let fx = Fixture::start("\n[public]\nrate_per_min = 1\nburst = 8\n", "");
    fx.local("project_access", json!({"project": "demo", "public": true}));
    runtime().block_on(async {
        let tree = json!({"project": "demo"});
        for _ in 0..2 {
            assert_eq!(anon(&fx, "trunk_tree", tree.clone()).await.status, 200);
        }
        assert_eq!(anon(&fx, "trunk_tree", tree).await.status, 429);
    });
}

#[test]
fn p11_a_server_with_anonymous_reads_off_answers_a_public_project_like_a_private_one() {
    let off = Fixture::start("public_reads = false", "");
    let private = Fixture::start("", "");
    off.local("project_access", json!({"project": "demo", "public": true}));
    runtime().block_on(async {
        for (op, args) in [
            ("projects", json!({})),
            ("log", json!({"project": "demo"})),
            ("trunk_tree", json!({"project": "demo"})),
            ("trunk_records", json!({"project": "demo", "from": 1})),
            (
                "trunk_blobs",
                json!({"project": "demo", "tx": 1, "hashes": []}),
            ),
        ] {
            let shut = anon(&off, op, args.clone()).await;
            let closed = anon(&private, op, args).await;
            assert_eq!((shut.status, closed.status), (401, 401), "{op}");
            assert_eq!(shut.json(), closed.json(), "{op}");
        }
        // A token with no permission on it is outside too; one with permission reads as before.
        let outsider = Client::new("project:otro:read");
        let member = Client::new("project:demo:read");
        for (who, status) in [(&outsider, 403), (&member, 200)] {
            let r = off
                .call(who, false, "log", json!({"project": "demo"}))
                .await;
            assert_eq!(r.status, status, "{:?}", r.json());
        }
    });
}

#[test]
fn p11_anonymous_trunk_reads_are_capped_by_address_with_the_read_budget() {
    let fx = Fixture::start("\n[net.limits]\nread_units_per_min = 8\n", "");
    fx.local("project_access", json!({"project": "demo", "public": true}));
    runtime().block_on(async {
        let tree = json!({"project": "demo"});
        for _ in 0..2 {
            assert_eq!(anon(&fx, "trunk_tree", tree.clone()).await.status, 200);
        }
        let r = anon(&fx, "trunk_tree", tree).await;
        assert_eq!(r.status, 429, "{:?}", r.json());
        assert_eq!(r.json()["error"]["details"]["reason"], "read_budget");
        assert!(r.headers.contains_key("retry-after"));
        // The cheap reads are not part of it.
        let log = anon(&fx, "log", json!({"project": "demo"})).await;
        assert_eq!(log.status, 200, "{:?}", log.json());
    });
}

/// A public project `priv` whose `jig.toml` keeps `secreto/**` private, with one change that
/// touches a file of each side.
fn with_private_paths(fx: &Fixture) {
    let src = tempfile::tempdir().unwrap();
    std::fs::create_dir(src.path().join("secreto")).unwrap();
    std::fs::write(
        src.path().join("jig.toml"),
        "[export]\nprivate = [\"secreto/**\"]\n",
    )
    .unwrap();
    std::fs::write(src.path().join("libre.txt"), "libre\n").unwrap();
    std::fs::write(src.path().join("secreto/uno.txt"), "clave-uno\n").unwrap();
    fx.local("import", json!({"project": "priv", "dir": src.path()}));
    fx.local(
        "land",
        json!({"project": "priv", "agent": "a", "motive": "dos", "files": [
            {"path": "libre.txt", "content": "libre dos\n"},
            {"path": "secreto/dos.txt", "content": "clave-dos\n"},
        ]}),
    );
    fx.local("project_access", json!({"project": "priv", "public": true}));
}

#[test]
fn p11_export_private_paths_are_missing_to_public_readers() {
    let fx = Fixture::start("", "");
    with_private_paths(&fx);
    runtime().block_on(async {
        let outsider = Client::new("project:otro:read");
        for (op, args) in [
            ("tree", json!({"project": "priv"})),
            ("log", json!({"project": "priv"})),
            ("show", json!({"project": "priv", "tx": 2})),
            ("diff", json!({"project": "priv", "tx": 2})),
            ("diff", json!({"project": "priv", "tx": "@1..@2"})),
        ] {
            for r in [
                anon(&fx, op, args.clone()).await,
                fx.call(&outsider, false, op, args.clone()).await,
            ] {
                assert_eq!(r.status, 200, "{op}: {:?}", r.json());
                let text = r.json().to_string();
                assert!(!text.contains("secreto/"), "{op}: {text}");
                assert!(!text.contains("\"secreto\""), "{op}: {text}");
                assert!(!text.contains("clave-"), "{op}: {text}");
            }
        }
        // A hidden path answers as one that does not exist.
        for (op, rest) in [
            ("cat", json!({"inline": true})),
            ("tree", json!({})),
            ("why", json!({})),
            ("blame", json!({})),
            ("log", json!({})),
            ("diff", json!({"tx": 2})),
        ] {
            let mut answers = Vec::new();
            for path in ["secreto/dos.txt", "ningun0/dos.txt"] {
                let mut args = rest.clone();
                args["project"] = json!("priv");
                args["path"] = json!(path);
                let r = anon(&fx, op, args).await;
                answers.push((r.status, r.json().to_string().replace(path, "X")));
            }
            assert_eq!(answers[0], answers[1], "{op}");
        }
        let member = Client::new("project:priv:read");
        let r = fx
            .call(
                &member,
                false,
                "cat",
                json!({"project": "priv", "path": "secreto/dos.txt"}),
            )
            .await;
        assert_eq!(r.status, 200, "{:?}", r.json());
    });
}

#[test]
fn p11_a_public_copy_without_private_paths_still_matches_its_records() {
    let fx = Fixture::start("", "");
    with_private_paths(&fx);
    runtime().block_on(async {
        let tree = anon(&fx, "trunk_tree", json!({"project": "priv"}))
            .await
            .json();
        let bytes = STANDARD
            .decode(tree["result"]["data"].as_str().unwrap())
            .unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains("secreto"));
        let manifest = jig_types::Manifest::from_bytes(&bytes).unwrap();
        assert_eq!(tree["result"]["manifest"], json!(manifest.hash()));
        let records = anon(&fx, "trunk_records", json!({"project": "priv", "from": 2}))
            .await
            .json();
        let line = STANDARD
            .decode(records["result"]["data"].as_str().unwrap())
            .unwrap();
        let record: jig_types::TxRecord =
            serde_json::from_slice(line.strip_suffix(b"\n").unwrap()).unwrap();
        assert_eq!(record.manifest, manifest.hash());
        assert_eq!(record.changes.len(), 1);
        // The content of a hidden file is not asked for by its hash either.
        let hidden = jig_types::Hash::of(b"clave-dos\n").to_hex();
        let blob = anon(
            &fx,
            "trunk_blobs",
            json!({"project": "priv", "tx": 2, "hashes": [hidden]}),
        )
        .await;
        assert_eq!(blob.status, 404, "{:?}", blob.json());
        // Nor through the history, whichever change added it; what is not hidden is.
        let history = |tx: u64, content: &str| {
            let hash = jig_types::Hash::of(content.as_bytes()).to_hex();
            json!({"project": "priv", "wanted": [[tx, hash]]})
        };
        for (tx, content) in [(1, "clave-uno\n"), (2, "clave-dos\n")] {
            let r = anon(&fx, "trunk_history", history(tx, content)).await;
            assert_eq!(r.status, 404, "{:?}", r.json());
        }
        let r = anon(&fx, "trunk_history", history(1, "libre\n")).await;
        assert_eq!(r.status, 200, "{:?}", r.json());
        assert_eq!(r.json()["result"]["done"], 1);
    });
}

#[test]
fn p11_public_readers_do_not_filter_the_log_by_person() {
    let fx = Fixture::start("", "");
    fx.local(
        "land",
        json!({"project": "demo", "agent": "a", "human": "ana@ejemplo.com", "motive": "m",
            "files": [{"path": "x.txt", "content": "x\n"}]}),
    );
    fx.local("project_access", json!({"project": "demo", "public": true}));
    runtime().block_on(async {
        for key in ["human", "responsible"] {
            let mut answers = Vec::new();
            for value in ["ana@ejemplo.com", "nadie"] {
                let mut args = json!({"project": "demo", "count": true});
                args[key] = json!(value);
                let r = anon(&fx, "log", args).await.json();
                assert_eq!(r["result"]["records"], json!([]), "{key} {value}: {r}");
                answers.push(r);
            }
            assert_eq!(answers[0], answers[1], "{key}");
        }
    });
}

#[test]
fn p11_an_anonymous_text_search_costs_like_a_members() {
    let fx = Fixture::start("\n[public]\nrate_per_min = 1\nburst = 30\n", "");
    fx.local("project_access", json!({"project": "demo", "public": true}));
    runtime().block_on(async {
        let search = json!({"project": "demo", "text": "x"});
        assert_eq!(anon(&fx, "log", search.clone()).await.status, 200);
        assert_eq!(anon(&fx, "log", search).await.status, 429);
    });
}

#[test]
fn p11_only_the_first_trunk_of_a_public_project_is_public() {
    let fx = Fixture::start("", "");
    with_swarm_traces(&fx);
    fx.local(
        "trunk_create",
        json!({"project": "demo", "name": "v1", "origin": "principal@1", "purpose": "privado"}),
    );
    fx.local("project_access", json!({"project": "demo", "public": true}));
    runtime().block_on(async {
        let outsider = Client::new("project:otro:read");
        let missing = anon(&fx, "log", json!({"project": "no-existe"})).await;
        for (op, args) in [
            ("log", json!({"project": "demo", "trunk": "v1"})),
            ("trunk_tree", json!({"project": "demo", "trunk": "v1"})),
            ("show", json!({"project": "demo", "tx": "v1@1"})),
            (
                "diff",
                json!({"project": "demo", "tx": "principal@1..v1@1"}),
            ),
            ("log", json!({"project": "demo~v1"})),
        ] {
            let r = anon(&fx, op, args.clone()).await;
            assert_eq!(r.status, 401, "{op} {args}: {:?}", r.json());
            assert_eq!(r.json(), missing.json(), "{op} {args}");
            let r = fx.call(&outsider, false, op, args.clone()).await;
            assert_eq!(r.status, 403, "{op} {args}: {:?}", r.json());
        }
        let named = json!({"project": "demo", "trunk": "principal"});
        assert_eq!(anon(&fx, "log", named).await.status, 200);
    });
}

#[test]
fn p11_the_history_of_a_path_that_was_private_stays_hidden() {
    let fx = Fixture::start("", "");
    with_private_paths(&fx);
    fx.local(
        "land",
        json!({"project": "priv", "agent": "a", "motive": "ya nada es privado", "files": [
            {"path": "jig.toml", "content": "[export]\nprivate = []\n"},
        ]}),
    );
    runtime().block_on(async {
        let log = anon(
            &fx,
            "log",
            json!({"project": "priv", "path": "secreto/dos.txt", "count": true}),
        )
        .await;
        assert_eq!(log.status, 200, "{:?}", log.json());
        assert_eq!(log.json()["result"]["records"], json!([]));
        assert_eq!(log.json()["result"]["total_matching"], 0);
        let why = anon(
            &fx,
            "why",
            json!({"project": "priv", "path": "secreto/dos.txt"}),
        )
        .await;
        assert_eq!(why.status, 404, "{:?}", why.json());
        let show = anon(&fx, "show", json!({"project": "priv", "tx": 2})).await;
        assert!(!show.json().to_string().contains("secreto/"));
        let blame = anon(
            &fx,
            "blame",
            json!({"project": "priv", "path": "secreto/dos.txt"}),
        )
        .await;
        assert_eq!(blame.json()["result"]["ranges"][0]["tx"], Value::Null);
    });
}

#[test]
fn p11_public_text_and_task_filters_match_what_the_reader_is_shown() {
    let fx = Fixture::start("", "");
    fx.local(
        "land",
        json!({"project": "demo", "agent": "a", "motive": "pedido de ana@example.com",
            "files": [{"path": "nuevo.txt", "content": "x\n"}]}),
    );
    fx.local("project_access", json!({"project": "demo", "public": true}));
    runtime().block_on(async {
        for (text, found) in [("ana@example.com", 0), ("pedido de", 1)] {
            let args = json!({"project": "demo", "text": text, "count": true});
            let r = anon(&fx, "log", args).await;
            assert_eq!(r.status, 200, "{:?}", r.json());
            assert_eq!(r.json()["result"]["total_matching"], found, "{text}");
        }
    });
}

#[test]
fn p11_an_anonymous_task_filter_costs_like_a_text_search() {
    let fx = Fixture::start("\n[public]\nrate_per_min = 1\nburst = 30\n", "");
    fx.local("project_access", json!({"project": "demo", "public": true}));
    runtime().block_on(async {
        let search = json!({"project": "demo", "task": "x"});
        assert_eq!(anon(&fx, "log", search.clone()).await.status, 200);
        assert_eq!(anon(&fx, "log", search).await.status, 429);
    });
}

#[test]
fn p11_a_public_project_is_read_without_a_token_and_only_read() {
    let fx = Fixture::start("", "");
    with_swarm_traces(&fx);
    let tip_before = fx.local("log", json!({"project": "demo"}))["tip"].clone();
    // An administrator over the network declares it; a reader cannot.
    runtime().block_on(async {
        let reader = Client::new("all:read");
        let r = fx
            .call(
                &reader,
                false,
                "project_access",
                json!({"project": "demo", "public": true}),
            )
            .await;
        assert_eq!(r.status, 403);
        let admin = Client::new("project:demo:admin");
        let r = fx
            .call(
                &admin,
                false,
                "project_access",
                json!({"project": "demo", "public": true}),
            )
            .await;
        assert_eq!(
            (r.status, r.json()["result"]["public"].clone()),
            (200, json!(true))
        );

        let demo_id = fx.local("project_info", json!({"project": "demo"}))["project_id"].clone();
        let list = anon(&fx, "projects", json!({})).await.json();
        assert_eq!(
            list["result"],
            json!({"projects": ["demo"], "ids": {"demo": demo_id}})
        );
        for (op, args) in [
            ("log", json!({"project": "demo"})),
            ("log", json!({"project": "demo", "agent": "agente-a"})),
            ("show", json!({"project": "demo", "tx": 2})),
            ("tree", json!({"project": "demo", "tx": 1})),
            (
                "cat",
                json!({"project": "demo", "tx": 1, "path": "README.md", "inline": true}),
            ),
            ("diff", json!({"project": "demo", "tx": "@1..@2"})),
            ("why", json!({"project": "demo", "path": "README.md"})),
            ("blame", json!({"project": "demo", "path": "README.md"})),
            ("derivatives", json!({"project": "demo"})),
        ] {
            let r = anon(&fx, op, args.clone()).await;
            assert_eq!(r.status, 200, "{op} {args}: {:?}", r.json());
            let mut found = Vec::new();
            keys(&r.json(), &mut found);
            for private in [
                "folder",
                "folders",
                "post_notes",
                "approvals",
                "approved_by",
                "blob",
                "origin",
                "parent_folder",
            ] {
                assert!(
                    !found.iter().any(|k| k == private),
                    "{op} deja ver «{private}»: {}",
                    r.json()
                );
            }
            let text = r.json().to_string();
            assert!(!text.contains("revisión interna"), "{op}: nota de revisión");
            assert!(
                !text.contains("agente-b"),
                "{op}: nombre de quien tiene carpeta"
            );
        }
        // Nobody's name from a note reaches a stranger.
        for (op, args) in [
            ("log", json!({"project": "demo"})),
            ("show", json!({"project": "demo", "tx": 2})),
        ] {
            let answer = anon(&fx, op, args).await.json();
            let mut found = Vec::new();
            keys(&answer, &mut found);
            assert!(!found.iter().any(|k| k == "person"), "{op}: {answer}");
            let text = answer.to_string();
            assert!(
                !text.contains("\"human\":\""),
                "{op} deja ver una persona: {answer}"
            );
        }
        // The public parts are really there.
        let shown = anon(&fx, "show", json!({"project": "demo", "tx": 2}))
            .await
            .json();
        assert_eq!(shown["result"]["agent_says"]["motive"], "con notas");
        assert_eq!(
            shown["result"]["agent_says"]["notes"]["text"],
            "notas largas"
        );
        // A fixed @N is cacheable by anyone.
        let cat = anon(
            &fx,
            "cat",
            json!({"project": "demo", "tx": 1, "path": "README.md"}),
        )
        .await;
        assert_eq!(cat.headers["cache-control"], "public, immutable");
        assert!(cat.headers.contains_key("etag"));
        assert_eq!(
            anon(&fx, "log", json!({"project": "demo"})).await.headers["cache-control"],
            "no-store"
        );
    });
    assert_eq!(
        fx.local("log", json!({"project": "demo"}))["tip"],
        tip_before
    );
}

#[test]
fn p11_an_anonymous_reader_cannot_write_administer_or_see_what_the_swarm_does() {
    let fx = Fixture::start("", "");
    with_swarm_traces(&fx);
    fx.local("project_access", json!({"project": "demo", "public": true}));
    let before = fx.local("projects", json!({}));
    let tip = fx.local("log", json!({"project": "demo"}))["tip"].clone();
    runtime().block_on(async {
        for (op, args) in [
            ("land", json!({"folder": "demo-01", "motive": "x"})),
            ("start", json!({"project": "demo", "task": "x"})),
            ("note", json!({"project": "demo", "tx": 1, "text": "x"})),
            ("approve", json!({"project": "demo", "id": "A1"})),
            ("import", json!({"project": "nuevo", "dir": "/tmp"})),
            ("project_copy", json!({"project": "demo", "as": "copia"})),
            (
                "project_access",
                json!({"project": "demo", "public": false}),
            ),
            ("gc", json!({"project": "demo"})),
            ("verify_now", json!({"project": "demo"})),
            ("export", json!({"project": "demo", "dest": "/tmp/x"})),
            ("git_export", json!({"project": "demo", "dest": "/tmp/x"})),
            ("git_bundle", json!({"project": "demo"})),
            ("folders", json!({"project": "demo"})),
            ("board", json!({"project": "demo"})),
            ("approvals", json!({"project": "demo"})),
            ("concerns", json!({"project": "demo"})),
            ("search", json!({"project": "demo", "query": "x"})),
            ("events", json!({"project": "demo", "after": 0})),
            ("project_info", json!({"project": "demo"})),
            ("status", json!({"folder": "demo-01"})),
            ("dash", json!({})),
            ("ping", json!({})),
            ("health", json!({})),
            ("log", json!({"project": "demo", "folder": "demo-02"})),
            ("diff", json!({"folder": "demo-01"})),
            ("diff", json!({"project": "demo", "snapshot": "x"})),
            ("operacion_inventada", json!({})),
        ] {
            let r = anon(&fx, op, args.clone()).await;
            assert_eq!(r.status, 401, "{op} {args}: {:?}", r.json());
            assert_eq!(r.json()["error"]["code"], "Unauthenticated", "{op}");
        }
        // The live event stream is not anonymous either.
        let sse = fx
            .exec(
                false,
                Fixture::request("GET", "/v1/events?project=demo", None, None, Vec::new()),
            )
            .await;
        assert_eq!(sse.status, 401);
        // A bad token is a refusal, not an anonymous read.
        let bad = fx
            .exec(false, {
                let mut r = Fixture::request(
                    "POST",
                    "/v1/log",
                    Some("basura"),
                    None,
                    json!({"id":"1","op":"log","args":{"project":"demo"}})
                        .to_string()
                        .into_bytes(),
                );
                r.headers_mut().insert("dpop", "x".parse().unwrap());
                r
            })
            .await;
        assert_eq!(bad.status, 401);
    });
    // Nothing changed.
    assert_eq!(fx.local("log", json!({"project": "demo"}))["tip"], tip);
    assert_eq!(fx.local("projects", json!({})), before);
    assert_eq!(
        fx.local("project_access", json!({"project": "demo"}))["public"],
        true
    );
    assert!(
        fx.local("projects", json!({}))["projects"]
            .as_array()
            .unwrap()
            .len()
            == 1
    );
    // The refusals are in the record, as anonymous, with no address.
    let log = fx.access_log();
    assert!(log.contains("\"anonymous\":true"), "{log}");
    assert!(!log.contains("127.0.0.1"), "{log}");
}

#[test]
fn p11_going_private_again_closes_it_and_the_limits_apply() {
    // The bucket refills with the wall clock: at one unit a minute nothing comes back while the
    // test runs, however slow the machine (at 150 it gave a unit back every 400 ms).
    let fx = Fixture::start(
        "\n[public]\nrate_per_min = 1\nburst = 150\nmax_response_bytes = 4096\n",
        "",
    );
    fx.local("project_access", json!({"project": "demo", "public": true}));
    runtime().block_on(async {
        let heavy = json!({"project": "demo", "tx": 1, "all": true});
        let a = anon(&fx, "diff", heavy.clone()).await;
        let b = anon(&fx, "diff", heavy.clone()).await;
        assert_eq!((a.status, b.status), (200, 200));
        let c = anon(&fx, "diff", heavy).await;
        assert_eq!(c.status, 429, "{:?}", c.json());
        assert_eq!(c.json()["error"]["code"], "Busy");
        let wait: u64 = c.headers["retry-after"].to_str().unwrap().parse().unwrap();
        assert!(wait >= 1);
        // The ones that cost one still have room (30 left).
        for _ in 0..30 {
            assert_eq!(
                anon(&fx, "show", json!({"project": "demo", "tx": 1}))
                    .await
                    .status,
                200
            );
        }
        assert_eq!(
            anon(&fx, "show", json!({"project": "demo", "tx": 1}))
                .await
                .status,
            429
        );
        // A token holder is not charged.
        let me = Client::new("all:read");
        assert_eq!(
            fx.call(&me, false, "show", json!({"project": "demo", "tx": 1}))
                .await
                .status,
            200
        );
    });
    fx.local(
        "project_access",
        json!({"project": "demo", "public": false}),
    );
    runtime().block_on(async {
        // Closed again, and the stranger cannot tell it from a missing one (the budget is spent too, so
        // wait for neither: the refusal comes before the bucket for a private project).
        let r = anon(&fx, "log", json!({"project": "demo"})).await;
        assert_eq!(r.status, 401);
    });
}

#[test]
fn p11_an_answer_over_the_cap_is_refused() {
    let fx = Fixture::start("\n[public]\nmax_response_bytes = 1024\n", "");
    let big = "x".repeat(3000);
    let s = fx.local(
        "start",
        json!({"project": "demo", "task": "t", "agent": "a"}),
    );
    let path = std::path::PathBuf::from(s["path"].as_str().unwrap());
    std::fs::write(path.join("grande.txt"), &big).unwrap();
    fx.local(
        "land",
        json!({"folder": s["folder"], "agent": "a", "motive": "grande"}),
    );
    fx.local("project_access", json!({"project": "demo", "public": true}));
    runtime().block_on(async {
        let r = anon(&fx, "cat", json!({"project": "demo", "tx": 2, "path": "grande.txt", "inline": true})).await;
        assert_eq!(r.status, 413, "{:?}", r.json());
        let ok = anon(&fx, "cat", json!({"project": "demo", "tx": 2, "path": "grande.txt", "inline": true, "length": 100})).await;
        assert_eq!(ok.status, 200);
    });
}

#[test]
fn p6_copying_over_the_network_needs_read_on_the_source_and_create() {
    let fx = Fixture::start("", "");
    runtime().block_on(async {
        let read_only = Client::new("all:read");
        let r = fx
            .call(
                &read_only,
                false,
                "project_copy",
                json!({"project": "demo", "as": "copia"}),
            )
            .await;
        assert_eq!(r.status, 403);
        assert_eq!(r.json()["error"]["details"]["needed"], "all:create");
        let no_source = Client::new("project:otro:read all:create");
        let r = fx
            .call(
                &no_source,
                false,
                "project_copy",
                json!({"project": "demo", "as": "copia"}),
            )
            .await;
        assert_eq!(r.status, 403);
        assert_eq!(r.json()["error"]["details"]["needed"], "project:demo:read");
        assert!(
            fx.local("projects", json!({}))["projects"]
                .as_array()
                .unwrap()
                .len()
                == 1
        );

        let mut me = Client::new("project:demo:read all:create");
        me.sub = "agente-copia";
        let r = fx
            .call(
                &me,
                false,
                "project_copy",
                json!({"project": "demo", "as": "copia", "agent": "otro"}),
            )
            .await;
        assert_eq!(r.status, 200, "{:?}", r.json());
        assert_eq!(
            r.json()["result"]["origin"]["copied_by"],
            "agente-copia",
            "la identidad es la del token"
        );
        // The copy exists but this token cannot read it: it does not see it in the lists.
        let list = fx
            .call(&me, false, "derivatives", json!({"project": "demo"}))
            .await
            .json();
        assert_eq!(list["result"]["derivatives"], json!([]));
        let all = Client::new("all:read");
        let list = fx
            .call(&all, false, "derivatives", json!({"project": "demo"}))
            .await
            .json();
        assert_eq!(list["result"]["derivatives"][0]["project"], "copia");
        let again = fx
            .call(
                &me,
                false,
                "project_copy",
                json!({"project": "demo", "as": "copia"}),
            )
            .await;
        assert_eq!(again.status, 409);
    });
}

/// What a clone downloads, asked one piece at a time: the tree of the tip, its contents and the records.
async fn clone_of(fx: &Fixture, who: &Client, project: &str) -> Vec<Reply> {
    let tree = fx
        .call(who, false, "trunk_tree", json!({"project": project}))
        .await;
    assert_eq!(tree.status, 200, "{:?}", tree.json());
    let tx = tree.json()["result"]["tx"].clone();
    let bytes = STANDARD
        .decode(tree.json()["result"]["data"].as_str().unwrap())
        .unwrap();
    let manifest = jig_types::Manifest::from_bytes(&bytes).unwrap();
    let hashes: Vec<String> = manifest
        .entries
        .values()
        .filter(|e| e.kind != jig_types::EntryKind::Dir)
        .map(|e| e.hash.to_hex())
        .collect();
    let blobs = fx
        .call(
            who,
            false,
            "trunk_blobs",
            json!({"project": project, "tx": tx, "hashes": hashes}),
        )
        .await;
    let records = fx
        .call(
            who,
            false,
            "trunk_records",
            json!({"project": project, "from": 1}),
        )
        .await;
    vec![tree, blobs, records]
}

#[test]
fn a_token_without_scope_clones_a_public_project_and_leaves_no_trace_in_it() {
    let fx = Fixture::start("", "");
    with_swarm_traces(&fx);
    fx.local("project_access", json!({"project": "demo", "public": true}));
    runtime().block_on(async {
        let outsider = Client::new("project:otro:read");
        let [_, blobs, records]: [Reply; 3] = clone_of(&fx, &outsider, "demo")
            .await
            .try_into()
            .unwrap_or_else(|_| panic!("tres respuestas"));
        assert_eq!((blobs.status, records.status), (200, 200));
        let sent = blobs.json()["result"]["blobs"].clone();
        assert!(!sent.as_array().unwrap().is_empty());
        let lines = STANDARD
            .decode(records.json()["result"]["data"].as_str().unwrap())
            .unwrap();
        let mut found = Vec::new();
        for line in lines.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
            keys(&serde_json::from_slice(line).unwrap(), &mut found);
        }
        assert!(found.iter().any(|k| k == "motive"), "{found:?}");
        assert!(!found.iter().any(|k| k == "approved_by"), "{found:?}");
        let list = fx.call(&outsider, false, "projects", json!({})).await;
        assert_eq!(list.json()["result"]["projects"], json!(["demo"]));
        let cat = fx
            .call(
                &outsider,
                false,
                "cat",
                json!({"project": "demo", "tx": 1, "path": "README.md"}),
            )
            .await;
        assert_eq!(cat.headers["cache-control"], "private, immutable");
        // The same without any token.
        let tree = anon(&fx, "trunk_tree", json!({"project": "demo"})).await;
        assert_eq!(tree.status, 200, "{:?}", tree.json());
    });
    let events = fx.local("events", json!({"project": "demo", "after": 0}));
    assert!(!events.to_string().contains("\"access\""), "{events}");
    // Nor in the members' access record.
    assert!(!fx.access_log().contains("sin alcance"));
}

#[test]
fn a_token_without_scope_cannot_tell_a_private_project_from_a_missing_one() {
    let fx = Fixture::start("", "");
    runtime().block_on(async {
        let outsider = Client::new("project:otro:read");
        for (op, rest) in [
            ("log", json!({})),
            ("show", json!({"tx": 1})),
            ("cat", json!({"tx": 1, "path": "README.md"})),
            ("trunk_tree", json!({})),
            ("trunk_records", json!({"from": 1})),
            ("trunk_blobs", json!({"tx": 1, "hashes": []})),
        ] {
            let mut answers = Vec::new();
            for name in ["demo", "no-existe"] {
                let mut args = rest.clone();
                args["project"] = json!(name);
                let r = fx.call(&outsider, false, op, args).await;
                // Only the name the caller typed differs.
                answers.push((r.status, r.json().to_string().replace(name, "X")));
            }
            assert_eq!(answers[0], answers[1], "{op}");
            assert_eq!(answers[0].0, 403, "{op}");
        }
    });
}

#[test]
fn a_token_without_scope_writes_nothing_in_a_public_project() {
    let fx = Fixture::start("", "");
    with_swarm_traces(&fx);
    fx.local("project_access", json!({"project": "demo", "public": true}));
    let tip = fx.local("log", json!({"project": "demo"}))["tip"].clone();
    runtime().block_on(async {
        let outsider = Client::new("project:otro:*");
        for (op, args) in [
            ("start", json!({"project": "demo", "task": "x"})),
            (
                "land",
                json!({"project": "demo", "motive": "x", "files": []}),
            ),
            ("land", json!({"folder": "demo-01", "motive": "x"})),
            ("note", json!({"project": "demo", "tx": 1, "text": "x"})),
            ("blob_put", json!({"project": "demo"})),
            (
                "project_access",
                json!({"project": "demo", "public": false}),
            ),
            (
                "project_delete",
                json!({"project": "demo", "confirm": "demo"}),
            ),
            ("gc", json!({"project": "demo"})),
            ("folders", json!({"project": "demo"})),
            ("events", json!({"project": "demo", "after": 0})),
            ("log", json!({"project": "demo", "folder": "demo-02"})),
            ("diff", json!({"folder": "demo-01"})),
        ] {
            let r = fx.call(&outsider, false, op, args.clone()).await;
            assert_eq!(r.status, 403, "{op} {args}: {:?}", r.json());
        }
    });
    assert_eq!(fx.local("log", json!({"project": "demo"}))["tip"], tip);
    assert_eq!(
        fx.local("project_access", json!({"project": "demo"}))["public"],
        true
    );
}

#[test]
fn reads_without_scope_are_charged_to_the_person() {
    let fx = Fixture::start("\n[public]\nrate_per_min = 3\nburst = 3\n", "");
    fx.local("project_access", json!({"project": "demo", "public": true}));
    runtime().block_on(async {
        let show = json!({"project": "demo", "tx": 1});
        let mut first = Client::new("project:otro:read");
        first.human = Some("ana");
        let mut second = Client::new("project:otro:read");
        second.human = Some("ana");
        second.sub = "agent-y";
        for who in [&first, &first, &second] {
            assert_eq!(fx.call(who, false, "show", show.clone()).await.status, 200);
        }
        let r = fx.call(&second, false, "show", show.clone()).await;
        assert_eq!(r.status, 429, "{:?}", r.json());
        assert!(r.headers.contains_key("retry-after"));
        let mut other = Client::new("project:otro:read");
        other.human = Some("eva");
        assert_eq!(fx.call(&other, false, "show", show).await.status, 200);
    });
}

#[test]
fn a_cap_answers_too_busy_and_a_service_identity_keeps_its_own_places() {
    // One stream per identity; `web-app` of `client-1` has four of its own.
    let fx = Fixture::start(
        &format!(
            "[net.limits]\nper_identity_streams = 1\nreserve_streams = 1\n[[net.limits.identity]]\nissuer = \"{}\"\nclient_id = \"client-1\"\nsub = \"web-app\"\nstreams = 4\n",
            super::ISS
        ),
        "",
    );
    let mut web = Client::new("all:read");
    web.sub = "web-app";
    let other = Client::new("all:read");
    runtime().block_on(async {
        let open = |who: &Client| {
            let token = who.token(&fx, 60);
            let url = "https://jigd.test/v1/events";
            let proof = proof(&who.key, "GET", url, &token, now_s(), &unique());
            fx.send(
                false,
                Fixture::request(
                    "GET",
                    "/v1/events?project=demo",
                    Some(&token),
                    Some(&proof),
                    vec![],
                ),
            )
        };
        let mut held = Vec::new();
        for _ in 0..4 {
            let r = open(&web).await;
            assert_eq!(r.status(), 200);
            held.push(r);
        }
        assert_eq!(open(&web).await.status(), 429);
        let first = open(&other).await;
        assert_eq!(first.status(), 200);
        let second = open(&other).await;
        assert_eq!(second.status(), 429);
        assert_eq!(second.headers()["retry-after"], "10");
    });
}

/// Every file under `dir`, relative to it.
fn files_under(dir: &std::path::Path, base: &std::path::Path, out: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() && !path.is_symlink() {
            files_under(&path, base, out);
        } else {
            out.push(
                path.strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
            );
        }
    }
}

#[test]
fn a_server_that_only_hosts_leaves_no_file_outside_its_store_whatever_is_asked() {
    let fx = Fixture::start("\n[server]\nhost_only = true\n", "");
    let me = Client::new(
        "all:read all:note all:approve all:land all:create all:run all:trunk all:admin",
    );
    let work = fx.work_dir();
    let outside = fx.home.path().join("fuera");
    let mut before = Vec::new();
    files_under(fx.home.path(), fx.home.path(), &mut before);
    // Every request has an id of its own: none is answered from the ledger of another.
    let mut asked = 0;
    let mut id = move || {
        asked += 1;
        format!("h-{asked}")
    };
    runtime().block_on(async {
        for op in crate::server::OPERATIONS {
            // Every argument an operation could use to put something somewhere.
            let args = json!({
                "project": "demo", "task": "t", "motive": "m", "folder": null, "agent": "x",
                "agent_path": "s/x", "path": "a.txt", "take": "mine", "photo": 1, "tx": 1,
                "id": "A1", "name": "n", "source": "@1", "dir": outside, "gitdir": outside,
                "dest": outside, "sha": "0", "base": null, "backup_dir": outside, "as": "copia",
                "command": "true", "exit_code": 0, "manifest_before": "0", "manifest_after": "0",
                "confirm": "nada", "port": 0, "url": "https://x.test",
            });
            let _ = fx.call_id(&me, false, op, args.clone(), &id(), &[]).await;
            let mut with_folder = args;
            with_folder["folder"] = json!("demo-01");
            let _ = fx.call_id(&me, false, op, with_folder, &id(), &[]).await;
        }
        for op in ["start", "sync", "release", "status", "split", "child", "authorship", "land"] {
            let args = json!({"project": "demo", "task": "t", "motive": "m"});
            let r = fx.call_id(&me, false, op, args, &id(), &[]).await;
            assert_eq!(r.status, 422, "{op}: {:?}", r.json());
            assert_eq!(r.json()["error"]["details"]["reason"], "no_server_folders", "{op}");
        }
        // A `land` with its files does enter, and writes no working folder.
        let args = json!({"project": "demo", "motive": "desde la red", "files": [{"path": "c.txt", "content": "c\n"}]});
        let landed = fx.call_id(&me, false, "land", args, &id(), &[]).await;
        assert_eq!(landed.status, 200, "{:?}", landed.json());
        assert_eq!(landed.json()["result"]["landed"], true);
        // A revocation is kept too, and the loop above left `me` known as a runner.
        let owner = Client::new("all:read all:runners");
        let args = json!({"id": "agent-x"});
        let revoked = fx.call_id(&owner, false, "runner_revoke", args, &id(), &[]).await;
        assert_eq!(revoked.json()["result"]["revoked"], true, "{:?}", revoked.json());
    });
    assert!(fx.home.path().join("projects/.runners/denied").is_file());
    let mut in_work = Vec::new();
    files_under(&work, &work, &mut in_work);
    assert_eq!(in_work, Vec::<String>::new());
    assert!(!outside.exists());
    // What is new under the home is the store, the uploads and the server's own books.
    let mut after = Vec::new();
    files_under(fx.home.path(), fx.home.path(), &mut after);
    let books = [
        "projects/",
        "uploads/",
        "requests/",
        "cuts/",
        "activity.log",
        "access.log",
    ];
    let stray: Vec<&String> = after
        .iter()
        .filter(|f| !before.contains(f) && !books.iter().any(|b| f.starts_with(b)))
        .collect();
    assert!(stray.is_empty(), "{stray:?}");
}

/// Everything a caller can see of an answer, with the name it typed replaced; the date aside.
fn seen(r: &Reply, name: &str) -> (u16, Vec<(String, String)>, String) {
    let mut headers: Vec<(String, String)> = r
        .headers
        .iter()
        .filter(|(k, _)| k.as_str() != "date")
        .map(|(k, v)| (k.to_string(), v.to_str().unwrap().replace(name, "X")))
        .collect();
    headers.sort();
    let body = String::from_utf8(r.body.to_vec()).unwrap();
    (r.status, headers, body.replace(name, "X"))
}

#[test]
fn a_private_project_and_a_missing_one_answer_alike_and_in_alike_time() {
    let fx = Fixture::start("", "");
    runtime().block_on(async {
        let outsider = Client::new("project:otro:read");
        // Names of one length (`demo` is private), so that even the length of the body matches.
        let names = ["demo", "nada"];
        for (op, rest) in [
            ("log", json!({})),
            ("show", json!({"tx": 1})),
            ("tree", json!({"tx": 1})),
            ("cat", json!({"tx": 1, "path": "README.md"})),
            ("diff", json!({"tx": 1})),
            ("why", json!({"path": "README.md"})),
            ("blame", json!({"path": "README.md"})),
            ("derivatives", json!({})),
            ("trunk_tree", json!({})),
            ("trunk_records", json!({"from": 1})),
            ("trunk_blobs", json!({"tx": 1, "hashes": []})),
        ] {
            let mut anonymous = Vec::new();
            let mut token = Vec::new();
            for name in names {
                let mut args = rest.clone();
                args["project"] = json!(name);
                anonymous.push(seen(&anon(&fx, op, args.clone()).await, name));
                token.push(seen(&fx.call(&outsider, false, op, args).await, name));
            }
            assert_eq!(anonymous[0], anonymous[1], "{op}");
            assert_eq!(token[0], token[1], "{op}");
            assert_eq!((anonymous[0].0, token[0].0), (401, 403), "{op}");
        }
        // The same rough class of time: medians of alternating requests, with a wide margin so that a
        // loaded machine does not matter; an extra open of a store would not fit in it.
        for with_token in [false, true] {
            let mut took = [Vec::new(), Vec::new()];
            for _ in 0..21 {
                for (i, name) in names.iter().enumerate() {
                    let args = json!({"project": name});
                    let started = std::time::Instant::now();
                    if with_token {
                        fx.call(&outsider, false, "log", args).await;
                    } else {
                        anon(&fx, "log", args).await;
                    }
                    took[i].push(started.elapsed());
                }
            }
            let [private, missing] = took.map(|mut t| {
                t.sort();
                t[t.len() / 2]
            });
            let slack = std::time::Duration::from_millis(25);
            assert!(
                private < missing * 4 + slack && missing < private * 4 + slack,
                "private {private:?}, missing {missing:?} (token: {with_token})"
            );
        }
    });
}

#[test]
fn many_accounts_behind_one_address_share_its_budget() {
    let fx = Fixture::start("\n[net.limits]\nper_ip_outsider_units = 3\n", "");
    fx.local("project_access", json!({"project": "demo", "public": true}));
    runtime().block_on(async {
        let show = json!({"project": "demo", "tx": 1});
        for person in ["ana", "eva", "leo"] {
            let mut who = Client::new("project:otro:read");
            who.human = Some(person);
            assert_eq!(fx.call(&who, false, "show", show.clone()).await.status, 200);
        }
        let mut next = Client::new("project:otro:read");
        next.human = Some("noa");
        let r = fx.call(&next, false, "show", show.clone()).await;
        assert_eq!(r.status, 429, "{:?}", r.json());
        assert!(r.headers.contains_key("retry-after"));
        // A member is not counted there.
        let member = Client::new("project:demo:read");
        assert_eq!(fx.call(&member, false, "show", show).await.status, 200);
    });
}

#[test]
fn a_reader_without_scope_sees_names_and_no_email_address() {
    let fx = Fixture::start("", "");
    let folder = fx.local(
        "start",
        json!({"project": "demo", "task": "t", "agent": "a", "human": "carla@ejemplo.com"}),
    );
    let path = std::path::PathBuf::from(folder["path"].as_str().unwrap());
    std::fs::write(path.join("correo.txt"), "contacto@ejemplo.com\n").unwrap();
    fx.local(
        "land",
        json!({
            "folder": folder["folder"], "agent": "a",
            "motive": "arreglo de Bo <bo@ejemplo.com>",
            "notes": "preguntar a dora@ejemplo.com",
            "git": {
                "commit": "0123456789012345678901234567890123456789",
                "author": "Eloy <eloy@ejemplo.com> 1 +0000",
                "committer": "Fina <fina@ejemplo.com> 1 +0000",
                "message": "arreglo\n\nCo-Authored-By: Gil <gil@ejemplo.com>\n",
            },
        }),
    );
    fx.local("project_access", json!({"project": "demo", "public": true}));
    let reads = [
        ("log", json!({"project": "demo"})),
        ("log", json!({"project": "demo", "path": "correo.txt"})),
        ("show", json!({"project": "demo", "tx": 2})),
        ("why", json!({"project": "demo", "path": "correo.txt"})),
        ("blame", json!({"project": "demo", "path": "correo.txt"})),
        ("diff", json!({"project": "demo", "tx": 2, "stat": true})),
    ];
    let records = |r: &Reply| {
        assert_eq!(r.status, 200, "{:?}", r.json());
        let data = r.json()["result"]["data"].as_str().unwrap().to_string();
        String::from_utf8(STANDARD.decode(data).unwrap()).unwrap()
    };
    runtime().block_on(async {
        let outsider = Client::new("project:otro:read");
        let member = Client::new("project:demo:read");
        for (op, args) in &reads {
            let a = anon(&fx, op, args.clone()).await;
            let o = fx.call(&outsider, false, op, args.clone()).await;
            for r in [a, o] {
                assert_eq!(r.status, 200, "{op}: {:?}", r.json());
                assert!(
                    !r.json().to_string().contains("@ejemplo"),
                    "{op}: {:?}",
                    r.json()
                );
            }
        }
        let shown = fx
            .call(&member, false, "show", json!({"project": "demo", "tx": 2}))
            .await;
        assert!(shown.json().to_string().contains("bo@ejemplo.com"));

        let from = json!({"project": "demo", "from": 2});
        let a = anon(&fx, "trunk_records", from.clone()).await;
        let o = fx
            .call(&outsider, false, "trunk_records", from.clone())
            .await;
        for text in [records(&a), records(&o)] {
            assert!(!text.contains("@ejemplo"), "{text}");
            for name in ["Eloy <>", "Fina <>", "Gil <>", "Bo <>"] {
                assert!(text.contains(name), "{name}: {text}");
            }
            // Still a record the replica can read.
            serde_json::from_str::<jig_types::TxRecord>(text.trim()).unwrap();
        }
        let m = fx.call(&member, false, "trunk_records", from).await;
        assert!(records(&m).contains("eloy@ejemplo.com"));
        // The contents of files are what they are.
        let cat = anon(
            &fx,
            "cat",
            json!({"project": "demo", "tx": 2, "path": "correo.txt", "inline": true}),
        )
        .await;
        assert_eq!(cat.json()["result"]["content"], "contacto@ejemplo.com\n");
        let why = anon(
            &fx,
            "why",
            json!({"project": "demo", "path": "correo.txt", "line": 1}),
        )
        .await;
        assert_eq!(why.json()["result"]["line"]["text"], "contacto@ejemplo.com");
    });
}

#[test]
fn the_seventeenth_read_without_scope_from_one_address_waits_and_a_member_does_not() {
    let fx = Fixture::start("\n[net.limits]\nper_ip_outsider_reads = 16\n", "");
    fx.local("project_access", json!({"project": "demo", "public": true}));
    let blame = || json!({"project": "demo", "path": "README.md"});
    let outsider = |person: usize| {
        let mut who = Client::new("project:otro:read");
        // An office: several people behind the address, none near their own caps.
        who.human = Some(["ana", "eva", "leo", "noa"][person % 4]);
        who
    };
    std::thread::scope(|scope| {
        // Dropped on the way out, also by a failed assertion: the held reads always end.
        let hold = Hold::of(&fx.server);
        let held: Vec<_> = (0..16)
            .map(|n| {
                let (fx, who) = (&fx, outsider(n));
                scope.spawn(move || {
                    runtime()
                        .block_on(fx.call(&who, false, "blame", blame()))
                        .status
                })
            })
            .collect();
        hold.arrived(16);
        runtime().block_on(async {
            let r = fx.call(&outsider(16), false, "blame", blame()).await;
            assert_eq!(r.status, 429, "{:?}", r.json());
            assert_eq!(r.json()["error"]["code"], "TooBusy");
            assert_eq!(r.json()["error"]["details"]["reason"], "ip");
            assert!(r.headers.contains_key("retry-after"), "{:?}", r.headers);
            // Without a token it is the same address.
            assert_eq!(anon(&fx, "blame", blame()).await.status, 429);
        });
        // A member is not refused: its read starts too, and is held like the sixteen.
        let fx = &fx;
        let member = scope.spawn(move || {
            let member = Client::new("project:demo:read");
            runtime()
                .block_on(fx.call(&member, false, "blame", blame()))
                .status
        });
        hold.arrived(17);
        drop(hold);
        assert_eq!(member.join().unwrap(), 200);
        for read in held {
            assert_eq!(read.join().unwrap(), 200);
        }
    });
    // The places came back.
    let r = runtime().block_on(fx.call(&outsider(0), false, "blame", blame()));
    assert_eq!(r.status, 200, "{:?}", r.json());
}

/// Everything a copy downloads of `priv` and everything it reads of it, as `who` (`None`: without a
/// token). Who wrote each change is left out: an outsider is told less of that, not of the files.
async fn copy_of_priv(fx: &Fixture, who: Option<&Client>) -> Vec<Value> {
    async fn ask(fx: &Fixture, who: Option<&Client>, op: &str, mut args: Value) -> Value {
        args["project"] = json!("priv");
        let r = match who {
            Some(who) => fx.call(who, false, op, args).await,
            None => anon(fx, op, args).await,
        };
        assert_eq!(r.status, 200, "{op}: {:?}", r.json());
        r.json()["result"].clone()
    }
    let decode = |v: &Value| STANDARD.decode(v.as_str().unwrap()).unwrap();
    let mut got = Vec::new();
    for tx in 1..=3 {
        let tree = ask(fx, who, "trunk_tree", json!({"tx": tx})).await;
        let manifest = jig_types::Manifest::from_bytes(&decode(&tree["data"])).unwrap();
        assert_eq!(tree["manifest"], json!(manifest.hash()));
        let hashes: Vec<String> = manifest.entries.values().map(|e| e.hash.to_hex()).collect();
        let blobs = ask(fx, who, "trunk_blobs", json!({"tx": tx, "hashes": hashes})).await;
        got.push(json!([tree["manifest"], tree["data"], blobs]));
    }
    let records = ask(fx, who, "trunk_records", json!({"from": 1})).await;
    for line in decode(&records["data"]).split(|b| *b == b'\n') {
        if !line.is_empty() {
            let r: jig_types::TxRecord = serde_json::from_slice(line).unwrap();
            got.push(json!([r.manifest, r.changes, r.motive]));
        }
    }
    for (op, args) in [
        ("tree", json!({})),
        ("diff", json!({"tx": "@1..@3"})),
        ("diff", json!({"tx": 2})),
    ] {
        got.push(ask(fx, who, op, args).await);
    }
    let cat = json!({"path": "secreto/uno.txt", "tx": 1, "inline": true});
    got.push(ask(fx, who, "cat", cat).await["content"].clone());
    let log = json!({"path": "secreto/uno.txt", "count": true});
    got.push(ask(fx, who, "log", log).await["total_matching"].clone());
    let shown = ask(fx, who, "show", json!({"tx": 3, "diff": true})).await;
    got.push(json!([shown["changes"], shown["manifest"], shown["diff"]]));
    got
}

#[test]
fn p11_with_private_paths_included_an_outsiders_copy_is_the_members() {
    let fx = Fixture::start("public_reads_include_private = true", "");
    with_private_paths(&fx);
    // One private file is left only in the history.
    fx.local(
        "land",
        json!({"project": "priv", "agent": "a", "motive": "tres", "files": [
            {"path": "secreto/uno.txt", "delete": true},
        ]}),
    );
    runtime().block_on(async {
        let member = copy_of_priv(&fx, Some(&Client::new("project:priv:read"))).await;
        assert!(json!(member).to_string().contains("secreto/uno.txt"));
        assert_eq!(copy_of_priv(&fx, None).await, member);
        let outsider = Client::new("project:otro:read");
        assert_eq!(copy_of_priv(&fx, Some(&outsider)).await, member);
    });
    // What leaves the server as an export still keeps them.
    let out = tempfile::tempdir().unwrap();
    let refused = fx.local_raw(
        "export",
        json!({"project": "priv", "tx": 1, "dest": out.path()}),
    );
    assert_eq!(
        refused["error"]["details"]["reason"], "private_paths",
        "{refused}"
    );
}

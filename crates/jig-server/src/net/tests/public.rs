//! P11, against a real listener: reading without a token. A project is private until an administrator
//! says otherwise; an anonymous reader gets a closed list of reads, never a write or an operation of
//! administration, and nothing that belongs to the swarm; the limits apply.

use serde_json::{Value, json};

use super::e2e::{Client, Fixture, Reply};
use super::{now_s, proof, unique};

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

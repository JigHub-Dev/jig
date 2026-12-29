//! Caps by what an identity owns, by address and by organization, and what a token may see or write.

use std::io::Read;
use std::time::Duration;

use serde_json::{Value, json};

use super::e2e::{Client, Fixture};

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn quota_of(fx: &Fixture, project: &str) -> Value {
    fx.local("project_quota", json!({"project": project}))["quota_bytes"].clone()
}

#[test]
fn one_address_holds_only_so_many_connections() {
    let fx = Fixture::start("", "");
    let mut held: Vec<std::net::TcpStream> = (0..80)
        .map(|_| std::net::TcpStream::connect(fx.addr()).unwrap())
        .collect();
    std::thread::sleep(Duration::from_millis(500));
    let closed = held
        .iter_mut()
        .filter_map(|c| {
            c.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
            matches!(c.read(&mut [0u8; 1]), Ok(0)).then_some(())
        })
        .count();
    assert_eq!(closed, 16, "64 of the 80 stay");
}

#[test]
fn heavy_reads_have_a_budget_by_person() {
    let fx = Fixture::start("", "");
    let me = Client::new("all:read");
    runtime().block_on(async {
        let mut refused = 0;
        for _ in 0..120 {
            let r = fx
                .call(
                    &me,
                    true,
                    "diff",
                    json!({"project": "demo", "tx": 1, "all": true}),
                )
                .await;
            if r.status == 429 {
                refused += 1;
            } else {
                assert_eq!(r.status, 200, "{:?}", r.json());
            }
        }
        assert!(refused > 0, "120 diffs of everything all passed");
        // What costs next to nothing still passes.
        let r = fx.call(&me, true, "ping", json!({})).await;
        assert_eq!(r.status, 200);
    });
}

#[test]
fn one_organization_holds_only_its_share_of_the_streams() {
    let fx = Fixture::start(
        "max_sse_streams = 8\n[net.limits]\nper_ip_streams = 100",
        "",
    );
    let people = ["a", "b", "c", "d", "e"];
    runtime().block_on(async {
        let mut open = Vec::new();
        let mut statuses = Vec::new();
        for person in people {
            let mut who = Client::new("all:read");
            who.human = Some(person);
            who.responsible = Some(("acme", "org"));
            let response = fx.sse(&who, "project=demo").await;
            statuses.push(response.status().as_u16());
            open.push(response);
        }
        assert_eq!(statuses, [200, 200, 200, 200, 429]);
        let mut other = Client::new("all:read");
        other.human = Some("f");
        other.responsible = Some(("otra", "org"));
        assert_eq!(fx.sse(&other, "project=demo").await.status(), 200);
    });
}

#[test]
fn runner_list_with_a_folder_and_no_project_is_refused() {
    let fx = Fixture::start("", "");
    let me = Client::new("project:demo:read");
    runtime().block_on(async {
        let r = fx
            .call(&me, true, "runner_list", json!({"folder": "demo-01"}))
            .await;
        assert_eq!(r.status, 400, "{:?}", r.json());
    });
}

#[test]
fn a_token_that_only_reads_writes_nothing_in_a_diary() {
    let fx = Fixture::start("", "");
    let mut stranger = Client::new("project:otro:read");
    stranger.sub = "de-fuera";
    let mut reader = Client::new("project:demo:read");
    reader.sub = "lector";
    runtime().block_on(async {
        for op in ["ping", "projects"] {
            let r = fx
                .call(&stranger, true, op, json!({"project": "demo"}))
                .await;
            assert_eq!(r.status, 200, "{:?}", r.json());
        }
        let r = fx
            .call(&stranger, true, "log", json!({"project": "demo"}))
            .await;
        assert_eq!(r.status, 403);
        let r = fx
            .call(&reader, true, "log", json!({"project": "demo"}))
            .await;
        assert_eq!(r.status, 200);
    });
    let diary = fx
        .local(
            "events",
            json!({"project": "demo", "after": 0, "limit": 1000}),
        )
        .to_string();
    assert!(!diary.contains("de-fuera"), "{diary}");
    assert!(!diary.contains("lector"), "{diary}");
}

#[test]
fn a_project_made_over_the_network_starts_with_a_quota() {
    let fx = Fixture::start("", "");
    let maker = Client::new("all:create");
    let admin_of_one = Client::new("project:dos:create project:dos:admin");
    let owner = Client::new("all:create all:admin");
    let new = |name: &str, quota: Option<u64>| {
        let mut args = json!({"project": name, "files": [{"path": "a.txt", "content": "a\n"}]});
        if let Some(q) = quota {
            args["quota_bytes"] = json!(q);
        }
        args
    };
    runtime().block_on(async {
        for (who, name, quota) in [
            (&maker, "uno", None),
            (&admin_of_one, "dos", Some(0)),
            (&owner, "tres", Some(0)),
        ] {
            let r = fx.call(who, true, "project_create", new(name, quota)).await;
            assert_eq!(r.status, 200, "{:?}", r.json());
        }
    });
    assert!(quota_of(&fx, "uno").is_u64(), "no quota by default");
    assert!(quota_of(&fx, "dos").is_u64(), "a project admin lifted it");
    assert!(quota_of(&fx, "tres").is_null());
}

#[test]
fn a_trusted_proxy_is_not_capped_and_the_address_it_forwards_is() {
    let fx = Fixture::start("behind_proxy = true\n[net.limits]\nper_ip_streams = 1", "");
    let mut held: Vec<std::net::TcpStream> = (0..80)
        .map(|_| std::net::TcpStream::connect(fx.addr()).unwrap())
        .collect();
    std::thread::sleep(Duration::from_millis(500));
    let closed = held
        .iter_mut()
        .filter_map(|c| {
            c.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
            matches!(c.read(&mut [0u8; 1]), Ok(0)).then_some(())
        })
        .count();
    assert_eq!(closed, 0, "the proxy carries everybody's");
    drop(held);
    let person = |name| {
        let mut who = Client::new("all:read");
        who.human = Some(name);
        who
    };
    let (a, b, c) = (person("a"), person("b"), person("c"));
    runtime().block_on(async {
        let first = fx.sse_from(&a, "project=demo", Some("203.0.113.1")).await;
        assert_eq!(first.status(), 200);
        let same = fx.sse_from(&b, "project=demo", Some("203.0.113.1")).await;
        assert_eq!(same.status(), 429, "one forwarded address, one place");
        let other = fx.sse_from(&c, "project=demo", Some("203.0.113.2")).await;
        assert_eq!(other.status(), 200);
        // Speaking for itself, as a service next to `jigd`, it is counted under no address.
        let own = fx.sse(&b, "project=demo").await;
        let too = fx.sse(&c, "project=demo").await;
        assert_eq!((own.status().as_u16(), too.status().as_u16()), (200, 200));
    });
}

/// `[[net.limits.identity]]` for the clients of the tests.
fn exception(sub: &str, more: &str) -> String {
    format!(
        "[[net.limits.identity]]\nissuer = \"{}\"\nclient_id = \"client-1\"\nsub = \"{sub}\"\n\
         requests = 8\nstreams = 8\n{more}\n",
        super::ISS
    )
}

#[test]
fn an_exception_pays_only_the_budget_it_was_given() {
    let limits = format!(
        "[net.limits]\nread_units_per_min = 60\n{}{}{}",
        exception("free", ""),
        exception("raised", "read_units_per_min = 600"),
        exception("low", "read_units_per_min = 60"),
    );
    let fx = Fixture::start(&limits, "");
    runtime().block_on(async {
        for (sub, passing) in [("agent-x", 1), ("free", 4), ("raised", 4), ("low", 1)] {
            let mut who = Client::new("all:read");
            who.sub = sub;
            let mut passed = 0;
            for _ in 0..4 {
                let args = json!({"project": "demo", "tx": 1, "all": true});
                let r = fx.call(&who, true, "diff", args).await;
                passed += u32::from(r.status == 200);
            }
            assert_eq!(passed, passing, "{sub}");
        }
    });
}

#[test]
fn an_exception_holds_the_organization_places_it_was_given() {
    let limits = format!(
        "max_sse_streams = 64\n[net.limits]\nper_ip_streams = 100\nper_org_streams = 1\n{}{}",
        exception("free", ""),
        exception("two", "per_org_streams = 2"),
    );
    let fx = Fixture::start(&limits, "");
    runtime().block_on(async {
        for (sub, org, statuses) in [
            ("free", "uno", [200, 200, 200]),
            ("two", "dos", [200, 200, 429]),
        ] {
            let mut who = Client::new("all:read");
            who.sub = sub;
            who.responsible = Some((org, "org"));
            let mut open = Vec::new();
            for _ in 0..3 {
                open.push(fx.sse(&who, "project=demo").await);
            }
            let said: Vec<u16> = open.iter().map(|r| r.status().as_u16()).collect();
            assert_eq!(said, statuses, "{sub}");
        }
    });
}

#[test]
fn a_copy_starts_with_the_default_quota_or_the_larger_one_of_its_source() {
    let fx = Fixture::start("", "");
    let maker = Client::new("all:create all:read");
    let gib = 1u64 << 30;
    fx.local(
        "project_quota",
        json!({"project": "demo", "quota_bytes": gib}),
    );
    let copy = |from: &str, to: &str| json!({"project": from, "as": to});
    runtime().block_on(async {
        let r = fx
            .call(&maker, true, "project_copy", copy("demo", "small"))
            .await;
        assert_eq!(r.status, 200, "{:?}", r.json());
    });
    assert_eq!(quota_of(&fx, "small"), json!(10 * gib));
    fx.local(
        "project_quota",
        json!({"project": "demo", "quota_bytes": 20 * gib}),
    );
    runtime().block_on(async {
        let r = fx
            .call(&maker, true, "project_copy", copy("demo", "large"))
            .await;
        assert_eq!(r.status, 200, "{:?}", r.json());
    });
    assert_eq!(quota_of(&fx, "large"), json!(20 * gib));
}

#[test]
fn heavy_reads_of_any_shape_spend_the_budget() {
    let fx = Fixture::start("[net.limits]\nread_units_per_min = 30", "");
    fx.local(
        "land",
        json!({"project": "demo", "agent": "a", "motive": "m",
            "files": [{"path": "big.txt", "content": "0123456789abcde\n".repeat(1 << 16)}]}),
    );
    let shapes = [
        ("log", json!({"project": "demo", "before": 9})),
        ("stats", json!({"project": "demo"})),
        ("trunk_records", json!({"project": "demo"})),
        (
            "cat",
            json!({"project": "demo", "path": "big.txt", "offset": 0, "length": 1}),
        ),
    ];
    runtime().block_on(async {
        for (n, (op, args)) in shapes.into_iter().enumerate() {
            let mut who = Client::new("all:read");
            who.human = Some(["a", "b", "c", "d"][n]);
            let mut refused = false;
            for _ in 0..20 {
                refused |= fx.call(&who, true, op, args.clone()).await.status == 429;
            }
            assert!(refused, "{op}");
        }
    });
}

#[test]
fn an_identity_owns_only_so_many_projects_and_a_reader_leaves_no_trace_on_the_source() {
    let fx = Fixture::start("[net.limits]\nprojects_per_identity = 2", "");
    let me = Client::new("project:demo:read all:create");
    runtime().block_on(async {
        for (name, status) in [("uno", 200), ("dos", 200), ("tres", 413)] {
            let args = json!({"project": "demo", "as": name});
            let r = fx.call(&me, true, "project_copy", args).await;
            assert_eq!(r.status == 200, status == 200, "{name}: {:?}", r.json());
        }
        let args = json!({"project": "cuatro", "files": [{"path": "a", "content": "a"}]});
        let r = fx.call(&me, true, "project_create", args).await;
        assert_eq!(
            r.json()["error"]["details"]["reason"],
            "projects_per_identity"
        );
    });
    let diary = fx.local(
        "events",
        json!({"project": "demo", "after": 0, "limit": 1000}),
    );
    assert!(!diary.to_string().contains("derivative_created"), "{diary}");
}

#[test]
fn health_warns_before_an_identity_reaches_what_it_may_own() {
    let problems = |fx: &Fixture| fx.local("health", json!({}))["problems"].to_string();
    let create = |fx: &Fixture, name: &str| {
        let args = json!({"project": name, "files": [{"path": "a", "content": "a"}]});
        runtime().block_on(async {
            let me = Client::new("all:create");
            let r = fx.call(&me, true, "project_create", args).await;
            assert_eq!(r.status, 200, "{:?}", r.json());
        });
    };
    // By count: four of five is 80%, not more.
    let fx = Fixture::start("[net.limits]\nprojects_per_identity = 5", "");
    for name in ["a", "b", "c", "d"] {
        create(&fx, name);
    }
    assert!(!problems(&fx).contains("se acerca"), "{}", problems(&fx));
    create(&fx, "e");
    let said = problems(&fx);
    assert!(
        said.contains("la identidad agent-x (emisor https://issuer.test, main) se acerca"),
        "{said}"
    );
    assert!(said.contains("[[net.limits.identity]]"), "{said}");
    // By quota: each starts with 10 GiB.
    let fx = Fixture::start("[net.limits]\nprojects_quota_gb = 20", "");
    create(&fx, "a");
    assert!(!problems(&fx).contains("se acerca"));
    create(&fx, "b");
    assert!(problems(&fx).contains("se acerca"));
    // An entry that lifts it silences it.
    let lifted = format!(
        "[net.limits]\nprojects_quota_gb = 20\n{}",
        exception("agent-x", "projects_quota_gb = 1000")
    );
    let fx = Fixture::start(&lifted, "");
    create(&fx, "a");
    create(&fx, "b");
    assert!(!problems(&fx).contains("se acerca"), "{}", problems(&fx));
    // A server that only hosts and names no service.
    let alone = "solo aloja y no tiene ningún";
    let fx = Fixture::start("[server]\nhost_only = true", "");
    assert!(problems(&fx).contains(alone));
    let named = format!("[server]\nhost_only = true\n{}", exception("web", ""));
    assert!(!problems(&Fixture::start(&named, "")).contains(alone));
}

#[test]
fn two_issuers_with_the_same_sub_hold_their_own_projects() {
    let keys = tempfile::tempdir().unwrap();
    let other = super::Ed::new();
    let jwks = keys.path().join("jwks.json");
    std::fs::write(&jwks, json!({"keys": [other.kid_jwk("k1")]}).to_string()).unwrap();
    let issuer = format!(
        "[auth.issuers.other]\niss = \"https://other.test\"\naudience = \"{}\"\njwks = \"file://{}\"\n",
        super::e2e::PUBLIC,
        jwks.display()
    );
    let fx = Fixture::start("[net.limits]\nprojects_per_identity = 2", &issuer);
    let me = Client::new("all:create");
    let args = |name: &str| json!({"project": name, "files": [{"path": "a", "content": "a"}]});
    let by_other = |name: &str| {
        let now = super::now_s();
        let mut claims = super::claims(
            now,
            super::e2e::PUBLIC,
            "all:create",
            Some(&me.key.thumbprint()),
        );
        claims["iss"] = json!("https://other.test");
        let token = super::jwt(&other, &super::header("Ed25519", "k1"), &claims);
        let url = format!("{}/v1/project_create", super::e2e::PUBLIC);
        let proof = super::proof(&me.key, "POST", &url, &token, now, &super::unique());
        let body = json!({"id": "", "op": "project_create", "args": args(name)});
        Fixture::request(
            "POST",
            "/v1/project_create",
            Some(&token),
            Some(&proof),
            body.to_string().into_bytes(),
        )
    };
    // One from before the issuer was recorded: it is in no issuer's bucket.
    fx.local("project_create", args("old"));
    std::fs::write(
        fx.home.path().join("projects/old/server.json"),
        r#"{"owner":"agent-x"}"#,
    )
    .unwrap();
    runtime().block_on(async {
        for (name, status) in [("a", 200), ("b", 200), ("c", 413)] {
            let r = fx.call(&me, true, "project_create", args(name)).await;
            assert_eq!(r.status == 200, status == 200, "{name}: {:?}", r.json());
        }
        for (name, passes) in [("d", true), ("e", true), ("f", false)] {
            let r = fx.exec(true, by_other(name)).await;
            assert_eq!(r.status == 200, passes, "{name}: {:?}", r.json());
        }
    });
    let said = fx.local("health", json!({}))["problems"].to_string();
    assert!(
        said.contains(&format!("agent-x (emisor {}, main)", super::ISS)),
        "{said}"
    );
    assert!(
        said.contains("agent-x (emisor https://other.test, other)"),
        "{said}"
    );
}

#[test]
fn what_an_identity_owns_follows_its_iss_and_not_the_label() {
    let keys = tempfile::tempdir().unwrap();
    let other = super::Ed::new();
    let jwks = keys.path().join("jwks.json");
    std::fs::write(&jwks, json!({"keys": [other.kid_jwk("k1")]}).to_string()).unwrap();
    let me = Client::new("all:create");
    let start = |label: &str, iss: &str| {
        let issuer = format!(
            "[auth.issuers.{label}]\niss = \"{iss}\"\naudience = \"{}\"\njwks = \"file://{}\"\n",
            super::e2e::PUBLIC,
            jwks.display()
        );
        Fixture::start("[net.limits]\nprojects_per_identity = 1", &issuer)
    };
    let args = |name: &str| json!({"project": name, "files": [{"path": "a", "content": "a"}]});
    let create = |fx: &Fixture, iss: &str, name: &str| {
        let now = super::now_s();
        let thumb = me.key.thumbprint();
        let mut claims = super::claims(now, super::e2e::PUBLIC, "all:create", Some(&thumb));
        claims["iss"] = json!(iss);
        let token = super::jwt(&other, &super::header("Ed25519", "k1"), &claims);
        let url = format!("{}/v1/project_create", super::e2e::PUBLIC);
        let proof = super::proof(&me.key, "POST", &url, &token, now, &super::unique());
        let body = json!({"id": "", "op": "project_create", "args": args(name)});
        let req = Fixture::request(
            "POST",
            "/v1/project_create",
            Some(&token),
            Some(&proof),
            body.to_string().into_bytes(),
        );
        runtime().block_on(async { fx.exec(true, req).await.status })
    };
    let record = |fx: &Fixture| fx.home.path().join("projects/mine/server.json");
    let first = start("before", "https://one.test");
    assert_eq!(create(&first, "https://one.test", "mine"), 200);
    let kept = std::fs::read_to_string(record(&first)).unwrap();
    assert!(
        kept.contains("https://one.test") && !kept.contains("before"),
        "{kept}"
    );
    // The same project in a server whose configuration says something else.
    let with_it = |label: &str, iss: &str| {
        let fx = start(label, iss);
        fx.local("project_create", args("mine"));
        std::fs::write(record(&fx), &kept).unwrap();
        fx
    };
    let renamed = with_it("after", "https://one.test");
    assert_eq!(create(&renamed, "https://one.test", "more"), 507);
    let repointed = with_it("before", "https://two.test");
    assert_eq!(create(&repointed, "https://two.test", "more"), 200);
}

#[test]
fn health_takes_an_entry_only_if_issuer_client_and_sub_all_match() {
    let entry = |client: &str| {
        format!(
            "[[net.limits.identity]]\nissuer = \"{}\"\nclient_id = \"{client}\"\nsub = \"agent-x\"\n\
             requests = 8\nstreams = 8\nprojects_per_identity = 100\n",
            super::ISS
        )
    };
    let args = |name: &str| json!({"project": name, "files": [{"path": "a", "content": "a"}]});
    let limits = "[net.limits]\nprojects_per_identity = 2\n";
    for (client, right) in [("client-1", true), ("client-l", false)] {
        let fx = Fixture::start(&format!("{limits}{}", entry(client)), "");
        let me = Client::new("all:create");
        runtime().block_on(async {
            for name in ["a", "b"] {
                let r = fx.call(&me, true, "project_create", args(name)).await;
                assert_eq!(r.status, 200, "{:?}", r.json());
            }
        });
        for (scope, status) in [("all:read", 403), ("all:admin", 200)] {
            let asker = Client::new(scope);
            let r = runtime().block_on(fx.call(&asker, true, "health", json!({})));
            assert_eq!(r.status, status, "{scope}: {:?}", r.json());
            let said = r.json().to_string();
            let shown = status == 200 && !right;
            assert_eq!(
                said.contains("client_id distinto"),
                shown,
                "{scope}: {said}"
            );
            assert_eq!(said.contains("agent-x"), shown, "{scope}: {said}");
        }
        let said = fx.local("health", json!({}))["problems"].to_string();
        assert_eq!(!said.contains("se acerca a su tope"), right, "{said}");
        assert_eq!(!said.contains("client_id distinto"), right, "{said}");
        if !right {
            assert!(
                said.contains("client-1") && said.contains("client-l"),
                "{said}"
            );
            // Projects from before the client was recorded cannot be checked.
            for name in ["a", "b"] {
                let file = fx.home.path().join(format!("projects/{name}/server.json"));
                let text = std::fs::read_to_string(&file).unwrap();
                let mut record: Value = serde_json::from_str(&text).unwrap();
                record.as_object_mut().unwrap().remove("owner_client");
                std::fs::write(&file, record.to_string()).unwrap();
            }
            let said = fx.local("health", json!({}))["problems"].to_string();
            assert!(said.contains("entrada sin comprobar"), "{said}");
        }
    }
}

#[test]
fn creations_and_copies_at_once_stop_at_the_cap() {
    let fx = Fixture::start("[net.limits]\nprojects_per_identity = 3", "");
    let me = Client::new("all:read all:create");
    let passed = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for n in 0..12 {
            let (fx, me, passed) = (&fx, &me, &passed);
            scope.spawn(move || {
                let name = format!("p{n}");
                let (op, args) = if n % 2 == 0 {
                    (
                        "project_create",
                        json!({"project": name, "files": [{"path": "a", "content": "a"}]}),
                    )
                } else {
                    ("project_copy", json!({"project": "demo", "as": name}))
                };
                let r = runtime().block_on(fx.call(me, true, op, args));
                if r.status == 200 {
                    passed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
            });
        }
    });
    assert_eq!(passed.load(std::sync::atomic::Ordering::SeqCst), 3);
    let listed = fx.local("projects", json!({}));
    // The three made here and `demo`, made on the local socket.
    assert_eq!(listed["projects"].as_array().unwrap().len(), 4, "{listed}");
}

#[test]
fn two_issuer_labels_with_one_iss_share_a_budget() {
    use crate::net::http::{org_of, own_key, person_of};
    let under = |label: &str, iss: &str| {
        let mut who = super::account("agente", Some("ana"));
        who.issuer = label.into();
        who.iss = iss.into();
        who.responsible = Some("acme".into());
        who.responsible_kind = Some("org".into());
        who
    };
    let one = under("main", "https://one.test");
    let renamed = under("other", "https://one.test");
    let elsewhere = under("main", "https://two.test");
    assert_eq!(person_of(&one), person_of(&renamed));
    assert_eq!(own_key(&one), own_key(&renamed));
    assert_eq!(org_of(&one), org_of(&renamed));
    assert_ne!(person_of(&one), person_of(&elsewhere));
    assert_ne!(own_key(&one), own_key(&elsewhere));
    assert_ne!(org_of(&one), org_of(&elsewhere));
}

#[test]
fn health_and_ping_over_the_network_reveal_nothing() {
    let fx = Fixture::start("", "");
    let reader = Client::new("all:read");
    runtime().block_on(async {
        let open = Fixture::request("GET", "/v1/health", None, None, vec![]);
        let r = fx.exec(true, open).await;
        assert_eq!(r.json(), json!({"ok": true, "result": {"status": "ok"}}));
        let r = fx.call(&reader, true, "health", json!({})).await;
        assert_eq!(r.status, 403, "{:?}", r.json());
        let ping = fx.call(&reader, true, "ping", json!({})).await.json();
        assert!(ping["result"].get("home").is_none() && ping["result"].get("pid").is_none());
        let home = fx.home.path().display().to_string();
        assert!(!ping.to_string().contains(&home), "{ping}");
    });
}

#[test]
fn owner_and_organization_both_survive() {
    let fx = Fixture::start("", "");
    let mut maker = Client::new("all:create");
    maker.responsible = Some(("acme", "org"));
    maker.group = Some("https://issuer.test org:acme");
    let admin = Client::new("all:create all:read all:admin");
    runtime().block_on(async {
        let args = json!({"project": "uno", "files": [{"path": "a", "content": "a"}]});
        let r = fx.call(&maker, true, "project_create", args).await;
        assert_eq!(r.status, 200, "{:?}", r.json());
        let args = json!({"project": "demo", "as": "dos", "group": "https://issuer.test org:acme"});
        let r = fx.call(&admin, true, "project_copy", args).await;
        assert_eq!(r.status, 200, "{:?}", r.json());
    });
    for name in ["uno", "dos"] {
        let file = fx.home.path().join(format!("projects/{name}/server.json"));
        let record: Value = serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap();
        assert_eq!(record["owner"], "agent-x", "{name}: {record}");
        assert_eq!(record["owner_issuer"], super::ISS, "{name}: {record}");
        assert_eq!(
            record["group"], "https://issuer.test org:acme",
            "{name}: {record}"
        );
    }
}

/// A Git repository with one commit in `at`.
fn repository(at: &std::path::Path) {
    std::fs::create_dir_all(at).unwrap();
    std::fs::write(at.join("a.txt"), "uno\n").unwrap();
    for args in [
        &["init", "-q"][..],
        &["add", "."],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.test",
            "commit",
            "-qm",
            "m",
        ],
    ] {
        let done = std::process::Command::new("git")
            .args(args)
            .current_dir(at)
            .status()
            .unwrap();
        assert!(done.success());
    }
}

/// A server that only hosts, with `root` as its one import root.
fn hosting(root: &std::path::Path) -> Fixture {
    let extra = format!(
        "[server]\nhost_only = true\n[intake]\nimport_roots = [\"{}\"]",
        root.display()
    );
    Fixture::start(&extra, "")
}

#[test]
fn a_server_that_only_hosts_lets_its_administrator_import_from_the_roots() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    repository(&repo);
    let fx = hosting(root.path());
    let admin = Client::new("all:admin");
    runtime().block_on(async {
        for (op, args) in [
            ("git_import", json!({"project": "cloned", "repo": repo})),
            ("import", json!({"project": "copied", "dir": repo})),
        ] {
            let r = fx.call(&admin, true, op, args).await;
            assert_eq!(r.json()["ok"], true, "{op}: {:?}", r.json());
        }
    });
}

#[test]
fn a_server_that_only_hosts_imports_no_folder_for_a_users_token() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    repository(&repo);
    let fx = hosting(root.path());
    runtime().block_on(async {
        for scope in [
            "all:create all:read",
            "project:nuevo:create project:nuevo:admin",
            "all:create all:gc all:git_import all:import",
        ] {
            let who = Client::new(scope);
            let args = json!({"project": "nuevo", "repo": repo, "server_admin": true});
            let r = fx.call(&who, true, "git_import", args).await;
            assert_eq!(r.json()["ok"], false, "{scope}: {:?}", r.json());
            assert_eq!(r.json()["error"]["code"], "Forbidden", "{scope}");
            assert_eq!(r.json()["error"]["details"]["reason"], "import_root");
            let args = json!({"project": "nuevo", "dir": repo, "server_admin": true});
            let r = fx.call(&who, true, "import", args).await;
            assert_eq!(r.json()["ok"], false, "{scope}: {:?}", r.json());
            assert_eq!(r.json()["error"]["details"]["reason"], "no_server_folders");
        }
    });
}

#[test]
fn a_link_out_of_the_import_roots_is_refused_to_the_administrator_too() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let repo = outside.path().join("repo");
    repository(&repo);
    let link = root.path().join("link");
    jig_fs::os::symlink(&repo, &link).unwrap();
    let through = root.path().join("parent");
    jig_fs::os::symlink(outside.path(), &through).unwrap();
    let fx = hosting(root.path());
    let admin = Client::new("all:admin");
    runtime().block_on(async {
        for path in [link, through.join("repo")] {
            for (op, key) in [("git_import", "repo"), ("import", "dir")] {
                let mut args = json!({"project": "nuevo"});
                args[key] = json!(path);
                let r = fx.call(&admin, true, op, args).await;
                assert_eq!(r.json()["ok"], false, "{op}: {:?}", r.json());
                assert_eq!(r.json()["error"]["details"]["reason"], "import_root");
            }
        }
    });
}

fn git(dir: &std::path::Path, args: &[&str]) -> String {
    let done = std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.test"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(done.status.success(), "git {args:?}");
    String::from_utf8_lossy(&done.stdout).trim().to_string()
}

/// A clone of the Git mirror of `demo` at `at` with one commit of its own: the arguments that push it.
fn push_of_a_clone(fx: &Fixture, at: &std::path::Path) -> Value {
    let mirror = fx.local("git_mirror", json!({"project": "demo", "sync": true}));
    let path = mirror["path"].as_str().unwrap();
    let to = at.to_str().unwrap();
    git(
        &std::env::temp_dir(),
        &["clone", "-q", "--no-local", path, to],
    );
    std::fs::write(at.join("nuevo.txt"), "n\n").unwrap();
    git(at, &["add", "-A"]);
    git(at, &["commit", "-q", "-m", "mine"]);
    let sha = git(at, &["rev-parse", "HEAD"]);
    json!({"project": "demo", "gitdir": at, "sha": sha, "base": mirror["head_commit"]})
}

#[test]
fn a_server_that_only_hosts_takes_a_push_from_the_roots_from_its_administrator_only() {
    let root = tempfile::tempdir().unwrap();
    let fx = hosting(root.path());
    let push = push_of_a_clone(&fx, &root.path().join("repo"));
    runtime().block_on(async {
        let user = Client::new("project:demo:admin project:demo:land all:gc all:git_push");
        let mut forged = push.clone();
        forged["server_admin"] = json!(true);
        let r = fx.call(&user, true, "git_push", forged).await;
        assert_eq!(r.status, 422, "{:?}", r.json());
        assert_eq!(r.json()["error"]["details"]["reason"], "no_server_folders");
        let r = fx
            .call(&Client::new("all:admin"), true, "git_push", push)
            .await;
        assert_eq!(r.json()["ok"], true, "{:?}", r.json());
        assert_eq!(r.json()["result"]["commits"], 1);
    });
}

/// The two `extensions` keys of such a repository are harmless, and its commit names are 64 long.
#[test]
fn a_sha256_reftable_repository_in_the_roots_is_imported_and_pushed_from() {
    let root = tempfile::tempdir().unwrap();
    let git = |at: &std::path::Path, args: &[&str]| {
        let done = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.test"])
            .args(args)
            .current_dir(at)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&done.stdout).trim().to_string();
        (done.status.success(), said)
    };
    let repo = root.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let init = [
        "init",
        "-q",
        "-b",
        "main",
        "--object-format=sha256",
        "--ref-format=reftable",
    ];
    if !git(&repo, &init).0 {
        eprintln!("AVISO: este git no hace repositorios SHA-256 con reftable; se salta la prueba");
        return;
    }
    let commit = |name: &str| {
        std::fs::write(repo.join(name), name).unwrap();
        assert!(git(&repo, &["add", "."]).0);
        assert!(git(&repo, &["commit", "-qm", name]).0);
        git(&repo, &["rev-parse", "HEAD"]).1
    };
    let base = commit("uno");
    let fx = hosting(root.path());
    let admin = Client::new("all:admin");
    runtime().block_on(async {
        let args = json!({"project": "long", "repo": repo});
        let r = fx.call(&admin, true, "git_import", args).await;
        assert_eq!(r.json()["ok"], true, "{:?}", r.json());
        // The mirror writes the imported commit back with the same name: it is the base.
        let sha = commit("dos");
        let args = json!({"project": "long", "gitdir": repo, "sha": sha, "base": base});
        let r = fx.call(&admin, true, "git_push", args).await;
        assert_eq!(r.json()["ok"], true, "{:?}", r.json());
        assert_eq!(r.json()["result"]["commits"], 1);
        assert_eq!(r.json()["result"]["head"], json!(sha));
    });
}

#[test]
fn a_push_through_a_link_out_of_the_import_roots_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let fx = hosting(root.path());
    let push = push_of_a_clone(&fx, &outside.path().join("repo"));
    let link = root.path().join("link");
    jig_fs::os::symlink(outside.path().join("repo"), &link).unwrap();
    let through = root.path().join("parent");
    jig_fs::os::symlink(outside.path(), &through).unwrap();
    let admin = Client::new("all:admin");
    runtime().block_on(async {
        for path in [link, through.join("repo")] {
            let mut args = push.clone();
            args["gitdir"] = json!(path);
            let r = fx.call(&admin, true, "git_push", args).await;
            assert_eq!(r.json()["ok"], false, "{:?}", r.json());
            assert_eq!(r.json()["error"]["details"]["reason"], "import_root");
        }
    });
}

#[test]
fn the_caps_of_a_request_and_of_a_project_hold_for_the_administrator_too() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    repository(&repo);
    let fx = hosting(root.path());
    let push = push_of_a_clone(&fx, &root.path().join("clone"));
    let tip = || fx.server.project("demo").unwrap().store.tip().0;
    let before = tip();
    fx.local(
        "project_quota",
        json!({"project": "demo", "quota_bytes": 1}),
    );
    let admin = Client::new("all:admin");
    runtime().block_on(async {
        for (op, args) in [
            (
                "git_import",
                json!({"project": "cloned", "repo": repo, "quota_bytes": 1}),
            ),
            (
                "import",
                json!({"project": "copied", "dir": repo, "quota_bytes": 1}),
            ),
            ("git_push", push),
        ] {
            let r = fx.call(&admin, true, op, args).await;
            assert_eq!(r.json()["ok"], false, "{op}: {:?}", r.json());
            assert_eq!(r.json()["error"]["code"], "QuotaExceeded", "{op}");
        }
    });
    for name in ["cloned", "copied"] {
        assert!(fx.server.project(name).is_err(), "{name}");
    }
    assert_eq!(tip(), before);
}

#[test]
fn the_disk_cap_of_the_whole_server_holds_for_the_administrator_too() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    repository(&repo);
    // The demo project, imported through the socket, already takes more than nothing.
    let extra = format!(
        "[server]\nhost_only = true\n[intake]\nimport_roots = [\"{}\"]\n[net.limits]\nprojects_total_quota_gb = 0",
        root.path().display()
    );
    let fx = Fixture::start(&extra, "");
    let push = push_of_a_clone(&fx, &root.path().join("clone"));
    let tip = || fx.server.project("demo").unwrap().store.tip().0;
    let before = tip();
    let admin = Client::new("all:admin");
    let hash = jig_types::Hash::of(b"x").to_hex();
    let part = json!({"project": "demo", "hash": hash, "offset": 0, "data": "eA==", "last": true});
    let mut bundle = part.clone();
    bundle["project"] = json!("bundled");
    bundle["new"] = json!(true);
    let files = json!([{"path": "c.txt", "content": "c\n"}]);
    runtime().block_on(async {
        for (op, args) in [
            ("git_import", json!({"project": "cloned", "repo": repo})),
            ("import", json!({"project": "imported", "dir": repo})),
            (
                "project_create",
                json!({"project": "created", "files": files}),
            ),
            ("project_copy", json!({"project": "demo", "as": "copied"})),
            ("git_push", push),
            ("blob_put", part),
            ("git_bundle_put", bundle),
            (
                "land",
                json!({"project": "demo", "motive": "m", "files": files}),
            ),
        ] {
            let r = fx.call(&admin, true, op, args).await;
            assert_eq!(r.json()["ok"], false, "{op}: {:?}", r.json());
            assert_eq!(
                r.json()["error"]["details"]["reason"],
                "projects_total",
                "{op}: {:?}",
                r.json()
            );
        }
        let delete = json!({"project": "demo", "motive": "m",
            "files": [{"path": "src/a.rs", "delete": true}]});
        let r = fx.call(&admin, true, "land", delete).await;
        assert_eq!(r.json()["ok"], true, "{:?}", r.json());
    });
    assert_eq!(tip(), before + 1);
}

#[test]
fn the_quotas_of_the_projects_do_not_fill_the_disk_cap_of_the_administrator() {
    let fx = Fixture::start("[net.limits]\nprojects_total_quota_gb = 1", "");
    let create = |name: &str| {
        json!({"project": name, "quota_bytes": 2u64 << 30,
            "files": [{"path": "a.txt", "content": "a\n"}]})
    };
    runtime().block_on(async {
        // Two quotas of 2 GiB under a cap of 1 GiB: the disk holds a few bytes.
        let admin = Client::new("all:admin");
        for name in ["uno", "dos"] {
            let r = fx.call(&admin, true, "project_create", create(name)).await;
            assert_eq!(r.json()["ok"], true, "{name}: {:?}", r.json());
        }
        let args = json!({"project": "uno", "as": "copia"});
        let r = fx.call(&admin, true, "project_copy", args).await;
        assert_eq!(r.json()["ok"], true, "{:?}", r.json());
        let user = Client::new("all:create all:read");
        let r = fx.call(&user, true, "project_create", create("tres")).await;
        assert_eq!(r.json()["error"]["details"]["reason"], "projects_total");
    });
}

#[test]
fn a_dry_run_leaves_its_content_to_gc() {
    let fx = Fixture::start("", "");
    let text = "contenido que primero solo se prueba\n";
    let land = |dry: bool| {
        json!({"project": "demo", "agent": "a", "motive": "m", "dry_run": dry,
            "files": [{"path": "nuevo.txt", "content": text}]})
    };
    fx.local("land", land(true));
    let project = fx.server.project("demo").unwrap();
    assert!(
        project
            .store
            .contains(&jig_types::Hash::of(text.as_bytes()))
    );
    assert_eq!(fx.local("land", land(false))["landed"], true);
}

#[test]
fn refused_credentials_have_a_record_of_their_own() {
    let fx = Fixture::start("", "");
    runtime().block_on(async {
        let junk = Fixture::request("POST", "/v1/log", Some("basura"), None, b"{}".to_vec());
        assert_eq!(fx.exec(true, junk).await.status, 401);
    });
    let main = std::fs::read_to_string(fx.home.path().join("access.log")).unwrap_or_default();
    assert!(!main.contains("Unauthenticated"), "{main}");
    assert!(fx.access_log().contains("Unauthenticated"));
}

#[test]
fn rebuilding_the_search_index_is_not_a_read() {
    let fx = Fixture::start("", "");
    let me = Client::new("project:demo:read");
    runtime().block_on(async {
        let r = fx
            .call(
                &me,
                true,
                "search",
                json!({"project": "demo", "query": "a", "reindex": true}),
            )
            .await;
        assert_eq!(r.status, 403, "{:?}", r.json());
    });
}

#[test]
fn what_nobody_signed_rotates_nothing_of_the_access_log_away() {
    let fx = Fixture::start("", "");
    let log = || std::fs::read_to_string(fx.home.path().join("access.log")).unwrap_or_default();
    let before = log().len();
    runtime().block_on(async {
        for _ in 0..3 {
            let req = Fixture::request("POST", "/v1/log", None, None, vec![b' '; 100_000]);
            assert_eq!(fx.exec(true, req).await.status, 413);
        }
    });
    assert_eq!(log().len(), before);
    assert!(fx.access_log().contains("\"status\":413"));
}

#[test]
fn the_texts_of_a_presence_row_are_cut() {
    let fx = Fixture::start("", "");
    let long = "a".repeat(1 << 20);
    fx.local(
        "presence",
        json!({"project": "demo", "agent": "a", "task": "t", "base": "@1", "paths": [long]}),
    );
    // Sharing a path shows the other row's task and the path.
    let seen = fx.local(
        "presence",
        json!({"project": "demo", "agent": "b", "task": "t", "base": "@1", "paths": [long]}),
    );
    assert_eq!(seen["overlaps"][0]["agent"], "a", "no overlap");
    let shown = seen.to_string();
    assert!(!shown.contains(&"a".repeat(2049)), "{} bytes", shown.len());
    assert!(shown.contains(&"a".repeat(2048)));
}

/// `project_create` of one small file over the network; answers `details.reason` of a refusal.
async fn make(fx: &Fixture, who: &Client, name: &str) -> (u16, Value) {
    let args = json!({"project": name, "files": [{"path": "a", "content": "a"}]});
    let r = fx.call(who, true, "project_create", args).await;
    (r.status, r.json()["error"]["details"]["reason"].clone())
}

#[test]
fn a_making_that_fails_mid_way_gives_its_place_back() {
    let fx = Fixture::start("[net.limits]\nprojects_per_identity = 1", "");
    let me = Client::new("all:create");
    runtime().block_on(async {
        // Its place is taken before the content is stored, which its own quota then refuses.
        let args = json!({"project": "roto", "quota_bytes": 1,
            "files": [{"path": "a", "content": "a".repeat(4096)}]});
        let r = fx.call(&me, true, "project_create", args).await;
        assert_ne!(r.status, 200, "{:?}", r.json());
        assert_eq!(make(&fx, &me, "uno").await.0, 200);
        let (status, reason) = make(&fx, &me, "dos").await;
        assert_eq!((status, reason), (507, json!("projects_per_identity")));
    });
}

#[test]
fn two_clients_of_one_identity_share_its_cap() {
    let fx = Fixture::start("[net.limits]\nprojects_per_identity = 1", "");
    let first = Client::new("all:create");
    let mut second = Client::new("all:create");
    second.client_id = Some("client-2");
    runtime().block_on(async {
        assert_eq!(make(&fx, &first, "uno").await.0, 200);
        assert_eq!(make(&fx, &second, "dos").await.1, "projects_per_identity");
    });
}

#[test]
fn a_project_with_no_owner_counts_only_for_the_server() {
    // `demo` was imported on this machine: it has no owner.
    let limits = "[net.limits]\nprojects_per_identity = 2\nprojects_total = 2";
    let fx = Fixture::start(limits, "");
    let me = Client::new("all:create");
    runtime().block_on(async {
        assert_eq!(make(&fx, &me, "uno").await.0, 200);
        assert_eq!(make(&fx, &me, "dos").await.1, "projects_total");
        let args = json!({"project": "dos", "files": [{"path": "a", "content": "a"}]});
        let refused = fx.call(&me, true, "project_create", args).await.json();
        let why = refused["error"]["message"].as_str().unwrap();
        assert!(!why.contains(|c: char| c.is_ascii_digit()), "{why}");
        let admin = Client::new("all:create all:admin");
        assert_eq!(make(&fx, &admin, "tres").await.0, 200);
    });
}

#[test]
fn one_organization_owns_only_so_many_projects() {
    let fx = Fixture::start("[net.limits]\nprojects_per_org = 1", "");
    let of = |sub| {
        let mut who = Client::new("all:create");
        who.sub = sub;
        who.responsible = Some(("acme", "org"));
        who
    };
    runtime().block_on(async {
        assert_eq!(make(&fx, &of("a"), "uno").await.0, 200);
        assert_eq!(make(&fx, &of("b"), "dos").await.1, "projects_per_org");
        assert_eq!(make(&fx, &Client::new("all:create"), "tres").await.0, 200);
    });
}

#[test]
fn an_entry_without_caps_of_its_own_has_those_of_the_server_config() {
    let limits = format!(
        "[net.limits]\nprojects_per_identity = 1\n{}",
        exception("agent-x", "")
    );
    let fx = Fixture::start(&limits, "");
    let me = Client::new("all:create");
    runtime().block_on(async {
        assert_eq!(make(&fx, &me, "uno").await.0, 200);
        assert_eq!(make(&fx, &me, "dos").await.1, "projects_per_identity");
    });
}

#[test]
fn the_backup_of_a_deleted_project_counts_in_the_bytes_of_its_owner() {
    // Room for one project of 10 GiB and not a byte more.
    let fx = Fixture::start("[net.limits]\nprojects_quota_gb = 10", "");
    let me = Client::new("all:create");
    runtime().block_on(async {
        assert_eq!(make(&fx, &me, "uno").await.0, 200);
    });
    fx.local(
        "project_delete",
        json!({"project": "uno", "confirm": "uno"}),
    );
    runtime().block_on(async {
        assert_eq!(make(&fx, &me, "dos").await.1, "projects_per_identity");
    });
}

#[test]
fn a_server_without_a_default_quota_refuses_who_has_a_cap_in_bytes() {
    let fx = Fixture::start("[intake]\nnew_project_quota_mb = 0", "");
    runtime().block_on(async {
        let (status, reason) = make(&fx, &Client::new("all:create"), "uno").await;
        assert_eq!((status, reason), (507, json!("unbounded_project")));
        let admin = Client::new("all:create all:admin");
        assert_eq!(make(&fx, &admin, "dos").await.0, 200);
    });
    assert!(quota_of(&fx, "dos").is_null());
}

#[test]
fn each_way_of_making_a_project_starts_it_with_ten_gib() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("dir");
    let repo = root.path().join("repo");
    for at in [&dir, &repo] {
        std::fs::create_dir_all(at).unwrap();
        std::fs::write(at.join("a.txt"), "uno\n").unwrap();
    }
    for args in [
        &["init", "-q"][..],
        &["add", "."],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t.test",
            "commit",
            "-qm",
            "m",
        ],
    ] {
        let done = std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .status()
            .unwrap();
        assert!(done.success());
    }
    let extra = format!("[intake]\nimport_roots = [\"{}\"]", root.path().display());
    let fx = Fixture::start(&extra, "");
    let me = Client::new("all:create all:read");
    runtime().block_on(async {
        assert_eq!(make(&fx, &me, "created").await.0, 200);
        for (op, args) in [
            ("project_copy", json!({"project": "demo", "as": "copied"})),
            ("import", json!({"project": "imported", "dir": dir})),
            ("git_import", json!({"project": "cloned", "repo": repo})),
        ] {
            let r = fx.call(&me, true, op, args).await;
            assert_eq!(r.status, 200, "{op}: {:?}", r.json());
        }
    });
    for name in ["created", "copied", "imported", "cloned"] {
        assert_eq!(quota_of(&fx, name), json!(10u64 << 30), "{name}");
    }
}

#[test]
fn an_address_an_untrusted_peer_forwards_is_not_believed() {
    let fx = Fixture::start("[net.limits]\nper_ip_streams = 1", "");
    let person = |name| {
        let mut who = Client::new("all:read");
        who.human = Some(name);
        who
    };
    let (a, b) = (person("a"), person("b"));
    runtime().block_on(async {
        let first = fx.sse_from(&a, "project=demo", Some("203.0.113.1")).await;
        assert_eq!(first.status(), 200);
        let other = fx.sse_from(&b, "project=demo", Some("203.0.113.2")).await;
        assert_eq!(other.status(), 429, "both are the peer's address");
    });
}

async fn refused(fx: &Fixture, path: &str) -> u16 {
    let junk = Fixture::request("POST", path, Some("basura"), None, b"{}".to_vec());
    fx.exec(true, junk).await.status
}

#[test]
fn a_flood_of_refusals_with_long_paths_writes_little() {
    let fx = Fixture::start("", "");
    let path = format!("/v1/{}", "a".repeat(8000));
    let log = || std::fs::read_to_string(fx.home.path().join("access-denied.log")).unwrap();
    runtime().block_on(async {
        for _ in 0..40 {
            assert_eq!(refused(&fx, &path).await, 401);
        }
        let said = log();
        // Ten a second from one address; the flood may straddle a few seconds.
        assert!(said.lines().count() <= 33, "{} lines", said.lines().count());
        assert!(said.lines().all(|l| l.len() < 1500), "a long line");
        tokio::time::sleep(Duration::from_millis(1100)).await;
        refused(&fx, &path).await;
    });
    assert!(log().contains("suppressed"), "{}", log());
}

#[test]
fn an_over_long_short_field_is_refused_over_the_network() {
    let fx = Fixture::start("", "");
    let me = Client::new("all:create");
    runtime().block_on(async {
        for (key, length) in [("task", 201), ("session", 129)] {
            let mut args = json!({"project": "largo", "files": [{"path": "a", "content": "a"}]});
            args[key] = json!("a".repeat(length));
            let r = fx.call(&me, true, "project_create", args).await;
            let body = r.json();
            assert_eq!(
                body["error"]["details"]["reason"], "field_too_long",
                "{body}"
            );
        }
    });
}

#[test]
fn the_network_does_not_import_from_the_servers_own_network_even_as_admin() {
    let fx = Fixture::start("", "");
    let me = Client::new("all:create all:read all:admin");
    runtime().block_on(async {
        for repo in ["https://127.0.0.1/r", "https://169.254.169.254/r"] {
            let args = json!({"project": "inside", "repo": repo});
            let r = fx.call(&me, true, "git_import", args).await;
            let reason = r.json()["error"]["details"]["reason"].clone();
            assert_eq!(reason, "import_address", "{repo}: {:?}", r.json());
        }
    });
}

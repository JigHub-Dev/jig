//! What a caller gets out of, or leaves in, a project that is not theirs (LA1–LA6 of the hosting's rehearsal).

use serde_json::{Value, json};

use super::e2e::{Client, Fixture, Reply};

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

const WRONG: &str = "00000000-0000-4000-8000-000000000000";

/// Both answers to `op` with `extra`, about the private `demo` and about a name nothing has.
async fn both(fx: &Fixture, who: Option<&Client>, op: &str, extra: &Value) -> [(u16, String); 2] {
    let mut out = Vec::new();
    for name in ["demo", "no-existe"] {
        let mut args = extra.clone();
        args["project"] = json!(name);
        let r = match who {
            Some(who) => fx.call(who, false, op, args).await,
            None => anon(fx, op, args).await,
        };
        let text = String::from_utf8_lossy(&r.body).replace(name, "<p>");
        out.push((r.status, text));
    }
    out.try_into().unwrap()
}

/// `demo` private and `otro-publico` public, so that a stranger has a list to ask.
fn with_a_public_one(fx: &Fixture) {
    fx.local(
        "project_copy",
        json!({"project": "demo", "as": "otro-publico"}),
    );
    fx.local(
        "project_access",
        json!({"project": "otro-publico", "public": true}),
    );
}

/// The id of `demo`.
fn demo_id(fx: &Fixture) -> String {
    let info = fx.local("project_info", json!({"project": "demo"}));
    info["project_id"].as_str().unwrap().to_string()
}

#[test]
fn la1_expect_project_id_says_nothing_of_a_project_one_may_not_read() {
    let fx = Fixture::start("", "");
    with_a_public_one(&fx);
    let id = demo_id(&fx);
    runtime().block_on(async {
        let extra = json!({"expect_project_id": WRONG});
        let outsider = Client::new("project:otro:read");
        for (who, op) in [
            (None, "projects"),
            (Some(&outsider), "projects"),
            (Some(&outsider), "ping"),
        ] {
            let [private, missing] = both(&fx, who, op, &extra).await;
            assert_eq!(private, missing, "{op}");
            assert!(!private.1.contains(&id), "{op}: {private:?}");
        }
        // Making a project does not look up the one that has the name either.
        let maker = Client::new("all:create");
        let r = fx
            .call(
                &maker,
                false,
                "project_create",
                json!({"project": "demo", "name": "demo", "expect_project_id": WRONG}),
            )
            .await;
        let text = r.json().to_string();
        assert!(!text.contains(&id), "{text}");
        assert!(!text.contains("ProjectMismatch"), "{text}");
    });
}

#[test]
fn la2_the_markers_of_a_project_one_may_not_read_are_not_listed_or_resolved() {
    let fx = Fixture::start("", "");
    with_a_public_one(&fx);
    fx.local(
        "mark_create",
        json!({"project": "demo", "name": "entrega-secreta", "tx": 1, "kind": "fixed", "reason": "r", "agent": "a"}),
    );
    runtime().block_on(async {
        let outsider = Client::new("project:otro:read");
        for extra in [
            json!({"tx": "@nada"}),
            json!({"tx": "@punta"}),
            json!({"tx": "@entrega-secreta"}),
            json!({"since": "@nada"}),
        ] {
            for (who, op) in [
                (None, "projects"),
                (Some(&outsider), "projects"),
                (Some(&outsider), "ping"),
            ] {
                let [private, missing] = both(&fx, who, op, &extra).await;
                assert_eq!(private, missing, "{op} {extra}");
                // The one name the caller said itself may come back; no other does.
                if !extra.to_string().contains("secreta") {
                    assert!(!private.1.contains("secreta"), "{op}: {private:?}");
                }
                assert!(!private.1.contains("resolved"), "{op}: {private:?}");
            }
        }
    });
}

#[test]
fn la3_an_answer_of_no_project_names_no_trunk_for_one_that_may_not_be_read() {
    let fx = Fixture::start("", "");
    with_a_public_one(&fx);
    runtime().block_on(async {
        let outsider = Client::new("project:otro:read");
        for (who, op) in [
            (None, "projects"),
            (Some(&outsider), "projects"),
            (Some(&outsider), "ping"),
        ] {
            let [private, missing] = both(&fx, who, op, &json!({})).await;
            assert_eq!(private, missing, "{op}");
            assert!(!private.1.contains("\"trunk\""), "{op}: {private:?}");
        }
        // Operations of one project refuse both alike.
        for op in ["log", "markers", "trunks", "project_info"] {
            let [private, missing] = both(&fx, Some(&outsider), op, &json!({})).await;
            assert_eq!(private, missing, "{op}");
            assert_eq!(private.0, 403, "{op}");
        }
    });
}

#[test]
fn la4_a_runner_learns_nothing_of_a_project_of_another_by_its_own_door() {
    let fx = Fixture::start("", "");
    let id = demo_id(&fx);
    fx.local(
        "mark_create",
        json!({"project": "demo", "name": "entrega-secreta", "tx": 1, "kind": "fixed", "reason": "r", "agent": "a"}),
    );
    runtime().block_on(async {
        let runner = Client::new("project:otro:run");
        for extra in [
            json!({"expect_project_id": WRONG}),
            json!({"tx": "@nada"}),
            json!({"tx": "@punta"}),
            json!({}),
        ] {
            let [private, missing] = both(&fx, Some(&runner), "runner_claim", &extra).await;
            assert_eq!(private, missing, "{extra}");
            assert_eq!(private.0, 200, "{extra}: {private:?}");
            for said in [id.as_str(), "secreta", "resolved", "\"trunk\""] {
                assert!(!private.1.contains(said), "{extra}: {private:?}");
            }
        }
    });
}

#[test]
fn la6_a_copy_does_not_name_an_origin_the_viewer_may_not_read() {
    let fx = Fixture::start("", "");
    let id = demo_id(&fx);
    fx.local("project_copy", json!({"project": "demo", "as": "copia"}));
    runtime().block_on(async {
        let reader = Client::new("project:copia:read");
        let hidden = json!({"private": true, "text": "copia de un proyecto privado"});
        let ask = |op: &'static str, args: Value| {
            let (fx, reader) = (&fx, &reader);
            async move {
                let r = fx.call(reader, false, op, args).await;
                assert_eq!(r.status, 200, "{op}: {:?}", r.json());
                r.json()["result"].clone()
            }
        };
        let info = ask("project_info", json!({"project": "copia"})).await;
        assert_eq!(info["origin"], hidden, "{info}");
        assert_eq!(info["derived_from"], hidden, "{info}");
        let list = ask("projects", json!({})).await;
        assert_eq!(list["origins"]["copia"], hidden, "{list}");
        let of_copy = [
            info,
            list,
            ask("derivatives", json!({"project": "copia"})).await,
            ask("log", json!({"project": "copia"})).await,
            ask("show", json!({"project": "copia", "tx": 1})).await,
        ];
        for answer in of_copy {
            let text = answer.to_string();
            assert!(!text.contains("\"demo\""), "{text}");
            assert!(!text.contains(&id), "{text}");
        }
        // Who reads the origin, by its scope or because it is public, is told which it is.
        let both = Client::new("project:copia:read project:demo:read");
        let r = fx
            .call(&both, false, "project_info", json!({"project": "copia"}))
            .await;
        assert_eq!(r.json()["result"]["origin"]["project"], "demo");
        fx.local("project_access", json!({"project": "demo", "public": true}));
        let info = ask("project_info", json!({"project": "copia"})).await;
        assert_eq!(info["derived_from"]["project"], "demo", "{info}");
    });
}

/// The stumbles of `demo` as one who only sees `demo` gets them.
fn cuts_of_demo(fx: &Fixture) -> String {
    fx.local(
        "cuts",
        json!({"only_project": "demo", "detail": true, "state": "all", "limit": 200}),
    )
    .to_string()
}

#[test]
fn la5_a_refused_request_writes_nothing_of_its_own_in_a_project_it_may_not_write() {
    let fx = Fixture::start("", "");
    runtime().block_on(async {
        let bad = |path: &str| json!({"project": "demo", "tx": 1, "path": path});
        let reader = Client::new("project:demo:read");
        let r = fx
            .call(&reader, false, "cat", bad("inyectado-lector"))
            .await;
        assert_ne!(r.status, 200);
        let report = json!({"project": "demo", "events": [
            {"op": "land", "code": "Internal", "message": "inyectado-informe", "project": "demo"},
        ]});
        fx.call(&reader, false, "cuts_report", report).await;
        fx.local("project_access", json!({"project": "demo", "public": true}));
        let r = anon(&fx, "cat", bad("inyectado-anonimo")).await;
        assert_ne!(r.status, 200);
        // A token of another project reads a public one as a stranger does.
        let outsider = Client::new("project:otro:read project:otro:land");
        let r = fx
            .call(&outsider, false, "cat", bad("inyectado-ajeno"))
            .await;
        assert_ne!(r.status, 200);
        let kept = cuts_of_demo(&fx);
        assert!(!kept.contains("inyectado"), "{kept}");
        // Who may write on it still leaves its stumbles there.
        let writer = Client::new("project:demo:read project:demo:land");
        fx.call(&writer, false, "cat", bad("tropiezo-de-miembro"))
            .await;
        let kept = cuts_of_demo(&fx);
        assert!(kept.contains("tropiezo-de-miembro"), "{kept}");
    });
}

//! What a caller gets out of, or leaves in, a project that is not theirs (LA1–LA6 of the hosting's rehearsal).

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::Request;
use hyper::client::conn::http2;
use hyper_util::rt::{TokioExecutor, TokioIo};
use rustls::pki_types::ServerName;
use serde_json::{Value, json};
use tokio::net::TcpStream;

use super::e2e::{Client, Fixture, PUBLIC, Reply};
use super::{Ed, claims, header, jwt, now_s, proof, unique};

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

// ---- The sweep of the hosting's rehearsal (`jigd-lo-ajeno`) ---------------------------------------
//
// Every operation and GET route against a private project of another, by another person, an agent, a
// stranger, a runner, nobody and tokens that are no good: refused, or answered exactly as for a name
// nothing has, and nothing of the project anywhere.

/// The private project of another; nothing has the name `G`, of the same length.
const P: &str = "ajeno-7f3a";
const G: &str = "nadie-9c1d";
/// The attacker's own project, a public one, and a shared copy of `P`.
const Q: &str = "mio-7f3a";
const PUB: &str = "publico-7f3a";
const COPY: &str = "copia-5b2e";

const TABLE: &str = "orden-reservada";

type Values = BTreeMap<&'static str, String>;

/// One operation and the arguments that, with permission, would do or give something. Each is added
/// to `{"project": "{P}"}`.
fn cases() -> Vec<(&'static str, Vec<Value>)> {
    let f = json!({"folder": "{F}"});
    let job = json!({"job_id": "{JOB}", "lease": "x"});
    let url = json!({"url": "https://example.invalid/x.git"});
    let dest = json!({"dest": "/nonexistent/corte"});
    let none = json!({});
    vec![
        ("ping", vec![none.clone()]),
        ("projects", vec![none.clone()]),
        ("health", vec![none.clone()]),
        ("import", vec![json!({"source": "/etc"})]),
        (
            "project_create",
            vec![json!({"files": [{"path": "a.txt", "content": "x"}]})],
        ),
        ("git_import", vec![url.clone()]),
        (
            "git_bundle_put",
            vec![
                json!({"hash": "{H}", "offset": 0, "data": "", "last": false}),
                json!({"new": true, "hash": "{H}", "offset": 0, "data": "", "last": false}),
            ],
        ),
        (
            "git_bundle_apply",
            vec![json!({"hash": "{H}"}), json!({"new": true, "hash": "{H}"})],
        ),
        ("import_status", vec![none.clone()]),
        ("git_mirror", vec![none.clone()]),
        ("git_index", vec![none.clone()]),
        (
            "git_bundle",
            vec![
                none.clone(),
                json!({"base": 0}),
                json!({"offset": 0, "tip": 1}),
                json!({"base": 1}),
                json!({"tip": 1, "offset": 0, "length": 65536}),
            ],
        ),
        ("git_push", vec![url]),
        ("git_export", vec![dest.clone()]),
        ("export", vec![dest]),
        ("blob_missing", vec![json!({"hashes": ["{H}"]})]),
        (
            "blob_put",
            vec![json!({"hash": "{H}", "offset": 0, "data": ""})],
        ),
        ("history_base", vec![json!({"commits": ["{H}"]})]),
        (
            "history_missing",
            vec![
                json!({"hashes": ["{H}"]}),
                json!({"new": true, "hashes": ["{H}"]}),
            ],
        ),
        (
            "history_put",
            vec![
                json!({"hash": "{H}", "offset": 0, "data": "", "last": false}),
                json!({"new": true, "hash": "{H}", "offset": 0, "data": "", "last": false}),
            ],
        ),
        ("history_pack", vec![json!({"new": false, "data": ""})]),
        (
            "history_apply",
            vec![json!({"hash": "{H}"}), json!({"new": true, "hash": "{H}"})],
        ),
        ("push_state", vec![none.clone()]),
        (
            "push_apply",
            vec![
                json!({"hash": "{H}", "linked_origin": "11111111-1111-4111-8111-111111111111"}),
                json!({"new": true, "hash": "{H}", "linked_origin": "11111111-1111-4111-8111-111111111111"}),
            ],
        ),
        ("remote_clone", vec![none.clone()]),
        ("trunk_tree", vec![json!({"tx": 1})]),
        ("trunk_records", vec![json!({"from": 1})]),
        ("trunk_blobs", vec![json!({"tx": 1, "hashes": ["{H}"]})]),
        ("trunk_history", vec![json!({"wanted": [[1, "{H}"]]})]),
        (
            "read_batch",
            vec![json!({"contents": [[1, "a.txt"]], "shows": [1]})],
        ),
        ("start", vec![json!({"task": "t"})]),
        ("photo", vec![f.clone()]),
        ("photos", vec![f.clone()]),
        ("status", vec![f.clone()]),
        ("sync", vec![f.clone()]),
        ("resolve", vec![f.clone()]),
        (
            "land",
            vec![
                json!({"files": [{"path": "x.txt", "content": "x"}], "motive": "m", "task": "t"}),
                json!({"folder": "{F}", "motive": "m"}),
            ],
        ),
        ("undo", vec![f.clone()]),
        (
            "restore_paths",
            vec![json!({"folder": "{F}", "photo": 1, "paths": ["a.txt"]})],
        ),
        ("discard", vec![f.clone()]),
        ("release", vec![f.clone()]),
        ("test_result", vec![json!({"folder": "{F}", "ok": true})]),
        ("kit", vec![f.clone()]),
        ("trust", vec![none.clone()]),
        ("main_folder", vec![none.clone()]),
        ("folders", vec![none.clone()]),
        ("queue", vec![none.clone()]),
        ("runs", vec![none.clone()]),
        ("tests", vec![none.clone()]),
        ("board", vec![none.clone()]),
        ("resolver_status", vec![none.clone()]),
        ("concerns", vec![none.clone()]),
        (
            "log",
            vec![
                none.clone(),
                json!({"limit": 50, "with_markers": true}),
                json!({"text": "contenido"}),
            ],
        ),
        (
            "show",
            vec![
                json!({"tx": "@{TX}"}),
                json!({"tx": "@{TX}", "diff": true, "all": true}),
            ],
        ),
        (
            "diff",
            vec![
                json!({"tx": "@1..@{TX}"}),
                json!({"tx": "{TRONCO}@1..@{TX}"}),
            ],
        ),
        (
            "cat",
            vec![
                json!({"path": "{RUTA}"}),
                json!({"path": "{RUTA}", "inline": true, "tx": "@{TX}"}),
            ],
        ),
        ("tree", vec![json!({"tx": "@{TX}"})]),
        ("blame", vec![json!({"path": "{RUTA}"})]),
        ("why", vec![json!({"path": "{RUTA}", "line": 1})]),
        (
            "search",
            vec![
                json!({"query": "contenido"}),
                json!({"query": "contenido", "reindex": true}),
            ],
        ),
        (
            "note",
            vec![json!({"tx": "@{TX}", "text": "x", "kind": "info"})],
        ),
        ("events", vec![none.clone()]),
        ("markers", vec![none.clone(), json!({"name": "{MARCA}"})]),
        (
            "mark_create",
            vec![json!({"name": "x-{Z}", "tx": "@{TX}", "kind": "fixed", "reason": "x"})],
        ),
        (
            "mark_move",
            vec![json!({"name": "{MARCA}", "tx": "@1", "reason": "x"})],
        ),
        (
            "mark_delete",
            vec![json!({"name": "{MARCA}", "reason": "x"})],
        ),
        ("approvals", vec![json!({"state": "all"})]),
        (
            "approval",
            vec![json!({"id": "{APR}"}), json!({"id": "{APR}", "diff": true})],
        ),
        ("approval_policy", vec![none.clone()]),
        ("zone_for", vec![json!({"path": "zona/x"})]),
        ("approve", vec![json!({"id": "{APR}"})]),
        ("reject", vec![json!({"id": "{APR}", "reason": "x"})]),
        ("reclaim", vec![json!({"folder": "{F}", "id": "{APR}"})]),
        ("dash", vec![none.clone()]),
        ("verify_status", vec![none.clone()]),
        ("verify_now", vec![none.clone()]),
        ("verify_cancel", vec![none.clone()]),
        (
            "verify_dismiss",
            vec![
                json!({"incident": 1, "reason": "x"}),
                json!({"held": 1, "reason": "x"}),
            ],
        ),
        (
            "verify_accept_rules",
            vec![
                json!({"tx": "@{TX}", "reason": "x"}),
                json!({"tx": "@{TX}", "preview": true}),
            ],
        ),
        ("verify_forget", vec![none.clone()]),
        ("repair", vec![none.clone()]),
        ("reapply", vec![none.clone()]),
        ("gc", vec![json!({"dry_run": true})]),
        ("leftovers", vec![none.clone()]),
        ("history_get", vec![none.clone()]),
        ("history_drop", vec![none.clone()]),
        (
            "child",
            vec![
                json!({"action": "list"}),
                json!({"action": "find", "agent_path": "{AGENTE}"}),
                json!({"action": "enter", "folder": "{F}", "task": "t"}),
            ],
        ),
        ("adopt", vec![f.clone()]),
        ("split", vec![f.clone()]),
        ("authorship", vec![f]),
        ("project_copy", vec![json!({"as": "nuevo-{Z}"})]),
        ("derivatives", vec![none.clone()]),
        ("project_info", vec![none.clone()]),
        (
            "project_access",
            vec![none.clone(), json!({"public": true})],
        ),
        ("project_server_exec", vec![json!({"server_exec": true})]),
        ("push_unlink", vec![json!({"confirm": "{P}"})]),
        ("usage", vec![none.clone()]),
        ("project_quota", vec![json!({"quota_mb": 1})]),
        ("project_delete", vec![json!({"confirm": "{P}"})]),
        ("trunks", vec![none.clone()]),
        (
            "trunk_create",
            vec![json!({"name": "x-{Z}", "purpose": "x"})],
        ),
        (
            "trunk_close",
            vec![json!({"name": "{TRONCO}", "reason": "x"})],
        ),
        ("graft", vec![json!({"from": "{TRONCO}@1", "motive": "x"})]),
        (
            "revert",
            vec![
                json!({"tx": "@{TX}", "motive": "x"}),
                json!({"tx": "@{TX}", "dry_run": true}),
            ],
        ),
        ("stats", vec![none.clone()]),
        (
            "cuts",
            vec![json!({"state": "all"}), json!({"id": "{CUT}"})],
        ),
        (
            "cuts_report",
            vec![
                json!({"events": [{"op": "x", "code": "Internal", "message": "x", "project": "{P}"}]}),
            ],
        ),
        ("cuts_resolve", vec![json!({"id": "{CUT}", "reason": "x"})]),
        ("presence", vec![json!({"task": "x", "base": 1})]),
        ("notices", vec![json!({"state": "all"})]),
        ("notice_claim", vec![json!({"id": "{AVISO}"})]),
        ("notice_close", vec![json!({"id": "{AVISO}", "lease": "x"})]),
        (
            "runner_claim",
            vec![json!({"projects": ["{P}"], "labels": [], "wait_ms": 0})],
        ),
        ("runner_heartbeat", vec![job.clone()]),
        ("job_tree", vec![job]),
        (
            "blob_get",
            vec![json!({"job_id": "{JOB}", "lease": "x", "hashes": ["{H}"]})],
        ),
        (
            "runner_result",
            vec![json!({"job_id": "{JOB}", "lease": "x", "result": {}})],
        ),
        ("runner_list", vec![none.clone()]),
        ("runner_revoke", vec![json!({"id": "runner:{RA}"})]),
        ("runner_revoked", vec![json!({"id": "runner:{RA}"})]),
        (
            "runner_allow",
            vec![json!({"id": "runner:x", "issuer": super::ISS})],
        ),
        (
            "project_group",
            vec![json!({"group": format!("{} x", super::ISS)})],
        ),
        // Operations the rehearsal's own list does not have yet.
        (
            "freeze_set",
            vec![
                json!({"trunk": "{TRONCO}", "until_ms": 4_000_000_000_000_u64}),
                json!({"until_ms": 4_000_000_000_000_u64}),
            ],
        ),
        ("freeze_remove", vec![json!({"id": "{FRZ}"})]),
        ("freezes", vec![none.clone()]),
        ("job_submit", vec![json!({"task": TABLE, "key": "k-{Z}"})]),
        (
            "job_status",
            vec![json!({"job_id": "{TJOB}"}), json!({"key": "{KEY}"})],
        ),
        (
            "job_cancel",
            vec![json!({"job_id": "{TJOB}"}), json!({"key": "{KEY}"})],
        ),
        ("task_list", vec![none, json!({"tx": "@{TX}"})]),
        (
            "token_revoke",
            vec![json!({"sub": "persona-reservada", "before": 4_000_000_000_u64})],
        ),
    ]
}

/// Added to the first case of every operation: the project slipped in through another field.
fn variants() -> Vec<(&'static str, Value)> {
    vec![
        (
            "expect_project_id",
            json!({"expect_project_id": "0".repeat(32)}),
        ),
        ("tx=@no-marker", json!({"tx": "@marca-que-no-hay"})),
        ("tx=@punta", json!({"tx": "@punta"})),
        ("tx=@their-marker", json!({"tx": "@{MARCA}"})),
        ("their trunk", json!({"trunk": "{TRONCO}"})),
        ("tx=trunk@N", json!({"tx": "{TRONCO}@1"})),
        ("folder alone", json!({"-project": true, "folder": "{F}"})),
        (
            "their folder, own project",
            json!({"project": "{Q}", "folder": "{F}"}),
        ),
        (
            "folder and expect_project_id",
            json!({"-project": true, "folder": "{F}", "expect_project_id": "0".repeat(32)}),
        ),
        ("project=name~trunk", json!({"project": "{P}~{TRONCO}"})),
    ]
}

fn fill(template: &Value, v: &Values) -> Value {
    match template {
        // A window of the freezes is named by its number.
        Value::String(s) if s == "{FRZ}" => json!(v["FRZ"].parse::<u64>().unwrap()),
        Value::String(s) => {
            let mut s = s.clone();
            for (k, value) in v {
                s = s.replace(&format!("{{{k}}}"), value);
            }
            Value::String(s)
        }
        Value::Array(a) => a.iter().map(|x| fill(x, v)).collect(),
        Value::Object(o) => Value::Object(o.iter().map(|(k, x)| (k.clone(), fill(x, v))).collect()),
        other => other.clone(),
    }
}

/// `{"project": project}` with `extra` over it, filled in.
fn arguments(extra: &Value, v: &Values, project: &str) -> Value {
    let mut args = serde_json::Map::new();
    args.insert("project".into(), json!(project));
    for (k, x) in extra.as_object().unwrap() {
        args.insert(k.clone(), x.clone());
    }
    if args.remove("-project").is_some() {
        args.remove("project");
    }
    fill(&Value::Object(args), v)
}

enum Who {
    Anon,
    Good(&'static str, Client),
    /// A token that would open everything, spoiled in the way of its name.
    Broken(&'static str, Client),
}

impl Who {
    fn name(&self) -> &'static str {
        match self {
            Who::Anon => "no token",
            Who::Good(n, _) | Who::Broken(n, _) => n,
        }
    }

    fn request(
        &self,
        fx: &Fixture,
        method: &str,
        path: &str,
        body: Vec<u8>,
    ) -> Request<Full<Bytes>> {
        let htu = format!("{PUBLIC}{}", path.split('?').next().unwrap());
        let prove = |key: &Ed, token: &str| proof(key, method, &htu, token, now_s(), &unique());
        match self {
            Who::Anon => Fixture::request(method, path, None, None, body),
            Who::Good(_, c) => {
                let token = c.token(fx, 300);
                let p = prove(&c.key, &token);
                Fixture::request(method, path, Some(&token), Some(&p), body)
            }
            Who::Broken(fault, c) => {
                let now = now_s();
                let thumb = c.key.thumbprint();
                let mut claim = claims(now, PUBLIC, c.scope, Some(&thumb));
                claim["sub"] = json!(c.sub);
                claim["human"] = json!(c.sub);
                let mut head = header("Ed25519", "k1");
                let mut other_signer = None;
                match *fault {
                    "expired token" => {
                        claim["iat"] = json!(now - 900);
                        claim["exp"] = json!(now - 600);
                    }
                    "bad signature" => other_signer = Some(Ed::new()),
                    "other audience" => claim["aud"] = json!("https://otro.test"),
                    "other issuer" => claim["iss"] = json!("https://otro-emisor.test"),
                    "other typ" => head["typ"] = json!("JWT"),
                    _ => {}
                }
                let token = jwt(other_signer.as_ref().unwrap_or(&fx.issuer), &head, &claim);
                if *fault == "as bearer" {
                    let mut req = Fixture::request(method, path, None, None, body);
                    req.headers_mut()
                        .insert("authorization", format!("Bearer {token}").parse().unwrap());
                    return req;
                }
                let p = if *fault == "proof of another key" {
                    prove(&Ed::new(), &token)
                } else {
                    prove(&c.key, &token)
                };
                Fixture::request(method, path, Some(&token), Some(&p), body)
            }
        }
    }
}

fn owner() -> Client {
    Client {
        sub: "persona-reservada",
        human: Some("persona-reservada"),
        responsible: Some(("persona-reservada", "person")),
        ..Client::new("project:ajeno-7f3a:admin project:ajeno-7f3a:read")
    }
}

/// Another person, an agent of theirs, a stranger with no scope and a runner of another.
fn attackers() -> [Who; 4] {
    let person = Client {
        sub: "sub-persona-b",
        human: Some("persona-b"),
        responsible: Some(("persona-b", "person")),
        ..Client::new("project:mio-7f3a:admin")
    };
    let agent = Client {
        sub: "agente-b",
        responsible: Some(("persona-b", "person")),
        ..Client::new(
            "project:mio-7f3a:read project:mio-7f3a:land project:mio-7f3a:note \
             project:mio-7f3a:approve project:mio-7f3a:trunk",
        )
    };
    let stranger = Client {
        sub: "sub-extrano",
        human: Some("extrano"),
        ..Client::new("")
    };
    let runner = Client {
        sub: "runner:otro",
        human: Some("persona-b"),
        ..Client::new("project:mio-7f3a:run")
    };
    [
        Who::Good("other person", person),
        Who::Good("agent", agent),
        Who::Good("stranger", stranger),
        Who::Good("other runner", runner),
    ]
}

fn broken() -> Vec<Who> {
    [
        "expired token",
        "bad signature",
        "other audience",
        "other issuer",
        "other typ",
        "as bearer",
        "proof of another key",
    ]
    .into_iter()
    .map(|fault| {
        let c = Client {
            sub: "sub-malo",
            ..Client::new("all:admin")
        };
        Who::Broken(fault, c)
    })
    .collect()
}

#[derive(Debug)]
struct Answer {
    status: u16,
    headers: BTreeMap<String, String>,
    text: String,
    /// The body without its `id`, or the text when it is not JSON.
    body: Value,
}

impl Answer {
    fn ok(&self) -> bool {
        self.body["ok"] == true
    }

    fn brief(&self) -> String {
        let text: String = self.text.chars().take(400).collect();
        format!("{} {text}", self.status)
    }
}

/// One HTTP/2 connection for thousands of requests.
struct Wire<'a> {
    fx: &'a Fixture,
    sender: Option<http2::SendRequest<Full<Bytes>>>,
}

impl<'a> Wire<'a> {
    fn new(fx: &'a Fixture) -> Wire<'a> {
        Wire { fx, sender: None }
    }

    async fn send(&mut self, req: Request<Full<Bytes>>) -> Answer {
        if self.sender.as_ref().is_none_or(|s| s.is_closed()) {
            let tcp = TcpStream::connect(self.fx.addr()).await.unwrap();
            // Thousands of small requests: none waits for the other side's delayed acknowledgement.
            tcp.set_nodelay(true).unwrap();
            let name = ServerName::try_from("localhost").unwrap();
            let tls = self.fx.tls(true).connect(name, tcp).await.unwrap();
            let (sender, conn) = http2::handshake(TokioExecutor::new(), TokioIo::new(tls))
                .await
                .unwrap();
            tokio::spawn(conn);
            self.sender = Some(sender);
        }
        let sender = self.sender.as_mut().unwrap();
        sender.ready().await.unwrap();
        let (parts, body) = sender.send_request(req).await.unwrap().into_parts();
        let mut headers = BTreeMap::new();
        for name in [
            "content-type",
            "jig-tip",
            "etag",
            "cache-control",
            "www-authenticate",
            "retry-after",
        ] {
            let said: Vec<&str> = parts
                .headers
                .get_all(name)
                .iter()
                .map(|v| v.to_str().unwrap())
                .collect();
            if !said.is_empty() {
                headers.insert(name.to_string(), said.join(", "));
            }
        }
        let stream = headers
            .get("content-type")
            .is_some_and(|t| t.starts_with("text/event-stream"));
        // An open stream has no end to wait for.
        let text = if stream {
            String::new()
        } else {
            String::from_utf8_lossy(&body.collect().await.unwrap().to_bytes()).into_owned()
        };
        let mut body: Value = serde_json::from_str(&text).unwrap_or_else(|_| json!(text));
        if let Some(o) = body.as_object_mut() {
            o.remove("id");
        }
        Answer {
            status: parts.status.as_u16(),
            headers,
            text,
            body,
        }
    }

    async fn op(&mut self, who: &Who, op: &str, args: &Value) -> Answer {
        let body = json!({"id": unique(), "op": op, "args": args})
            .to_string()
            .into_bytes();
        let req = who.request(self.fx, "POST", &format!("/v1/{op}"), body);
        match tokio::time::timeout(Duration::from_secs(60), self.send(req)).await {
            Ok(a) => a,
            Err(_) => panic!("no answer to {op} {args} of {}", who.name()),
        }
    }

    async fn get(&mut self, who: &Who, path: &str) -> Answer {
        let req = who.request(self.fx, "GET", path, Vec::new());
        self.send(req).await
    }
}

/// Status, headers and body, with the names that are meant to differ turned into one mark.
fn shape(a: &Answer, changes: &[(String, String)]) -> Value {
    let mut t = json!([a.status, a.headers, a.body]).to_string();
    for (i, (x, y)) in changes.iter().enumerate() {
        let mut pair = [x, y];
        pair.sort_by_key(|s| std::cmp::Reverse(s.len()));
        for s in pair {
            t = t.replace(s.as_str(), &format!("«{i}»"));
        }
    }
    serde_json::from_str(&t).unwrap()
}

/// The places where two values differ.
fn differing(a: &Value, b: &Value, at: &str, out: &mut BTreeSet<String>) {
    match (a, b) {
        (Value::Object(x), Value::Object(y)) => {
            for k in x.keys().chain(y.keys()) {
                let at = format!("{at}/{k}");
                match (x.get(k), y.get(k)) {
                    (Some(a), Some(b)) => differing(a, b, &at, out),
                    _ => {
                        out.insert(at);
                    }
                }
            }
        }
        (Value::Array(x), Value::Array(y)) if x.len() == y.len() => {
            for (i, (a, b)) in x.iter().zip(y).enumerate() {
                differing(a, b, &format!("{at}/{i}"), out);
            }
        }
        _ if a == b => {}
        _ => {
            out.insert(at.to_string());
        }
    }
}

fn masked(v: &Value, places: &BTreeSet<String>, at: &str) -> Value {
    if places.contains(at) {
        return json!("«varies»");
    }
    match v {
        Value::Object(o) => Value::Object(
            o.iter()
                .map(|(k, x)| (k.clone(), masked(x, places, &format!("{at}/{k}"))))
                .collect(),
        ),
        Value::Array(a) => a
            .iter()
            .enumerate()
            .map(|(i, x)| masked(x, places, &format!("{at}/{i}")))
            .collect(),
        other => other.clone(),
    }
}

/// Who ran into a problem, in which cases, and one example.
type Found = (BTreeSet<String>, BTreeSet<String>, String);

/// Everything found wrong, so that one run says all of it.
#[derive(Default)]
struct Report {
    /// By (operation, problem).
    failures: BTreeMap<(String, String), Found>,
    probes: usize,
    /// All that was asked: `cuts` repeats, in one's own, the errors of earlier requests.
    written: String,
}

impl Report {
    fn fail(&mut self, op: &str, problem: &str, who: &str, case: &str, example: &str) {
        let f = self
            .failures
            .entry((op.to_string(), problem.to_string()))
            .or_insert_with(|| {
                let example = example.chars().take(900).collect();
                (BTreeSet::new(), BTreeSet::new(), example)
            });
        f.0.insert(who.to_string());
        f.1.insert(case.to_string());
    }

    /// Something of the other project in the answer that the caller did not put there.
    fn leaks(&mut self, secrets: &Values, op: &str, who: &str, case: &str, sent: &str, a: &Answer) {
        let raw = format!("{}{}", a.text, json!(a.headers));
        self.written.push_str(sent);
        let sent = if op == "cuts" { &self.written } else { sent };
        let found: Vec<&str> = secrets
            .iter()
            .filter(|(_, v)| raw.contains(v.as_str()) && !sent.contains(v.as_str()))
            .map(|(name, _)| *name)
            .collect();
        for name in found {
            let problem = format!("gives away the other's {name}");
            self.fail(op, &problem, who, case, &a.brief());
        }
    }

    /// The probe proves something: it got as far as the permission check and nothing broke.
    fn sane(&mut self, op: &str, who: &str, case: &str, a: &Answer, good_token: bool) {
        let problem = if a.status == 401 && good_token {
            "401 with a good token"
        } else if a.status == 429 {
            "429: not probed"
        } else if a.status >= 500 && a.status != 507 {
            "internal error"
        } else if a.text.contains("operación desconocida") {
            "unknown operation"
        } else {
            return;
        };
        self.fail(op, problem, who, case, &a.brief());
    }

    fn close(self) {
        let lines: Vec<String> = self
            .failures
            .iter()
            .map(|((op, problem), (who, cases, example))| {
                format!("{op}: {problem} [who: {who:?}] [cases: {cases:?}] e.g. {example}")
            })
            .collect();
        assert!(
            lines.is_empty(),
            "{} problems in {} probes:\n{}",
            lines.len(),
            self.probes,
            lines.join("\n")
        );
    }
}

struct World {
    fx: Fixture,
    /// What goes into the placeholders of the cases.
    v: Values,
    /// What of `P` must never come out.
    secrets: Values,
}

impl World {
    /// `P` with a bit of everything, `Q`, `PUB` and the copy of `P`.
    fn prepare() -> World {
        let fx = Fixture::start(
            "\n[net.limits]\nread_units_per_min = 100000000\nper_ip_outsider_reads = 1000\n\
             per_ip_outsider_units = 1000000000\n\n[public]\nrate_per_min = 1000000\n\
             burst = 1000000\n\n[server]\nhost_only = true\n",
            "",
        );
        let secrets: Values = [
            ("project name", P),
            ("content", "contenido-reservado-7f3a"),
            ("path", "reservado-7f3a.txt"),
            ("motive", "motivo-reservado"),
            ("marker", "marca-reservada-7f3a"),
            ("trunk", "tronco-reservado-7f3a"),
            ("note", "nota-reservada"),
            ("task", "tarea-reservada"),
            ("agent", "agente-reservado"),
            ("zone", "zona-reservada"),
            ("person", "persona-reservada"),
            ("live marker", "marca-viva-7f3a"),
            ("freeze reason", "congelado-reservado"),
            ("command", "echo mandato-reservado"),
            ("job key", "clave-reservada"),
        ]
        .into_iter()
        .map(|(k, v)| (k, v.to_string()))
        .collect();
        let s = |k: &str| secrets[k].clone();
        let conf = format!(
            "[commands]\ntest = \"true\"\n\n[verify]\nenabled = true\nmode = \"manual\"\n\
             command = \"true\"\n\n[tasks.{TABLE}]\nrun = \"{}\"\n\n[approval]\n\n\
             [[approval.zones]]\nname = \"{}\"\npaths = [\"zona/**\"]\n",
            s("command"),
            s("zone"),
        );
        let agent = s("agent");
        fx.local(
            "project_create",
            json!({"project": P, "agent": agent, "files": [
                {"path": "README.md", "content": "# privado\n"},
                {"path": s("path"), "content": format!("{}\n", s("content"))},
                {"path": "jig.toml", "content": conf},
            ]}),
        );
        for name in [Q, PUB] {
            fx.local(
                "project_create",
                json!({"project": name, "agent": "corte", "files": [
                    {"path": "README.md", "content": "# mío\n"},
                ]}),
            );
        }
        fx.local("project_access", json!({"project": PUB, "public": true}));
        fx.local(
            "runner_allow",
            json!({"project": P, "issuer": super::ISS, "id": "runner:duena"}),
        );
        let landed = fx.local(
            "land",
            json!({"project": P, "agent": agent, "motive": s("motive"), "task": s("task"), "files": [
                {"path": "otro.txt", "content": format!("{} 2\n", s("content"))},
            ]}),
        );
        let tx = landed["tx"].as_u64().unwrap_or_else(|| panic!("{landed}"));
        fx.local("verify_now", json!({"project": P}));
        fx.local(
            "mark_create",
            json!({"project": P, "name": s("marker"), "tx": tx, "kind": "fixed", "reason": "corte",
                "by": agent, "agent": agent}),
        );
        fx.local(
            "trunk_create",
            json!({"project": P, "name": s("trunk"), "purpose": "corte", "agent": agent}),
        );
        fx.local(
            "note",
            json!({"project": P, "tx": tx, "text": s("note"), "kind": "info", "agent": agent}),
        );
        fx.local(
            "presence",
            json!({"project": P, "task": s("task"), "agent": agent, "base": tx}),
        );
        let frozen = fx.local(
            "freeze_set",
            json!({"project": P, "trunk": s("trunk"), "until_ms": 4_000_000_000_000_u64,
                "reason": s("freeze reason")}),
        );
        let pending = fx.local(
            "land",
            json!({"project": P, "agent": agent, "motive": s("motive"), "task": s("task"), "files": [
                {"path": "zona/a.txt", "content": "x\n"},
            ]}),
        );
        let submitted = fx.local(
            "job_submit",
            json!({"project": P, "task": TABLE, "key": s("job key")}),
        );
        // A refused request, so that the project has a stumble of its own.
        let refused = fx.local_raw("show", json!({"project": P, "tx": "@no-hay-tal"}));
        assert_eq!(refused["ok"], false, "{refused}");
        let cuts = fx.local("cuts", json!({"project": P, "state": "all"}));
        let cut = find(&cuts, &|o| o.contains_key("id") && o.contains_key("count"))
            .unwrap_or_else(|| panic!("no stumble: {cuts}"));
        let notices = fx.local("notices", json!({"project": P, "state": "all"}));
        let notice = find(&notices, &|o| o.contains_key("id"));
        let read = fx.local("cat", json!({"project": P, "path": s("path")}));
        let hash = read["hash"]
            .as_str()
            .unwrap_or_else(|| panic!("{read}"))
            .to_string();
        let info = fx.local("project_info", json!({"project": P}));
        let id = info["project_id"].as_str().unwrap().to_string();
        fx.local(
            "project_copy",
            json!({"project": P, "as": COPY, "agent": agent}),
        );

        let said = |x: &Value| x.as_str().map(String::from);
        let window = frozen["freeze"]["id"]
            .as_u64()
            .unwrap_or_else(|| panic!("{frozen}"));
        let v: Values = [
            ("P", P.to_string()),
            ("Q", Q.to_string()),
            ("F", format!("{P}-01")),
            ("Z", "4c4c4c4c".to_string()),
            ("RUTA", s("path")),
            ("MARCA", s("marker")),
            ("TRONCO", s("trunk")),
            ("KEY", s("job key")),
            ("AGENTE", "corte/nadie".to_string()),
            ("TX", tx.to_string()),
            ("H", hash.clone()),
            (
                "APR",
                said(&pending["approval"]).unwrap_or_else(|| panic!("{pending}")),
            ),
            ("CUT", said(&cut["id"]).unwrap()),
            (
                "AVISO",
                notice
                    .and_then(|n| said(&n["id"]))
                    .unwrap_or_else(|| "N1".into()),
            ),
            ("FRZ", window.to_string()),
            (
                "TJOB",
                said(&submitted["job_id"]).unwrap_or_else(|| panic!("{submitted}")),
            ),
            ("JOB", "j-7f3a".to_string()),
            ("LEASE", "1".repeat(32)),
            ("RA", "duena".to_string()),
        ]
        .into_iter()
        .collect();
        let mut secrets = secrets;
        secrets.insert("project id", id);
        secrets.insert("content hash", hash);
        World { fx, v, secrets }
    }

    /// Without these, "all refused" would prove nothing: the owner reads its own, and each attacker
    /// gets in with its token to what is theirs. The owner's runner takes a job of `P`.
    async fn controls(&mut self) {
        let mut wire = Wire::new(&self.fx);
        let owner = Who::Good("owner", owner());
        let note = json!({"project": P, "tx": 1, "text": "nota-reservada por red", "kind": "info"});
        for (op, args) in [
            ("note", note),
            ("log", json!({"project": P})),
            ("show", json!({"project": P, "tx": 1})),
            ("tree", json!({"project": P})),
            ("cat", json!({"project": P, "path": self.v["RUTA"]})),
            ("markers", json!({"project": P})),
            ("trunks", json!({"project": P})),
            ("project_info", json!({"project": P})),
            ("trunk_tree", json!({"project": P, "tx": 1})),
            ("blame", json!({"project": P, "path": self.v["RUTA"]})),
            ("approvals", json!({"project": P, "state": "all"})),
            ("events", json!({"project": P})),
            ("stats", json!({"project": P})),
            ("ping", json!({})),
            ("projects", json!({})),
        ] {
            let a = wire.op(&owner, op, &args).await;
            assert!(a.ok(), "control, the owner's {op}: {}", a.brief());
        }
        let [person, agent, stranger, runner] = attackers();
        for who in [&person, &agent] {
            let a = wire.op(who, "log", &json!({"project": Q})).await;
            assert!(a.ok(), "control, {} on its own: {}", who.name(), a.brief());
        }
        let claim = json!({"projects": [Q], "labels": [], "wait_ms": 0});
        let a = wire.op(&runner, "runner_claim", &claim).await;
        assert!(a.ok(), "control, the other runner: {}", a.brief());
        let a = wire.op(&stranger, "log", &json!({"project": P})).await;
        assert_eq!(
            a.status,
            403,
            "control, the stranger's token is good: {}",
            a.brief()
        );
        let a = wire.op(&Who::Anon, "log", &json!({"project": PUB})).await;
        assert!(
            a.ok(),
            "control, nobody reads the public one: {}",
            a.brief()
        );
        let unspoiled = Who::Broken("unspoiled", Client::new("all:admin"));
        let a = wire.op(&unspoiled, "log", &json!({"project": P})).await;
        assert!(
            a.ok(),
            "control, a token like the spoiled ones: {}",
            a.brief()
        );

        let runner = Client {
            sub: "runner:duena",
            ..Client::new("project:ajeno-7f3a:run")
        };
        // The label of who runs tasks: the job of `job_submit` is there to be taken.
        let claim = json!({"projects": [P], "labels": ["jig-tasks"], "wait_ms": 5000});
        let a = wire
            .op(&Who::Good("owner's runner", runner), "runner_claim", &claim)
            .await;
        let got = &a.body["result"];
        let job = got["job"]["job_id"].as_str();
        let lease = got["lease"].as_str();
        let (Some(job), Some(lease)) = (job, lease) else {
            panic!("control, no job of P for its runner: {}", a.brief());
        };
        self.v.insert("JOB", job.to_string());
        self.v.insert("LEASE", lease.to_string());
    }

    /// The same placeholders with the name that nothing has in the place of `P`.
    fn of_nothing(&self) -> Values {
        let mut v = self.v.clone();
        v.insert("P", G.to_string());
        v.insert("F", format!("{G}-01"));
        v
    }

    /// What `P` holds, as its own machine sees it.
    fn picture(&self) -> BTreeMap<&'static str, Value> {
        [
            ("log", json!({})),
            ("markers", json!({})),
            ("trunks", json!({})),
            ("project_info", json!({})),
            ("approvals", json!({"state": "all"})),
            ("tree", json!({})),
            ("project_access", json!({})),
            ("freezes", json!({})),
            ("events", json!({})),
            ("cuts", json!({"state": "all"})),
        ]
        .into_iter()
        .map(|(op, mut args)| {
            args["project"] = json!(P);
            let r = self.fx.local_raw(op, args);
            let said = if r["ok"] == true {
                r["result"].clone()
            } else {
                r["error"].clone()
            };
            (op, said)
        })
        .collect()
    }

    /// Two pictures a moment apart: what changes by itself between them does not count.
    async fn still(&self) -> [BTreeMap<&'static str, Value>; 2] {
        let first = self.picture();
        tokio::time::sleep(Duration::from_millis(1100)).await;
        [first, self.picture()]
    }

    fn untouched(&self, [before, again]: [BTreeMap<&'static str, Value>; 2]) {
        let after = self.picture();
        for (op, was) in &before {
            // `now_ms` is a clock; the diary and the stumbles are looked at below.
            if ["events", "cuts"].contains(op) {
                continue;
            }
            let mut varies = BTreeSet::from(["/now_ms".to_string()]);
            differing(was, &again[op], "", &mut varies);
            assert_eq!(
                masked(was, &varies, ""),
                masked(&after[op], &varies, ""),
                "`{op}` of the other project changed"
            );
        }
        let written: Vec<String> = after["events"]["events"]
            .as_array()
            .unwrap_or_else(|| panic!("{}", after["events"]))
            .iter()
            .map(Value::to_string)
            .filter(|e| {
                [
                    "persona-b",
                    "agente-b",
                    "sub-extrano",
                    "runner:otro",
                    "sub-malo",
                ]
                .iter()
                .any(|s| e.contains(s))
            })
            .collect();
        assert!(
            written.is_empty(),
            "the diary took from who has no access: {written:?}"
        );
        let (mut had, mut has) = (BTreeMap::new(), BTreeMap::new());
        stumbles(&again["cuts"], &mut had);
        stumbles(&after["cuts"], &mut has);
        assert!(!had.is_empty(), "{}", again["cuts"]);
        let grown: Vec<_> = has
            .iter()
            .filter(|(id, (count, _))| had.get(*id).is_none_or(|(was, _)| count > was))
            .collect();
        assert!(
            grown.is_empty(),
            "stumbles written by who has no access: {grown:?}"
        );
    }
}

/// The first object, at any depth, that fits.
fn find<'v>(
    v: &'v Value,
    fits: &dyn Fn(&serde_json::Map<String, Value>) -> bool,
) -> Option<&'v Value> {
    match v {
        Value::Object(o) if fits(o) => Some(v),
        Value::Object(o) => o.values().find_map(|x| find(x, fits)),
        Value::Array(a) => a.iter().find_map(|x| find(x, fits)),
        _ => None,
    }
}

/// id -> (count, what it says), of every stumble in `v`.
fn stumbles(v: &Value, out: &mut BTreeMap<String, (u64, String)>) {
    match v {
        Value::Object(o) => {
            if let (Some(id), Some(count)) = (o.get("id"), o.get("count")) {
                let said = format!("{} {}", v["op"], v["message"]);
                out.insert(id.to_string(), (count.as_u64().unwrap_or(0), said));
            }
            o.values().for_each(|x| stumbles(x, out));
        }
        Value::Array(a) => a.iter().for_each(|x| stumbles(x, out)),
        _ => {}
    }
}

#[test]
fn every_operation_and_route_has_a_case_in_the_sweep() {
    let swept: BTreeSet<&str> = cases().iter().map(|(op, _)| *op).collect();
    let served: BTreeSet<&str> = crate::server::OPERATIONS
        .iter()
        .chain(jig_net::runner::OPERATIONS.iter())
        .copied()
        .collect();
    let missing: Vec<_> = served.difference(&swept).collect();
    assert!(
        missing.is_empty(),
        "add to cases() with arguments that would act: {missing:?}"
    );
    let gone: Vec<_> = swept.difference(&served).collect();
    assert!(gone.is_empty(), "no longer served: {gone:?}");

    // The GET routes are written out in the code: one more needs its probes in the sweep.
    let sources = [
        include_str!("../http.rs"),
        include_str!("../../../../jig-net/src/serve.rs"),
    ];
    let mut routes = BTreeSet::new();
    for source in sources {
        let code = source.split("\n#[cfg(test)]\nmod ").next().unwrap();
        for line in code.lines().filter(|l| !l.trim_start().starts_with("//")) {
            for quoted in line.split('"').skip(1).step_by(2) {
                if quoted.len() > 4 && quoted.starts_with("/v1/") && !quoted.contains(['{', '*']) {
                    routes.insert(quoted);
                }
            }
        }
    }
    assert_eq!(
        routes,
        BTreeSet::from(["/v1/auth-info", "/v1/events", "/v1/health", "/v1/tip"])
    );
}

#[test]
fn no_operation_tells_a_project_of_another_from_a_missing_one() {
    let mut world = World::prepare();
    runtime().block_on(async {
        world.controls().await;
        let (v, nothing) = (world.v.clone(), world.of_nothing());
        let changes = [(P.to_string(), G.to_string())];
        let (good, bad) = (attackers(), broken());
        let before = world.still().await;
        let mut wire = Wire::new(&world.fx);
        let mut report = Report::default();
        for (op, extras) in cases() {
            let mut all: Vec<(String, Value)> = extras
                .iter()
                .enumerate()
                .map(|(i, x)| (format!("case {}", i + 1), x.clone()))
                .collect();
            for (name, over) in variants() {
                let mut x = extras[0].clone();
                for (k, value) in over.as_object().unwrap() {
                    x[k] = value.clone();
                }
                all.push((name.to_string(), x));
            }
            for (case, extra) in &all {
                let ours = arguments(extra, &v, &v["P"]);
                let none = arguments(extra, &nothing, &nothing["P"]);
                let sent = ours.to_string();
                let spoiled = case == "case 1" || case == "expect_project_id";
                let callers = good
                    .iter()
                    .chain([&Who::Anon])
                    .chain(bad.iter().filter(|_| spoiled));
                for who in callers {
                    let a = wire.op(who, op, &ours).await;
                    let b = wire.op(who, op, &none).await;
                    report.probes += 1;
                    let name = who.name();
                    report.sane(op, name, case, &a, matches!(who, Who::Good(..)));
                    report.leaks(&world.secrets, op, name, case, &sent, &a);
                    let (x, y) = (shape(&a, &changes), shape(&b, &changes));
                    if x != y {
                        // What changes by itself between two equal requests does not count.
                        let again = shape(&wire.op(who, op, &ours).await, &changes);
                        let again_b = shape(&wire.op(who, op, &none).await, &changes);
                        let mut varies = BTreeSet::new();
                        differing(&x, &again, "", &mut varies);
                        differing(&y, &again_b, "", &mut varies);
                        if masked(&x, &varies, "") != masked(&y, &varies, "") {
                            let example = format!("theirs {} / missing {}", a.brief(), b.brief());
                            report.fail(op, "tells them apart", name, case, &example);
                        }
                    }
                    let broken = matches!(who, Who::Broken(..));
                    // Anyone may ask these; what they answer is compared above.
                    let anyones = ["ping", "projects", "runner_claim"].contains(&op);
                    // A beat on a job that is not one's own is answered "leave it" (PROTOCOLO,
                    // `runner_heartbeat`), the same as for a job there is not.
                    let told_to_leave =
                        op == "runner_heartbeat" && a.body["result"]["cancel"] == true;
                    if a.ok() && sent.contains(P) && (broken || !(anyones || told_to_leave)) {
                        report.fail(
                            op,
                            "accepted on the other's project",
                            name,
                            case,
                            &a.brief(),
                        );
                    }
                    if broken && a.status != 401 {
                        report.fail(
                            op,
                            "a token that is no good gets no 401",
                            name,
                            case,
                            &a.brief(),
                        );
                    }
                }
            }
        }
        world.untouched(before);
        report.close();
    });
}

#[test]
fn an_id_of_a_project_of_another_is_no_better_than_an_invented_one() {
    let mut world = World::prepare();
    runtime().block_on(async {
        world.controls().await;
        let v = world.v.clone();
        let mut invented = v.clone();
        for (k, value) in [
            ("H", "9c1d".repeat(16)),
            ("RUTA", "reservado-9c1d.txt".into()),
            ("MARCA", "marca-reservada-9c1d".into()),
            ("TRONCO", "tronco-reservado-9c1d".into()),
            ("APR", "A999999".into()),
            ("CUT", "7e7e7e7e7e7e".into()),
            ("AVISO", "N999999".into()),
            ("FRZ", "999999".into()),
            ("TJOB", "j-999999".into()),
            ("KEY", "clave-inventada".into()),
            ("JOB", "j-9c1d".into()),
            ("LEASE", "2".repeat(32)),
            ("RA", "nadie".into()),
            ("P", G.into()),
            ("F", format!("{G}-01")),
        ] {
            invented.insert(k, value);
        }
        let mut changes: Vec<(String, String)> = invented
            .iter()
            // A window's number is a digit found anywhere: only where it is named.
            .filter(|(k, value)| **k != "FRZ" && v[*k] != **value)
            .map(|(k, value)| (v[*k].clone(), value.clone()))
            .collect();
        let named = |window: &str| format!("la ventana {window}");
        changes.push((named(&v["FRZ"]), named(&invented["FRZ"])));
        // The longest first: a short id must not eat into a hash.
        changes.sort_by_key(|(x, y)| std::cmp::Reverse(x.len().max(y.len())));
        let crossed = [
            ("blob_missing", json!({"hashes": ["{H}"]})),
            ("trunk_blobs", json!({"tx": 1, "hashes": ["{H}"]})),
            ("trunk_history", json!({"wanted": [[1, "{H}"]]})),
            ("blob_put", json!({"hash": "{H}", "offset": 0, "data": ""})),
            ("git_bundle_put", json!({"hash": "{H}", "offset": 0, "data": "", "last": false})),
            ("git_bundle_apply", json!({"hash": "{H}"})),
            ("history_missing", json!({"hashes": ["{H}"]})),
            ("history_put", json!({"hash": "{H}", "offset": 0, "data": "", "last": false})),
            ("history_apply", json!({"hash": "{H}"})),
            (
                "land",
                json!({"files": [{"path": "robado.txt", "blob": "{H}"}], "motive": "m", "task": "t"}),
            ),
            ("cat", json!({"path": "{RUTA}"})),
            ("show", json!({"tx": "{TRONCO}@1"})),
            ("tree", json!({"tx": "{TRONCO}@1"})),
            ("diff", json!({"tx": "{P}@1..@1"})),
            ("log", json!({"trunk": "{TRONCO}"})),
            ("markers", json!({"name": "{MARCA}"})),
            ("show", json!({"tx": "@{MARCA}"})),
            ("approval", json!({"id": "{APR}"})),
            ("approve", json!({"id": "{APR}"})),
            ("reject", json!({"id": "{APR}", "reason": "x"})),
            ("cuts", json!({"id": "{CUT}"})),
            ("cuts_resolve", json!({"id": "{CUT}", "reason": "x"})),
            ("notice_claim", json!({"id": "{AVISO}"})),
            ("notice_close", json!({"id": "{AVISO}", "lease": "x"})),
            ("graft", json!({"from": "{P}@1", "motive": "x"})),
            (
                "trunk_create",
                json!({"name": "c-{Z}", "purpose": "x", "origin": "{TRONCO}@1"}),
            ),
            ("project_copy", json!({"project": "{P}", "as": "{Q}-copia"})),
            ("runner_revoke", json!({"id": "runner:{RA}"})),
            ("runner_heartbeat", json!({"job_id": "{JOB}", "lease": "{LEASE}"})),
            ("job_tree", json!({"job_id": "{JOB}", "lease": "{LEASE}"})),
            (
                "blob_get",
                json!({"job_id": "{JOB}", "lease": "{LEASE}", "hashes": ["{H}"]}),
            ),
            (
                "runner_result",
                json!({"job_id": "{JOB}", "lease": "{LEASE}", "result": {}}),
            ),
            ("child", json!({"action": "find", "agent_path": "{F}"})),
            ("freeze_remove", json!({"id": "{FRZ}"})),
            ("job_status", json!({"job_id": "{TJOB}"})),
            ("job_status", json!({"key": "{KEY}"})),
            ("job_cancel", json!({"job_id": "{TJOB}"})),
        ];
        let [person, agent, _, runner] = attackers();
        let before = world.still().await;
        let mut wire = Wire::new(&world.fx);
        let mut report = Report::default();
        for (op, extra) in &crossed {
            let callers = [(&person, Q), (&agent, Q), (&runner, Q), (&Who::Anon, PUB)];
            for (who, own) in callers {
                let theirs = arguments(extra, &v, own);
                let made_up = arguments(extra, &invented, own);
                let a = wire.op(who, op, &theirs).await;
                let b = wire.op(who, op, &made_up).await;
                report.probes += 1;
                let (name, case) = (who.name(), "own project, their ids");
                report.sane(op, name, case, &a, matches!(who, Who::Good(..)));
                report.leaks(&world.secrets, op, name, case, &theirs.to_string(), &a);
                let (x, y) = (shape(&a, &changes), shape(&b, &changes));
                if x != y {
                    let again = shape(&wire.op(who, op, &theirs).await, &changes);
                    let again_b = shape(&wire.op(who, op, &made_up).await, &changes);
                    let mut varies = BTreeSet::new();
                    differing(&x, &again, "", &mut varies);
                    differing(&y, &again_b, "", &mut varies);
                    if masked(&x, &varies, "") != masked(&y, &varies, "") {
                        let example = format!("theirs {} / invented {}", a.brief(), b.brief());
                        report.fail(op, "their id is told from an invented one", name, case, &example);
                    }
                }
            }
        }
        world.untouched(before);
        let stolen = world.fx.local_raw(
            "cat",
            json!({"project": Q, "path": "robado.txt", "inline": true}),
        );
        assert_eq!(stolen["ok"], false, "their content got in by its hash: {stolen}");
        report.close();
    });
}

#[test]
fn no_list_gives_anything_of_a_project_of_another() {
    let mut world = World::prepare();
    runtime().block_on(async {
        world.controls().await;
        let [person, agent, stranger, runner] = attackers();
        let mut wire = Wire::new(&world.fx);
        let mut report = Report::default();
        for op in [
            "ping",
            "projects",
            "health",
            "folders",
            "queue",
            "runs",
            "tests",
            "board",
            "resolver_status",
            "concerns",
            "log",
            "show",
            "diff",
            "tree",
            "search",
            "events",
            "markers",
            "approvals",
            "approval_policy",
            "verify_status",
            "derivatives",
            "project_info",
            "stats",
            "cuts",
            "trunks",
            "usage",
            "runner_list",
            "notices",
            "git_index",
            "git_mirror",
            "history_base",
            "import_status",
            "freezes",
            "task_list",
            "job_status",
        ] {
            for (who, own) in [
                (&person, Some(Q)),
                (&agent, Some(Q)),
                (&runner, Some(Q)),
                (&stranger, None),
                (&Who::Anon, Some(PUB)),
            ] {
                let everything = json!({"all": true, "limit": 500, "state": "all"});
                let mut asks = vec![
                    ("no project", json!({})),
                    ("no project, all", everything.clone()),
                ];
                if let Some(own) = own {
                    asks.push(("on its own", json!({"project": own})));
                    let mut all = everything;
                    all["project"] = json!(own);
                    asks.push(("on its own, all", all));
                }
                for (case, args) in asks {
                    let a = wire.op(who, op, &args).await;
                    report.probes += 1;
                    let name = who.name();
                    report.sane(op, name, case, &a, matches!(who, Who::Good(..)));
                    report.leaks(&world.secrets, op, name, case, &args.to_string(), &a);
                }
            }
        }
        report.close();
    });
}

#[test]
fn no_read_of_a_shared_copy_names_its_private_origin() {
    let world = World::prepare();
    runtime().block_on(async {
        let reader = Client {
            sub: "sub-lector",
            human: Some("lector"),
            ..Client::new("project:copia-5b2e:read")
        };
        let reader = Who::Good("reader of the copy", reader);
        let mut wire = Wire::new(&world.fx);
        let a = wire.op(&reader, "log", &json!({"project": COPY})).await;
        assert!(a.ok(), "{}", a.brief());
        let mut tell = Vec::new();
        for op in [
            "ping",
            "projects",
            "project_info",
            "derivatives",
            "log",
            "show",
            "events",
            "trunks",
            "markers",
            "git_bundle",
        ] {
            let args = match op {
                "ping" | "projects" => json!({}),
                "show" => json!({"project": COPY, "tx": 1}),
                _ => json!({"project": COPY}),
            };
            let a = wire.op(&reader, op, &args).await;
            if a.text.contains(P) || a.text.contains(&world.secrets["project id"]) {
                tell.push(format!("{op}: {}", a.brief()));
            }
        }
        assert!(tell.is_empty(), "{tell:#?}");
    });
}

#[test]
fn nobody_makes_a_project_without_the_create_scope() {
    let world = World::prepare();
    runtime().block_on(async {
        let free = "libre-3d9a";
        let hash = &world.v["H"];
        let ways = [
            ("project_create", json!({"project": free, "files": [{"path": "a", "content": "a"}]})),
            ("project_copy", json!({"project": Q, "as": free})),
            ("git_import", json!({"project": free, "url": "https://example.invalid/x.git"})),
            ("import", json!({"project": free, "source": "/etc"})),
            (
                "git_bundle_put",
                json!({"project": free, "new": true, "hash": hash, "offset": 0, "data": "", "last": false}),
            ),
            ("git_bundle_apply", json!({"project": free, "new": true, "hash": hash})),
            (
                "history_put",
                json!({"project": free, "new": true, "hash": hash, "offset": 0, "data": "", "last": false}),
            ),
            ("history_apply", json!({"project": free, "new": true, "hash": hash})),
        ];
        let good = attackers();
        let mut wire = Wire::new(&world.fx);
        let mut report = Report::default();
        for (op, args) in &ways {
            for who in good.iter().chain([&Who::Anon]) {
                let a = wire.op(who, op, args).await;
                report.probes += 1;
                let name = who.name();
                report.sane(op, name, "make", &a, matches!(who, Who::Good(..)));
                if a.status != 401 && a.status != 403 {
                    report.fail(op, "may try to make one without `create`", name, "make", &a.brief());
                }
            }
        }
        let projects = world.fx.local("projects", json!({}));
        assert!(!projects.to_string().contains(free), "{projects}");
        report.close();
    });
}

#[test]
fn the_get_routes_tell_nothing_of_a_project_of_another() {
    let mut world = World::prepare();
    runtime().block_on(async {
        world.controls().await;
        let (v, nothing) = (world.v.clone(), world.of_nothing());
        let changes = [(P.to_string(), G.to_string())];
        let (good, bad) = (attackers(), broken());
        let mut wire = Wire::new(&world.fx);
        let mut report = Report::default();
        for template in [
            "/v1/tip?project={P}",
            "/v1/tip?project={P}&since=0",
            "/v1/tip?project={P}&trunk={TRONCO}",
            "/v1/tip?project={P}~{TRONCO}",
            "/v1/events?project={P}",
            "/v1/events?project={P}&trunk={TRONCO}",
            "/v1/events?project={P}&after=1.abc",
            "/v1/events?project={P}&types=land",
            "/v1/events?project={P}&all=0",
            "/v1/log?project={P}",
            "/v1/events/{P}",
            "/v1/{P}/log",
        ] {
            let theirs = fill(&json!(template), &v).as_str().unwrap().to_string();
            let missing = fill(&json!(template), &nothing)
                .as_str()
                .unwrap()
                .to_string();
            let route = format!("GET {}", template.split('?').next().unwrap());
            for who in good.iter().chain([&Who::Anon]).chain(bad.iter()) {
                let a = wire.get(who, &theirs).await;
                let b = wire.get(who, &missing).await;
                report.probes += 1;
                let name = who.name();
                report.sane(&route, name, template, &a, matches!(who, Who::Good(..)));
                report.leaks(&world.secrets, &route, name, template, &theirs, &a);
                if shape(&a, &changes) != shape(&b, &changes) {
                    let example = format!("theirs {} / missing {}", a.brief(), b.brief());
                    report.fail(&route, "tells them apart", name, template, &example);
                }
                if a.status == 200 {
                    report.fail(&route, "answers 200 on theirs", name, template, &a.brief());
                }
            }
        }
        for route in ["/v1/auth-info", "/v1/health"] {
            for who in [&good[0], &Who::Anon] {
                let a = wire.get(who, route).await;
                report.probes += 1;
                report.leaks(&world.secrets, route, who.name(), route, route, &a);
            }
        }
        report.close();
    });
}

/// What a stream says from its opening until `wanted` shows up (with what was `moved` once it was
/// open) and a moment after, or until the status that refuses it.
async fn listen(
    fx: &Fixture,
    who: &Who,
    query: &str,
    cursor: Option<&str>,
    wanted: &str,
    moved: impl FnOnce(),
) -> (u16, String) {
    let mut req = who.request(fx, "GET", &format!("/v1/events?{query}"), Vec::new());
    if let Some(c) = cursor {
        req.headers_mut()
            .insert("last-event-id", c.parse().unwrap());
    }
    let response = fx.send(true, req).await;
    let status = response.status().as_u16();
    let mut body = response.into_body();
    let mut seen = String::new();
    let mut moved = Some(moved);
    let mut until = Instant::now() + Duration::from_secs(1);
    loop {
        let left = until.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left, body.frame()).await {
            Ok(Some(Ok(frame))) => {
                if let Some(data) = frame.data_ref() {
                    seen.push_str(&String::from_utf8_lossy(data));
                }
            }
            Ok(_) => break,
            // The time of a step is up: first what moves, then the wait for it, then the margin.
            Err(_) => match moved.take() {
                Some(go) => {
                    go();
                    until = Instant::now() + Duration::from_secs(8);
                }
                None => break,
            },
        }
        if moved.is_none() && seen.contains(wanted) {
            until = until.min(Instant::now() + Duration::from_millis(1200));
        }
    }
    (status, seen)
}

#[test]
fn the_event_streams_bring_nothing_of_a_project_of_another() {
    let mut world = World::prepare();
    runtime().block_on(async {
        world.controls().await;
        let fx = &world.fx;
        let round = std::cell::Cell::new(0);
        // A change and a marker in theirs, and a change in one's own to know the stream is alive.
        let move_both = || {
            let n = round.get() + 1;
            round.set(n);
            for (name, motive) in [
                (P, world.secrets["motive"].clone()),
                (Q, format!("propio-{n}")),
            ] {
                fx.local(
                    "land",
                    json!({"project": name, "motive": motive, "task": "t", "agent": "corte", "files": [
                        {"path": format!("vivo{n}.txt"), "content": motive},
                    ]}),
                );
            }
            fx.local(
                "mark_create",
                json!({"project": P, "name": format!("marca-viva-7f3a-{n}"), "tx": 1,
                    "kind": "fixed", "reason": "corte", "by": "corte", "agent": "corte"}),
            );
        };
        let cursor = |seen: &str| {
            seen.lines()
                .find_map(|l| l.strip_prefix("id: "))
                .map(String::from)
        };
        // The owner's cursors, of the stream of all and of its project's diary.
        let owner = Who::Good("owner", owner());
        let (status, seen) = listen(fx, &owner, "all=1", None, P, move_both).await;
        assert_eq!(status, 200, "{seen}");
        assert!(seen.contains(P), "the owner hears of its own: {seen}");
        let of_all = cursor(&seen).unwrap_or_else(|| panic!("{seen}"));
        let query = format!("project={P}");
        let (status, seen) = listen(fx, &owner, &query, None, "marca-viva", move_both).await;
        assert_eq!(status, 200, "{seen}");
        let of_theirs = cursor(&seen).unwrap_or_else(|| "1.abc".into());

        let [person, agent, stranger, runner] = attackers();
        let mut report = Report::default();
        for who in [&person, &agent] {
            let named = format!("all=1&project={P}&trunk={}", world.secrets["trunk"]);
            for (case, query, from) in [
                ("all=1", "all=1".to_string(), None),
                ("all=1 from the start", "all=1".to_string(), Some("v3.0")),
                ("all=1 with the owner's cursor", "all=1".to_string(), Some(of_all.as_str())),
                ("all=1 naming theirs", named, None),
                ("own from 0", format!("project={Q}&after=0.0"), None),
                ("own after theirs", format!("project={Q}&after={of_theirs}"), None),
            ] {
                let (status, seen) = listen(fx, who, &query, from, Q, move_both).await;
                report.probes += 1;
                let sent = format!("{query}{}", from.unwrap_or(""));
                let a = Answer {
                    status,
                    headers: BTreeMap::new(),
                    body: Value::Null,
                    text: seen,
                };
                report.leaks(&world.secrets, "GET /v1/events", who.name(), case, &sent, &a);
                if case == "all=1" && !a.text.contains(Q) {
                    let problem = "nothing of its own came: proves nothing";
                    report.fail("GET /v1/events", problem, who.name(), case, &a.brief());
                }
            }
        }
        let mut wire = Wire::new(fx);
        let a = wire.get(&stranger, "/v1/events?all=1").await;
        if a.status == 200 {
            let problem = "opens the stream of all with no scope";
            report.fail("GET /v1/events", problem, stranger.name(), "all=1", &a.brief());
        }
        let (status, seen) = listen(fx, &runner, "all=1", None, Q, move_both).await;
        let a = Answer {
            status,
            headers: BTreeMap::new(),
            body: Value::Null,
            text: seen,
        };
        report.leaks(&world.secrets, "GET /v1/events", runner.name(), "all=1", "all=1", &a);
        report.close();
    });
}

/// A reply as the wire gives it, but for its date and the name that was typed.
fn wire_of(r: Reply, typed: &str) -> (u16, Vec<(String, String)>, String) {
    let headers = (r.headers.iter())
        .filter(|(k, _)| k.as_str() != "date")
        .map(|(k, v)| (k.to_string(), format!("{v:?}")))
        .collect();
    let body = String::from_utf8_lossy(&r.body).replace(typed, "<p>");
    (r.status, headers, body)
}

/// Names ignore case (@355), and that must not tell who may not read a private project that it is
/// there: `DEMO` answers byte for byte as a name nothing has, not as the `demo` it is stored as.
#[test]
fn another_casing_of_a_private_project_answers_as_a_missing_one() {
    for public_reads in [true, false] {
        let extra = if public_reads {
            ""
        } else {
            "public_reads = false"
        };
        let fx = Fixture::start(extra, "");
        with_a_public_one(&fx);
        runtime().block_on(async {
            let stranger = Client::new("project:otro-publico:read");
            let mut told = Vec::new();
            for who in [Some(&stranger), None] {
                for op in [
                    "log",
                    "show",
                    "cat",
                    "blame",
                    "tree",
                    "project_info",
                    "markers",
                    "start",
                    "land",
                    "ping",
                    "project_create",
                    "project_copy",
                ] {
                    let mut answers = Vec::new();
                    for name in ["DEMO", "NADA"] {
                        let args = json!({"project": name, "path": "README.md"});
                        let r = match who {
                            Some(who) => fx.call(who, false, op, args).await,
                            None => anon(&fx, op, args).await,
                        };
                        answers.push(wire_of(r, name));
                    }
                    if answers[0] != answers[1] {
                        told.push(format!("POST {op} {}: {answers:?}", who.is_some()));
                    }
                }
                for path in [
                    "/v1/events?project={p}",
                    "/v1/events?project={p}&trunk=x",
                    "/v1/events?project={p}~x",
                    "/v1/tip?project={p}",
                    "/v1/tip?project={p}&since=0",
                ] {
                    let mut answers = Vec::new();
                    for name in ["DEMO", "NADA"] {
                        let target = path.replace("{p}", name);
                        let request = match who {
                            Some(who) => {
                                let token = who.token(&fx, 300);
                                let htu = format!("{PUBLIC}{}", target.split('?').next().unwrap());
                                let p = proof(&who.key, "GET", &htu, &token, now_s(), &unique());
                                Fixture::request("GET", &target, Some(&token), Some(&p), vec![])
                            }
                            None => Fixture::request("GET", &target, None, None, vec![]),
                        };
                        answers.push(wire_of(fx.exec(true, request).await, name));
                    }
                    if answers[0] != answers[1] {
                        told.push(format!("GET {path} {}: {answers:?}", who.is_some()));
                    }
                }
            }
            assert!(told.is_empty(), "public_reads {public_reads}: {told:#?}");
            // Who may read it, and anybody for a public one, is still found in any casing.
            let member = Client::new("project:DeMo:read");
            let r = fx
                .call(&member, false, "log", json!({"project": "DEMO"}))
                .await;
            assert_eq!(r.status, 200, "{:?}", r.json());
            if public_reads {
                for who in [Some(&stranger), None] {
                    let args = json!({"project": "OTRO-Publico"});
                    let r = match who {
                        Some(who) => fx.call(who, false, "log", args).await,
                        None => anon(&fx, "log", args).await,
                    };
                    assert_eq!(r.status, 200, "{:?}", r.json());
                }
            }
        });
    }
}

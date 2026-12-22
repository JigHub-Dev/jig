//! Who may touch a runner's job, and what its result says of who ran it. The requests carry what the network
//! transport would put beside them (`runner`, `caller`).

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use jig_runner::client::Key;
use jig_server::Server;
use serde_json::{Value, json};

const ISS: &str = "https://issuer.test";

struct Rig {
    server: Arc<Server>,
    home: tempfile::TempDir,
    _work: tempfile::TempDir,
    _one: MutexGuard<'static, ()>,
}

/// Verifiers of one process take turns, and one waiting for a runner holds it: one test at a time.
static ONE: Mutex<()> = Mutex::new(());

impl Drop for Rig {
    /// Lets go of a job the test left unanswered.
    fn drop(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let cancel = json!({"id": "", "op": "verify_cancel", "args": {"project": "a"}});
            let cancelled = self.server.handle_value(cancel);
            if cancelled["result"]["cancelled"] != true || Instant::now() > deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

fn ok(server: &Server, request: Value) -> Value {
    let reply = server.handle_value(request);
    assert_eq!(reply["ok"], true, "{reply}");
    reply["result"].clone()
}

fn op(server: &Server, op: &str, args: Value) -> Value {
    ok(server, json!({"id": "", "op": op, "args": args}))
}

/// A server with project `a` of the organization `acme`.
fn rig() -> Rig {
    let one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let home = tempfile::Builder::new().prefix("h").tempdir().unwrap();
    let work = tempfile::Builder::new().prefix("w").tempdir().unwrap();
    let server = Arc::new(Server::open(home.path(), work.path()).unwrap());
    let listener = server.bind().unwrap();
    let serving = Arc::clone(&server);
    std::thread::spawn(move || serving.serve(listener));
    // An answer on the socket: it is serving, and a project imported now gets its verifier.
    let mut socket = UnixStream::connect(home.path().join("jigd.sock")).unwrap();
    writeln!(socket, "{}", json!({"id": "", "op": "ping", "args": {}})).unwrap();
    BufReader::new(socket)
        .read_line(&mut String::new())
        .unwrap();
    let src = tempfile::tempdir().unwrap();
    std::fs::write(
        src.path().join("jig.toml"),
        "[verify]\nenabled = true\nmode = \"manual\"\ncommand = \"true\"\n",
    )
    .unwrap();
    ok(
        &server,
        json!({"id": "i", "op": "import", "args": {"project": "a", "dir": src.path(), "template": true,
                "creator_group": format!("{ISS} org:acme")},
            "caller": {"id": "ana", "act_as": [], "issuer": ISS,
                "responsible": {"kind": "org", "id": "acme", "verified": true}}}),
    );
    Rig {
        server,
        home,
        _work: work,
        _one: one,
    }
}

/// What the transport says of a runner of `org`.
fn runner(sub: &str, org: &str) -> Value {
    json!({"sub": sub, "issuer": ISS, "jkt": "key-1", "scopes": ["all:run"],
        "responsible": {"kind": "org", "id": org}, "group": format!("{ISS} org:{org}"),
        "name": "torre", "human": "ana"})
}

fn ask(server: &Server, who: &Value, op: &str, args: Value) -> Value {
    server.handle_value(json!({"id": "", "op": op, "args": args, "runner": who}))
}

fn claim(server: &Server, who: &Value, wait_ms: u64) -> Value {
    let args = json!({"labels": ["x"], "projects": ["a"], "wait_ms": wait_ms});
    let reply = ask(server, who, "runner_claim", args);
    assert_eq!(reply["ok"], true, "{reply}");
    reply["result"].clone()
}

/// Queues the verification of `a` with `who` connected, and lets it take the job.
fn take(rig: &Rig, who: &Value) -> (String, String) {
    assert!(claim(&rig.server, who, 0)["job"].is_null());
    op(&rig.server, "verify_now", json!({"project": "a"}));
    let got = claim(&rig.server, who, 20_000);
    let status = op(&rig.server, "verify_status", json!({"project": "a"}));
    let job = got["job"]["job_id"]
        .as_str()
        .unwrap_or_else(|| panic!("no job: {status}"));
    let job = job.to_string();
    (job, got["lease"].as_str().unwrap().to_string())
}

#[test]
fn a_runner_of_another_group_gets_nothing_until_an_administrator_allows_it() {
    let rig = rig();
    let own = runner("runner:own", "acme");
    let other = runner("runner:other", "rivals");
    assert!(claim(&rig.server, &own, 0)["job"].is_null());
    op(&rig.server, "verify_now", json!({"project": "a"}));
    let refused = claim(&rig.server, &other, 2_000);
    assert!(refused["job"].is_null(), "{refused}");
    assert_eq!(refused["projects"], json!([]));

    let allow = json!({"project": "a", "issuer": ISS, "id": "runner:other"});
    ok(
        &rig.server,
        json!({"id": "", "op": "runner_allow", "args": allow, "caller": {"id": "root", "act_as": []}}),
    );
    let got = claim(&rig.server, &other, 20_000);
    assert_eq!(got["job"]["project"], "a", "{got}");

    // Taking the exception back stops the job it holds.
    let mut back = allow;
    back["remove"] = json!(true);
    op(&rig.server, "runner_allow", back);
    let args = json!({"job_id": got["job"]["job_id"], "lease": got["lease"]});
    let reply = ask(&rig.server, &other, "job_tree", args);
    assert_eq!(reply["error"]["details"]["reason"], "lease_lost", "{reply}");
    let log = std::fs::read_to_string(rig.home.path().join("projects/.runners/allow.log")).unwrap();
    assert_eq!(log.lines().count(), 2, "{log}");
    assert!(
        log.lines().next().unwrap().contains("\"sub\":\"root\""),
        "{log}"
    );
}

#[test]
fn a_job_is_only_for_the_runner_that_holds_it_and_may_run_its_project() {
    let rig = rig();
    let own = runner("runner:own", "acme");
    let (job, lease) = take(&rig, &own);
    assert!(lease.len() >= 22 && !lease.starts_with('L'), "{lease}");
    let held = json!({"job_id": job, "lease": lease, "hashes": []});

    // The same name from another issuer, or with another key, is another runner.
    for (field, value) in [("issuer", "second"), ("jkt", "key-2")] {
        let mut twin = own.clone();
        twin[field] = json!(value);
        for name in ["job_tree", "blob_get"] {
            let reply = ask(&rig.server, &twin, name, held.clone());
            assert_eq!(
                reply["error"]["details"]["reason"], "lease_lost",
                "{name}: {reply}"
            );
        }
    }
    assert_eq!(ask(&rig.server, &own, "job_tree", held.clone())["ok"], true);

    // A token that lost the scope is told so once, and the job is no longer its own.
    let mut narrowed = own.clone();
    narrowed["scopes"] = json!(["project:b:run"]);
    for (name, reason) in [("job_tree", "scope"), ("blob_get", "lease_lost")] {
        let reply = ask(&rig.server, &narrowed, name, held.clone());
        assert_eq!(
            reply["error"]["details"]["reason"], reason,
            "{name}: {reply}"
        );
    }
    let reply = ask(&rig.server, &own, "job_tree", held);
    assert_eq!(reply["error"]["details"]["reason"], "lease_lost", "{reply}");
}

#[test]
fn a_result_says_who_ran_it() {
    let rig = rig();
    // Nobody is connected: the server runs it.
    op(&rig.server, "verify_now", json!({"project": "a"}));
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        let status = op(&rig.server, "verify_status", json!({"project": "a"}));
        if !status["green"].is_null() && status["running"].is_null() {
            break status;
        }
        assert!(Instant::now() < deadline, "sin verde: {status}");
        std::thread::sleep(Duration::from_millis(50));
    };
    for place in ["green", "last_run"] {
        let by = &status[place]["runner"];
        assert_eq!(by["id"], "local", "{place}: {status}");
        assert_eq!(by["name"], "embedded", "{place}: {status}");
    }
}

/// The transport's view of a runner with a real key, and a result it signs.
fn signing_runner(org: &str, key: &Key) -> Value {
    let mut who = runner("runner:signer", org);
    who["jkt"] = json!(key.thumbprint());
    who
}

#[test]
fn a_project_that_changes_hands_takes_its_jobs_from_the_runners_of_the_old_one() {
    let rig = rig();
    let keys = tempfile::tempdir().unwrap();
    let key = Key::load_or_create(&keys.path().join("key")).unwrap();
    let old = signing_runner("acme", &key);
    let (job, lease) = take(&rig, &old);
    let set = op(
        &rig.server,
        "project_group",
        json!({"project": "a", "group": format!("{ISS} org:rivals")}),
    );
    assert_eq!(
        (&set["group"], &set["generation"], &set["withdrawn"]),
        (&json!(format!("{ISS} org:rivals")), &json!(1), &json!(1))
    );

    let held = json!({"job_id": job, "lease": lease, "hashes": []});
    for name in ["job_tree", "blob_get", "runner_heartbeat"] {
        let reply = ask(&rig.server, &old, name, held.clone());
        assert_eq!(
            reply["error"]["details"]["reason"], "lease_lost",
            "{name}: {reply}"
        );
    }
    let claims = json!({"job_id": job, "manifest": "m", "ran": true, "exit_code": 0, "timed_out": false,
        "duration_ms": 1, "output": "", "command": "true", "scope": "given", "fallback": null, "env": ""});
    let signed = key.jws(&json!({"alg": "Ed25519", "jwk": key.jwk()}), &claims);
    let late = ask(
        &rig.server,
        &old,
        "runner_result",
        json!({"lease": lease, "signed": signed}),
    );
    assert_eq!(late["error"]["details"]["reason"], "lease_lost", "{late}");

    let got = claim(&rig.server, &runner("runner:new", "rivals"), 20_000);
    assert_eq!(got["job"]["job_id"], job.as_str(), "{got}");
    assert_eq!(got["job"]["group_generation"], 1, "{got}");
    assert!(claim(&rig.server, &old, 0)["job"].is_null());
    let log = std::fs::read_to_string(rig.home.path().join("projects/.runners/org.log")).unwrap();
    assert!(
        log.contains("\"group\":\"https://issuer.test org:rivals\""),
        "{log}"
    );
}

#[test]
fn an_administrator_may_name_the_group_at_creation() {
    let rig = rig();
    let src = tempfile::tempdir().unwrap();
    std::fs::write(src.path().join("a.txt"), "a\n").unwrap();
    ok(
        &rig.server,
        json!({"id": "i2", "op": "import", "args": {"project": "b", "dir": src.path(),
                "group": "team 7"},
            "caller": {"id": "ana", "act_as": [], "issuer": ISS,
                "responsible": {"kind": "person", "id": "ana", "verified": true}}}),
    );
    let log = std::fs::read_to_string(rig.home.path().join("projects/.runners/org.log")).unwrap();
    assert!(
        log.contains("\"project\":\"b\"") && log.contains("\"group\":\"team 7\""),
        "{log}"
    );
    let info = op(&rig.server, "project_info", json!({"project": "b"}));
    assert_eq!(info["group"], "team 7", "{info}");
    let hidden = op(
        &rig.server,
        "project_info",
        json!({"project": "b", "hide_group": true}),
    );
    assert!(hidden["group"].is_null(), "{hidden}");
    let read = op(&rig.server, "project_group", json!({"project": "b"}));
    assert_eq!(&read["group"], &json!("team 7"));
}

#[test]
fn a_runner_that_may_no_longer_serve_the_project_loses_its_job_at_once() {
    let rig = rig();
    let other = runner("runner:other", "rivals");
    let own = runner("runner:own", "acme");
    let allow = json!({"project": "a", "issuer": ISS, "id": "runner:other"});
    op(&rig.server, "runner_allow", allow.clone());
    let (job, _) = take(&rig, &other);
    let mut back = allow.clone();
    back["remove"] = json!(true);
    op(&rig.server, "runner_allow", back);
    let got = claim(&rig.server, &own, 20_000);
    assert_eq!(got["job"]["job_id"], job.as_str(), "{got}");

    // Scope loss: its next heartbeat gives the job back.
    let mut less = own.clone();
    less["scopes"] = json!([]);
    let held = json!({"job_id": job, "lease": got["lease"]});
    let beat = ask(&rig.server, &less, "runner_heartbeat", held.clone());
    assert_eq!(beat["error"]["details"]["reason"], "scope", "{beat}");
    let again = ask(&rig.server, &own, "runner_heartbeat", held);
    assert_eq!(again["error"]["details"]["reason"], "lease_lost", "{again}");
    let got = claim(&rig.server, &own, 20_000);
    assert_eq!(got["job"]["job_id"], job.as_str(), "{got}");
}

#[test]
fn an_exception_does_not_pass_to_a_project_created_again_under_the_name() {
    let rig = rig();
    let src = tempfile::tempdir().unwrap();
    std::fs::write(src.path().join("a.txt"), "a\n").unwrap();
    let import = |id: &str| {
        ok(
            &rig.server,
            json!({"id": id, "op": "import", "args": {"project": "p", "dir": src.path()}}),
        );
    };
    import("p1");
    let other = runner("runner:other", "rivals");
    op(
        &rig.server,
        "runner_allow",
        json!({"project": "p", "issuer": ISS, "id": "runner:other"}),
    );
    op(
        &rig.server,
        "project_delete",
        json!({"project": "p", "confirm": "p"}),
    );
    let list = rig.home.path().join("projects/.runners/allow.json");
    assert_eq!(std::fs::read_to_string(&list).unwrap(), "[]");
    import("p2");
    let args = json!({"labels": ["x"], "projects": ["p"]});
    let reply = ask(&rig.server, &other, "runner_claim", args);
    assert_eq!(reply["result"]["projects"], json!([]), "{reply}");
}

#[test]
fn a_copy_of_a_project_has_no_group_and_no_runner() {
    let rig = rig();
    let own = runner("runner:own", "acme");
    ok(
        &rig.server,
        json!({"id": "c", "op": "project_copy", "args": {"project": "a", "as": "c"},
        "caller": {"id": "eve", "act_as": [], "issuer": ISS,
            "responsible": {"kind": "org", "id": "rivals", "verified": true}}}),
    );
    let args = json!({"labels": ["x"], "projects": ["c"]});
    for who in [own, runner("runner:other", "rivals")] {
        assert!(claim(&rig.server, &who, 0)["job"].is_null());
        let reply = ask(&rig.server, &who, "runner_claim", args.clone());
        assert_eq!(reply["result"]["projects"], json!([]), "{reply}");
    }
    assert!(op(&rig.server, "project_group", json!({"project": "c"}))["group"].is_null());
    // Everywhere that leaves it without runners says what to do.
    let todo = "jig project group c <grupo>";
    let list = op(&rig.server, "runner_list", json!({}));
    assert_eq!(list["without_group"], json!(["c"]), "{list}");
    for said in [
        list["hints"][0].clone(),
        op(&rig.server, "verify_status", json!({"project": "c"}))["runner_hint"].clone(),
        op(&rig.server, "health", json!({}))["problems"].clone(),
    ] {
        assert!(said.to_string().contains(todo), "{said}");
    }
}

#[test]
fn a_runner_is_listed_and_revoked_within_its_group_and_issuer() {
    let rig = rig();
    let own = runner("runner:own", "acme");
    let (job, lease) = take(&rig, &own);
    let list = |only: &str| op(&rig.server, "runner_list", json!({"only_group": only}));
    let mine = list(&format!("{ISS} org:acme"));
    assert_eq!(mine["runners"][0]["job"]["project"], "a", "{mine}");
    let theirs = list(&format!("{ISS} org:rivals"));
    assert_eq!(theirs, json!({"runners": [], "queued": 0}));

    // The same `sub` of another issuer is another runner.
    let mut namesake = own.clone();
    namesake["issuer"] = json!("https://else.test");
    assert!(claim(&rig.server, &namesake, 0)["job"].is_null());
    op(
        &rig.server,
        "runner_revoke",
        json!({"id": "runner:own", "issuer": "https://else.test"}),
    );
    let held = json!({"job_id": job, "lease": lease});
    let beat = ask(&rig.server, &own, "runner_heartbeat", held);
    assert_eq!(beat["ok"], true, "{beat}");
    let gone = ask(&rig.server, &namesake, "runner_claim", json!({}));
    assert_eq!(
        gone["error"]["details"]["reason"], "runner_revoked",
        "{gone}"
    );
}

#[test]
fn a_full_battery_cannot_be_answered_with_nothing_run() {
    let rig = rig();
    let keys = tempfile::tempdir().unwrap();
    let key = Key::load_or_create(&keys.path().join("key")).unwrap();
    let own = signing_runner("acme", &key);
    assert!(claim(&rig.server, &own, 0)["job"].is_null());
    op(&rig.server, "verify_now", json!({"project": "a"}));
    let got = claim(&rig.server, &own, 20_000);
    let claims = json!({"job_id": got["job"]["job_id"], "manifest": got["job"]["manifest"], "ran": false,
        "exit_code": 0, "timed_out": false, "duration_ms": 0, "output": "", "command": "",
        "scope": "unchanged", "fallback": null, "env": ""});
    let signed = key.jws(&json!({"alg": "Ed25519", "jwk": key.jwk()}), &claims);
    let args = json!({"lease": got["lease"], "signed": signed});
    let reply = ask(&rig.server, &own, "runner_result", args);
    assert_eq!(
        reply["error"]["details"]["reason"], "nothing_run",
        "{reply}"
    );
    let status = op(&rig.server, "verify_status", json!({"project": "a"}));
    assert!(status["green"].is_null(), "{status}");
}

#[test]
fn ping_announces_project_group() {
    let rig = rig();
    let pong = op(&rig.server, "ping", json!({}));
    let capabilities = pong["capabilities"].as_array().unwrap();
    assert!(capabilities.contains(&json!("project_group")), "{pong}");
}

#[test]
fn a_revocation_never_takes_an_empty_issuer() {
    let rig = rig();
    let empty =
        json!({"id": "", "op": "runner_revoke", "args": {"id": "runner:old", "issuer": ""}});
    let reply = rig.server.handle_value(empty);
    assert_eq!(reply["ok"], false, "{reply}");
}

#[test]
fn the_group_is_compared_as_it_is_and_never_composed_from_the_responsible() {
    let rig = rig();
    // The responsible that would have spelled the project's group, with no `group` claim.
    let mut bare = runner("runner:bare", "acme");
    bare.as_object_mut().unwrap().remove("group");
    let got = claim(&rig.server, &bare, 2_000);
    assert!(got["job"].is_null(), "{got}");
    assert_eq!(got["reason"], "no_group_match", "{got}");
    assert!(got["group"].is_null(), "{got}");

    // Any string is a group: what counts is that both are the same.
    op(
        &rig.server,
        "project_group",
        json!({"project": "a", "group": "Team Ω / 7"}),
    );
    bare["group"] = json!("Team Ω / 7");
    // Connected before the run is asked for, or the server would run it itself.
    take(&rig, &bare);
}

#[test]
fn a_runner_without_a_group_takes_only_what_admitted_it_by_hand() {
    let rig = rig();
    let mut bare = runner("runner:bare", "acme");
    bare.as_object_mut().unwrap().remove("group");
    op(
        &rig.server,
        "runner_allow",
        json!({"project": "a", "issuer": ISS, "id": "runner:bare"}),
    );
    let (job, _) = take(&rig, &bare);
    assert!(!job.is_empty());
}

#[test]
fn a_group_that_matches_no_project_is_said() {
    let rig = rig();
    let lost = runner("runner:lost", "nobody");
    let got = claim(&rig.server, &lost, 0);
    assert_eq!(got["reason"], "no_group_match", "{got}");
    assert_eq!(got["group"], json!(format!("{ISS} org:nobody")), "{got}");
    // An empty queue of a group that matches says nothing.
    let own = claim(&rig.server, &runner("runner:own", "acme"), 0);
    assert!(own["reason"].is_null(), "{own}");
}

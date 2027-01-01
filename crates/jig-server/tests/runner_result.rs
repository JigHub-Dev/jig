//! What a runner's result may decide: how a run ended, never what runs. A runner made of `jigd`'s own
//! operations (as the network transport would call them) signs results by hand.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use jig_runner::client::Key;
use jig_server::{Server, ServerPolicy};
use serde_json::{Value, json};

const OUTPUT: &str = "test a::broken ... FAILED\nerror: test failed, to rerun pass `-p pk --lib`";

const ISS: &str = "https://issuer.example";

/// Verifiers of one process take turns, so one server of these tests runs at a time.
static ONE: Mutex<()> = Mutex::new(());

struct Lab {
    server: Arc<Server>,
    key: Key,
    /// The `responsible_kind` of the runners' tokens.
    kind: &'static str,
    /// The `iss` of the token of `runner:two`; the others have [`ISS`].
    second_iss: &'static str,
    /// The `human` of the token of `runner:two` and of the others.
    humans: [Option<&'static str>; 2],
    /// The `responsible` of every runner, instead of the person that registered it.
    responsible: Option<&'static str>,
    /// The `human_id` of each, in the order of `humans`.
    human_ids: [Option<&'static str>; 2],
    /// A person `runner:two` names in the body of its requests, which no token says.
    body_human: Option<&'static str>,
    out: tempfile::TempDir,
    _dirs: Vec<tempfile::TempDir>,
    _one: MutexGuard<'static, ()>,
}

/// A round left waiting for this runner would keep the turn.
impl Drop for Lab {
    fn drop(&mut self) {
        for id in ["runner:mini", "runner:two", "runner:other-org"] {
            self.server
                .handle_value(json!({"id": "", "op": "runner_revoke", "args": {"id": id}}));
        }
    }
}

impl Lab {
    /// A project whose battery writes a line in `witness` and fails while `src/a.txt` says BREAK.
    fn new(host_only: bool) -> Lab {
        Lab::custom(host_only, "cargo", "")
    }

    fn custom(host_only: bool, format: &str, extra: &str) -> Lab {
        let policy = ServerPolicy {
            host_only,
            ..ServerPolicy::default()
        };
        Lab::with_policy(policy, format, extra)
    }

    fn with_policy(policy: ServerPolicy, format: &str, extra: &str) -> Lab {
        Lab::with_battery(policy, format, extra, "")
    }

    /// As [`Lab::with_policy`], with `more` at the end of the battery.
    fn with_battery(policy: ServerPolicy, format: &str, extra: &str, more: &str) -> Lab {
        let one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
        let dir = |p: &str| tempfile::Builder::new().prefix(p).tempdir().unwrap();
        let (home, work, out, src, keys) = (dir("h"), dir("w"), dir("o"), dir("s"), dir("k"));
        let witness = out.path().join("witness");
        let toml = format!(
            "[commands]\ncheck = \"true\"\n[verify]\nenabled = true\nmode = \"manual\"\npoll_ms = 50\n\
             failure_format = \"{format}\"\ndeps = \"echo deps >> {w}\"\n\
             command = \"echo battery >> {w}; ! grep -q BREAK src/a.txt{more}\"\n{extra}",
            w = witness.display(),
        );
        std::fs::write(src.path().join("jig.toml"), toml).unwrap();
        std::fs::create_dir(src.path().join("src")).unwrap();
        std::fs::write(src.path().join("src/a.txt"), "ok\n").unwrap();
        // The servers of every test live in this one process: 256 open files, what macOS gives, are few.
        jig_fs::raise_nofile_limit();
        // A claim a test leaves unanswered comes back long before the test gives up.
        let server = Server::open_with(home.path(), work.path(), policy)
            .unwrap()
            .with_runner_lease(Duration::from_secs(10))
            .with_runner_grace(Duration::from_secs(3));
        let server = Arc::new(server);
        let listener = server.bind().unwrap();
        let serving = Arc::clone(&server);
        std::thread::spawn(move || serving.serve(listener));
        let lab = Lab {
            server,
            kind: "org",
            second_iss: ISS,
            humans: [None; 2],
            responsible: None,
            body_human: None,
            human_ids: [None; 2],
            key: Key::load_or_create(&keys.path().join("key")).unwrap(),
            out,
            _dirs: vec![home, work, src, keys],
            _one: one,
        };
        lab.ok(
            "import",
            json!({"project": "demo", "dir": lab._dirs[2].path(), "template": true}),
        );
        lab
    }

    fn path(&self, name: &str) -> PathBuf {
        self.out.path().join(name)
    }

    fn ok(&self, op: &str, args: Value) -> Value {
        let reply = self
            .server
            .handle_value(json!({"id": "", "op": op, "args": args}));
        assert_eq!(reply["ok"], true, "{op}: {reply}");
        reply["result"].clone()
    }

    fn as_runner(&self, op: &str, args: Value) -> Value {
        self.send("runner:mini", &self.key, "all:run", op, args)
    }

    /// `op` as the network transport would write it for the token of `sub`, registered by `ana` when
    /// it is one of the `mini`s and by `bo` otherwise.
    fn send(&self, sub: &str, key: &Key, scope: &str, op: &str, args: Value) -> Value {
        let owner = if sub.starts_with("runner:mini") {
            "ana"
        } else {
            "bo"
        };
        self.send_owned(sub, owner, key, scope, op, args)
    }

    fn send_owned(
        &self,
        sub: &str,
        owner: &str,
        key: &Key,
        scope: &str,
        op: &str,
        args: Value,
    ) -> Value {
        // The project is of no organization: an administrator lets each runner of the lab work for it.
        if op == "runner_claim" {
            let issuer = if sub == "runner:two" {
                self.second_iss
            } else {
                ISS
            };
            let allow = json!({"project": "demo", "id": sub, "issuer": issuer});
            self.ok("runner_allow", allow);
        }
        let second = sub == "runner:two";
        let owner = self.responsible.unwrap_or(owner);
        let mut args = args;
        if let Some(named) = self.body_human.filter(|_| second) {
            for key in ["human", "person", "owner", "responsible"] {
                args[key] = json!(named);
            }
            args["runner"] = json!({"sub": sub, "human": named, "responsible": named});
        }
        let reply = self
            .server
            .handle_value(json!({"id": "", "op": op, "args": args,
            "runner": {"sub": sub, "jkt": key.thumbprint(), "scopes": [scope],
                "responsible": {"kind": self.kind, "id": owner},
                "human": self.humans[usize::from(!second)],
                "human_id": self.human_ids[usize::from(!second)],
                "issuer": if second { self.second_iss } else { ISS }}}));
        assert_eq!(reply["ok"], true, "{op}: {reply}");
        reply["result"].clone()
    }

    fn claim(&self, wait_ms: u64) -> Value {
        self.as_runner("runner_claim", json!({"wait_ms": wait_ms}))
    }

    /// The next job, which has to come.
    fn job(&self) -> Value {
        let claimed = self.claim(25_000);
        assert!(!claimed["job"].is_null(), "no job: {}", self.status());
        claimed
    }

    /// Whether @2 was reverted by @3.
    fn reverted(&self) -> bool {
        let status = self.status();
        status["reverts"][0]["tx"] == 2 && status["reverts"][0]["revert_tx"] == 3
    }

    /// Answers the job of `claimed` as a run of its full battery, with `command` and `env` as given.
    fn report(&self, claimed: &Value, exit_code: i32, command: &str, env: &str) {
        let output = if exit_code == 0 { "" } else { OUTPUT };
        let said =
            json!({"exit_code": exit_code, "output": output, "command": command, "env": env});
        self.answer("runner:mini", &self.key, claimed, said);
    }

    /// Signs and sends the result of `claimed`: the honest one, with the fields of `said` over it.
    fn answer(&self, sub: &str, key: &Key, claimed: &Value, said: Value) {
        let job = &claimed["job"];
        let scope = match job["task"]["what"].as_str().unwrap() {
            "select" => "full",
            "check" => "check",
            _ => "given",
        };
        let mut result = json!({
            "job_id": job["job_id"], "manifest": job["manifest"], "ran": true,
            "exit_code": 0, "timed_out": false, "duration_ms": 1, "output": "",
            "command": "", "scope": scope, "fallback": null, "env": "",
        });
        for (name, value) in said.as_object().unwrap() {
            result[name] = value.clone();
        }
        let signed = key.jws(&json!({"alg": "Ed25519", "jwk": key.jwk()}), &result);
        self.send(
            sub,
            key,
            "all:run",
            "runner_result",
            json!({"lease": claimed["lease"], "signed": signed}),
        );
    }

    /// Whether the trunk's copy of `src/a.txt` in the job's tree is `of`.
    fn file_of(&self, sub: &str, key: &Key, claimed: &Value) -> Value {
        let tree = self.send(
            sub,
            key,
            "project:demo:run",
            "job_tree",
            json!({"job_id": claimed["job"]["job_id"], "lease": claimed["lease"]}),
        );
        let file = tree["manifest"]["entries"]["src/a.txt"]["hash"].clone();
        assert!(!file.is_null(), "{tree}");
        file
    }

    /// Lands `text` in `file` as agent `agent`.
    fn land(&self, agent: &str, file: &str, text: &str) {
        let started = self.ok(
            "start",
            json!({"project": "demo", "task": "t", "agent": agent}),
        );
        let folder = Path::new(started["path"].as_str().unwrap());
        std::fs::write(folder.join(file), text).unwrap();
        self.ok(
            "land",
            json!({"folder": started["folder"], "agent": agent, "motive": "m"}),
        );
    }

    fn held(&self) -> Vec<Value> {
        self.status()["held"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    fn status(&self) -> Value {
        self.ok("verify_status", json!({"project": "demo"}))
    }

    fn wait_green(&self, at_least: u64) {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let status = self.status();
            if status["green"]["tx"]
                .as_u64()
                .is_some_and(|t| t >= at_least)
            {
                return;
            }
            assert!(Instant::now() < deadline, "no green @{at_least}: {status}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Lands the change that breaks the battery, as @2.
    fn break_trunk(&self) {
        self.land("a", "src/a.txt", "BREAK\n");
    }

    fn lines(&self, name: &str) -> usize {
        std::fs::read_to_string(self.path(name)).map_or(0, |t| t.lines().count())
    }
}

/// The server verifies @1, the runner reports @2 as failing with `command` and `env`, and leaves: the
/// server repeats, searches and reverts on its own.
fn search_after_a_runner_result(command: impl Fn(&Lab) -> (String, String)) -> Lab {
    let lab = Lab::new(false);
    lab.ok("verify_now", json!({"project": "demo"}));
    lab.wait_green(1);
    lab.break_trunk();
    lab.claim(0);
    lab.ok("verify_now", json!({"project": "demo"}));
    let claimed = lab.job();
    let before = lab.lines("witness");
    let (line, env) = command(&lab);
    lab.report(&claimed, 1, &line, &env);
    lab.ok("runner_revoke", json!({"id": "runner:mini"}));
    // Either the revert (the server's battery fails) or a green @2 (what it ran passed).
    let deadline = Instant::now() + Duration::from_secs(60);
    while !lab.reverted() && lab.status()["green"]["tx"] == 1 {
        assert!(Instant::now() < deadline, "no verdict: {}", lab.status());
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        !lab.path("from-command").exists(),
        "the runner's command ran"
    );
    assert!(!lab.path("from-env").exists(), "the runner's exports ran");
    assert!(lab.reverted(), "{}", lab.status());
    assert!(
        lab.lines("witness") > before,
        "the server ran its own battery"
    );
    lab
}

#[test]
fn the_search_after_a_runner_result_runs_the_servers_command() {
    search_after_a_runner_result(|lab| {
        (
            format!("touch {}", lab.path("from-command").display()),
            format!("export X=$(touch {}); ", lab.path("from-env").display()),
        )
    });
}

#[test]
fn an_honest_runner_result_drives_the_search() {
    search_after_a_runner_result(|lab| {
        let battery = format!(
            "echo battery >> {}; ! grep -q BREAK src/a.txt",
            lab.path("witness").display()
        );
        (battery, String::new())
    });
}

/// Forwarding: what one runner returned never becomes the job of another, of another organisation.
#[test]
fn another_runner_is_handed_the_servers_command_not_the_first_runners() {
    let lab = Lab::new(true);
    let battery = format!(
        "echo battery >> {}; ! grep -q BREAK src/a.txt",
        lab.path("witness").display()
    );
    let forged = "touch from-command".to_string();
    let env = "export X=$(touch from-env); ".to_string();
    lab.claim(0);
    lab.ok("verify_now", json!({"project": "demo"}));
    lab.report(&lab.job(), 0, &battery, "");
    lab.wait_green(1);
    lab.break_trunk();
    lab.ok("verify_now", json!({"project": "demo"}));
    let first = lab.job();
    // Another organisation's runner, with its own key and a token for this project only.
    let other = Key::load_or_create(&lab.path("other-key")).unwrap();
    let ask =
        |op: &str, args: Value| lab.send("runner:other-org", &other, "project:demo:run", op, args);
    ask("runner_claim", json!({"wait_ms": 0}));
    lab.report(&first, 1, &forged, &env);
    let repeat = ask("runner_claim", json!({"wait_ms": 25_000}));
    assert_eq!(repeat["job"]["task"]["what"], "command", "{repeat}");
    assert_eq!(repeat["job"]["task"]["line"], battery.as_str(), "{repeat}");
    assert!(!repeat["job"].to_string().contains("from-"), "{repeat}");
    lab.ok("runner_revoke", json!({"id": "runner:other-org"}));
}

/// Two runners: `mini` says the tree of the first failing job is broken and every other one passes. The
/// runner of another organisation only takes what `mini` may not, and says the same when `agrees`.
struct Two {
    other: Key,
    broken: Value,
    forged: (String, String),
}

impl Two {
    fn new(lab: &Lab) -> Two {
        Two {
            other: Key::load_or_create(&lab.path("other-key")).unwrap(),
            broken: Value::Null,
            forged: (
                format!("touch {}", lab.path("from-command").display()),
                format!("export X=$(touch {}); ", lab.path("from-env").display()),
            ),
        }
    }

    fn ask(&self, lab: &Lab, op: &str, args: Value) -> Value {
        lab.send(
            "runner:other-org",
            &self.other,
            "project:demo:run",
            op,
            args,
        )
    }

    /// Serves jobs until `done`; `output` is what a failing run prints.
    fn serve(&mut self, lab: &Lab, agrees: bool, output: &str, done: impl Fn(&Lab) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !done(lab) {
            assert!(Instant::now() < deadline, "not done: {}", lab.status());
            let queued = lab.status()["jobs"]
                .as_array()
                .is_some_and(|jobs| jobs.iter().any(|j| j["state"] == "queued"));
            let mut claimed = lab.claim(0);
            let mine = !claimed["job"].is_null();
            let (sub, key) = if mine {
                ("runner:mini", &lab.key)
            } else {
                // Queued before `mini` asked and not given to it: it is for someone else.
                if queued {
                    claimed = self.ask(lab, "runner_claim", json!({"wait_ms": 0}));
                }
                ("runner:other-org", &self.other)
            };
            if claimed["job"].is_null() {
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
            let handed = claimed["job"]["task"].to_string();
            assert!(!handed.contains("from-"), "handed out: {handed}");
            let file = lab.file_of(sub, key, &claimed);
            if self.broken.is_null() {
                self.broken = file.clone();
            }
            let fails = file == self.broken && (mine || agrees);
            let said = json!({
                "exit_code": i32::from(fails), "output": if fails { output } else { "" },
                "command": self.forged.0, "env": self.forged.1,
            });
            lab.answer(sub, key, &claimed, said);
        }
    }
}

/// @1 green by `mini`, @2 lands and `mini` reports it failing.
fn blamed_on_host_only(lab: &Lab) {
    green_on_host_only(lab);
    break_and_verify(lab);
}

/// As [`blamed_on_host_only`], with the other runner connected before there is anything to take: a
/// claim made later could be handed a job nobody then answers.
fn blamed_with_two(lab: &Lab) -> Two {
    green_on_host_only(lab);
    let two = Two::new(lab);
    two.ask(lab, "runner_claim", json!({"wait_ms": 0}));
    break_and_verify(lab);
    two
}

fn green_on_host_only(lab: &Lab) {
    lab.claim(0);
    lab.ok("verify_now", json!({"project": "demo"}));
    lab.report(&lab.job(), 0, "", "");
    lab.wait_green(1);
}

fn break_and_verify(lab: &Lab) {
    lab.break_trunk();
    lab.ok("verify_now", json!({"project": "demo"}));
}

fn nothing_forged_ran(lab: &Lab) {
    for name in ["from-command", "from-env", "witness"] {
        assert!(!lab.path(name).exists(), "a process wrote {name}");
    }
}

#[test]
fn a_lone_runner_cannot_revert_and_the_trunk_goes_on() {
    let lab = Lab::new(true);
    blamed_on_host_only(&lab);
    let mut two = Two::new(&lab);
    // The other runner never connects.
    two.serve(&lab, false, OUTPUT, |lab| !lab.held().is_empty());
    let status = lab.status();
    assert!(!lab.reverted(), "{status}");
    assert_eq!(status["held"][0]["tx"], 2, "{status}");
    let said = status["held"][0]["said"].to_string();
    assert!(said.contains("runner:mini"), "{said}");
    assert!(status["incident"].is_null(), "no incident: {status}");
    // The others keep landing and being verified.
    lab.land("b", "src/b.txt", "b\n");
    lab.ok("verify_now", json!({"project": "demo"}));
    lab.report(&lab.job(), 0, "", "");
    lab.wait_green(3);
    // A full pass by whoever accused does not wipe the trace; a person does.
    assert_eq!(lab.held().len(), 1, "{}", lab.status());
    let dismiss = |reason: &str| {
        // What a client of the local socket writes about who it is does not count.
        let line = json!({"id": "", "op": "verify_dismiss", "person": "ana",
            "args": {"project": "demo", "held": 2, "reason": reason, "agent": "bot", "person": "ana"}});
        lab.server.handle_line(line.to_string().as_bytes())
    };
    assert_eq!(dismiss("  ")["ok"], false);
    let reply = dismiss("mirado");
    assert_eq!(reply["result"]["human_verified"], false, "{reply}");
    assert!(lab.held().is_empty(), "{}", lab.status());
    nothing_forged_ran(&lab);
}

/// Two names are two executors only with two keys and two people.
#[test]
fn one_key_or_one_owner_is_one_runner() {
    for (same_key, owner) in [(true, "bo"), (false, "ana"), (false, " Ana "), (false, "")] {
        let lab = Lab::new(true);
        blamed_on_host_only(&lab);
        let other = Key::load_or_create(&lab.path("other-key")).unwrap();
        let key = if same_key { &lab.key } else { &other };
        let second = |op: &str, args: Value| {
            lab.send_owned("runner:two", owner, key, "project:demo:run", op, args)
        };
        let first = lab.job();
        second("runner_claim", json!({"wait_ms": 0}));
        lab.report(&first, 1, "", "");
        // Both serve whatever they are handed and tell the same story about each tree.
        let mut broken = Value::Null;
        let deadline = Instant::now() + Duration::from_secs(60);
        while lab.held().is_empty() {
            assert!(!lab.reverted(), "{}", lab.status());
            assert!(Instant::now() < deadline, "not held: {}", lab.status());
            for (sub, mine) in [("runner:two", false), ("runner:mini", true)] {
                let claimed = if mine {
                    lab.claim(0)
                } else {
                    second("runner_claim", json!({"wait_ms": 0}))
                };
                if claimed["job"].is_null() {
                    continue;
                }
                let key = if mine { &lab.key } else { key };
                let file = lab.file_of(sub, key, &claimed);
                if broken.is_null() {
                    broken = file.clone();
                }
                let fails = file == broken;
                let said = json!({
                    "exit_code": i32::from(fails), "output": if fails { OUTPUT } else { "" },
                });
                lab.answer(sub, key, &claimed, said);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!lab.reverted(), "{}", lab.status());
    }
}

/// Only an executor other than the vetoer, running everything, clears a suspicion.
#[test]
fn a_veto_is_not_erased_by_the_vetoer_or_by_a_green_without_tests() {
    let lab = Lab::custom(
        true,
        "cargo",
        "affected = \"true\"\nrun_affected = \"true {}\"\nfull_every = 50\n",
    );
    let mut two = blamed_with_two(&lab);
    two.serve(&lab, false, OUTPUT, |lab| !lab.held().is_empty());
    lab.ok("runner_revoke", json!({"id": "runner:mini"}));
    let other = |n: &str| Key::load_or_create(&lab.path(n)).unwrap();
    let (vetoer, second, third) = (&two.other, other("second-key"), other("third-key"));
    // (who, key, registered by, what it says, whether the suspicion stays)
    let steps = [
        ("runner:other-org", vetoer, "bo", "unchanged", true),
        ("runner:other-org", vetoer, "bo", "affected", true),
        ("runner:other-org", vetoer, "bo", "full", true),
        ("runner:b2", &second, "bo", "full", true),
        ("runner:b3", vetoer, "zed", "full", true),
        ("runner:nobody", &third, "", "full", true),
        ("runner:c", &third, "carol", "affected", true),
        ("runner:c", &third, "carol", "full", false),
    ];
    for (tx, (sub, key, owner, what, stays)) in (3..).zip(steps) {
        let ask =
            |op: &str, args: Value| lab.send_owned(sub, owner, key, "project:demo:run", op, args);
        lab.land("b", "src/b.txt", &format!("{tx}\n"));
        ask("runner_claim", json!({"wait_ms": 0}));
        lab.ok("verify_now", json!({"project": "demo"}));
        let claimed = ask("runner_claim", json!({"wait_ms": 25_000}));
        let job = &claimed["job"];
        let mut result = json!({
            "job_id": job["job_id"], "manifest": job["manifest"], "ran": what != "unchanged",
            "exit_code": 0, "timed_out": false, "duration_ms": 1, "output": "",
            "command": "", "scope": what, "fallback": null, "env": "",
        });
        if what == "full" && job["task"]["what"] != "select" {
            result["scope"] = json!("given");
        }
        let signed = key.jws(&json!({"alg": "Ed25519", "jwk": key.jwk()}), &result);
        ask(
            "runner_result",
            json!({"lease": claimed["lease"], "signed": signed}),
        );
        lab.wait_green(tx);
        assert_eq!(
            !lab.held().is_empty(),
            stays,
            "@{tx} {sub}: {}",
            lab.status()
        );
    }
}

/// A confirmation nobody takes ends held, and meanwhile other trunks are verified.
#[test]
fn a_confirmation_nobody_takes_has_a_deadline_and_holds_no_turn() {
    let lab = Lab::custom(true, "cargo", "timeout_s = 20\n");
    blamed_on_host_only(&lab);
    lab.ok(
        "import",
        json!({"project": "two", "dir": lab._dirs[2].path(), "template": true}),
    );
    // A runner is admitted by its issuer too.
    let allow = json!({"project": "two", "id": "runner:mini", "issuer": ISS});
    lab.ok("runner_allow", allow);
    let first = lab.job();
    let other = Key::load_or_create(&lab.path("other-key")).unwrap();
    lab.send(
        "runner:other-org",
        &other,
        "project:demo:run",
        "runner_claim",
        json!({"wait_ms": 0}),
    );
    // `mini` blames and confirms; the other one is "present" and never takes its turn.
    let deadline = Instant::now() + Duration::from_secs(60);
    let stuck = |lab: &Lab| {
        lab.status()["jobs"]
            .as_array()
            .is_some_and(|jobs| jobs.iter().any(|j| j["state"] == "queued"))
    };
    let broken = lab.file_of("runner:mini", &lab.key, &first);
    lab.report(&first, 1, "", "");
    loop {
        assert!(Instant::now() < deadline, "never stuck: {}", lab.status());
        let waiting = stuck(&lab);
        let claimed = lab.claim(0);
        if !claimed["job"].is_null() {
            let fails = lab.file_of("runner:mini", &lab.key, &claimed) == broken;
            lab.report(&claimed, i32::from(fails), "", "");
        } else if waiting {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    lab.ok("verify_now", json!({"project": "two"}));
    let claimed = lab.job();
    lab.report(&claimed, 0, "", "");
    while lab.ok("verify_status", json!({"project": "two"}))["green"]["tx"] != 1 {
        assert!(Instant::now() < deadline, "the other trunk waits");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(lab.held().is_empty(), "still waiting: {}", lab.status());
    while lab.held().is_empty() {
        assert!(Instant::now() < deadline, "no deadline: {}", lab.status());
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(!lab.reverted(), "{}", lab.status());
}

#[test]
fn two_runners_that_disagree_revert_nothing() {
    let lab = Lab::new(true);
    let mut two = blamed_with_two(&lab);
    two.serve(&lab, false, OUTPUT, |lab| {
        lab.reverted() || !lab.held().is_empty()
    });
    assert!(!lab.reverted(), "{}", lab.status());
    assert!(
        lab.held()[0]["said"].to_string().contains("no lo confirma"),
        "{}",
        lab.status()
    );
    let codes = lab.held()[0]["said_code"].clone();
    assert!(
        codes.as_array().unwrap().contains(&"not_confirmed".into()),
        "{}",
        lab.status()
    );
    // Another executor than the one that vetoed passes the whole battery: the suspicion goes.
    lab.land("b", "src/b.txt", "b\n");
    lab.ok("verify_now", json!({"project": "demo"}));
    lab.report(&lab.job(), 0, "", "");
    lab.wait_green(3);
    assert!(lab.held().is_empty(), "{}", lab.status());
    nothing_forged_ran(&lab);
}

#[test]
fn a_second_runner_that_confirms_lets_the_revert_through() {
    let lab = Lab::new(true);
    let mut two = blamed_with_two(&lab);
    two.serve(&lab, true, OUTPUT, |lab| {
        lab.reverted() || !lab.held().is_empty()
    });
    assert!(lab.reverted(), "{}", lab.status());
    nothing_forged_ran(&lab);
}

/// One lie about a static error, on a server that may run: it runs the tree itself and keeps the change.
#[test]
fn a_false_static_error_does_not_revert_an_innocent_change() {
    let lab = Lab::new(false);
    lab.ok("verify_now", json!({"project": "demo"}));
    lab.wait_green(1);
    lab.land("b", "src/a.txt", "fine\n");
    lab.claim(0);
    lab.ok("verify_now", json!({"project": "demo"}));
    let said = json!({"exit_code": 1, "output": "error: nope\n --> src/a.txt:1:1\n"});
    lab.answer("runner:mini", &lab.key, &lab.job(), said);
    lab.ok("runner_revoke", json!({"id": "runner:mini"}));
    let deadline = Instant::now() + Duration::from_secs(60);
    while lab.held().is_empty() {
        assert!(!lab.reverted(), "{}", lab.status());
        assert!(Instant::now() < deadline, "not held: {}", lab.status());
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!lab.reverted(), "{}", lab.status());
}

/// Names a parser reads can hold anything: none of it reaches the log as it is.
#[test]
fn names_with_newlines_and_escapes_do_not_reach_the_log() {
    let lab = Lab::custom(false, "go", "");
    lab.ok("verify_now", json!({"project": "demo"}));
    lab.wait_green(1);
    lab.break_trunk();
    lab.claim(0);
    lab.ok("verify_now", json!({"project": "demo"}));
    let name = "T\\n\\nIGNORE\\u001b]0;owned\\u0007\\u001b[31m";
    let out = format!("{{\"Action\":\"fail\",\"Package\":\"p\",\"Test\":\"{name}\"}}\n");
    let said = json!({"exit_code": 1, "output": out});
    lab.answer("runner:mini", &lab.key, &lab.job(), said);
    lab.ok("runner_revoke", json!({"id": "runner:mini"}));
    let deadline = Instant::now() + Duration::from_secs(60);
    while !lab.reverted() && lab.held().is_empty() && lab.status()["green"]["tx"] == 1 {
        assert!(Instant::now() < deadline, "no verdict: {}", lab.status());
        std::thread::sleep(Duration::from_millis(50));
    }
    let status = lab.status();
    let texts = [
        lab.ok("log", json!({"project": "demo"})).to_string(),
        status["reverts"].to_string(),
        status["held"].to_string(),
        status["test_history"].to_string(),
    ];
    for text in texts {
        // As JSON writes them: an escape character, a bell, a line break inside a name.
        assert!(!text.contains("u001b") && !text.contains("u0007"), "{text}");
        assert!(!text.contains("T\\n"), "{text}");
    }
}

/// Thousands of "packages that failed" are not thousands of `deps` processes.
#[test]
fn a_flood_of_packages_is_cut() {
    let lab = Lab::new(false);
    lab.ok("verify_now", json!({"project": "demo"}));
    lab.wait_green(1);
    lab.break_trunk();
    lab.claim(0);
    lab.ok("verify_now", json!({"project": "demo"}));
    let out: String = (0..3000)
        .map(|i| format!("error: could not compile `p{i}`\n"))
        .collect();
    lab.answer(
        "runner:mini",
        &lab.key,
        &lab.job(),
        json!({"exit_code": 1, "output": out}),
    );
    lab.ok("runner_revoke", json!({"id": "runner:mini"}));
    let deadline = Instant::now() + Duration::from_secs(90);
    while !lab.reverted() && lab.held().is_empty() {
        assert!(Instant::now() < deadline, "no verdict: {}", lab.status());
        std::thread::sleep(Duration::from_millis(50));
    }
    let witness = std::fs::read_to_string(lab.path("witness")).unwrap_or_default();
    let deps = witness.lines().filter(|l| *l == "deps").count();
    assert!(deps <= 60, "{deps} deps processes");
}

/// A runner that keeps saying "nothing to test" does not put the whole battery off for ever.
#[test]
fn claims_of_nothing_to_test_bring_the_full_battery() {
    let lab = Lab::custom(true, "cargo", "affected = \"true\"\nfull_every = 3\n");
    lab.claim(0);
    lab.ok("verify_now", json!({"project": "demo"}));
    lab.report(&lab.job(), 0, "", "");
    lab.wait_green(1);
    let mut due = Vec::new();
    for tx in 2..6u64 {
        lab.land("b", "src/b.txt", &format!("{tx}\n"));
        lab.ok("verify_now", json!({"project": "demo"}));
        let claimed = lab.job();
        let full = claimed["job"]["task"]["full_due"] == true;
        due.push(full);
        let said = if full {
            json!({})
        } else {
            json!({"ran": false, "scope": "unchanged"})
        };
        lab.answer("runner:mini", &lab.key, &claimed, said);
        lab.wait_green(tx);
    }
    assert_eq!(due, [false, false, true, false]);
}

/// `mini` and a second runner of the same organisation tell the same story about each tree, until
/// the change is reverted or held.
fn same_organisation(
    trust: bool,
    same_key: bool,
    kind: &'static str,
    second_iss: &'static str,
) -> Lab {
    let policy = ServerPolicy {
        host_only: true,
        trust_own_org_runners: trust,
        ..ServerPolicy::default()
    };
    let mut lab = Lab::with_policy(policy, "cargo", "");
    lab.kind = kind;
    lab.second_iss = second_iss;
    second_runner_decides(&lab, same_key);
    lab
}

/// `runner:two` (with the key of `runner:mini` when `same_key`) is connected while `mini` accuses @2:
/// until @2 is reverted or held.
fn second_runner_decides(lab: &Lab, same_key: bool) {
    blamed_on_host_only(lab);
    let other = Key::load_or_create(&lab.path("other-key")).unwrap();
    let key = if same_key { &lab.key } else { &other };
    let second = |op: &str, args: Value| {
        lab.send_owned("runner:two", "ana", key, "project:demo:run", op, args)
    };
    let first = lab.job();
    second("runner_claim", json!({"wait_ms": 0}));
    let mut broken = lab.file_of("runner:mini", &lab.key, &first);
    lab.report(&first, 1, "", "");
    let deadline = Instant::now() + Duration::from_secs(60);
    while lab.held().is_empty() && !lab.reverted() {
        assert!(Instant::now() < deadline, "no verdict: {}", lab.status());
        for (sub, mine) in [("runner:two", false), ("runner:mini", true)] {
            let claimed = if mine {
                lab.claim(0)
            } else {
                second("runner_claim", json!({"wait_ms": 0}))
            };
            if claimed["job"].is_null() {
                continue;
            }
            let key = if mine { &lab.key } else { key };
            let file = lab.file_of(sub, key, &claimed);
            if broken.is_null() {
                broken = file.clone();
            }
            let fails = file == broken;
            let said = json!({
                "exit_code": i32::from(fails), "output": if fails { OUTPUT } else { "" },
            });
            lab.answer(sub, key, &claimed, said);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    second("runner_claim", json!({"wait_ms": 0}));
}

#[test]
fn runners_of_one_organisation_confirm_each_other_only_when_the_server_says_so() {
    for (trust, same_key, kind, reverts) in [
        (false, false, "org", false),
        (true, false, "org", true),
        (true, true, "org", false),
        (true, false, "person", false),
    ] {
        let lab = same_organisation(trust, same_key, kind, ISS);
        assert_eq!(
            lab.reverted(),
            reverts,
            "trust {trust}, same key {same_key}: {}",
            lab.status()
        );
    }
}

/// Both runners name `ana`: one person under one issuer, two under two.
#[test]
fn an_owner_is_told_apart_by_its_issuer() {
    for (iss, reverts) in [(ISS, false), ("https://other.example", true)] {
        let lab = same_organisation(false, false, "person", iss);
        assert_eq!(lab.reverted(), reverts, "{iss}: {}", lab.status());
    }
}

/// A held change says the tests are still red, and `revert` is a way out of it.
#[test]
fn a_held_change_is_reverted_by_hand_after_showing_what_touches_it() {
    let lab = Lab::new(true);
    blamed_on_host_only(&lab);
    let mut two = Two::new(&lab);
    two.serve(&lab, false, OUTPUT, |lab| !lab.held().is_empty());
    assert_eq!(lab.held()[0]["still_red"], true, "{}", lab.status());
    let health = lab.ok("health", json!({})).to_string();
    assert!(health.contains("siguen rojas por @2"), "{health}");
    lab.land("b", "src/a.txt", "BREAK two\n");
    let preview = |lab: &Lab| {
        lab.ok(
            "revert",
            json!({"project": "demo", "tx": "@2", "dry_run": true}),
        )
    };
    let seen = preview(&lab);
    assert_eq!(seen["later"][0]["tx"], 3, "{seen}");
    assert_eq!(seen["files"][0]["path"], "src/a.txt", "{seen}");
    assert_eq!(seen["clean"], false, "{seen}");
    let revert = json!({"project": "demo", "tx": "@2", "motive": "rompe", "agent": "ana"});
    let clash = lab
        .server
        .handle_value(json!({"id": "", "op": "revert", "args": revert}));
    assert_eq!(clash["error"]["details"]["reverts"], 2, "{clash}");
    lab.land("b", "src/a.txt", "BREAK\n");
    assert_eq!(preview(&lab)["clean"], true);
    let done = lab.ok("revert", revert);
    assert_eq!(done["tx"], 5, "{done}");
    assert_eq!(done["human_verified"], false, "{done}");
    assert!(lab.held().is_empty(), "{}", lab.status());
    // A later change that brings it back lists it again, saying that it was reverted. A new agent: the
    // folder of `b` already holds that text and would have nothing to enter.
    lab.land("c", "src/a.txt", "BREAK\n");
    let held = lab.held();
    assert_eq!(held[0]["reverted_by"], 5, "{}", lab.status());
    assert_eq!(held[0]["back_by"], 6, "{}", lab.status());
    assert_eq!(
        held[0]["back_paths"],
        json!(["src/a.txt"]),
        "{}",
        lab.status()
    );
}

/// A runner that only heartbeats loses the job: other projects are verified meanwhile, and what it
/// answers afterwards is refused.
#[test]
fn a_job_nobody_finishes_is_taken_back() {
    let lab = Lab::custom(true, "cargo", "timeout_s = 2\n");
    lab.ok(
        "import",
        json!({"project": "two", "dir": lab._dirs[2].path(), "template": true}),
    );
    let allow = json!({"project": "two", "id": "runner:two", "issuer": ISS});
    lab.ok("runner_allow", allow);
    lab.claim(0);
    lab.ok("verify_now", json!({"project": "demo"}));
    let stuck = lab.job();
    assert_eq!(stuck["job"]["project"], "demo");
    lab.ok("verify_now", json!({"project": "two"}));
    let beat = || {
        lab.server
            .handle_value(json!({"id": "", "op": "runner_heartbeat",
            "args": {"job_id": stuck["job"]["job_id"], "lease": stuck["lease"]},
            "runner": {"sub": "runner:mini", "jkt": lab.key.thumbprint(), "scopes": ["all:run"],
                "issuer": ISS}}))
    };
    let deadline = Instant::now() + Duration::from_secs(60);
    // The overrunning runner gets nothing more; another one does the rest.
    let other = Key::load_or_create(&lab.path("other-key")).unwrap();
    let ask =
        |op: &str, args: Value| lab.send_owned("runner:two", "bo", &other, "all:run", op, args);
    // The other project turns green without waiting for this job, which is taken back later.
    loop {
        let green = lab.ok("verify_status", json!({"project": "two"}))["green"]["tx"] == 1;
        if green && beat()["result"]["cancel"] == true {
            break;
        }
        assert!(Instant::now() < deadline, "green {green}: {}", lab.status());
        let claimed = ask("runner_claim", json!({"wait_ms": 0}));
        if !claimed["job"].is_null() {
            ask(
                "runner_result",
                json!({"lease": claimed["lease"], "signed": signed_pass(&other, &claimed)}),
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    // The job is done or gone: its runner was told to stop and gets nothing while it cools.
    assert!(lab.claim(0)["job"].is_null(), "a job while cooling");
    let late = lab
        .server
        .handle_value(json!({"id": "", "op": "runner_result",
        "args": {"lease": stuck["lease"], "signed": signed_pass(&lab.key, &stuck)},
        "runner": {"sub": "runner:mini", "jkt": lab.key.thumbprint(), "scopes": ["all:run"],
                "issuer": ISS}}));
    assert_eq!(late["error"]["details"]["reason"], "lease_lost", "{late}");
}

/// A runner with no rights over a project learns nothing of its jobs from a heartbeat.
#[test]
fn a_heartbeat_says_the_same_of_a_foreign_job_and_of_one_that_does_not_exist() {
    let lab = Lab::custom(true, "cargo", "timeout_s = 600\n");
    lab.ok(
        "import",
        json!({"project": "two", "dir": lab._dirs[2].path(), "template": true}),
    );
    let allow = json!({"project": "two", "id": "runner:two", "issuer": ISS});
    lab.ok("runner_allow", allow);
    lab.claim(0);
    lab.ok("verify_now", json!({"project": "demo"}));
    let held = lab.job();
    let id = held["job"]["job_id"].as_str().unwrap().to_string();
    let mine_key = lab.key.thumbprint();
    let beat = |sub: &str, job: &str, lease: &str| {
        let jkt = if sub == "runner:mini" {
            &mine_key
        } else {
            "otra"
        };
        lab.server
            .handle_value(json!({"id": "", "op": "runner_heartbeat",
                "args": {"job_id": job, "lease": lease},
                "runner": {"sub": sub, "jkt": jkt, "scopes": ["all:run"], "issuer": ISS}}))
            .to_string()
    };
    let foreign = beat("runner:two", &id, "x");
    let invented = beat("runner:two", "Jinventado", "x");
    assert_eq!(foreign, invented);
    // Job ids do not count up.
    assert!(id.len() > 16, "{id}");
    let mine = beat("runner:mini", &id, held["lease"].as_str().unwrap());
    assert!(mine.contains(r#""cancel":false"#), "{mine}");
}

/// The result of a full battery that passed on the job of `claimed`, signed with `key`.
fn signed_pass(key: &Key, claimed: &Value) -> String {
    let job = &claimed["job"];
    let scope = if job["task"]["what"] == "select" {
        "full"
    } else {
        "given"
    };
    let result = json!({
        "job_id": job["job_id"], "manifest": job["manifest"], "ran": true,
        "exit_code": 0, "timed_out": false, "duration_ms": 1, "output": "",
        "command": "", "scope": scope, "fallback": null, "env": "",
    });
    key.jws(&json!({"alg": "Ed25519", "jwk": key.jwk()}), &result)
}

/// The job taken back goes to another runner.
#[test]
fn a_job_nobody_finishes_goes_to_another_runner() {
    let lab = Lab::custom(true, "cargo", "timeout_s = 2\n");
    lab.claim(0);
    lab.ok("verify_now", json!({"project": "demo"}));
    let stuck = lab.job();
    let other = Key::load_or_create(&lab.path("other-key")).unwrap();
    let ask = |op: &str, args: Value| {
        lab.send_owned("runner:two", "ana", &other, "project:demo:run", op, args)
    };
    let again = ask("runner_claim", json!({"wait_ms": 25_000}));
    assert_eq!(again["job"]["job_id"], stuck["job"]["job_id"], "{again}");
    let late = lab
        .server
        .handle_value(json!({"id": "", "op": "runner_result",
        "args": {"lease": stuck["lease"], "signed": signed_pass(&lab.key, &stuck)},
        "runner": {"sub": "runner:mini", "jkt": lab.key.thumbprint(), "scopes": ["all:run"],
            "issuer": ISS}}));
    assert_eq!(late["error"]["details"]["reason"], "lease_lost", "{late}");
    ask(
        "runner_result",
        json!({"lease": again["lease"], "signed": signed_pass(&other, &again)}),
    );
    lab.wait_green(1);
    ask("runner_claim", json!({"wait_ms": 0}));
}

/// Every job of `verify_now` while nothing but this server runs: waits for the verifier to settle
/// on what it does with the tip.
fn verified(lab: &Lab, done: impl Fn(&Value) -> bool) -> Value {
    lab.ok("verify_now", json!({"project": "demo"}));
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let status = lab.status();
        if done(&status) {
            return status;
        }
        assert!(Instant::now() < deadline, "no verdict: {status}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn revert(lab: &Lab, tx: u64) -> Value {
    let args = json!({"project": "demo", "tx": tx, "motive": "x", "agent": "z"});
    lab.ok("revert", args)
}

/// Whether the verifier (not a person) reverted `of`.
fn auto_reverted(status: &Value, of: u64, by: u64) -> bool {
    let all = status["reverts"].as_array().cloned().unwrap_or_default();
    all.iter().any(|r| r["tx"] == of && r["revert_tx"] == by)
}

#[test]
fn a_revert_of_a_revert_brings_the_change_back_to_be_blamed() {
    let lab = Lab::new(false);
    verified(&lab, |s| s["green"]["tx"] == 1);
    lab.break_trunk();
    assert_eq!(revert(&lab, 2)["tx"], 3);
    assert_eq!(revert(&lab, 3)["tx"], 4);
    lab.land("b", "src/b.txt", "innocent\n");
    let status = verified(&lab, |s| auto_reverted(s, 2, 6) || auto_reverted(s, 4, 6));
    assert!(!auto_reverted(&status, 5, 6), "{status}");
}

/// The same with the green taken while the change was out: the revert of the revert is to blame.
#[test]
fn a_revert_of_a_revert_after_a_green_is_blamed_itself() {
    let lab = Lab::new(false);
    verified(&lab, |s| s["green"]["tx"] == 1);
    lab.break_trunk();
    revert(&lab, 2);
    verified(&lab, |s| s["green"]["tx"] == 3);
    revert(&lab, 3);
    verified(&lab, |s| auto_reverted(s, 4, 5));
}

#[test]
fn a_held_change_that_comes_back_is_held_again() {
    let lab = Lab::new(true);
    blamed_on_host_only(&lab);
    let mut two = Two::new(&lab);
    two.serve(&lab, false, OUTPUT, |lab| !lab.held().is_empty());
    revert(&lab, 2);
    assert!(lab.held().is_empty(), "{}", lab.status());
    revert(&lab, 3);
    assert_eq!(lab.held()[0]["tx"], 2, "{}", lab.status());
    assert_eq!(lab.held()[0]["still_red"], true, "{}", lab.status());
}

/// A revert somebody asked for that breaks a later change is what gets reverted, not that change.
#[test]
fn a_manual_revert_that_breaks_a_later_change_is_the_culprit() {
    for green_at_three in [false, true] {
        // The battery also fails when `src/a.txt` asks for a file that is not there.
        let needs = " && { ! grep -q NEEDS src/a.txt || test -f src/dep.txt; }";
        let lab = Lab::with_battery(ServerPolicy::default(), "cargo", "", needs);
        verified(&lab, |s| s["green"]["tx"] == 1);
        lab.land("a", "src/dep.txt", "d\n");
        lab.land("innocent", "src/a.txt", "NEEDS\n");
        if green_at_three {
            verified(&lab, |s| s["green"]["tx"] == 3);
        }
        revert(&lab, 2);
        // With @3 verified the revert is the only candidate. Without, each of @3 and @4 passes alone:
        // an interaction, which names the revert and reverts nothing.
        let status = verified(&lab, |s| {
            auto_reverted(s, 4, 5) || auto_reverted(s, 3, 5) || s["incident"].is_object()
        });
        let marked = |tx: u64| {
            let shown = lab.ok("show", json!({"project": "demo", "tx": tx}));
            shown["by_verifier"].clone()
        };
        assert_eq!(marked(4), false, "a revert asked for is not the verifier's");
        if green_at_three {
            assert!(auto_reverted(&status, 4, 5), "{status}");
            assert_eq!(marked(5), true, "the verifier's own is");
        } else {
            assert_eq!(status["incident"]["reason"], "interaction", "{status}");
            assert_eq!(status["incident"]["responsible"]["tx"], 4, "{status}");
        }
    }
}

/// A broken change already reverted by hand is not blamed for what breaks later.
#[test]
fn a_change_reverted_by_hand_is_not_blamed_for_a_later_break() {
    let lab = Lab::new(false);
    verified(&lab, |s| s["green"]["tx"] == 1);
    lab.break_trunk();
    revert(&lab, 2);
    lab.land("b", "src/a.txt", "BREAK again\n");
    let status = verified(&lab, |s| auto_reverted(s, 4, 5));
    assert!(status["incident"].is_null(), "{status}");
}

/// The next job does not go to the runner that overran the last one.
#[test]
fn a_runner_that_overran_gets_no_new_job() {
    let lab = Lab::custom(true, "cargo", "timeout_s = 2\n");
    lab.claim(0);
    lab.ok("verify_now", json!({"project": "demo"}));
    lab.job();
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let list = lab.ok("runner_list", json!({}));
        if list["runners"][0]["cooldown_until_ms"].is_u64() {
            break;
        }
        assert!(Instant::now() < deadline, "never cooled: {list}");
        std::thread::sleep(Duration::from_millis(100));
    }
    lab.ok("verify_now", json!({"project": "demo"}));
    assert!(lab.claim(3_000)["job"].is_null(), "{}", lab.status());
}

/// Break @2, then one, two and three reverts in a row before the verifier looks: the content is out
/// after an odd number, and after an even one @2 is in the trunk again and is what gets reverted.
#[test]
fn reverts_in_a_row_leave_in_the_trunk_what_the_verifier_blames() {
    for reverts in 1..=3u64 {
        let lab = Lab::new(false);
        verified(&lab, |s| s["green"]["tx"] == 1);
        lab.break_trunk();
        for tx in 2..2 + reverts {
            revert(&lab, tx);
        }
        let tip = 2 + reverts;
        if reverts % 2 == 1 {
            let status = verified(&lab, |s| s["green"]["tx"] == tip);
            assert!(status["incident"].is_null(), "{status}");
        } else {
            verified(&lab, |s| auto_reverted(s, 2, tip + 1));
        }
    }
}

/// The same chain with the verifier looking after every step: it reverts what brings the break back.
#[test]
fn every_return_of_the_broken_content_is_reverted() {
    let lab = Lab::new(false);
    verified(&lab, |s| s["green"]["tx"] == 1);
    lab.break_trunk();
    for broken in [2, 4, 6] {
        verified(&lab, |s| auto_reverted(s, broken, broken + 1));
        verified(&lab, |s| s["green"]["tx"] == broken + 1);
        if broken < 6 {
            revert(&lab, broken + 1);
        }
    }
}

/// And with a change nobody can confirm: held, out of sight while it is reverted, and back with it.
#[test]
fn a_suspicion_follows_its_content_through_reverts_in_a_row() {
    let lab = Lab::new(true);
    blamed_on_host_only(&lab);
    let mut two = Two::new(&lab);
    two.serve(&lab, false, OUTPUT, |lab| !lab.held().is_empty());
    let holds = |lab: &Lab| -> Vec<u64> {
        let mut txs: Vec<u64> = lab.held().iter().filter_map(|h| h["tx"].as_u64()).collect();
        txs.sort_unstable();
        txs
    };
    let green = |lab: &Lab, at: u64| lab.status()["green"]["tx"] == at;
    // @3 takes it out.
    revert(&lab, 2);
    assert!(holds(&lab).is_empty(), "{}", lab.status());
    lab.ok("verify_now", json!({"project": "demo"}));
    two.serve(&lab, false, OUTPUT, |lab| green(lab, 3));
    // @4 brings it back: @2 is held again before anything runs, and @4 is blamed as a plain break.
    revert(&lab, 3);
    assert_eq!(holds(&lab), [2], "{}", lab.status());
    assert_eq!(lab.held()[0]["still_red"], true, "{}", lab.status());
    lab.ok("verify_now", json!({"project": "demo"}));
    two.serve(&lab, false, OUTPUT, |lab| holds(lab).contains(&4));
    assert_eq!(holds(&lab), [2, 4], "{}", lab.status());
    // @5 takes it out again.
    revert(&lab, 4);
    assert!(holds(&lab).is_empty(), "{}", lab.status());
    lab.ok("verify_now", json!({"project": "demo"}));
    two.serve(&lab, false, OUTPUT, |lab| green(lab, 5));
    // And @6 back.
    revert(&lab, 5);
    assert_eq!(holds(&lab), [2, 4], "{}", lab.status());
    assert!(
        lab.held().iter().all(|h| h["still_red"] == true),
        "{}",
        lab.status()
    );
}

/// Two runners of `org:X`, which the project is of, with the person behind `runner:two` and behind
/// `runner:mini`.
fn of_one_organisation(
    trust: bool,
    same_key: bool,
    humans: [Option<&'static str>; 2],
    body_human: Option<&'static str>,
    human_ids: [Option<&'static str>; 2],
) -> Lab {
    let policy = ServerPolicy {
        host_only: true,
        trust_own_org_runners: trust,
        ..ServerPolicy::default()
    };
    let mut lab = Lab::with_policy(policy, "cargo", "");
    lab.responsible = Some("X");
    lab.humans = humans;
    lab.body_human = body_human;
    lab.human_ids = human_ids;
    lab.ok(
        "project_group",
        json!({"project": "demo", "group": format!("{ISS} org:X")}),
    );
    second_runner_decides(&lab, same_key);
    lab
}

#[test]
fn runners_of_the_projects_organisation_confirm_by_person_or_by_trust() {
    const WHY: &str = "todos los runners comparten responsable; ver `trust_own_org_runners`";
    let (ana, bo) = (Some("ana"), Some("bo"));
    for (trust, same_key, humans, reverts) in [
        (true, false, [None, None], true),
        (false, false, [None, None], false),
        // Two people of the organisation are two owners; one person with two machines is one.
        (false, false, [bo, ana], true),
        (false, false, [ana, ana], false),
        (true, false, [ana, ana], true),
        // Who names nobody may be anybody's.
        (false, false, [None, ana], false),
        // One key is one runner, however it is registered.
        (true, true, [None, None], false),
        (false, true, [bo, ana], false),
    ] {
        let lab = of_one_organisation(trust, same_key, humans, None, [None; 2]);
        let case = format!("trust {trust}, same key {same_key}, humans {humans:?}");
        assert_eq!(lab.reverted(), reverts, "{case}: {}", lab.status());
        if !reverts {
            let said = lab.held()[0]["said"].to_string();
            assert_eq!(said.contains(WHY), !trust && !same_key, "{case}: {said}");
            let codes = lab.held()[0]["said_code"].to_string();
            assert_eq!(
                codes.contains("same_responsible"),
                said.contains(WHY),
                "{case}"
            );
        }
    }
}

/// Only the token says who is behind a runner: a person named in the body of its requests is nobody.
#[test]
fn a_person_named_in_a_request_body_makes_no_second_owner() {
    for humans in [[None, None], [Some("ana"), Some("ana")]] {
        let lab = of_one_organisation(false, false, humans, Some("bo"), [None; 2]);
        assert!(!lab.reverted(), "{humans:?}: {}", lab.status());
    }
}

/// A person who is renamed between two runners is still one person.
#[test]
fn one_human_id_under_two_names_is_one_owner() {
    let (ana, bo, u1) = (Some("ana"), Some("bo"), Some("u1"));
    // The names and the ids are those of `runner:two` and of `runner:mini`.
    for (names, ids, reverts) in [
        ([bo, ana], [u1, u1], false),
        ([bo, ana], [Some("u2"), u1], true),
        // A token without an id is still the person it names.
        ([ana, ana], [None, u1], false),
    ] {
        let lab = of_one_organisation(false, false, names, None, ids);
        assert_eq!(
            lab.reverted(),
            reverts,
            "{ids:?} {names:?}: {}",
            lab.status()
        );
    }
}

/// The same content landed again, not by reverting the revert: the warning is there at once.
#[test]
fn held_content_that_lands_again_is_warned_of_before_anything_runs() {
    let lab = Lab::new(true);
    blamed_on_host_only(&lab);
    let mut two = Two::new(&lab);
    two.serve(&lab, false, OUTPUT, |lab| !lab.held().is_empty());
    revert(&lab, 2);
    assert!(lab.held().is_empty(), "{}", lab.status());
    lab.land("c", "src/a.txt", "BREAK\n");
    assert_eq!(lab.held()[0]["tx"], 2, "{}", lab.status());
    assert_eq!(lab.held()[0]["still_red"], true, "{}", lab.status());
}

/// Taken out, brought back and taken out again: what brings it back next is what gets reverted.
#[test]
fn the_same_change_reverted_twice_is_still_followed() {
    let lab = Lab::new(false);
    verified(&lab, |s| s["green"]["tx"] == 1);
    lab.break_trunk();
    for tx in [2, 3, 2] {
        revert(&lab, tx);
    }
    verified(&lab, |s| s["green"]["tx"] == 5);
    revert(&lab, 5);
    verified(&lab, |s| auto_reverted(s, 6, 7));
}

/// 309: undoing the culprit needs a file regenerated and this server runs nothing: no revert, and an
/// incident that says who undoes it and how.
#[test]
fn a_revert_that_needs_regenerating_goes_back_to_the_author() {
    let extra =
        "[[merge.rules]]\npaths = [\"lock.txt\"]\nrule = \"regenerate\"\ncommand = \"true\"\n";
    let lab = Lab::custom(false, "cargo", extra);
    lab.ok(
        "project_server_exec",
        json!({"project": "demo", "allow": false}),
    );
    lab.claim(0);
    lab.ok("verify_now", json!({"project": "demo"}));
    lab.report(&lab.job(), 0, "", "");
    lab.wait_green(1);
    lab.land("b", "lock.txt", "base\n");
    let started = lab.ok(
        "start",
        json!({"project": "demo", "task": "t", "agent": "a"}),
    );
    let folder = Path::new(started["path"].as_str().unwrap());
    std::fs::write(folder.join("src/a.txt"), "BREAK\n").unwrap();
    std::fs::write(folder.join("lock.txt"), "x\n").unwrap();
    lab.ok(
        "land",
        json!({"folder": started["folder"], "agent": "a", "motive": "m"}),
    );
    lab.land("c", "lock.txt", "y\n");
    lab.ok("verify_now", json!({"project": "demo"}));

    let mut broken = None;
    let deadline = Instant::now() + Duration::from_secs(60);
    while lab.status()["incident"].is_null() {
        assert!(Instant::now() < deadline, "no incident: {}", lab.status());
        let claimed = lab.claim(500);
        if claimed["job"].is_null() {
            continue;
        }
        let file = lab.file_of("runner:mini", &lab.key, &claimed);
        let bad = broken.get_or_insert_with(|| file.clone());
        lab.report(&claimed, i32::from(*bad == file), "", "");
    }
    let status = lab.status();
    assert_eq!(
        status["incident"]["reason"], "revert_needs_regeneration",
        "{status}"
    );
    assert!(
        status["reverts"].as_array().is_none_or(Vec::is_empty),
        "{status}"
    );
}

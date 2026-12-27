//! D114 with a runner made of `jigd`'s own operations, which signs results by hand.

use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use jig_runner::client::Key;
use jig_server::{Server, ServerPolicy};
use serde_json::{Value, json};

const OUTPUT: &str = "test a::broken ... FAILED\nerror: test failed, to rerun pass `-p pk --lib`";

/// Verifiers of one process take turns, so one server of these tests runs at a time.
static ONE: Mutex<()> = Mutex::new(());

struct Lab {
    server: Arc<Server>,
    key: Key,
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
    fn custom(host_only: bool, format: &str, extra: &str) -> Lab {
        let one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
        let dir = |p: &str| tempfile::Builder::new().prefix(p).tempdir().unwrap();
        let (home, work, out, src, keys) = (dir("h"), dir("w"), dir("o"), dir("s"), dir("k"));
        let witness = out.path().join("witness");
        let toml = format!(
            "[commands]\ncheck = \"true\"\n[verify]\nenabled = true\nmode = \"manual\"\npoll_ms = 50\n\
             failure_format = \"{format}\"\ndeps = \"echo deps >> {w}\"\n\
             command = \"echo battery >> {w}; ! grep -q BREAK src/a.txt\"\n{extra}",
            w = witness.display(),
        );
        // A test that says its own mode replaces the default one.
        let toml = if extra.contains("mode = ") {
            toml.replacen("mode = \"manual\"\n", "", 1)
        } else {
            toml
        };
        std::fs::write(src.path().join("jig.toml"), toml).unwrap();
        std::fs::create_dir(src.path().join("src")).unwrap();
        std::fs::write(src.path().join("src/a.txt"), "ok\n").unwrap();
        let policy = ServerPolicy {
            host_only,
            ..ServerPolicy::default()
        };
        // A claim a test leaves unanswered comes back long before the test gives up.
        let server = Server::open_with(home.path(), work.path(), policy)
            .unwrap()
            .with_runner_lease(Duration::from_secs(10));
        let server = Arc::new(server);
        let listener = server.bind().unwrap();
        let serving = Arc::clone(&server);
        std::thread::spawn(move || serving.serve(listener));
        let lab = Lab {
            server,
            key: Key::load_or_create(&keys.path().join("key")).unwrap(),
            _dirs: vec![home, work, src, keys, out],
            _one: one,
        };
        lab.ok(
            "import",
            json!({"project": "demo", "dir": lab._dirs[2].path(), "template": true}),
        );
        lab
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
        let reply = self
            .server
            .handle_value(json!({"id": "", "op": op, "args": args,
            "runner": {"sub": sub, "jkt": key.thumbprint(), "scopes": [scope], "responsible": owner}}));
        assert_eq!(reply["ok"], true, "{op}: {reply}");
        reply["result"].clone()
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
            "project:demo:run",
            "runner_result",
            json!({"lease": claimed["lease"], "signed": signed}),
        );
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

    fn status(&self) -> Value {
        self.ok("verify_status", json!({"project": "demo"}))
    }
}

/// A run left a group out: neither its repeat nor anything else makes that the full battery.
#[test]
fn a_flaky_run_that_skipped_a_group_is_never_the_full_green() {
    let lab = Lab::custom(
        true,
        "cargo",
        "affected = \"x\"\nrun_affected = \"y {}\"\n[[verify.group]]\nname = \"web\"\ncommand = \"sh web\"\nunless_changed = [\"web/**\"]\n",
    );
    lab.ok(
        "runner_allow",
        json!({"project": "demo", "id": "runner:mini"}),
    );
    let claim = |w: u64| {
        lab.as_runner(
            "runner_claim",
            json!({"wait_ms": w, "labels": ["jig-groups"]}),
        )
    };
    let next = || {
        let c = claim(25_000);
        assert!(!c["job"].is_null(), "no job: {}", lab.status());
        c
    };
    let green_at = |tx: u64| {
        let end = Instant::now() + Duration::from_secs(30);
        loop {
            let s = lab.status();
            if s["green"]["tx"] == tx && s["running"].is_null() {
                return s;
            }
            assert!(Instant::now() < end, "{s}");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    claim(0);
    lab.ok("verify_now", json!({"project": "demo"}));
    let c = next();
    let task = &c["job"]["task"];
    let base = task["command"].as_str().unwrap().to_string();
    let groups: Vec<String> = task["groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| g.as_str().unwrap().to_string())
        .collect();
    let whole = jig_runner::affected::compose(Some(&base), &groups);
    lab.answer(
        "runner:mini",
        &lab.key,
        &c,
        json!({"command": whole, "env": task["zone_env"].as_str().unwrap_or("")}),
    );
    green_at(1);
    lab.land("a1", "src/a.txt", "ok2\n");
    claim(0);
    lab.ok("verify_now", json!({"project": "demo"}));
    let c = next();
    assert_eq!(
        c["job"]["task"]["groups"].as_array().map_or(0, Vec::len),
        0,
        "web skipped"
    );
    lab.answer(
        "runner:mini",
        &lab.key,
        &c,
        json!({"scope": "affected", "exit_code": 1, "output": OUTPUT, "command": "y", "env": ""}),
    );
    let c = next();
    let line = c["job"]["task"]["line"].as_str().unwrap().to_string();
    lab.answer(
        "runner:mini",
        &lab.key,
        &c,
        json!({"command": line, "env": ""}),
    );
    let s = green_at(2);
    assert_eq!(s["green_full"]["tx"], 1, "{s}");
    assert_eq!(s["green"]["scope"], "affected", "{s}");
    assert!(
        s["green"]["not_run"].to_string().contains("grupo web"),
        "{s}"
    );
}

/// With a runner that is not the server, the full run of a quiet queue is a job like any other, and a
/// new change withdraws it.
#[test]
fn a_new_change_withdraws_the_full_job_of_a_quiet_queue() {
    let lab = Lab::custom(
        true,
        "cargo",
        "mode = \"continuous\"\ngreen = \"affected\"\nfull_when_idle = true\naffected = \"x\"\nrun_affected = \"y {}\"\n",
    );
    lab.ok(
        "runner_allow",
        json!({"project": "demo", "id": "runner:mini"}),
    );
    let claim = |w: u64| lab.as_runner("runner_claim", json!({"wait_ms": w, "labels": []}));
    let next = || {
        let c = claim(25_000);
        assert!(!c["job"].is_null(), "no job: {}", lab.status());
        c
    };
    let pass_full = |c: &Value| {
        let task = &c["job"]["task"];
        lab.answer(
            "runner:mini",
            &lab.key,
            c,
            json!({"command": task["command"], "env": task["zone_env"].as_str().unwrap_or("")}),
        );
    };
    let pass_fast = |c: &Value| {
        lab.answer(
            "runner:mini",
            &lab.key,
            c,
            json!({"scope": "affected", "command": "y", "env": ""}),
        );
    };
    claim(0);
    pass_full(&next());
    lab.land("a1", "src/a.txt", "ok2\n");
    pass_fast(&next());
    // The full run of @2, taken and not answered.
    let full = next();
    assert_eq!(full["job"]["tx"], 2, "{full}");
    lab.land("a2", "src/a.txt", "ok3\n");
    let fast = next();
    assert_eq!(fast["job"]["tx"], 3, "{fast}");
    pass_fast(&fast);
    let full = next();
    assert_eq!(full["job"]["tx"], 3, "{full}");
    pass_full(&full);
    let end = Instant::now() + Duration::from_secs(30);
    while lab.status()["green_full"]["tx"] != 3 {
        assert!(Instant::now() < end, "{}", lab.status());
        std::thread::sleep(Duration::from_millis(50));
    }
}

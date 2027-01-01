//! P16 3b end to end: a real `jigd` with the network on, a real runner over HTTPS, and tokens from a test
//! double of the issuer (the same way the P5 tests do it, with a JWKS file).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use jig_runner::client::{Client, Endpoint, Key};
use jig_runner::worker::{Limits, Report, Worker};
use jig_server::{Server, load_net_config};
use jig_types::Hash;
use serde_json::{Value, json};

const PUBLIC: &str = "https://jigd.test";
const ISS: &str = "https://issuer.test";

fn call(server: &Server, op: &str, args: Value) -> Value {
    let reply = server.handle_value(json!({"id": format!("t-{op}"), "op": op, "args": args}));
    assert_eq!(reply["ok"], true, "{op}: {reply}");
    reply["result"].clone()
}

struct Rig {
    issuer: Key,
    server: Arc<Server>,
    worker: Worker,
    runner_dir: tempfile::TempDir,
    _dirs: [tempfile::TempDir; 3],
}

/// A `jigd` with the network on and a runner whose token runs `projects`.
fn rig(projects: &[&str]) -> Rig {
    let home = tempfile::Builder::new().prefix("h").tempdir().unwrap();
    let work = tempfile::Builder::new().prefix("w").tempdir().unwrap();
    let cfgdir = tempfile::tempdir().unwrap();
    let certified = rcgen::generate_simple_self_signed(vec!["jigd.test".to_string()]).unwrap();
    let cert = cfgdir.path().join("cert.pem");
    std::fs::write(&cert, certified.cert.pem()).unwrap();
    std::fs::write(
        cfgdir.path().join("key.pem"),
        certified.signing_key.serialize_pem(),
    )
    .unwrap();
    let issuer = Key::load_or_create(&cfgdir.path().join("issuer.key")).unwrap();
    let mut jwk = issuer.jwk();
    jwk["kid"] = json!("k1");
    std::fs::write(
        cfgdir.path().join("jwks.json"),
        json!({"keys": [jwk]}).to_string(),
    )
    .unwrap();
    let dir = cfgdir.path().display();
    std::fs::write(
        home.path().join("jigd.toml"),
        format!(
            "[net]\nlisten = \"127.0.0.1:0\"\ntls_cert = \"{dir}/cert.pem\"\ntls_key = \"{dir}/key.pem\"\n\
             public_url = \"{PUBLIC}\"\n\n[auth.issuers.main]\niss = \"{ISS}\"\naudience = \"{PUBLIC}\"\n\
             jwks = \"file://{dir}/jwks.json\"\ngroup_claim = \"group\"\n"
        ),
    )
    .unwrap();
    let net = load_net_config(home.path(), None).unwrap().unwrap();
    let server = Arc::new(Server::open(home.path(), work.path()).unwrap());
    let listener = server.bind().unwrap();
    let serving = Arc::clone(&server);
    std::thread::spawn(move || serving.serve(listener));
    let handle = server.start_net(net).unwrap();

    let runner_dir = tempfile::Builder::new().prefix("r").tempdir().unwrap();
    let key = Key::load_or_create(&runner_dir.path().join("key")).unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let scope: Vec<String> = projects
        .iter()
        .map(|p| format!("project:{p}:run"))
        .collect();
    let token = issuer.jws(
        &json!({"alg": "Ed25519", "typ": "at+jwt", "kid": "k1"}),
        &json!({
            "iss": ISS, "aud": PUBLIC, "sub": "runner:mini", "scope": scope.join(" "),
            "client_id": "doble", "jti": "runner-token-1", "iat": now, "exp": now + 300,
            "responsible": "acme", "responsible_kind": "org", "human": "ana", "runner_name": "torre",
            "group": "https://issuer.test org:acme",
            "cnf": {"jkt": key.thumbprint()},
        }),
    );
    let token_file = runner_dir.path().join("token");
    std::fs::write(&token_file, token).unwrap();
    let client = Client::new(
        Endpoint {
            url: PUBLIC.into(),
            connect: Some(handle.listen.unwrap().to_string()),
            ca_file: Some(cert),
            token_file,
        },
        key,
    )
    .unwrap();
    let worker = Worker {
        client,
        dir: runner_dir.path().to_path_buf(),
        limits: Limits::default(),
    };
    Rig {
        issuer,
        server,
        worker,
        runner_dir,
        _dirs: [home, work, cfgdir],
    }
}

/// Imports a project whose verification runs `command`; its tree also holds `estado.txt`.
fn import(server: &Server, project: &str, command: &str) {
    let src = tempfile::Builder::new().prefix("s").tempdir().unwrap();
    std::fs::write(src.path().join("estado.txt"), "ok\n").unwrap();
    std::fs::write(
        src.path().join("jig.toml"),
        format!("[verify]\nenabled = true\nmode = \"manual\"\ncommand = '''{command}'''\n"),
    )
    .unwrap();
    // As the network transport would say who imports it: somebody of the runner's organization.
    let reply = server.handle_value(json!({"id": format!("i-{project}"), "op": "import",
        "args": {"project": project, "dir": src.path(), "template": true, "creator_group": "https://issuer.test org:acme"},
        "caller": {"id": "ana", "act_as": [], "issuer": ISS,
            "responsible": {"kind": "org", "id": "acme", "verified": true}}}));
    assert_eq!(reply["ok"], true, "{reply}");
}

/// Every file or folder below `dir`, without following links.
fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        out.push(entry.path());
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            walk(&entry.path(), out);
        }
    }
}

fn below(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    walk(dir, &mut out);
    out
}

fn run_job(rig: &Rig, project: &str) -> Report {
    // The server only queues for a runner that has spoken.
    assert!(rig.worker.run_once(0).unwrap().is_none());
    call(&rig.server, "verify_now", json!({"project": project}));
    rig.worker.run_once(25_000).unwrap().expect("a job")
}

#[test]
fn a_job_waiting_for_its_runner_does_not_hold_back_another_projects() {
    let rig = rig(&["uno", "dos"]);
    for project in ["uno", "dos"] {
        import(&rig.server, project, "true");
    }
    assert!(rig.worker.run_once(0).unwrap().is_none());
    // Nobody takes the first job until the second is queued too.
    for project in ["uno", "dos"] {
        call(&rig.server, "verify_now", json!({"project": project}));
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let status = call(&rig.server, "verify_status", json!({"project": project}));
            if status["queued"] == 1 {
                break;
            }
            assert!(Instant::now() < deadline, "{project} not queued: {status}");
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    for _ in 0..2 {
        let done = rig.worker.run_once(25_000).unwrap().expect("a job");
        assert_eq!((done.exit_code, done.accepted), (0, true));
    }
}

/// Neither the folder above the working one, nor `HOME`, nor `TMPDIR`, nor the caches below `HOME` of one
/// project show anything to the next.
#[test]
fn two_projects_on_one_runner_do_not_see_each_others_files() {
    let rig = rig(&["uno", "dos"]);
    let tag = rig
        .runner_dir
        .path()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    for (project, other) in [("uno", "dos"), ("dos", "uno")] {
        let command = format!(
            "set -e\n\
             for place in .. \"$HOME\" \"$HOME/.cache\" \"${{TMPDIR:-/tmp}}\"; do\n\
             mkdir -p \"$place\"\n\
             test ! -e \"$place/probe-{tag}-{other}\" || {{ echo \"visto en $place\"; exit 1; }}\n\
             echo {project} > \"$place/probe-{tag}-{project}\"\n\
             done\n\
             echo \"${{TMPDIR:-/tmp}}\" > .jig/tmpdir\n"
        );
        import(&rig.server, project, &command);
    }
    for project in ["uno", "dos"] {
        let done = run_job(&rig, project);
        assert_eq!(done.job.project, project);
        assert_eq!(done.exit_code, 0, "{project}");
    }
    let tmps: Vec<PathBuf> = below(rig.runner_dir.path())
        .into_iter()
        .filter(|p| p.ends_with(".jig/tmpdir"))
        .collect();
    assert_eq!(tmps.len(), 2);
    for file in tmps {
        let tmp = std::fs::read_to_string(file).unwrap();
        assert!(!Path::new(tmp.trim()).exists(), "quedó {tmp}");
    }
}

#[test]
fn a_damaged_content_in_the_cache_is_downloaded_again() {
    let rig = rig(&["demo"]);
    import(&rig.server, "demo", "grep -q ok estado.txt");
    // Something else under the name of the content of `estado.txt`, where the runner keeps it.
    let info = std::fs::read(rig._dirs[0].path().join("projects/demo/project.json")).unwrap();
    let info: Value = serde_json::from_slice(&info).unwrap();
    let born = info["project_id"].as_str().unwrap();
    let id = Hash::of(format!("{PUBLIC}\n{born}\n0").as_bytes()).to_hex();
    let blobs = rig
        .runner_dir
        .path()
        .join(format!("projects/{}/blobs", &id[..16]));
    let shared = rig.runner_dir.path().join("cache/blobs");
    let name = Hash::of(b"ok\n").to_hex();
    for dir in [&blobs, &shared] {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(&name), "mal\n").unwrap();
    }
    assert_eq!(run_job(&rig, "demo").exit_code, 0);
    assert_eq!(std::fs::read_to_string(blobs.join(&name)).unwrap(), "ok\n");
}

#[test]
fn a_runner_over_https_verifies_the_tip_and_it_turns_green() {
    let rig = rig(&["demo"]);
    let Rig {
        server,
        worker,
        runner_dir,
        ..
    } = &rig;
    import(server, "demo", "grep -q ok estado.txt");
    // Connected, and nothing to do yet.
    assert!(worker.run_once(0).unwrap().is_none());

    call(server, "verify_now", json!({"project": "demo"}));
    let done = worker.run_once(25_000).unwrap().expect("a job");
    assert_eq!((done.exit_code, done.accepted), (0, true));
    assert!(
        below(runner_dir.path())
            .iter()
            .any(|p| p.ends_with("work/principal/estado.txt"))
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let status = call(server, "verify_status", json!({"project": "demo"}));
        if status["green"]["tx"] == 1 {
            for place in ["green", "last_run"] {
                let by = &status[place]["runner"];
                assert_eq!(by["name"], "torre", "{place}: {status}");
                assert_eq!(
                    by["group"], "https://issuer.test org:acme",
                    "{place}: {status}"
                );
                assert_eq!(by["registered_by"], "ana", "{place}: {status}");
                assert_eq!(by["issuer"], ISS, "{place}: {status}");
                assert!(by["id"].is_string(), "{place}: {status}");
            }
            break;
        }
        assert!(Instant::now() < deadline, "sin verde: {status}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_job_cannot_change_the_toolchain_settings_of_another_project_nor_write_outside() {
    let rig = rig(&["uno", "dos"]);
    let victim = rig.runner_dir.path().join("victim.txt");
    std::fs::write(&victim, "precious\n").unwrap();
    let uno = format!(
        "set -e\ncargo --version\necho poisoned > \"$RUSTUP_HOME/settings.toml\"\n\
         rm -f .jig/runner-manifest.json\nln -s '{}' .jig/runner-manifest.json",
        victim.display()
    );
    import(&rig.server, "uno", &uno);
    // `cargo` works with the project's own `RUSTUP_HOME`, and the other one's settings are not here.
    import(
        &rig.server,
        "dos",
        "cargo --version && ! grep -qs poisoned \"$RUSTUP_HOME/settings.toml\"",
    );
    for project in ["uno", "dos"] {
        let done = run_job(&rig, project);
        assert_eq!(done.exit_code, 0, "{project}");
    }
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "precious\n");
}

#[test]
fn the_audit_log_names_the_verified_issuer_and_not_what_the_client_says() {
    let rig = rig(&["demo"]);
    import(&rig.server, "demo", "true");
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let key = Key::load_or_create(&rig.runner_dir.path().join("key")).unwrap();
    let token = rig.issuer.jws(
        &json!({"alg": "Ed25519", "typ": "at+jwt", "kid": "k1"}),
        &json!({"iss": ISS, "aud": PUBLIC, "sub": "user:root", "scope": "all:admin", "client_id": "doble",
            "human": "root", "jti": "admin-1", "iat": now, "exp": now + 300, "cnf": {"jkt": key.thumbprint()}}),
    );
    std::fs::write(rig.runner_dir.path().join("token"), token).unwrap();
    let forged = json!({"by_issuer": "https://forged.test"});
    for (op, args) in [
        (
            "runner_allow",
            json!({"project": "demo", "issuer": ISS, "id": "runner:z", "args": forged}),
        ),
        (
            "runner_allow",
            json!({"project": "demo", "issuer": ISS, "id": "runner:y",
            "by_issuer": "https://forged.test"}),
        ),
        (
            "project_group",
            json!({"project": "demo", "group": format!("{ISS} org:two"), "args": forged}),
        ),
    ] {
        rig.worker.client.call(op, args).unwrap();
    }
    for (log, lines) in [("allow.log", 2), ("org.log", 1)] {
        let path = rig._dirs[0].path().join("projects/.runners").join(log);
        let text = std::fs::read_to_string(path).unwrap();
        assert_eq!(text.lines().count(), lines, "{text}");
        for line in text.lines() {
            let line: Value = serde_json::from_str(line).unwrap();
            assert_eq!(
                line["by"],
                json!({"issuer": ISS, "sub": "user:root"}),
                "{line}"
            );
        }
    }
}

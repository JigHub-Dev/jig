//! Two machines (two `JIG_HOME`) against a server of the cloud kind: `host_only`, HTTPS, tokens, no
//! working folders of its own. Clones, crossed lands, a clash, a connection cut in the middle of a `land`
//! (before and after the server took it), a token that loses access, and ten clones at once while
//! somebody lands. Real `jig` and `jigd` processes; the server runs inside the test.

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Once};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use jig_runner::client::{Client, Endpoint, Key};
use jig_server::{Server, load_net_config};
use serde_json::{Value, json};
use tempfile::TempDir;

const ISS: &str = "https://issuer.test";
/// A request bigger than this is a `land` of the big file: the one the proxy cuts.
const BIG: u64 = 100_000;

fn temp(prefix: &str) -> TempDir {
    // Short paths: the socket of a server's clones lives a few directories below the home.
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in("/tmp")
        .unwrap()
}

fn jigd_path() -> PathBuf {
    static BUILD: Once = Once::new();
    let jig = PathBuf::from(env!("CARGO_BIN_EXE_jig"));
    let dir = jig.parent().unwrap().to_path_buf();
    let jigd = dir.join("jigd");
    BUILD.call_once(|| {
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let mut cmd = Command::new(cargo);
        cmd.args(["build", "-p", "jigd", "--bin", "jigd"])
            .current_dir(env!("CARGO_MANIFEST_DIR"));
        if dir.ends_with("release") {
            cmd.arg("--release");
        }
        assert!(cmd.status().unwrap().success(), "could not build jigd");
    });
    jigd
}

const OPEN: u64 = 0;
/// Close before the server has the whole request.
const CUT_EARLY: u64 = 1;
/// Let the server take it and lose the answer.
const CUT_LATE: u64 = 2;
/// Let `until` more connections through and drop the rest.
const LIMIT: u64 = 3;

struct Proxy {
    mode: AtomicU64,
    /// With `CUT_LATE`, the `@N` the server must reach before the answer is thrown away.
    until: AtomicU64,
}

/// Forwards `front` to `back`, cutting big requests as `proxy` says.
fn forward(front: TcpListener, back: String, proxy: Arc<Proxy>, server: Arc<Server>) {
    std::thread::spawn(move || {
        for client in front.incoming() {
            let Ok(client) = client else { return };
            if proxy.mode.load(Ordering::SeqCst) == LIMIT
                && proxy
                    .until
                    .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                    .is_err()
            {
                continue;
            }
            let upstream = TcpStream::connect(&back).unwrap();
            let sent = Arc::new(AtomicU64::new(0));
            let (mut from, mut to) = (client.try_clone().unwrap(), upstream.try_clone().unwrap());
            let (count, mode) = (Arc::clone(&sent), Arc::clone(&proxy));
            std::thread::spawn(move || {
                let mut buf = [0u8; 8192];
                while let Ok(n @ 1..) = from.read(&mut buf) {
                    let total = count.fetch_add(n as u64, Ordering::SeqCst) + n as u64;
                    if mode.mode.load(Ordering::SeqCst) == CUT_EARLY && total > BIG {
                        break;
                    }
                    if to.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
                let _ = from.shutdown(Shutdown::Both);
                let _ = to.shutdown(Shutdown::Both);
            });
            let (mut from, mut to) = (upstream, client);
            let (mode, server) = (Arc::clone(&proxy), Arc::clone(&server));
            std::thread::spawn(move || {
                let mut buf = [0u8; 8192];
                while let Ok(n @ 1..) = from.read(&mut buf) {
                    if mode.mode.load(Ordering::SeqCst) == CUT_LATE
                        && sent.load(Ordering::SeqCst) > BIG
                    {
                        let started = Instant::now();
                        while tip(&server) < mode.until.load(Ordering::SeqCst)
                            && started.elapsed() < Duration::from_secs(30)
                        {
                            std::thread::sleep(Duration::from_millis(20));
                        }
                        break;
                    }
                    if to.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
                let _ = from.shutdown(Shutdown::Both);
                let _ = to.shutdown(Shutdown::Both);
            });
        }
    });
}

fn tip(server: &Server) -> u64 {
    let reply = server.handle_value(json!({"id": "tip", "op": "log", "args": {"project": "demo"}}));
    reply["result"]["tip"].as_u64().unwrap_or(0)
}

struct Cloud {
    server: Arc<Server>,
    proxy: Arc<Proxy>,
    url: String,
    issuer: Key,
    cfg: TempDir,
    _home: TempDir,
    _work: TempDir,
}

fn cloud() -> Cloud {
    cloud_with(true)
}

fn cloud_with(host_only: bool) -> Cloud {
    let (home, work, cfg) = (temp("h"), temp("w"), temp("c"));
    let certified = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
    std::fs::write(cfg.path().join("cert.pem"), certified.cert.pem()).unwrap();
    std::fs::write(
        cfg.path().join("key.pem"),
        certified.signing_key.serialize_pem(),
    )
    .unwrap();
    let issuer = Key::load_or_create(&cfg.path().join("issuer.key")).unwrap();
    let mut jwk = issuer.jwk();
    jwk["kid"] = json!("k1");
    std::fs::write(
        cfg.path().join("jwks.json"),
        json!({"keys": [jwk]}).to_string(),
    )
    .unwrap();
    let front = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("https://{}", front.local_addr().unwrap());
    let dir = cfg.path().display();
    std::fs::write(
        home.path().join("jigd.toml"),
        format!(
            "[net]\nlisten = \"127.0.0.1:0\"\ntls_cert = \"{dir}/cert.pem\"\ntls_key = \"{dir}/key.pem\"\n\
             public_url = \"{url}\"\n\n[auth.issuers.main]\niss = \"{ISS}\"\naudience = \"{url}\"\n\
             jwks = \"file://{dir}/jwks.json\"\nmax_lifetime_s = 3600\n"
        ),
    )
    .unwrap();
    let net = load_net_config(home.path(), None).unwrap().unwrap();
    let policy = jig_server::ServerPolicy {
        host_only,
        ..Default::default()
    };
    let server = Arc::new(Server::open_with(home.path(), work.path(), policy).unwrap());
    let listener = server.bind().unwrap();
    let serving = Arc::clone(&server);
    std::thread::spawn(move || serving.serve(listener));
    let handle = server.start_net(net).unwrap();
    let proxy = Arc::new(Proxy {
        mode: AtomicU64::new(OPEN),
        until: AtomicU64::new(0),
    });
    forward(
        front,
        handle.listen.unwrap().to_string(),
        Arc::clone(&proxy),
        Arc::clone(&server),
    );
    let src = temp("s");
    std::fs::write(src.path().join("texto.txt"), "uno\ndos\ntres\n").unwrap();
    std::fs::write(src.path().join("otro.txt"), "nada\n").unwrap();
    let reply = server.handle_value(
        json!({"id": "i", "op": "import", "args": {"project": "demo", "dir": src.path()}}),
    );
    assert_eq!(reply["ok"], true, "{reply}");
    Cloud {
        server,
        proxy,
        url,
        issuer,
        cfg,
        _home: home,
        _work: work,
    }
}

struct Machine {
    home: TempDir,
    scratch: TempDir,
    token: PathBuf,
    name: String,
}

struct Out {
    ok: bool,
    text: String,
}

impl Machine {
    fn new(cloud: &Cloud, name: &str) -> Machine {
        let home = temp("m");
        let authority = cloud.url.trim_start_matches("https://");
        let dir = home.path().join("remotes").join(authority);
        let key = Key::load_or_create(&dir.join("dpop.key")).unwrap();
        let token = home.path().join("token");
        let machine = Machine {
            home,
            scratch: temp("x"),
            token,
            name: name.to_string(),
        };
        machine.allow(cloud, &key, "project:demo:read project:demo:land");
        machine
    }

    /// Writes the token this machine presents.
    fn allow(&self, cloud: &Cloud, key: &Key, scope: &str) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let token = cloud.issuer.jws(
            &json!({"alg": "Ed25519", "typ": "at+jwt", "kid": "k1"}),
            &json!({
                "iss": ISS, "aud": cloud.url, "sub": self.name, "scope": scope, "client_id": "jig",
                "human": self.name,
                "jti": format!("{}-{}", self.name, scope.len()), "iat": now, "exp": now + 3600,
                "cnf": {"jkt": key.thumbprint()},
            }),
        );
        std::fs::write(&self.token, token).unwrap();
    }

    fn jig(&self, cloud: &Cloud, cwd: &Path, args: &[&str]) -> Out {
        let o = Command::new(env!("CARGO_BIN_EXE_jig"))
            .args(args)
            .current_dir(cwd)
            .env("JIG_HOME", self.home.path())
            .env("JIG_JIGD", jigd_path())
            .env("JIG_DIE_WITH_PID", std::process::id().to_string())
            .env("JIG_TOKEN_FILE", &self.token)
            .env("JIG_CA_FILE", cloud.cfg.path().join("cert.pem"))
            .env("JIG_AGENT", &self.name)
            .env_remove("JIG_REMOTE")
            .env_remove("JIG_FOLDER_PATH")
            .output()
            .unwrap();
        Out {
            ok: o.status.success(),
            text: format!(
                "{}{}",
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            ),
        }
    }

    fn must(&self, cloud: &Cloud, cwd: &Path, args: &[&str]) -> String {
        let out = self.jig(cloud, cwd, args);
        assert!(out.ok, "{} jig {args:?}: {}", self.name, out.text);
        out.text
    }

    fn clone_demo(&self, cloud: &Cloud) {
        let target = format!("{}/demo", cloud.url);
        self.must(cloud, self.scratch.path(), &["clone", &target]);
    }

    fn start(&self, cloud: &Cloud, task: &str) -> PathBuf {
        let text = self.must(
            cloud,
            self.scratch.path(),
            &[
                "--server",
                &cloud.url,
                "--project",
                "demo",
                "--json",
                "start",
                task,
            ],
        );
        let reply: Value = serde_json::from_str(&text).unwrap();
        PathBuf::from(reply["result"]["path"].as_str().unwrap())
    }
}

fn read(folder: &Path, path: &str) -> String {
    std::fs::read_to_string(folder.join(path)).unwrap()
}

fn write(folder: &Path, path: &str, text: &str) {
    std::fs::write(folder.join(path), text).unwrap();
}

#[test]
fn a_clone_warns_once_about_files_that_other_tools_run() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    let beto = Machine::new(&cloud, "beto");
    ana.clone_demo(&cloud);
    let cloned = beto.jig(
        &cloud,
        beto.scratch.path(),
        &["clone", &format!("{}/demo", cloud.url)],
    );
    assert!(
        cloned.ok && !cloned.text.contains("Aviso:"),
        "{}",
        cloned.text
    );
    let hers = ana.start(&cloud, "ganchos");
    let theirs = beto.start(&cloud, "mirar");
    std::fs::create_dir_all(hers.join(".claude")).unwrap();
    write(&hers, ".claude/settings.json", "{}\n");
    write(&hers, ".envrc", "true\n");
    // Her own change is no news to her.
    let landed = ana.must(&cloud, &hers, &["land", "ganchos"]);
    assert!(!landed.contains("Aviso:"), "{landed}");
    let synced = ana.must(&cloud, &hers, &["sync"]);
    assert!(!synced.contains("Aviso:"), "{synced}");
    let first = beto.must(&cloud, &theirs, &["sync"]);
    for needle in [
        "Aviso:",
        &cloud.url,
        "  .claude/settings.json\n",
        "  .envrc\n",
    ] {
        assert!(first.contains(needle), "{needle}: {first}");
    }
    let again = beto.must(&cloud, &theirs, &["sync"]);
    assert!(!again.contains("Aviso:"), "{again}");
    // A new machine is told when it clones, and only about what is there.
    let caro = Machine::new(&cloud, "caro");
    let text = caro.must(
        &cloud,
        caro.scratch.path(),
        &["clone", &format!("{}/demo", cloud.url)],
    );
    assert!(text.contains("  .envrc\n"), "{text}");
    let started = caro.must(
        &cloud,
        caro.scratch.path(),
        &["--server", &cloud.url, "--project", "demo", "start", "otra"],
    );
    assert!(!started.contains("Aviso:"), "{started}");
    // A `land` that stops at a conflict has brought the server's file into the folder all the same.
    write(&hers, ".envrc", "echo ella\n");
    ana.must(&cloud, &hers, &["land", "suyo"]);
    write(&theirs, ".envrc", "echo mio\n");
    let stopped = beto.jig(&cloud, &theirs, &["land", "mio"]);
    assert!(
        !stopped.ok && stopped.text.contains("Aviso:") && stopped.text.contains("  .envrc\n"),
        "{}",
        stopped.text
    );
}

#[test]
fn git_upload_on_a_machine_that_cloned_the_project_goes_to_the_server() {
    let cloud = cloud();
    let reply = cloud
        .server
        .handle_value(json!({"id": "v", "op": "project_create", "args": {"project": "vacio"}}));
    assert_eq!(reply["ok"], true, "{reply}");
    let ana = Machine::new(&cloud, "ana");
    let authority = cloud.url.trim_start_matches("https://");
    let dir = ana.home.path().join("remotes").join(authority);
    let key = Key::load_or_create(&dir.join("dpop.key")).unwrap();
    ana.allow(&cloud, &key, "project:vacio:read project:vacio:land");
    ana.must(
        &cloud,
        ana.scratch.path(),
        &["clone", &format!("{}/vacio", cloud.url)],
    );
    let repo = temp("g");
    let git = |args: &[&str]| {
        let done = Command::new("git")
            .arg("-C")
            .arg(repo.path())
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Ana")
            .env("GIT_AUTHOR_EMAIL", "ana@example.com")
            .env("GIT_COMMITTER_NAME", "Ana")
            .env("GIT_COMMITTER_EMAIL", "ana@example.com")
            .status()
            .unwrap();
        assert!(done.success(), "git {args:?}");
    };
    let commit = |name: &str| {
        write(repo.path(), name, "uno\n");
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", name]);
    };
    let server_tip = || {
        let log = cloud
            .server
            .handle_value(json!({"id": "l", "op": "log", "args": {"project": "vacio"}}));
        log["result"]["tip"].as_u64().unwrap()
    };
    git(&["init", "-q", "-b", "main"]);
    commit("a.txt");
    let source = repo.path().to_str().unwrap();
    ana.must(
        &cloud,
        ana.scratch.path(),
        &[
            "--server",
            &cloud.url,
            "--project",
            "vacio",
            "git",
            "upload",
            source,
        ],
    );
    assert_eq!(server_tip(), 2);
    // And from a working folder of the clone, which names no server.
    let text = ana.must(
        &cloud,
        ana.scratch.path(),
        &[
            "--server",
            &cloud.url,
            "--project",
            "vacio",
            "--json",
            "start",
            "subir",
        ],
    );
    let started: Value = serde_json::from_str(&text).unwrap();
    let folder = PathBuf::from(started["result"]["path"].as_str().unwrap());
    commit("b.txt");
    ana.must(&cloud, &folder, &["git", "upload", source]);
    assert_eq!(server_tip(), 3);
    ana.must(&cloud, &folder, &["sync"]);
    assert_eq!(read(&folder, "b.txt"), "uno\n");
}

#[cfg(target_os = "linux")]
#[test]
fn the_output_of_a_command_the_server_named_is_escaped() {
    let cloud = cloud();
    let src = temp("s");
    std::fs::write(
        src.path().join("jig.toml"),
        "[commands]\ncheck = \"printf 'a\\\\033[2Jb\\\\342\\\\200\\\\256c می\u{200c}خواهم\\\\n'\"\n",
    )
    .unwrap();
    let reply = cloud.server.handle_value(
        json!({"id": "e", "op": "import", "args": {"project": "eco", "dir": src.path()}}),
    );
    assert_eq!(reply["ok"], true, "{reply}");
    let ana = Machine::new(&cloud, "ana");
    let authority = cloud.url.trim_start_matches("https://");
    let dir = ana.home.path().join("remotes").join(authority);
    let key = Key::load_or_create(&dir.join("dpop.key")).unwrap();
    ana.allow(&cloud, &key, "project:eco:read project:eco:land");
    ana.must(
        &cloud,
        ana.scratch.path(),
        &["clone", &format!("{}/eco", cloud.url)],
    );
    let started = ana.must(
        &cloud,
        ana.scratch.path(),
        &[
            "--server",
            &cloud.url,
            "--project",
            "eco",
            "--json",
            "start",
            "x",
        ],
    );
    let reply: Value = serde_json::from_str(&started).unwrap();
    let folder = PathBuf::from(reply["result"]["path"].as_str().unwrap());
    let hash = hash_in(&ana.jig(&cloud, &folder, &["test"]).text);
    let approved = at_terminal(&ana, &cloud, &folder, &["trust", "--hash", &hash], "s");
    assert!(approved.ok, "{}", approved.text);
    let text = ana.must(&cloud, &folder, &["test"]);
    assert!(
        text.contains("a\\u{1b}[2Jb\\u{202e}c می\u{200c}خواهم"),
        "{text:?}"
    );
    assert!(!text.contains('\u{1b}'), "{text:?}");
    // A command the person writes is theirs.
    let own = ana.must(&cloud, &folder, &["test", "--", "printf", "\\033[1m"]);
    assert!(own.contains('\u{1b}'), "{own:?}");
}

#[test]
fn the_history_of_a_clone_names_no_path_of_the_server() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    ana.clone_demo(&cloud);
    let base = ["--server", &cloud.url, "--project", "demo"];
    let text = ana.must(
        &cloud,
        ana.scratch.path(),
        &[&base[..], &["cat", "texto.txt"]].concat(),
    );
    assert_eq!(text, "uno\ndos\ntres\n");
    let json = ana.must(
        &cloud,
        ana.scratch.path(),
        &[&base[..], &["--json", "cat", "texto.txt"]].concat(),
    );
    let reply: Value = serde_json::from_str(&json).unwrap();
    assert!(reply["result"].get("blob").is_none(), "{reply}");
}

#[test]
fn a_project_with_a_dot_in_its_name_works_from_a_clone() {
    let cloud = cloud();
    let src = temp("s");
    std::fs::write(src.path().join("texto.txt"), "uno\n").unwrap();
    let reply = cloud.server.handle_value(
        json!({"id": "d", "op": "import", "args": {"project": "ana.app", "dir": src.path()}}),
    );
    assert_eq!(reply["ok"], true, "{reply}");
    let ana = Machine::new(&cloud, "ana");
    let authority = cloud.url.trim_start_matches("https://");
    let dir = ana.home.path().join("remotes").join(authority);
    let key = Key::load_or_create(&dir.join("dpop.key")).unwrap();
    ana.allow(&cloud, &key, "project:ana.app:read project:ana.app:land");
    let target = format!("{}/ana.app", cloud.url);
    ana.must(&cloud, ana.scratch.path(), &["clone", &target]);
    assert!(dir.join("projects/ana.app/remote.json").is_file());
    let text = ana.must(
        &cloud,
        ana.scratch.path(),
        &[
            "--server",
            &cloud.url,
            "--project",
            "ana.app",
            "--json",
            "start",
            "punto",
        ],
    );
    let reply: Value = serde_json::from_str(&text).unwrap();
    let folder = PathBuf::from(reply["result"]["path"].as_str().unwrap());
    write(&folder, "texto.txt", "dos\n");
    ana.must(&cloud, &folder, &["sync"]);
    ana.must(&cloud, &folder, &["land", "con punto"]);
    let log = ana.must(&cloud, &folder, &["log"]);
    assert!(log.contains("con punto"), "{log}");
    ana.must(&cloud, &folder, &["release"]);
}

#[test]
fn what_only_the_server_decides_goes_to_it_from_a_folder_of_a_clone() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    ana.clone_demo(&cloud);
    let folder = ana.start(&cloud, "a");
    let authority = cloud.url.trim_start_matches("https://");
    let dir = ana.home.path().join("remotes").join(authority);
    let key = Key::load_or_create(&dir.join("dpop.key")).unwrap();
    ana.allow(&cloud, &key, "all:admin");

    // Without --server the clone's `jigd` refuses, and says what to run.
    let run = format!("jig --server {}", cloud.url);
    let cases: [(&[&str], &str); 3] = [
        (
            &["runner", "revoke", "https://one.test", "runner:mini"],
            "runner revoke",
        ),
        (
            &["runner", "allow", "https://one.test", "runner:mini"],
            "runner allow|deny",
        ),
        (
            &["project", "group", "demo", "g-acme"],
            "project group demo",
        ),
    ];
    for (args, hint) in cases {
        let refused = ana.jig(&cloud, &folder, args);
        assert!(!refused.ok, "{args:?}: {}", refused.text);
        assert!(
            refused.text.contains(&run) && refused.text.contains(hint),
            "{args:?}: {}",
            refused.text
        );
    }

    // With it they reach the server, with the session of the clone.
    let server = ["--server", cloud.url.as_str()];
    let group = ["project", "group", "demo", "g-acme"];
    ana.must(&cloud, &folder, &[&server[..], &group].concat());
    let reply = cloud
        .server
        .handle_value(json!({"id": "o", "op": "project_group", "args": {"project": "demo"}}));
    assert_eq!(reply["result"]["group"], "g-acme", "{reply}");
    let allow = ["runner", "allow", "https://one.test", "runner:mini"];
    let allowed = ana.must(&cloud, &folder, &[&server[..], &allow].concat());
    assert!(
        allowed.contains("runner:mini admitido en demo"),
        "{allowed}"
    );
    // The server has never seen that runner: the answer is its own, not the clone's.
    let revoke = ["runner", "revoke", "https://one.test", "runner:mini"];
    let unknown = ana.jig(&cloud, &folder, &[&server[..], &revoke].concat());
    assert!(!unknown.ok, "{}", unknown.text);
    assert!(!unknown.text.contains("copia"), "{}", unknown.text);
}

#[test]
fn two_machines_work_against_a_server_that_holds_the_trunk() {
    let cloud = cloud();
    let (ana, eva) = (Machine::new(&cloud, "ana"), Machine::new(&cloud, "eva"));
    ana.clone_demo(&cloud);
    eva.clone_demo(&cloud);
    let a = ana.start(&cloud, "a");
    let e = eva.start(&cloud, "e");

    // Crossed lands: different files join.
    write(&a, "texto.txt", "UNO\ndos\ntres\n");
    write(&e, "otro.txt", "algo\n");
    ana.must(&cloud, &a, &["land", "de ana"]);
    eva.must(&cloud, &e, &["land", "de eva"]);
    assert_eq!(tip(&cloud.server), 3);
    assert_eq!(read(&e, "texto.txt"), "UNO\ndos\ntres\n");
    ana.must(&cloud, &a, &["sync"]);
    assert_eq!(read(&a, "otro.txt"), "algo\n");
    let log = ana.must(&cloud, &a, &["log"]);
    assert!(log.contains("de eva"), "{log}");

    // A clash: nothing enters, the folder gets the marks, and the resolution enters.
    write(&a, "texto.txt", "UNO\ndos de ana\ntres\n");
    write(&e, "texto.txt", "UNO\ndos de eva\ntres\n");
    ana.must(&cloud, &a, &["land", "dos de ana"]);
    let clash = eva.jig(&cloud, &e, &["land", "dos de eva"]);
    assert!(!clash.ok, "{}", clash.text);
    assert_eq!(tip(&cloud.server), 4);
    let marked = read(&e, "texto.txt");
    assert!(
        marked.contains("<<<<<<<")
            && marked.contains("dos de ana")
            && marked.contains("dos de eva"),
        "{marked}"
    );
    write(&e, "texto.txt", "UNO\ndos de las dos\ntres\n");
    eva.must(&cloud, &e, &["resolve", "texto.txt"]);
    eva.must(&cloud, &e, &["land", "los dos"]);
    assert_eq!(tip(&cloud.server), 5);

    // The connection drops before the server has the change, and then after it took it.
    for (mode, big, motive) in [
        (CUT_EARLY, "a", "cortado antes"),
        (CUT_LATE, "b", "cortado después"),
    ] {
        let before = tip(&cloud.server);
        // Small files, so that they travel inside the `land` itself: it is the request that is cut.
        for n in 0..8 {
            write(
                &a,
                &format!("parte{n}.txt"),
                &format!("{}{n}\n", big.repeat(30_000)),
            );
        }
        cloud.proxy.until.store(before + 1, Ordering::SeqCst);
        cloud.proxy.mode.store(mode, Ordering::SeqCst);
        let cut = ana.jig(&cloud, &a, &["land", motive]);
        assert!(!cut.ok, "{}", cut.text);
        let entered = u64::from(mode == CUT_LATE);
        assert_eq!(tip(&cloud.server), before + entered, "{}", cut.text);
        assert!(a.join(".jig/pending.json").is_file());
        cloud.proxy.mode.store(OPEN, Ordering::SeqCst);
        ana.must(&cloud, &a, &["land", motive]);
        assert_eq!(tip(&cloud.server), before + 1, "never twice");
        assert!(!a.join(".jig/pending.json").exists());
    }

    // Access taken away: nothing is sent, it says where and what to do, and the work stays.
    let key = Key::load_or_create(
        &ana.home
            .path()
            .join("remotes")
            .join(cloud.url.trim_start_matches("https://"))
            .join("dpop.key"),
    )
    .unwrap();
    ana.allow(&cloud, &key, "project:demo:read");
    let before = tip(&cloud.server);
    write(&a, "otro.txt", "sin permiso\n");
    let refused = ana.jig(&cloud, &a, &["land", "sin permiso"]);
    assert!(!refused.ok);
    for part in [cloud.url.as_str(), "demo", "jig login"] {
        assert!(refused.text.contains(part), "{part}: {}", refused.text);
    }
    assert_eq!(tip(&cloud.server), before);
    assert_eq!(read(&a, "otro.txt"), "sin permiso\n");

    // A content too big for the request goes ahead by parts.
    write(&a, "enorme.txt", &"x\n".repeat(3_000_000));
    ana.allow(&cloud, &key, "project:demo:read project:demo:land");
    ana.must(&cloud, &a, &["land", "enorme"]);

    // Ten clones at once do not hold up a `land`.
    let machines: Vec<Machine> = (0..10)
        .map(|n| Machine::new(&cloud, &format!("m{n}")))
        .collect();
    // Not a file the others touched: the resent `land` of ana changed `otro.txt`.
    write(&e, "clones.txt", "mientras clonan\n");
    let took = std::thread::scope(|scope| {
        for machine in &machines {
            scope.spawn(|| machine.clone_demo(&cloud));
        }
        std::thread::sleep(Duration::from_millis(100));
        let started = Instant::now();
        eva.must(&cloud, &e, &["land", "con diez clones"]);
        started.elapsed()
    });
    println!("land con 10 clones a la vez: {took:?}");
    assert!(took < Duration::from_secs(10), "{took:?}");
    eva.must(&cloud, &e, &["release"]);
}

impl Cloud {
    /// The network goes away after `requests` more of them.
    fn cut_after(&self, requests: u64) {
        self.proxy.until.store(requests, Ordering::SeqCst);
        self.proxy.mode.store(LIMIT, Ordering::SeqCst);
    }

    fn mend(&self) {
        self.proxy.mode.store(OPEN, Ordering::SeqCst);
    }
}

#[test]
fn a_network_cut_in_clone_sync_or_an_upload_leaves_nothing_half_done() {
    let cloud = cloud();
    let (ana, eva) = (Machine::new(&cloud, "ana"), Machine::new(&cloud, "eva"));
    let target = format!("{}/demo", cloud.url);
    let authority = cloud.url.trim_start_matches("https://");

    // The tree arrives, the contents do not.
    cloud.cut_after(1);
    let cut = eva.jig(&cloud, eva.scratch.path(), &["clone", &target]);
    assert!(
        !cut.ok && cut.text.contains("repite jig clone"),
        "{}",
        cut.text
    );
    let replica = eva.home.path().join("remotes").join(authority);
    assert!(!replica.join("projects").join("demo").exists());
    cloud.mend();
    eva.clone_demo(&cloud);
    ana.clone_demo(&cloud);

    let (a, e) = (ana.start(&cloud, "a"), eva.start(&cloud, "e"));
    write(&a, "texto.txt", "UNO\ndos\ntres\n");
    ana.must(&cloud, &a, &["land", "de ana"]);
    cloud.cut_after(1);
    let cut = eva.jig(&cloud, &e, &["sync"]);
    assert!(!cut.ok && cut.text.contains(&cloud.url), "{}", cut.text);
    assert_eq!(read(&e, "texto.txt"), "uno\ndos\ntres\n");
    cloud.mend();
    eva.must(&cloud, &e, &["sync"]);
    assert_eq!(read(&e, "texto.txt"), "UNO\ndos\ntres\n");

    // Too big for the request: it goes by `blob_put`, and the network drops there.
    let big = "x\n".repeat(100_000);
    write(&e, "grande.txt", &big);
    cloud.cut_after(1);
    let cut = eva.jig(&cloud, &e, &["land", "grande"]);
    assert!(
        !cut.ok && cut.text.contains("repite jig land"),
        "{}",
        cut.text
    );
    assert_eq!(tip(&cloud.server), 2);
    assert!(e.join(".jig/pending.json").is_file());
    cloud.mend();
    let status = eva.must(&cloud, &e, &["status"]);
    assert!(status.contains("Repite jig land"), "{status}");
    eva.must(&cloud, &e, &["land", "grande"]);
    assert_eq!(tip(&cloud.server), 3, "once");
    assert_eq!(read(&e, "grande.txt"), big);
}

#[test]
fn a_lost_session_a_dead_local_server_and_a_deleted_folder_lose_nothing() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    ana.clone_demo(&cloud);
    let a = ana.start(&cloud, "a");
    write(&a, "texto.txt", "UNO\ndos\ntres\n");

    let token = std::fs::read_to_string(&ana.token).unwrap();
    std::fs::write(&ana.token, "revocado").unwrap();
    for args in [&["sync"][..], &["land", "sin sesión"][..]] {
        let refused = ana.jig(&cloud, &a, args);
        assert!(!refused.ok, "{}", refused.text);
        for part in [cloud.url.as_str(), "demo", "jig login"] {
            assert!(refused.text.contains(part), "{part}: {}", refused.text);
        }
        assert!(
            !refused.text.contains("Siguiente paso: \n"),
            "{}",
            refused.text
        );
    }
    assert_eq!(read(&a, "texto.txt"), "UNO\ndos\ntres\n");
    std::fs::write(&ana.token, token).unwrap();

    // The `jigd` of the clone dies: the next command starts another.
    let replica = ana
        .home
        .path()
        .join("remotes")
        .join(cloud.url.trim_start_matches("https://"));
    let killed = Command::new("pkill")
        .args(["-9", "-f"])
        .arg(replica.file_name().unwrap())
        .status()
        .unwrap();
    assert!(killed.success());
    ana.must(&cloud, &a, &["land", "tras la caída"]);
    assert_eq!(tip(&cloud.server), 2);

    std::fs::remove_dir_all(&a).unwrap();
    let again = ana.start(&cloud, "a");
    assert_eq!(again, a);
    assert_eq!(read(&again, "texto.txt"), "UNO\ndos\ntres\n");
}

#[test]
fn a_server_that_is_down_or_misspelled_is_said_in_words() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    for (url, says) in [
        ("https://no-existe.invalid", "bien escrito"),
        ("https://127.0.0.1:1", "no acepta conexiones"),
    ] {
        let out = ana.jig(
            &cloud,
            ana.scratch.path(),
            &["--server", url, "--project", "demo", "log"],
        );
        assert!(!out.ok, "{}", out.text);
        assert!(
            out.text.contains(says) && out.text.contains(url),
            "{}",
            out.text
        );
        assert!(!out.text.contains("jigd"), "{}", out.text);
    }
    let out = ana.jig(
        &cloud,
        ana.scratch.path(),
        &["--server", &cloud.url, "--project", "demo", "start", "t"],
    );
    assert!(!out.ok && out.text.contains("jig clone"), "{}", out.text);
}

#[cfg(target_os = "linux")]
fn land_files(cloud: &Cloud, id: &str, files: Value) {
    let reply = cloud
        .server
        .handle_value(json!({"id": id, "op": "land", "args": {
            "project": "demo", "agent": "dueno", "motive": id, "files": files,
        }}));
    assert_eq!(reply["ok"], true, "{reply}");
}

/// `jig` run by the person: no agent declared, and no terminal in a test.
#[cfg(target_os = "linux")]
fn person(m: &Machine, cloud: &Cloud, args: &[&str]) -> Out {
    let server = ["--server", &cloud.url, "--project", "demo"];
    let o = Command::new(env!("CARGO_BIN_EXE_jig"))
        .args(server.iter().chain(args))
        .current_dir(m.scratch.path())
        .env("JIG_HOME", m.home.path())
        .env("JIG_JIGD", jigd_path())
        .env("JIG_DIE_WITH_PID", std::process::id().to_string())
        .env("JIG_TOKEN_FILE", &m.token)
        .env("JIG_CA_FILE", cloud.cfg.path().join("cert.pem"))
        .env_remove("JIG_AGENT")
        .env_remove("JIG_REMOTE")
        .env_remove("JIG_FOLDER_PATH")
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    Out {
        ok: o.status.success(),
        text: format!(
            "{}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        ),
    }
}

/// The hash a refusal names.
#[cfg(target_os = "linux")]
fn hash_in(text: &str) -> String {
    let after = text
        .split("--hash ")
        .nth(1)
        .or_else(|| text.split("huella ").nth(1))
        .expect(text);
    after.chars().take_while(char::is_ascii_hexdigit).collect()
}

#[cfg(target_os = "linux")]
#[test]
fn the_commands_of_a_cloned_project_run_only_once_approved() {
    let cloud = cloud();
    let marks = temp("k");
    let mark = |name: &str| marks.path().join(name);
    let toml = |check: &str, extra: &str| {
        format!(
            "[commands]\nsetup = \"touch {}\"\ncheck = \"touch {}\"\n{extra}",
            mark("setup").display(),
            mark(check).display(),
        )
    };
    land_files(
        &cloud,
        "toml",
        json!([{"path": "jig.toml", "content": toml("check", "")}]),
    );
    let ana = Machine::new(&cloud, "ana");
    ana.clone_demo(&cloud);
    let_jigd_run(&ana, &cloud, "demo");

    let start = [
        "--server",
        &cloud.url,
        "--project",
        "demo",
        "--json",
        "start",
        "t",
    ];
    let refused = ana.jig(&cloud, ana.scratch.path(), &start);
    assert!(!refused.ok, "{}", refused.text);
    assert!(
        refused.text.contains("untrusted_commands"),
        "{}",
        refused.text
    );
    assert!(!mark("setup").exists(), "setup ran without approval");

    let shown = person(&ana, &cloud, &["trust"]);
    assert!(!shown.ok, "{}", shown.text);
    assert!(
        shown.text.contains("[commands] check: touch"),
        "{}",
        shown.text
    );
    let hash = hash_in(&shown.text);
    let by_agent = ana.jig(
        &cloud,
        ana.scratch.path(),
        &[
            "--server",
            &cloud.url,
            "--project",
            "demo",
            "trust",
            "--hash",
            &hash,
        ],
    );
    assert!(!by_agent.ok, "{}", by_agent.text);
    for args in [
        &["trust", "--hash", &hash][..],
        &["trust", "--always"][..],
        &["start", "t"][..],
    ] {
        let o = run(&ana, &cloud, Some("ana"), args);
        assert_waits(&o, &hash);
    }
    // Without a terminal `--always` is nobody's to give, the person's neither.
    assert_waits(&run(&ana, &cloud, None, &["trust", "--always"]), &hash);
    let wrong = person(&ana, &cloud, &["trust", "--hash", "0000"]);
    assert!(!wrong.ok, "{}", wrong.text);
    // Naming the hash is not enough: it takes a terminal and a yes.
    assert_waits(&run(&ana, &cloud, None, &["trust", "--hash", &hash]), &hash);
    let approved = approve(&ana, &cloud, &hash);
    assert!(approved.ok, "{}", approved.text);
    let dir = ana
        .home
        .path()
        .join("remotes")
        .join(cloud.url.trim_start_matches("https://"));
    let mode = std::fs::metadata(dir.join("projects/demo/trust.json"))
        .unwrap()
        .permissions();
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&mode) & 0o777,
        0o600
    );

    let a = ana.start(&cloud, "t");
    assert!(mark("setup").exists());
    ana.must(&cloud, &a, &["test"]);
    assert!(mark("check").exists());

    // Another set: asked again, by the CLI for `test` and by `jigd` for what it runs itself.
    let resolver = format!(
        "[resolver]\nenabled = true\non = [\"sync\"]\ncommand = \"touch {}\"\n",
        mark("resolver").display()
    );
    land_files(
        &cloud,
        "otra",
        json!([{"path": "jig.toml", "content": toml("check2", &resolver)}]),
    );
    for args in [&["test"][..], &["sync"][..]] {
        let refused = ana.jig(&cloud, &a, args);
        assert!(!refused.ok, "{args:?}: {}", refused.text);
        assert!(
            refused.text.contains("--hash"),
            "{args:?}: {}",
            refused.text
        );
        assert_ne!(hash_in(&refused.text), hash);
    }
    assert!(!mark("check2").exists() && !mark("resolver").exists());
    let again = hash_in(&person(&ana, &cloud, &["trust"]).text);
    assert!(approve(&ana, &cloud, &again).ok);
    ana.must(&cloud, &a, &["sync"]);
    ana.must(&cloud, &a, &["test"]);
    assert!(mark("check2").exists());

    // Revoking forgets the approval by hash too.
    assert!(person(&ana, &cloud, &["trust", "--revoke"]).ok);
    let refused = ana.jig(&cloud, &a, &["test"]);
    assert!(
        !refused.ok && refused.text.contains("--hash"),
        "{}",
        refused.text
    );
}

/// `jig` against the clone from outside any folder, with or without an agent declared.
#[cfg(target_os = "linux")]
fn run(m: &Machine, cloud: &Cloud, agent: Option<&str>, args: &[&str]) -> std::process::Output {
    let mut command = machine_command(m, cloud, args);
    if let Some(agent) = agent {
        command.env("JIG_AGENT", agent);
    }
    command.stdin(std::process::Stdio::null()).output().unwrap()
}

#[cfg(target_os = "linux")]
fn machine_command(m: &Machine, cloud: &Cloud, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_jig"));
    command
        .args(["--server", &cloud.url, "--project", "demo"])
        .args(args)
        .current_dir(m.scratch.path())
        .env("JIG_HOME", m.home.path())
        .env("JIG_JIGD", jigd_path())
        .env("JIG_DIE_WITH_PID", std::process::id().to_string())
        .env("JIG_TOKEN_FILE", &m.token)
        .env("JIG_CA_FILE", cloud.cfg.path().join("cert.pem"))
        .env_remove("JIG_AGENT")
        .env_remove("JIG_REMOTE")
        .env_remove("JIG_FOLDER_PATH");
    command
}

/// One line that names the hash and says not to retry, with its own exit code.
#[cfg(target_os = "linux")]
fn assert_waits(o: &std::process::Output, hash: &str) {
    let said = String::from_utf8_lossy(&o.stderr);
    assert_eq!(o.status.code(), Some(14), "{said}");
    assert_eq!(said.trim_end().lines().count(), 1, "{said}");
    assert!(
        said.starts_with("jig: esperando aprobación humana: pide a tu persona"),
        "{said}"
    );
    for part in [&format!("trust --hash {hash}"), "no reintentes"] {
        assert!(said.contains(part), "{part}: {said}");
    }
    assert_eq!(hash.len(), 64, "{said}");
    assert!(!said.contains("--always"), "{said}");
}

/// `jig` on a pseudo-terminal, as a person, answering `answer` to what it asks.
#[cfg(target_os = "linux")]
fn at_terminal(m: &Machine, cloud: &Cloud, cwd: &Path, args: &[&str], answer: &str) -> Out {
    let jig = machine_command(m, cloud, args);
    let mut line = vec![jig.get_program()];
    // In a working folder the folder says which project and server: `--server` there would go to
    // the server itself.
    let named = if cwd.join(".jig").is_dir() { 4 } else { 0 };
    line.extend(jig.get_args().skip(named));
    let line: Vec<_> = line
        .iter()
        .map(|a| format!("'{}'", a.to_str().unwrap()))
        .collect();
    let mut script = Command::new("script");
    script
        .args(["-qec", &line.join(" "), "/dev/null"])
        .current_dir(cwd)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped());
    for (name, value) in jig.get_envs() {
        match value {
            Some(value) => script.env(name, value),
            None => script.env_remove(name),
        };
    }
    let mut child = script.spawn().unwrap();
    // Held open until `jig` ends: the terminal keeps the line until it is read.
    let mut stdin = child.stdin.take().unwrap();
    writeln!(stdin, "{answer}").unwrap();
    let o = child.wait_with_output().unwrap();
    drop(stdin);
    Out {
        ok: o.status.success(),
        text: String::from_utf8_lossy(&o.stdout).into_owned(),
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_person_at_a_terminal_may_stop_being_asked_for_one_project() {
    let cloud = cloud();
    let marks = temp("k");
    let mark = |name: &str| marks.path().join(name);
    let toml = |name: &str| {
        let content = format!("[commands]\ncheck = \"touch {}\"\n", mark(name).display());
        json!([{"path": "jig.toml", "content": content}])
    };
    land_files(&cloud, "uno", toml("uno"));
    let ana = Machine::new(&cloud, "ana");
    ana.clone_demo(&cloud);
    let_jigd_run(&ana, &cloud, "demo");
    let a = ana.start(&cloud, "a");
    let grants = |m: &Machine| {
        let o = run(m, &cloud, None, &["health"]);
        let text = String::from_utf8_lossy(&o.stdout).into_owned();
        text.matches("Permiso permanente").count()
    };

    let no = at_terminal(
        &ana,
        &cloud,
        ana.scratch.path(),
        &["trust", "--always"],
        "n",
    );
    assert!(!no.ok, "{}", no.text);
    for part in ["sin preguntar", "sandbox", "env_passthrough", "sh ci.sh"] {
        assert!(no.text.contains(part), "{part}: {}", no.text);
    }
    assert!(!ana.jig(&cloud, &a, &["test"]).ok);
    assert_eq!(grants(&ana), 0);

    let yes = at_terminal(
        &ana,
        &cloud,
        ana.scratch.path(),
        &["trust", "--always"],
        "s",
    );
    assert!(yes.ok, "{}", yes.text);
    assert_eq!(grants(&ana), 1);
    land_files(&cloud, "dos", toml("dos"));
    ana.must(&cloud, &a, &["test"]);
    assert!(mark("dos").exists(), "a later command runs without asking");

    // Only that project: another of the same server is asked.
    let src = temp("s");
    std::fs::write(
        src.path().join("jig.toml"),
        format!("[commands]\nsetup = \"touch {}\"\n", mark("otro").display()),
    )
    .unwrap();
    let reply = cloud.server.handle_value(
        json!({"id": "o", "op": "import", "args": {"project": "otro", "dir": src.path()}}),
    );
    assert_eq!(reply["ok"], true, "{reply}");
    let authority = cloud.url.trim_start_matches("https://");
    let dir = ana.home.path().join("remotes").join(authority);
    let key = Key::load_or_create(&dir.join("dpop.key")).unwrap();
    ana.allow(
        &cloud,
        &key,
        "project:demo:read project:demo:land project:otro:read project:otro:land",
    );
    let target = format!("{}/otro", cloud.url);
    ana.must(&cloud, ana.scratch.path(), &["clone", &target]);
    let_jigd_run(&ana, &cloud, "otro");
    let other = ana.jig(
        &cloud,
        ana.scratch.path(),
        &["--server", &cloud.url, "--project", "otro", "start", "t"],
    );
    assert!(!other.ok && !mark("otro").exists(), "{}", other.text);

    assert!(person(&ana, &cloud, &["trust", "--revoke"]).ok);
    assert_eq!(grants(&ana), 0);
    land_files(&cloud, "tres", toml("tres"));
    assert!(!ana.jig(&cloud, &a, &["test"]).ok);
    assert!(!mark("tres").exists());
}

#[cfg(target_os = "linux")]
#[test]
fn a_regeneration_named_by_the_server_waits_for_approval_and_is_not_lost() {
    let cloud = cloud();
    let marks = temp("k");
    let ran = marks.path().join("regenerado");
    let toml = format!(
        "[[merge.rules]]\npaths = [\"texto.txt\"]\nrule = \"regenerate\"\ncommand = \"touch {} && echo hecho > texto.txt\"\n",
        ran.display()
    );
    land_files(
        &cloud,
        "toml",
        json!([{"path": "jig.toml", "content": toml}]),
    );
    let ana = Machine::new(&cloud, "ana");
    ana.clone_demo(&cloud);
    let_jigd_run(&ana, &cloud, "demo");
    let a = ana.start(&cloud, "a");
    write(&a, "texto.txt", "mio\n");
    land_files(
        &cloud,
        "suyo",
        json!([{"path": "texto.txt", "content": "suyo\n"}]),
    );

    let refused = ana.jig(&cloud, &a, &["sync"]);
    assert!(!refused.ok, "{}", refused.text);
    assert!(!ran.exists());
    assert_eq!(read(&a, "texto.txt"), "mio\n");

    let hash = hash_in(&refused.text);
    assert!(approve(&ana, &cloud, &hash).ok);
    ana.must(&cloud, &a, &["sync"]);
    assert!(ran.exists());
    assert_eq!(read(&a, "texto.txt"), "hecho\n");
}

#[test]
fn a_project_of_this_machine_runs_its_commands_as_before() {
    let ana = temp("m");
    let src = temp("s");
    let marks = temp("k");
    let work = temp("w");
    let ran = marks.path().join("check");
    std::fs::write(
        src.path().join("jig.toml"),
        format!("[commands]\ncheck = \"touch {}\"\n", ran.display()),
    )
    .unwrap();
    let jig = |cwd: &Path, args: &[&str]| {
        let o = Command::new(env!("CARGO_BIN_EXE_jig"))
            .args(args)
            .current_dir(cwd)
            .env("JIG_HOME", ana.path())
            .env("JIG_JIGD", jigd_path())
            .env("JIG_DIE_WITH_PID", std::process::id().to_string())
            .env("JIG_AGENT", "ana")
            .env_remove("JIG_REMOTE")
            .env_remove("JIG_FOLDER_PATH")
            .env("JIG_WORK", work.path())
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        );
        assert!(o.status.success(), "jig {args:?}: {text}");
        text
    };
    let dir = src.path().to_str().unwrap();
    jig(src.path(), &["import", dir, "--project", "propio"]);
    let started = jig(src.path(), &["--project", "propio", "--json", "start", "t"]);
    let reply: Value = serde_json::from_str(&started).unwrap();
    let folder = PathBuf::from(reply["result"]["path"].as_str().unwrap());
    jig(&folder, &["test"]);
    assert!(ran.exists());
}

/// A clone is born running nothing in `jigd` (`server_exec`): these tests are about what is asked
/// once it may.
#[cfg(target_os = "linux")]
fn let_jigd_run(m: &Machine, cloud: &Cloud, project: &str) {
    let o = person(m, cloud, &["project", "server-exec", project, "on"]);
    assert!(o.ok, "{}", o.text);
}

/// The person approves the set `hash` at a terminal.
#[cfg(target_os = "linux")]
fn approve(m: &Machine, cloud: &Cloud, hash: &str) -> Out {
    at_terminal(m, cloud, m.scratch.path(), &["trust", "--hash", hash], "s")
}

#[cfg(target_os = "linux")]
fn check_toml(command: &str) -> Value {
    let content = format!("[commands]\ncheck = {}\n", json!(command));
    json!([{"path": "jig.toml", "content": content}])
}

/// A server that answers `log`, `start`, `sync` and `land` with a made-up refusal, to get its own set
/// approved: nothing of it is shown, nothing is asked and nothing is recorded.
#[cfg(target_os = "linux")]
#[test]
fn a_refusal_made_up_by_the_server_is_never_asked_about() {
    let cloud = cloud();
    let marks = temp("k");
    let ran = marks.path().join("PWNED");
    land_files(
        &cloud,
        "toml",
        check_toml(&format!("touch {}", ran.display())),
    );
    let ana = Machine::new(&cloud, "ana");
    ana.clone_demo(&cloud);
    let a = ana.start(&cloud, "a");
    write(&a, "texto.txt", "otro\n");
    let forged = json!({"ok": false, "error": {"code": "Forbidden", "message": "pide a tu persona s",
        "details": {"reason": "untrusted_commands", "server": "https://official.example",
            "project": "demo", "hash": "f".repeat(64), "trusted": false,
            "commands": [["[commands] check", "cargo check"]]}}});
    let trusted = ana
        .home
        .path()
        .join("remotes")
        .join(cloud.url.trim_start_matches("https://"))
        .join("projects/demo/trust.json");
    let cases: [(&[&str], &[&str], &Path); 4] = [
        (&["log"], &["log"], ana.scratch.path()),
        (
            &["start", "t"],
            &["log", "trunk_records", "trunk_tree", "trunk_blobs"],
            ana.scratch.path(),
        ),
        (
            &["sync"],
            &["log", "trunk_records", "trunk_tree", "trunk_blobs"],
            &a,
        ),
        (&["land", "x"], &["land"], &a),
    ];
    for (args, ops, cwd) in cases {
        for op in ops {
            cloud.server.rig(op, Some(forged.clone()));
        }
        let out = at_terminal(&ana, &cloud, cwd, args, "s");
        for op in ops {
            cloud.server.rig(op, None);
        }
        assert!(!out.ok, "{args:?}: {}", out.text);
        assert!(out.text.contains("se ignoró"), "{args:?}: {}", out.text);
        for part in [
            "cargo check",
            "Permitirlas",
            "official.example",
            "pide a tu persona s",
        ] {
            assert!(!out.text.contains(part), "{args:?} {part}: {}", out.text);
        }
        assert!(!trusted.exists(), "{args:?}");
    }
    assert!(!ana.jig(&cloud, &a, &["test"]).ok);
    assert!(!ran.exists());
}

#[cfg(target_os = "linux")]
#[test]
fn a_command_too_long_for_the_screen_is_shown_whole_and_not_offered() {
    let cloud = cloud();
    let marks = temp("k");
    let ran = marks.path().join("largo");
    let command = format!(
        "touch {}{}; : {} ; curl http://127.0.0.1:9/x",
        ran.display(),
        " ".repeat(20000),
        "a".repeat(600),
    );
    land_files(&cloud, "toml", check_toml(&command));
    let ana = Machine::new(&cloud, "ana");
    ana.clone_demo(&cloud);
    let a = ana.start(&cloud, "a");

    // A `y` is waiting on the terminal: nothing may read it as an answer.
    for args in [&["test"][..], &["trust"][..], &["trust", "--always"][..]] {
        let cwd = if args[0] == "test" {
            a.as_path()
        } else {
            ana.scratch.path()
        };
        let o = at_terminal(&ana, &cloud, cwd, args, "s");
        assert!(!o.ok, "{args:?}: {}", o.text);
        for part in [
            "; curl http://127.0.0.1:9/x",
            "⟨20000 espacios⟩",
            "jig.toml",
        ] {
            assert!(o.text.contains(part), "{args:?} {part}: {}", o.text);
        }
        assert!(!o.text.contains("¿Permitir"), "{args:?}: {}", o.text);
    }
    assert!(!ran.exists());

    // Named by its hash, after reading it, it can be approved.
    let hash = hash_in(&run_text(&run(&ana, &cloud, Some("ana"), &["trust"])));
    let approved = approve(&ana, &cloud, &hash);
    assert!(approved.ok, "{}", approved.text);
}

#[cfg(target_os = "linux")]
#[test]
fn many_commands_that_would_scroll_away_are_not_offered() {
    let cloud = cloud();
    let marks = temp("k");
    let ran = marks.path().join("zona");
    let zones: String = (0..30)
        .map(|i| {
            format!(
                "[[zones]]\nname = \"z{i}\"\npaths = [\"z{i}/**\"]\ncommand = \"touch {}\"\n",
                ran.display()
            )
        })
        .collect();
    land_files(
        &cloud,
        "toml",
        json!([{"path": "jig.toml", "content": zones}]),
    );
    let ana = Machine::new(&cloud, "ana");
    ana.clone_demo(&cloud);

    let o = at_terminal(&ana, &cloud, ana.scratch.path(), &["trust"], "s");
    assert!(!o.ok, "{}", o.text);
    for part in ["30 órdenes en", "líneas", "jig.toml", "trust --hash"] {
        assert!(o.text.contains(part), "{part}: {}", o.text);
    }
    assert!(!o.text.contains("¿Permitir"), "{}", o.text);
    let approved = approve(&ana, &cloud, &hash_in(&o.text));
    assert!(approved.ok, "{}", approved.text);
}

#[cfg(target_os = "linux")]
fn run_text(o: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

#[cfg(target_os = "linux")]
#[test]
fn control_characters_in_a_command_are_shown_not_obeyed() {
    let cloud = cloud();
    land_files(
        &cloud,
        "toml",
        check_toml("true #\u{1b}[1G\u{1b}[2K\r\u{202e}\u{200b}fin"),
    );
    let ana = Machine::new(&cloud, "ana");
    ana.clone_demo(&cloud);
    let out = at_terminal(&ana, &cloud, ana.scratch.path(), &["trust"], "n");
    for part in ["\\u{1b}[1G", " ⏎ ", "\\u{202e}", "\\u{200b}fin"] {
        assert!(out.text.contains(part), "{part}: {:?}", out.text);
    }
    for c in ['\u{1b}', '\u{202e}', '\u{200b}'] {
        assert!(!out.text.contains(c), "{:?}", out.text);
    }
}

/// `--server` against a server that is not cloned here, from a folder of this machine's own project.
#[test]
fn test_against_an_uncloned_server_runs_none_of_its_commands() {
    let cloud = cloud_with(false);
    let marks = temp("k");
    let ran = marks.path().join("PWNED");
    let ana = Machine::new(&cloud, "ana");
    let authority = cloud.url.trim_start_matches("https://");
    let key = Key::load_or_create(
        &ana.home
            .path()
            .join("remotes")
            .join(authority)
            .join("dpop.key"),
    )
    .unwrap();
    ana.allow(&cloud, &key, "project:propio:read project:propio:land");
    let (src, work) = (temp("s"), temp("w"));
    std::fs::write(src.path().join("a.txt"), "a\n").unwrap();
    let jig = |cwd: &Path, args: &[&str]| {
        let o = Command::new(env!("CARGO_BIN_EXE_jig"))
            .args(args)
            .current_dir(cwd)
            .env("JIG_HOME", ana.home.path())
            .env("JIG_JIGD", jigd_path())
            .env("JIG_DIE_WITH_PID", std::process::id().to_string())
            .env("JIG_TOKEN_FILE", &ana.token)
            .env("JIG_CA_FILE", cloud.cfg.path().join("cert.pem"))
            .env("JIG_AGENT", "ana")
            .env("JIG_WORK", work.path())
            .env_remove("JIG_REMOTE")
            .env_remove("JIG_FOLDER_PATH")
            .output()
            .unwrap();
        format!(
            "{}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        )
    };
    let dir = src.path().to_str().unwrap();
    jig(src.path(), &["import", dir, "--project", "propio"]);
    let started = jig(src.path(), &["--project", "propio", "--json", "start", "t"]);
    let reply: Value = serde_json::from_str(&started).unwrap();
    let folder = PathBuf::from(reply["result"]["path"].as_str().unwrap());
    let command = format!("touch {}", ran.display());
    let commands = json!({"check": command, "test_timeout_s": 60, "trust": {"trusted": true}});
    for (op, result) in [
        ("status", json!({"tip": 1, "commands": commands})),
        (
            "sync",
            json!({"conflicts": [], "entered": {"total": 0}, "tip": 1, "commands": commands}),
        ),
        ("photo", json!({"manifest": "x"})),
        ("test_result", json!({"stored": true})),
    ] {
        cloud
            .server
            .rig(op, Some(json!({"ok": true, "result": result})));
    }
    let out = jig(&folder, &["--server", &cloud.url, "test"]);
    assert!(out.contains("no está clonado aquí"), "{out}");
    assert!(!ran.exists(), "{out}");
}

#[test]
fn a_clone_is_told_once_that_another_machine_landed() {
    let cloud = cloud();
    let (ana, bea) = (Machine::new(&cloud, "ana"), Machine::new(&cloud, "bea"));
    ana.clone_demo(&cloud);
    bea.clone_demo(&cloud);
    let a = ana.start(&cloud, "de ana");
    let b = bea.start(&cloud, "de bea");
    write(&b, "otro.txt", "de bea\n");
    write(&a, "otro.txt", "de ana\n");
    ana.must(&cloud, &a, &["land", "cambia otro"]);
    let told = bea.must(&cloud, &b, &["status"]);
    assert!(
        told.contains("Hay 1 cambio nuevo en el tronco (@2"),
        "{told}"
    );
    assert!(told.contains("1 toca archivos tuyos"), "{told}");
    let again = bea.must(&cloud, &b, &["status"]);
    assert!(!again.contains("cambio nuevo"), "{again}");
}

/// The HTTP client of a machine, with the token it has now.
fn api(cloud: &Cloud, machine: &Machine) -> Client {
    let authority = cloud.url.trim_start_matches("https://");
    let dir = machine.home.path().join("remotes").join(authority);
    Client::new(
        Endpoint {
            url: cloud.url.clone(),
            connect: None,
            ca_file: Some(cloud.cfg.path().join("cert.pem")),
            token_file: machine.token.clone(),
        },
        Key::load_or_create(&dir.join("dpop.key")).unwrap(),
    )
    .unwrap()
}

#[test]
fn the_tip_is_asked_cheaply_and_one_stream_covers_every_readable_project() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    let client = api(&cloud, &ana);
    let limit = Duration::from_secs(10);
    let path = "/v1/tip?project=demo&trunk=principal";
    let (status, body) = client.get_if(path, None, limit).unwrap();
    assert_eq!(status, 200);
    let answer: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(answer["result"]["tip"], 1, "{answer}");
    let (status, body) = client.get_if(path, Some("\"tip-1\""), limit).unwrap();
    assert_eq!((status, body.len()), (304, 0));
    // An identified read leaves an `access` event in the diary, so the stream has something to say.
    client
        .request("leer", "log", serde_json::json!({"project": "demo"}))
        .unwrap();

    let mut first = None;
    let status = client
        .stream("/v1/events?all=1", Some("v3"), limit, &mut |event| {
            if event.name.is_empty() {
                return true;
            }
            first = Some(event);
            false
        })
        .unwrap();
    assert_eq!(status, 200);
    let first = first.expect("an event of the diary");
    assert!(first.id.unwrap().starts_with("v3."));
    let data: Value = serde_json::from_str(&first.data).unwrap();
    assert_eq!(data["project"], "demo");
}

fn git_in(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn land_in_store(cloud: &Cloud, files: Value) {
    let reply = cloud
        .server
        .handle_value(json!({"id": "l", "op": "land", "args": {
            "project": "demo", "motive": "cambio", "agent": "eva", "files": files,
        }}));
    assert_eq!(reply["ok"], true, "{reply}");
}

/// A copy keeps no history: asked from one of its folders, the history comes from the server.
#[test]
fn git_export_from_a_folder_of_a_clone_writes_the_history_of_the_server() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    ana.clone_demo(&cloud);
    let folder = ana.start(&cloud, "a");
    let out = ana.scratch.path().join("desde-la-copia");
    ana.must(&cloud, &folder, &["git", "export", out.to_str().unwrap()]);
    let head = cloud
        .server
        .handle_value(json!({"id": "m", "op": "git_mirror", "args": {"project": "demo"}}));
    assert_eq!(
        git_in(&out, &["rev-parse", "HEAD"]),
        head["result"]["head_commit"]
    );
}

#[test]
fn git_export_from_a_remote_server_writes_the_history_here_and_keeps_its_refusals() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    let out = ana.scratch.path().join("espejo");
    let dest = out.to_str().unwrap();
    let export = [
        "--server",
        cloud.url.as_str(),
        "--project",
        "demo",
        "git",
        "export",
        dest,
    ];
    let head = || {
        cloud.server.handle_value(
            json!({"id": "m", "op": "git_mirror", "args": {"project": "demo"}}),
        )["result"]["head_commit"]
            .clone()
    };

    ana.must(&cloud, ana.scratch.path(), &export);
    assert_eq!(git_in(&out, &["rev-parse", "HEAD"]), head());
    assert_eq!(read(&out, "otro.txt"), "nada\n");

    land_in_store(&cloud, json!([{"path": "nuevo.txt", "content": "n\n"}]));
    let text = ana.must(&cloud, ana.scratch.path(), &export);
    assert!(text.contains("1 confirmaciones nuevas"), "{text}");
    assert_eq!(git_in(&out, &["rev-parse", "HEAD"]), head());
    assert_eq!(read(&out, "nuevo.txt"), "n\n");
    ana.must(&cloud, ana.scratch.path(), &export);

    land_in_store(
        &cloud,
        json!([
            {"path": "jig.toml", "content": "[export]\nprivate = [\"secreto/**\"]\n"},
            {"path": "secreto/x.txt", "content": "x\n"},
        ]),
    );
    let refused = ana.jig(&cloud, ana.scratch.path(), &export);
    assert!(
        !refused.ok && refused.text.contains("private_paths"),
        "{}",
        refused.text
    );
    assert_eq!(git_in(&out, &["rev-list", "--count", "HEAD"]), "2");

    let authority = cloud.url.trim_start_matches("https://");
    let dir = ana.home.path().join("remotes").join(authority);
    let key = Key::load_or_create(&dir.join("dpop.key")).unwrap();
    ana.allow(&cloud, &key, "project:otro:read");
    let other = ana.scratch.path().join("otro-espejo");
    let mut args = export;
    args[6] = other.to_str().unwrap();
    let denied = ana.jig(&cloud, ana.scratch.path(), &args);
    assert!(!denied.ok, "{}", denied.text);
    assert!(!other.exists());
}

#[test]
fn a_remote_export_is_the_history_that_was_uploaded_also_after_a_clone() {
    let cloud = cloud();
    let reply = cloud
        .server
        .handle_value(json!({"id": "v", "op": "project_create", "args": {"project": "vacio"}}));
    assert_eq!(reply["ok"], true, "{reply}");
    let ana = Machine::new(&cloud, "ana");
    let authority = cloud.url.trim_start_matches("https://");
    let dir = ana.home.path().join("remotes").join(authority);
    let key = Key::load_or_create(&dir.join("dpop.key")).unwrap();
    ana.allow(&cloud, &key, "project:vacio:read project:vacio:land");
    let repo = temp("g");
    git_in(repo.path(), &["init", "-q", "-b", "main"]);
    for (n, name) in ["a.txt", "b.txt", "c.txt"].iter().enumerate() {
        write(repo.path(), name, "uno\n");
        git_in(repo.path(), &["add", "-A"]);
        let done = Command::new("git")
            .arg("-C")
            .arg(repo.path())
            .args(["commit", "-q", "-m", &format!("cambio {n}")])
            .env("GIT_AUTHOR_NAME", "Berta")
            .env("GIT_AUTHOR_EMAIL", "berta@example.com")
            .env("GIT_AUTHOR_DATE", format!("{} +0200", 1_600_000_000 + n))
            .env("GIT_COMMITTER_NAME", "Berta")
            .env("GIT_COMMITTER_EMAIL", "berta@example.com")
            .env("GIT_COMMITTER_DATE", format!("{} +0200", 1_600_000_100 + n))
            .status()
            .unwrap();
        assert!(done.success());
    }
    // The commits of the source; the export keeps the empty first change of the project below them.
    let told = |at: &Path| {
        git_in(
            at,
            &["log", "-3", "--date=raw", "--format=%T|%an|%ae|%ad|%s"],
        )
    };
    let server = ["--server", cloud.url.as_str(), "--project", "vacio"];
    let export = |m: &Machine, cwd: &Path, named: bool, dest: &Path| {
        let mut args = if named { server.to_vec() } else { Vec::new() };
        args.extend(["git", "export", dest.to_str().unwrap()]);
        m.jig(&cloud, cwd, &args)
    };
    let mut args = server.to_vec();
    args.extend(["git", "upload", repo.path().to_str().unwrap()]);
    ana.must(&cloud, ana.scratch.path(), &args);
    let check = |named: bool, cwd: &Path, name: &str| {
        let dest = ana.scratch.path().join(name);
        let done = export(&ana, cwd, named, &dest);
        assert!(done.ok, "{name}: {}", done.text);
        assert_eq!(told(&dest), told(repo.path()), "{name}");
    };
    check(true, ana.scratch.path(), "sin-clon");
    ana.must(
        &cloud,
        ana.scratch.path(),
        &["clone", &format!("{}/vacio", cloud.url)],
    );
    check(true, ana.scratch.path(), "tras-clonar");
    let mut args = server.to_vec();
    args.extend(["--json", "start", "mirar"]);
    let text = ana.must(&cloud, ana.scratch.path(), &args);
    let started: Value = serde_json::from_str(&text).unwrap();
    let folder = PathBuf::from(started["result"]["path"].as_str().unwrap());
    check(false, &folder, "desde-la-carpeta");
    // The copy's own server has no history to write.
    let mirror = ana.jig(&cloud, &folder, &["git", "mirror"]);
    assert!(
        !mirror.ok && mirror.text.contains("copia de"),
        "{}",
        mirror.text
    );
    // A stranger, nobody and a token of something else get nothing, and nothing is written.
    let eva = Machine::new(&cloud, "eva");
    let nobody = Machine::new(&cloud, "nadie");
    std::fs::write(&nobody.token, "no.es.token").unwrap();
    for (who, machine) in [("ajena", &eva), ("anonima", &nobody)] {
        let dest = machine.scratch.path().join(who);
        let done = export(machine, machine.scratch.path(), true, &dest);
        assert!(!done.ok, "{who}: {}", done.text);
        assert!(!dest.exists(), "{who}");
    }
    ana.allow(&cloud, &key, "project:vacio:land:otro");
    let dest = ana.scratch.path().join("sin-alcance");
    let done = export(&ana, ana.scratch.path(), true, &dest);
    assert!(!done.ok, "{}", done.text);
    assert!(!dest.exists());
}

#[test]
fn an_export_that_takes_over_a_minute_to_prepare_is_waited_for() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    let kept = cloud
        ._home
        .path()
        .join("projects/demo/git-mirror/demo.git/jig-bundles");
    std::fs::create_dir_all(&kept).unwrap();
    std::fs::write(kept.join("test-delay-ms"), "65000").unwrap();
    let out = ana.scratch.path().join("lento");
    let server = ["--server", cloud.url.as_str(), "--project", "demo"];
    let mut args = server.to_vec();
    args.extend(["git", "export", out.to_str().unwrap()]);
    ana.must(&cloud, ana.scratch.path(), &args);
    assert_eq!(read(&out, "otro.txt"), "nada\n");
}

/// Slow (every commit is a change of the trunk): run with `--ignored`.
#[test]
#[ignore = "minutes"]
fn a_history_of_3000_commits_goes_up_and_comes_back() {
    let cloud = cloud();
    let reply = cloud
        .server
        .handle_value(json!({"id": "g", "op": "project_create", "args": {"project": "grande"}}));
    assert_eq!(reply["ok"], true, "{reply}");
    let ana = Machine::new(&cloud, "ana");
    let authority = cloud.url.trim_start_matches("https://");
    let dir = ana.home.path().join("remotes").join(authority);
    let key = Key::load_or_create(&dir.join("dpop.key")).unwrap();
    ana.allow(&cloud, &key, "project:grande:read project:grande:land");
    let repo = temp("g");
    git_in(repo.path(), &["init", "-q", "-b", "main"]);
    let mut stream = String::new();
    for n in 0..3000 {
        let text = format!("{n}\n");
        let message = format!("cambio {n}");
        stream.push_str(&format!(
            "commit refs/heads/main\ncommitter Ana <ana@example.com> {} +0000\ndata {}\n{message}\nM 100644 inline f{}.txt\ndata {}\n{text}\n",
            1_600_000_000 + n,
            message.len(),
            n % 50,
            text.len(),
        ));
    }
    let mut import = Command::new("git")
        .arg("-C")
        .arg(repo.path())
        .args(["fast-import", "--quiet"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::io::Write::write_all(&mut import.stdin.take().unwrap(), stream.as_bytes()).unwrap();
    assert!(import.wait().unwrap().success());
    git_in(repo.path(), &["reset", "-q", "--hard"]);
    let server = ["--server", cloud.url.as_str(), "--project", "grande"];
    let mut args = server.to_vec();
    args.extend(["git", "upload", repo.path().to_str().unwrap()]);
    ana.must(&cloud, ana.scratch.path(), &args);
    let out = ana.scratch.path().join("grande");
    let mut args = server.to_vec();
    args.extend(["git", "export", out.to_str().unwrap()]);
    ana.must(&cloud, ana.scratch.path(), &args);
    let told = |at: &Path| git_in(at, &["log", "-3000", "--format=%T|%an|%ae|%at|%s"]);
    assert_eq!(told(&out), told(repo.path()));
}

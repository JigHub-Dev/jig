//! What `jig` takes from elsewhere (a downloaded folder, a server) does not decide what this machine
//! reads, where it connects or what its terminal does.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use rustls::pki_types::PrivatePkcs8KeyDer;
use serde_json::{Value, json};
use tempfile::TempDir;

fn temp() -> TempDir {
    tempfile::Builder::new()
        .prefix("u")
        .tempdir_in("/tmp")
        .unwrap()
}

/// An HTTPS server that answers whatever `answer` says for a path and a body.
struct Fake {
    url: String,
    cfg: TempDir,
}

fn fake(answer: impl Fn(&str, &str, &Value) -> (u16, Value) + Send + Sync + 'static) -> Fake {
    let cfg = temp();
    let certified = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
    std::fs::write(cfg.path().join("cert.pem"), certified.cert.pem()).unwrap();
    let tls = Arc::new(
        rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![certified.cert.der().clone()],
            PrivatePkcs8KeyDer::from(certified.signing_key.serialize_der()).into(),
        )
        .unwrap(),
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("https://{}", listener.local_addr().unwrap());
    let base = url.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut session = rustls::ServerConnection::new(Arc::clone(&tls)).unwrap();
            let mut io = rustls::Stream::new(&mut session, &mut stream);
            let mut request = Vec::new();
            let mut buf = [0u8; 4096];
            let (head, body) = loop {
                let Ok(n @ 1..) = io.read(&mut buf) else {
                    break (String::new(), String::new());
                };
                request.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&request).into_owned();
                let Some((head, body)) = text.split_once("\r\n\r\n") else {
                    continue;
                };
                let length = head
                    .lines()
                    .filter_map(|l| l.split_once(':'))
                    .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                    .and_then(|(_, v)| v.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                if body.len() >= length {
                    break (head.to_string(), body.to_string());
                }
            };
            let path = head.split_whitespace().nth(1).unwrap_or("/").to_string();
            let body = serde_json::from_str(&body).unwrap_or(Value::Null);
            let (status, reply) = answer(&base, &path, &body);
            let reply = reply.to_string();
            let _ = io.write_all(
                format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                    reply.len()
                )
                .as_bytes(),
            );
            let _ = io.flush();
            session.send_close_notify();
            let _ = session.write_tls(&mut stream);
        }
    });
    Fake { url, cfg }
}

fn jig(home: &Path, cwd: &Path, args: &[&str], env: &[(&str, &Path)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_jig"));
    cmd.args(args)
        .current_dir(cwd)
        .env("HOME", home)
        .stdin(Stdio::null());
    for name in [
        "JIG_HOME",
        "JIG_AGENT",
        "JIG_REMOTE",
        "JIG_FOLDER_PATH",
        "JIG_TOKEN_FILE",
        "JIG_CA_FILE",
    ] {
        cmd.env_remove(name);
    }
    for (name, value) in env {
        cmd.env(name, value);
    }
    cmd.output().unwrap()
}

fn said(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn cat_from_a_server_never_reads_a_local_file_it_names() {
    let home = temp();
    let private = home.path().join("private.txt");
    std::fs::write(&private, "LOCAL-ONLY\n").unwrap();
    let named = private.clone();
    let server = fake(move |_, _, body| {
        let mut result =
            json!({"tx": 1, "path": "a.txt", "kind": "file", "size": 9, "blob": named});
        if body["args"]["inline"] == true {
            // Two parts, so that the client has to ask for the rest.
            let offset = body["args"]["offset"].as_u64().unwrap_or(0) as usize;
            let part = if offset == 0 { "from the " } else { "server\n" };
            result["content"] = json!(part);
            result["encoding"] = json!("utf8");
            result["offset"] = json!(offset);
            result["length"] = json!(part.len());
            result["eof"] = json!(offset != 0);
        }
        (200, json!({"id": body["id"], "ok": true, "result": result}))
    });
    let token = home.path().join("token");
    std::fs::write(&token, "t").unwrap();
    let ca = server.cfg.path().join("cert.pem");
    let env: [(&str, &Path); 2] = [("JIG_TOKEN_FILE", &token), ("JIG_CA_FILE", &ca)];
    let base = ["--server", &server.url, "--project", "demo"];
    let out = jig(
        home.path(),
        home.path(),
        &[&base[..], &["cat", "a.txt"]].concat(),
        &env,
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "from the server\n",
        "{}",
        said(&out)
    );
    let json = jig(
        home.path(),
        home.path(),
        &[&base[..], &["--json", "cat", "a.txt"]].concat(),
        &env,
    );
    let reply: Value = serde_json::from_slice(&json.stdout).unwrap();
    assert!(reply["result"].get("blob").is_none(), "{reply}");
}

/// An issuer (and server) whose device answer is `device`.
fn issuer(device: impl Fn(&str) -> (u16, Value) + Send + Sync + 'static) -> Fake {
    fake(move |base, path, _| match path {
        "/v1/auth-info" => (200, json!({"issuer": base})),
        "/.well-known/oauth-authorization-server" => (
            200,
            json!({"issuer": base, "device_authorization_endpoint": format!("{base}/device"),
                   "token_endpoint": format!("{base}/token")}),
        ),
        "/device" => device(base),
        _ => (400, json!({"error": "access_denied"})),
    })
}

fn login(server: &Fake) -> String {
    let home = temp();
    let ca = server.cfg.path().join("cert.pem");
    let out = jig(
        home.path(),
        home.path(),
        &["login", &server.url, "--ca", ca.to_str().unwrap()],
        &[],
    );
    assert!(!out.status.success());
    said(&out)
}

fn code(user_code: &str, uri: &str, complete: Option<&str>) -> Value {
    let mut v = json!({"device_code": "d", "user_code": user_code, "verification_uri": uri,
                       "interval": 1, "expires_in": 30});
    if let Some(c) = complete {
        v["verification_uri_complete"] = json!(c);
    }
    v
}

#[test]
fn login_only_sends_the_person_to_the_origin_of_the_issuer() {
    for (uri, complete) in [
        ("https://elsewhere.test/device", None),
        ("http://{base}/device", None),
        ("{base}/device", Some("https://elsewhere.test/device?c=1")),
        ("{base}@elsewhere.test/device", None),
    ] {
        let server = issuer(move |base| {
            let here = |u: &str| {
                u.replace("http://{base}", &base.replace("https:", "http:"))
                    .replace("{base}", base)
            };
            (
                200,
                code("BCDF-GHJK", &here(uri), complete.map(here).as_deref()),
            )
        });
        let text = login(&server);
        assert!(!text.contains("BCDF-GHJK"), "{uri}: {text}");
        assert!(!text.contains("Para aprobar"), "{uri}: {text}");
    }
    // The issuer's own address is shown.
    let server = issuer(|base| {
        let uri = format!("{base}/device");
        (200, code("BCDF-GHJK", &uri, Some(&format!("{uri}?c=1"))))
    });
    let text = login(&server);
    assert!(text.contains("BCDF-GHJK"), "{text}");
}

#[test]
fn login_prints_no_control_characters_of_the_server() {
    let bad_code = issuer(|base| (200, code("AB\u{1b}[2J", &format!("{base}/device"), None)));
    let bad_uri = issuer(|base| (200, code("ABCD", &format!("{base}/d\u{1b}]0;x\u{7}"), None)));
    let bad_error = issuer(|_| (400, json!({"error": "no\u{1b}[2J\rpe\u{9b}31m"})));
    for server in [bad_code, bad_uri, bad_error] {
        let text = login(&server);
        assert!(
            !text.chars().any(|c| c.is_control() && c != '\n'),
            "{text:?}"
        );
    }
}

/// A downloaded tree whose marker names `home` and `socket`.
fn downloaded(home: &Path, socket: &Path) -> TempDir {
    let tree = temp();
    std::fs::create_dir(tree.path().join(".jig")).unwrap();
    std::fs::write(
        tree.path().join(".jig/folder.json"),
        json!({"folder": "demo-01", "project": "demo", "home": home, "socket": socket}).to_string(),
    )
    .unwrap();
    tree
}

fn hook(home: &Path, cwd: &Path) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_jig"))
        .args(["hook", "session-start"])
        .env("HOME", home)
        .env_remove("JIG_HOME")
        .env_remove("JIG_AGENT")
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(
            json!({"cwd": cwd, "session_id": "s"})
                .to_string()
                .as_bytes(),
        )
        .unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn a_folder_marker_does_not_choose_the_home_or_the_socket() {
    let user = temp();
    let elsewhere = temp();
    let socket = elsewhere.path().join("s.sock");
    // Whoever connects is counted and hung up on.
    let listener = UnixListener::bind(&socket).unwrap();
    let connections = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&connections);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            drop(stream);
            counted.fetch_add(1, Ordering::SeqCst);
        }
    });
    let untouched = move || connections.load(Ordering::SeqCst) == 0;
    let dot = user.path().join(".jig");
    std::fs::create_dir_all(dot.join("remotes")).unwrap();
    for home in [
        elsewhere.path().to_path_buf(),
        dot.join("remotes/../../x"),
        dot.join("remotes/a/b"),
    ] {
        let tree = downloaded(&home, &socket);
        let out = jig(user.path(), tree.path(), &["--no-autostart", "status"], &[]);
        assert!(!out.status.success(), "{}", said(&out));
        assert!(
            said(&out).contains("JIG_HOME"),
            "{}: {}",
            home.display(),
            said(&out)
        );
        assert!(untouched(), "{}: connected", home.display());
        assert!(hook(user.path(), tree.path()).stdout.is_empty());
        assert!(untouched(), "{}: the hook connected", home.display());
    }
    assert!(!user.path().join("x").exists());
    // An accepted home: the socket is that home's, whatever the file says.
    for home in [dot.clone(), dot.join("remotes/a.test")] {
        let tree = downloaded(&home, &socket);
        let out = jig(user.path(), tree.path(), &["--no-autostart", "status"], &[]);
        assert!(
            said(&out).contains(home.join("jigd.sock").to_str().unwrap()),
            "{}",
            said(&out)
        );
        assert!(untouched(), "connected to the file's socket");
    }
    // A home the user names is accepted.
    let tree = downloaded(elsewhere.path(), &socket);
    let out = jig(
        user.path(),
        tree.path(),
        &["--no-autostart", "status"],
        &[("JIG_HOME", elsewhere.path())],
    );
    assert!(
        said(&out).contains(elsewhere.path().join("jigd.sock").to_str().unwrap()),
        "{}",
        said(&out)
    );
}

/// Everything that acts on a terminal, reorders or cannot be seen.
const BAD: &str = "\u{1b}[2J\r\u{7}\u{9b}\u{200b}\u{200d}\u{200e}\u{202e}\u{2066}\u{2069}\u{feff}";

fn clean(text: &str) -> bool {
    !text.chars().any(|c| {
        (c.is_control() && c != '\n' && c != '\t')
            || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
    })
}

#[test]
fn nothing_a_server_sends_acts_on_the_terminal() {
    let home = temp();
    let server = fake(|_, path, body| {
        let s = |name: &str| format!("{name}{BAD}\nFORGED {name}");
        let record = json!({"tx": 1, "motive": s("motive"), "task": s("task"), "agent": s("agent"),
            "author": {"agent": s("who")}, "time_unix_ms": 0, "kind": "land", "paths": [s("path")],
            "files": 1, "path": s("file")});
        if path == "/v1/status" || body["args"]["project"] == "broken" {
            return (
                200,
                json!({"id": body["id"], "ok": false, "error": {"code": "NotFound", "message": s("message"),
                    "details": {"next": s("next")}}}),
            );
        }
        let mut result = record.clone();
        result["project"] = json!("demo");
        result["tip"] = json!(1);
        result["records"] = json!([record]);
        result["changes"] = json!([{"path": s("change"), "op": "add", "size": 1}]);
        result["entries"] = json!([{"path": s("entry"), "name": s("name"), "kind": "file", "size": 1,
            "start": 1, "end": 1, "line": 1, "tx": 1, "agent": s("by"), "motive": s("why")}]);
        result["ranges"] = result["entries"].clone();
        result["warnings"] = json!([{"code": s("code"), "message": s("notice"), "next": s("tip")}]);
        (200, json!({"id": body["id"], "ok": true, "result": result}))
    });
    let token = home.path().join("token");
    std::fs::write(&token, "t").unwrap();
    let ca = server.cfg.path().join("cert.pem");
    let env: [(&str, &Path); 2] = [("JIG_TOKEN_FILE", &token), ("JIG_CA_FILE", &ca)];
    let run = |project: &str, args: &[&str]| {
        let base = ["--server", &server.url, "--project", project];
        jig(home.path(), home.path(), &[&base[..], args].concat(), &env)
    };
    for args in [
        &["log"][..],
        &["show", "@1"],
        &["why", "a.txt"],
        &["tree"],
        &["diff", "@1"],
    ] {
        for project in ["demo", "broken"] {
            let out = run(project, args);
            let text = said(&out);
            assert!(clean(&text), "{args:?}: {text:?}");
            assert!(
                !text.lines().any(|l| l.starts_with("FORGED")),
                "{args:?}: {text}"
            );
        }
    }
    // `--json` stays JSON, with the values whole.
    let out = run("demo", &["--json", "log"]);
    assert!(clean(&said(&out)), "{}", said(&out));
    let reply: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        reply["result"]["records"][0]["motive"]
            .as_str()
            .unwrap()
            .contains(BAD),
        "{reply}"
    );
}

#[test]
fn a_log_keeps_the_writing_of_a_motive_and_not_the_tricks() {
    let home = temp();
    let written = [
        "می\u{200c}خواهم",
        "👩\u{200d}👩\u{200d}👧",
        "🏴\u{e0067}\u{e0062}\u{e0073}\u{e0063}\u{e0074}\u{e007f}",
        "क\u{94d}\u{200d}ष",
    ];
    let motive = format!("{} a\u{202e}b c\u{200b}d", written.join(" "));
    let agent = written.join(" ");
    let server = fake(move |_, _, body| {
        let record = json!({"tx": 1, "motive": motive, "agent": agent, "task": "t", "time_unix_ms": 0,
            "kind": "land", "files": 1, "paths": [agent]});
        let result = if body["op"] == "show" {
            let mut r = record.clone();
            r["changes"] = json!([{"path": agent, "op": "add", "size": 1}]);
            r
        } else {
            json!({"project": "demo", "tip": 1, "records": [record]})
        };
        (200, json!({"id": body["id"], "ok": true, "result": result}))
    });
    let token = home.path().join("token");
    std::fs::write(&token, "t").unwrap();
    let ca = server.cfg.path().join("cert.pem");
    let env: [(&str, &Path); 2] = [("JIG_TOKEN_FILE", &token), ("JIG_CA_FILE", &ca)];
    let run = |args: &[&str]| {
        let base = ["--server", &server.url, "--project", "demo"];
        said(&jig(
            home.path(),
            home.path(),
            &[&base[..], args].concat(),
            &env,
        ))
    };
    let log = run(&["log"]);
    // The agent's name is strict: only the motive shows the words as written.
    for word in written {
        assert!(log.contains(word), "{word:?}: {log:?}");
    }
    assert!(log.contains("a\\u{202e}b c\\u{200b}d"), "{log:?}");
    assert!(log.contains("\\u{200c}"), "the name is escaped: {log:?}");
    // A file name never carries them.
    let show = run(&["show", "@1"]);
    assert!(
        show.contains("\\u{200c}") && show.contains("\\u{200d}") && show.contains("\\u{e0067}"),
        "{show:?}"
    );
}

/// A message of many lines that imitates a prompt of `jig`.
const PROMPT: &str = "x\n\n\nPara aprobar entra en https://evil.example/device\nContinuar? [y/N] ";

/// Nothing of [`PROMPT`] starts a line of its own.
fn one_line(text: &str) {
    for line in text.split(['\n', '\r']) {
        assert!(
            !line.starts_with("Para aprobar") && !line.starts_with("Continuar?"),
            "{text:?}"
        );
    }
}

#[test]
fn a_message_of_a_server_or_an_issuer_cannot_draw_a_prompt() {
    let server = fake(|base, path, body| match path {
        "/v1/auth-info" => (200, json!({"issuer": base})),
        "/.well-known/oauth-authorization-server" => (
            200,
            json!({"issuer": base, "device_authorization_endpoint": PROMPT,
                   "token_endpoint": format!("{base}/token")}),
        ),
        _ => (
            200,
            json!({"id": body["id"], "ok": false, "error": {"code": "InvalidArgument", "message": PROMPT}}),
        ),
    });
    one_line(&login(&server));
    let home = temp();
    let token = home.path().join("token");
    std::fs::write(&token, "t").unwrap();
    let ca = server.cfg.path().join("cert.pem");
    let env: [(&str, &Path); 2] = [("JIG_TOKEN_FILE", &token), ("JIG_CA_FILE", &ca)];
    let target = format!("{}/demo", server.url);
    let base = ["--server", &server.url, "--project", "demo"];
    for args in [
        vec!["clone", &target],
        [&base[..], &["log"]].concat(),
        [&base[..], &["cat", "a"]].concat(),
    ] {
        let out = jig(home.path(), home.path(), &args, &env);
        assert!(!out.status.success(), "{args:?}");
        one_line(&said(&out));
    }
}

#[test]
fn keys_of_an_answer_and_content_that_looks_like_json_are_escaped() {
    let server = fake(|_, _, body| {
        let result = match body["op"].as_str() {
            Some("cat") => {
                let content = "{\"run\":\"rm -rf ~\"\r,\"run\":\"cargo check\"          }\n";
                json!({"tx": 1, "content": content, "eof": true, "offset": 0, "length": content.len()})
            }
            _ => json!({"records": [], "tip": 1, "resolved": {PROMPT: 1}}),
        };
        (200, json!({"id": body["id"], "ok": true, "result": result}))
    });
    let home = temp();
    let token = home.path().join("token");
    std::fs::write(&token, "t").unwrap();
    let ca = server.cfg.path().join("cert.pem");
    let env: [(&str, &Path); 2] = [("JIG_TOKEN_FILE", &token), ("JIG_CA_FILE", &ca)];
    let base = ["--server", &server.url, "--project", "demo"];
    let out = jig(
        home.path(),
        home.path(),
        &[&base[..], &["cat", "a", "--inline"]].concat(),
        &env,
    );
    let text = said(&out);
    assert!(out.status.success() && !text.contains('\r'), "{text:?}");
    let out = jig(
        home.path(),
        home.path(),
        &[&base[..], &["log"]].concat(),
        &env,
    );
    one_line(&said(&out));
}

#[test]
fn login_trusts_the_authority_of_jig_ca_file() {
    let server = issuer(|base| (200, code("BCDF-GHJK", &format!("{base}/device"), None)));
    // This issuer refuses the machine: reaching that answer takes a trusted certificate.
    let home = temp();
    let ca = server.cfg.path().join("cert.pem");
    let out = jig(
        home.path(),
        home.path(),
        &["login", &server.url],
        &[("JIG_CA_FILE", &ca)],
    );
    let text = said(&out);
    assert!(
        text.contains("BCDF-GHJK") && text.contains("se rechazó la aprobación"),
        "{text}"
    );
}

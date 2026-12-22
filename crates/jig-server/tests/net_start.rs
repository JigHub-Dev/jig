//! The network section at start, with the real `jigd` binary: bad configurations stop it with a clear
//! message, a good one leaves the Unix socket exactly as it was, and with no configuration nothing listens.

mod common;

use std::io::Read;
use std::process::{Command, Stdio};

use common::Daemon;
use serde_json::json;

const JWKS: &str = r#"{"keys":[{"kty":"OKP","crv":"Ed25519","x":"11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo","kid":"k"}]}"#;

fn config(dir: &std::path::Path, net: &str) -> std::path::PathBuf {
    std::fs::write(dir.join("jwks.json"), JWKS).unwrap();
    let path = dir.join("net.toml");
    std::fs::write(
        &path,
        format!(
            "[net]\n{net}\n[auth.issuers.a]\niss = \"https://i.test\"\naudience = \"https://j.test\"\njwks = \"file://jwks.json\"\n"
        ),
    )
    .unwrap();
    path
}

/// Runs `jigd` with the configuration and returns its exit code and what it printed.
fn run_to_exit(net: &str) -> (Option<i32>, String) {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::Builder::new().prefix("h").tempdir().unwrap();
    let work = tempfile::Builder::new().prefix("w").tempdir().unwrap();
    let cfg = config(dir.path(), net);
    let mut child = Command::new(env!("CARGO_BIN_EXE_jigd"))
        .arg("--home")
        .arg(home.path())
        .arg("--work")
        .arg(work.path())
        .arg("--net-config")
        .arg(&cfg)
        .env("JIG_DIE_WITH_PID", std::process::id().to_string())
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let started = std::time::Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status.code();
        }
        if started.elapsed() > std::time::Duration::from_secs(5) {
            child.kill().unwrap();
            child.wait().unwrap();
            break None;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    let mut err = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut err)
        .unwrap();
    (status, err)
}

#[test]
fn n1_jigd_refuses_to_start_exposed_without_tls() {
    let (code, err) = run_to_exit("listen = \"0.0.0.0:0\"");
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("sin TLS") && err.contains("tls_cert"), "{err}");
    let (code, err) = run_to_exit("listen_http = \"0.0.0.0:0\"");
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("behind_proxy"), "{err}");
    // A certificate that is not there stops it too, before any client connects.
    let (code, err) =
        run_to_exit("listen = \"127.0.0.1:0\"\ntls_cert = \"nada.pem\"\ntls_key = \"nada.key\"");
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("nada.pem"), "{err}");
}

#[test]
fn n8_with_the_network_on_the_socket_answers_the_same() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(dir.path(), "listen = \"127.0.0.1:0\"");
    let d = Daemon::launch_with(&["--net-config", cfg.to_str().unwrap()]);
    assert_eq!(
        d.call("projects", json!({}))["result"]["projects"],
        json!([])
    );
    assert_eq!(
        d.call("ping", json!({}))["result"]["home"],
        d.home.path().to_str().unwrap()
    );
    let off = Daemon::launch();
    assert_eq!(off.call("projects", json!({}))["ok"], true);
}

//! A `jigd` that `jig` starts keeps nothing of its caller's open: whoever reads the caller's output
//! to the end gets there while the server lives on.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

fn jigd_path() -> PathBuf {
    let jig = PathBuf::from(env!("CARGO_BIN_EXE_jig"));
    let dir = jig.parent().unwrap().to_path_buf();
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let mut cmd = Command::new(cargo);
    cmd.args(["build", "-p", "jigd", "--bin", "jigd"])
        .current_dir(env!("CARGO_MANIFEST_DIR"));
    if dir.ends_with("release") {
        cmd.arg("--release");
    }
    assert!(cmd.status().unwrap().success(), "could not build jigd");
    dir.join("jigd")
}

fn kill_daemon(home: &Path) {
    let _ = Command::new("pkill")
        .args(["-f", &format!("jigd --home {}", home.display())])
        .status();
}

/// Descriptors 3 and 4 are copies of the pipes of the output, as a script's `3>&1` or a pipe of
/// another thread caught by a spawn (macOS has no atomic close-on-exec for pipes).
#[test]
fn a_server_started_by_jig_does_not_hold_the_callers_pipes() {
    let jigd = jigd_path();
    let home = tempfile::Builder::new().prefix("h").tempdir().unwrap();
    let work = tempfile::Builder::new().prefix("w").tempdir().unwrap();
    std::fs::write(work.path().join("a.txt"), "a\n").unwrap();
    let child = Command::new("sh")
        .args(["-c", "exec \"$0\" import . --project demo 3>&1 4>&2"])
        .arg(env!("CARGO_BIN_EXE_jig"))
        .current_dir(work.path())
        .env("JIG_HOME", home.path())
        .env("JIG_WORK", work.path())
        .env("JIG_JIGD", jigd)
        .env("JIG_DIE_WITH_PID", std::process::id().to_string())
        .env_remove("JIG_AGENT")
        .env_remove("JIG_NO_AUTOSTART")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (done, read) = mpsc::channel();
    std::thread::spawn(move || done.send(child.wait_with_output()));
    let out = read.recv_timeout(Duration::from_secs(60));
    let alive = jig_fs::connect_socket(&jig_fs::socket_path(home.path())).is_ok();
    kill_daemon(home.path());
    let out = out
        .expect("the output of `jig import` never ended: `jigd` holds it")
        .unwrap();
    assert!(
        out.status.success() && alive,
        "`jig import` failed or left no `jigd` running: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

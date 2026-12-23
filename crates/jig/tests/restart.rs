//! The client with a server that says it is stopping: it asks again with the same id.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

#[test]
fn a_stopping_server_is_asked_again_with_the_same_id() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().canonicalize().unwrap().join("home");
    std::fs::create_dir(&home).unwrap();
    let socket = jig_fs::socket_path(&home);
    if jig_fs::is_short_socket(&socket) {
        jig_fs::prepare_short_dir(&socket).unwrap();
    }
    let listener = UnixListener::bind(&socket).unwrap();
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let kept = Arc::clone(&seen);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let stream = stream.unwrap();
            let mut line = String::new();
            if BufReader::new(&stream).read_line(&mut line).unwrap_or(0) == 0 {
                continue;
            }
            let request: Value = serde_json::from_str(&line).unwrap();
            let mut seen = kept.lock().unwrap();
            seen.push(request.clone());
            let id = request["id"].clone();
            let reply = if seen.len() < 3 {
                json!({"id": id, "ok": false, "error": {"code": "Unavailable",
                    "message": "parando",
                    "details": {"reason": "shutting_down", "retry_after_s": 0}}})
            } else {
                json!({"id": id, "ok": true, "result": {"changes": [], "tip": 0}})
            };
            let _ = (&stream).write_all(format!("{reply}\n").as_bytes());
        }
    });
    let out = Command::new(env!("CARGO_BIN_EXE_jig"))
        .args(["log", "--project", "demo", "--json"])
        .current_dir(tmp.path())
        .env("JIG_HOME", &home)
        .env("JIG_NO_AUTOSTART", "1")
        .output()
        .unwrap();
    let _ = std::fs::remove_file(&socket);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let seen = seen.lock().unwrap();
    assert!(seen.len() >= 3);
    assert_eq!(seen[0]["id"], seen[1]["id"]);
    assert_eq!(seen[0]["id"], seen[2]["id"]);
}

#[test]
fn a_server_that_stays_stopping_for_seconds_is_waited_for() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().canonicalize().unwrap().join("home");
    std::fs::create_dir(&home).unwrap();
    let socket = jig_fs::socket_path(&home);
    if jig_fs::is_short_socket(&socket) {
        jig_fs::prepare_short_dir(&socket).unwrap();
    }
    let listener = UnixListener::bind(&socket).unwrap();
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let kept = Arc::clone(&seen);
    std::thread::spawn(move || {
        let mut first = None;
        for stream in listener.incoming() {
            let stream = stream.unwrap();
            let mut line = String::new();
            if BufReader::new(&stream).read_line(&mut line).unwrap_or(0) == 0 {
                continue;
            }
            let request: Value = serde_json::from_str(&line).unwrap();
            let mut seen = kept.lock().unwrap();
            seen.push(request.clone());
            let id = request["id"].clone();
            let since = *first.get_or_insert_with(Instant::now);
            let reply = if since.elapsed() < Duration::from_secs(6) {
                json!({"id": id, "ok": false, "error": {"code": "Unavailable",
                    "message": "parando",
                    "details": {"reason": "shutting_down", "retry_after_s": 1, "grace_s": 30}}})
            } else {
                json!({"id": id, "ok": true, "result": {"changes": [], "tip": 0}})
            };
            let _ = (&stream).write_all(format!("{reply}\n").as_bytes());
        }
    });
    let out = Command::new(env!("CARGO_BIN_EXE_jig"))
        .args(["log", "--project", "demo", "--json"])
        .current_dir(tmp.path())
        .env("JIG_HOME", &home)
        .env("JIG_NO_AUTOSTART", "1")
        .output()
        .unwrap();
    let _ = std::fs::remove_file(&socket);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let seen = seen.lock().unwrap();
    assert!(seen.len() >= 4, "{}", seen.len());
    assert!(seen.iter().all(|r| r["id"] == seen[0]["id"]));
}

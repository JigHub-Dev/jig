//! `jigd` and the open-file limit: the real `Too many open files` of the service (launchd gives it 256
//! descriptors and every connection cost two of them).
#![cfg(unix)]

mod common;

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use common::{Daemon, wait_until};
use serde_json::{Value, json};

/// A `jigd` started by a shell that first sets the limit of open files (`ulimit`), as launchd would.
struct Limited {
    home: tempfile::TempDir,
    _work: tempfile::TempDir,
    child: Child,
}

impl Limited {
    fn launch(ulimit: &str) -> Limited {
        let home = tempfile::Builder::new().prefix("h").tempdir().unwrap();
        let work = tempfile::Builder::new().prefix("w").tempdir().unwrap();
        let child = Command::new("sh")
            .arg("-c")
            .arg(format!("{ulimit}; exec \"$0\" \"$@\""))
            .arg(common::jigd())
            .arg("--home")
            .arg(home.path())
            .arg("--work")
            .arg(work.path())
            .env("JIG_DIE_WITH_PID", std::process::id().to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let d = Limited {
            home,
            _work: work,
            child,
        };
        let started = Instant::now();
        while d.ask("ping")["ok"] != true {
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "jigd did not start"
            );
            std::thread::sleep(Duration::from_millis(30));
        }
        d
    }

    fn socket(&self) -> PathBuf {
        self.home.path().join("jigd.sock")
    }

    /// One request on its own connection; `Null` while the server is not there yet.
    fn ask(&self, op: &str) -> Value {
        let Ok(mut stream) = UnixStream::connect(self.socket()) else {
            return Value::Null;
        };
        stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
        let line = format!("{}\n", json!({"id": "t", "op": op, "args": {}}));
        if stream.write_all(line.as_bytes()).is_err() {
            return Value::Null;
        }
        let mut reply = String::new();
        if BufReader::new(stream).read_line(&mut reply).is_err() {
            return Value::Null;
        }
        serde_json::from_str(&reply).unwrap_or(Value::Null)
    }

    fn server(&self) -> Value {
        let h = self.ask("health");
        assert_eq!(h["ok"], true, "{h}");
        h["result"]["server"].clone()
    }
}

impl Drop for Limited {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Opens a connection, sends a ping and returns it with the first answer; the connection stays open.
fn held(socket: &PathBuf) -> (UnixStream, Value) {
    let mut stream = UnixStream::connect(socket).unwrap();
    // A refused connection is already closed by the server: on macOS `set_read_timeout` then fails with
    // `EINVAL` and the write with `EPIPE`, yet the `Busy` answer is still waiting to be read.
    stream.set_read_timeout(Some(Duration::from_secs(10))).ok();
    stream
        .write_all(b"{\"id\":\"h\",\"op\":\"ping\",\"args\":{}}\n")
        .ok();
    let mut line = String::new();
    BufReader::new(&stream).read_line(&mut line).unwrap();
    let answer = serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line:?}"));
    (stream, answer)
}

#[test]
fn jigd_raises_its_soft_limit_of_open_files_when_it_starts() {
    // A soft limit of 128 with the hard one as the system has it: what a launchd service gets, only smaller.
    let d = Limited::launch("ulimit -S -n 128");
    let server = d.server();
    let soft = server["nofile_soft"]
        .as_u64()
        .expect("health tells the limit");
    assert!(soft > 128, "jigd left the limit at {soft}: {server}");
    assert!(server["open_files"].as_u64().unwrap() < soft, "{server}");
    // The cap on connections follows the limit but never exceeds what was configured.
    assert!(
        server["max_connections"].as_u64().unwrap() <= 256,
        "{server}"
    );
}

#[test]
fn a_connection_costs_one_descriptor_and_gives_it_back() {
    let d = Daemon::launch();
    let open = |d: &Daemon| {
        d.ok("health", json!({}))["server"]["open_files"]
            .as_u64()
            .unwrap()
    };
    // The server closes the connections of the start-up pings on its own time: count once it is still.
    let settled = |d: &Daemon| {
        let mut last = open(d);
        let mut same = 0;
        wait_until(Duration::from_secs(20), || {
            std::thread::sleep(Duration::from_millis(50));
            let now = open(d);
            same = if now == last { same + 1 } else { 0 };
            last = now;
            same >= 5
        });
        last
    };
    let before = settled(&d);
    let mut conns = Vec::new();
    for _ in 0..40 {
        let (stream, answer) = held(&d.socket());
        assert_eq!(answer["ok"], true, "{answer}");
        conns.push(stream);
    }
    let during = settled(&d);
    // The health request itself uses a connection too. With the old `try_clone` this was about 80 more.
    assert!(
        during >= before + 40 && during <= before + 46,
        "40 open connections moved the descriptors from {before} to {during}"
    );
    drop(conns);
    assert!(
        wait_until(Duration::from_secs(10), || open(&d) <= before + 3),
        "the descriptors did not come back: {} (was {before})",
        open(&d)
    );
}

#[test]
fn with_too_few_descriptors_extra_connections_are_refused_with_busy_and_jigd_recovers() {
    // Hard and soft limit both 64: jigd cannot raise it, so it has to keep inside it.
    let d = Limited::launch("ulimit -n 64");
    let mut kept = Vec::new();
    let (mut served, mut busy) = (0, 0);
    for _ in 0..90 {
        let (stream, answer) = held(&d.socket());
        if answer["ok"] == true {
            served += 1;
            kept.push(stream);
        } else {
            assert_eq!(
                answer["error"]["code"], "Busy",
                "refused for another reason: {answer}"
            );
            assert!(
                !answer.to_string().contains("Too many open files"),
                "the descriptors ran out: {answer}"
            );
            busy += 1;
        }
    }
    assert!(
        (1..=16).contains(&served),
        "{served} served with a limit of 64"
    );
    assert!(busy >= 70, "only {busy} refused");
    // Nothing broke: when the connections go, the server answers again.
    drop(kept);
    assert!(
        wait_until(Duration::from_secs(10), || d.ask("ping")["ok"] == true),
        "jigd did not recover"
    );
    let server = d.server();
    assert!(server["connections"].as_u64().unwrap() <= 16, "{server}");
}

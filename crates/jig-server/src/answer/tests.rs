//! Over a real socket: a caller that keeps taking a piece of a bundle gets all of it however long
//! that takes, one that stalls is cut, and full places keep nothing else waiting.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;

use super::PIECES;
use crate::server::Server;

/// Bytes that do not compress, so that a piece is as big as it says.
fn noise(len: usize) -> Vec<u8> {
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

pub(crate) fn ask(stream: &mut UnixStream, op: &str, args: Value) {
    let line = format!("{}\n", json!({"id": "q", "op": op, "args": args}));
    stream.write_all(line.as_bytes()).unwrap();
}

pub(crate) struct Fx {
    pub(crate) server: Arc<Server>,
    pub(crate) socket: PathBuf,
    _home: TempDir,
    _work: TempDir,
}

impl Fx {
    /// A server with a project `p` of `len` bytes that do not compress, its bundle already built.
    fn start(len: usize, window: Duration) -> Fx {
        let fx = Fx::start_unbuilt(len, window);
        fx.ok("git_bundle", json!({"project": "p"}));
        fx
    }

    /// The same with no mirror and no bundle yet.
    pub(crate) fn start_unbuilt(len: usize, window: Duration) -> Fx {
        let home = tempfile::Builder::new().prefix("h").tempdir().unwrap();
        let work = tempfile::Builder::new().prefix("w").tempdir().unwrap();
        let source = tempfile::tempdir().unwrap();
        std::fs::write(source.path().join("big.bin"), noise(len)).unwrap();
        let server = Arc::new(Server::open(home.path(), work.path()).unwrap());
        let ms = window.as_millis() as u64;
        server.send_window_ms.store(ms, Ordering::SeqCst);
        let socket = work.path().join("s");
        let listener = UnixListener::bind(&socket).unwrap();
        let serving = Arc::clone(&server);
        std::thread::spawn(move || serving.serve(listener));
        let fx = Fx {
            server,
            socket,
            _home: home,
            _work: work,
        };
        fx.ok("import", json!({"project": "p", "dir": source.path()}));
        fx
    }

    fn call(&self, op: &str, args: Value) -> Value {
        let mut stream = UnixStream::connect(&self.socket).unwrap();
        ask(&mut stream, op, args);
        let mut reply = String::new();
        BufReader::new(stream).read_line(&mut reply).unwrap();
        serde_json::from_str(&reply).unwrap()
    }

    pub(crate) fn ok(&self, op: &str, args: Value) -> Value {
        let reply = self.call(op, args);
        assert_eq!(reply["ok"], true, "{op}: {}", reply["error"]);
        reply["result"].clone()
    }

    /// A caller that asked for a piece and has the first byte of it: it holds a place.
    fn reader(&self) -> UnixStream {
        let mut stream = UnixStream::connect(&self.socket).unwrap();
        ask(&mut stream, "git_bundle", json!({"project": "p"}));
        stream.read_exact(&mut [0]).unwrap();
        stream
    }
}

impl Drop for Fx {
    fn drop(&mut self) {
        self.server.shutdown();
    }
}

/// Takes `each` bytes every 100 ms until the answer ends; whether all of it came.
fn drip(mut stream: UnixStream, each: usize) -> bool {
    let mut piece = vec![0; each];
    let mut last = 0;
    loop {
        match stream.read(&mut piece) {
            Ok(0) | Err(_) => return last == b'\n',
            Ok(n) => last = piece[n - 1],
        }
        if last == b'\n' {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_slow_reader_gets_all_of_a_piece_however_long_it_takes() {
    // Some 2.8 MB of answer at under 100 KB/s: many windows.
    let fx = Fx::start(2 << 20, Duration::from_secs(2));
    let started = Instant::now();
    assert!(drip(fx.reader(), 10_000), "cut while it was moving");
    assert!(started.elapsed() > Duration::from_secs(20));
}

#[test]
fn a_reader_that_stalls_or_barely_moves_is_cut() {
    let fx = Fx::start(2 << 20, Duration::from_secs(1));
    let still = fx.reader();
    let trickling = fx.reader();
    let started = Instant::now();
    // 2 KB a second, under the 16 KiB of a window.
    while started.elapsed() < Duration::from_secs(5) {
        let _ = (&trickling).read(&mut [0; 200]);
        std::thread::sleep(Duration::from_millis(100));
    }
    for stream in [still, trickling] {
        assert!(!drip(stream, 1 << 20), "the whole answer arrived");
    }
}

#[test]
fn full_places_are_said_and_keep_nothing_else_waiting() {
    let fx = Fx::start(5 << 20, Duration::from_secs(120));
    let folder = fx.ok("start", json!({"project": "p", "task": "t", "agent": "a"}));
    let held: Vec<UnixStream> = (0..PIECES).map(|_| fx.reader()).collect();
    let refused = fx.call("git_bundle", json!({"project": "p"}));
    assert_eq!(refused["error"]["details"]["reason"], "bundle_busy");

    let started = Instant::now();
    let path = Path::new(folder["path"].as_str().unwrap());
    std::fs::write(path.join("small.txt"), "small\n").unwrap();
    let land = json!({"folder": folder["folder"], "agent": "a", "motive": "m"});
    fx.ok("land", land);
    fx.ok("sync", json!({"folder": folder["folder"], "agent": "a"}));
    fx.ok("git_mirror", json!({"project": "p"}));
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
    drop(held);
    // The places of callers that left are free again.
    let started = Instant::now();
    while fx.call("git_bundle", json!({"project": "p"}))["ok"] != true {
        assert!(started.elapsed() < Duration::from_secs(10), "never freed");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn serving_one_server_leaves_another_able_to_reopen() {
    let _served = Fx::start_unbuilt(16, Duration::from_secs(60));
    let dirs = [(); 3].map(|()| tempfile::tempdir().unwrap());
    let [home, work, source] = &dirs;
    std::fs::write(source.path().join("a.txt"), "uno\n").unwrap();
    let open = || Server::open(home.path(), work.path()).unwrap();
    let call = |server: &Server, op: &str, args: Value| {
        let line = json!({"id": op, "op": op, "args": args}).to_string();
        let reply = server.handle_line(line.as_bytes());
        assert_eq!(reply["ok"], true, "{reply}");
    };
    let server = open();
    let args = json!({"project": "p", "dir": source.path()});
    call(&server, "import", args);
    drop(server);
    let args = json!({"project": "p", "task": "t", "agent": "a"});
    call(&open(), "start", args);
}

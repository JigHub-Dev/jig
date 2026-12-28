//! Shared helpers: a real `jigd` process, a raw protocol client and a synthetic project.
#![allow(dead_code)]

use jig_fs::os::UnixStream;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;

/// `jigd` of this run: its crate is another one, so it is built once and found next to the tests.
pub fn jigd() -> &'static Path {
    static JIGD: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    JIGD.get_or_init(|| {
        // The test sits under `deps` or `build`, depending on cargo's layout.
        let exe = std::env::current_exe().unwrap();
        let dir = exe
            .ancestors()
            .find(|p| p.ends_with("deps") || p.ends_with("build"))
            .and_then(Path::parent)
            .unwrap();
        let jigd = dir.join("jigd");
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let mut build = Command::new(cargo);
        build
            .args(["build", "-p", "jigd", "--bin", "jigd"])
            .current_dir(env!("CARGO_MANIFEST_DIR"));
        if dir.ends_with("release") {
            build.arg("--release");
        }
        assert!(build.status().unwrap().success(), "could not build jigd");
        assert!(jigd.is_file(), "jigd not found at {}", jigd.display());
        jigd
    })
}

/// A running `jigd` with its own temporary home and folders root.
pub struct Daemon {
    pub home: TempDir,
    pub work: TempDir,
    extra_args: Vec<String>,
    /// Environment variables of the server process (fault injection in the crash tests).
    extra_env: Vec<(String, String)>,
    child: Option<Child>,
    /// Where the server's log is added, when a test reads it.
    pub log: Option<PathBuf>,
}

impl Daemon {
    pub fn launch() -> Daemon {
        Daemon::launch_with(&[])
    }

    /// Starts `jigd` with extra command-line arguments (tuning flags).
    pub fn launch_with(extra_args: &[&str]) -> Daemon {
        let mut d = Daemon {
            home: tempfile::Builder::new().prefix("h").tempdir().unwrap(),
            work: tempfile::Builder::new().prefix("w").tempdir().unwrap(),
            extra_args: extra_args.iter().map(|a| a.to_string()).collect(),
            extra_env: Vec::new(),
            child: None,
            log: None,
        };
        d.spawn();
        d
    }

    /// Starts `jigd` with extra arguments and environment variables.
    pub fn launch_with_env(extra_args: &[&str], env: &[(&str, &str)]) -> Daemon {
        let mut d = Daemon {
            home: tempfile::Builder::new().prefix("h").tempdir().unwrap(),
            work: tempfile::Builder::new().prefix("w").tempdir().unwrap(),
            extra_args: extra_args.iter().map(|a| a.to_string()).collect(),
            extra_env: env
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            child: None,
            log: None,
        };
        d.spawn();
        d
    }

    /// Adds a variable to the environment of the next start.
    pub fn set_env(&mut self, name: &str, value: &str) {
        self.extra_env.push((name.to_string(), value.to_string()));
    }

    /// Forgets the extra environment: the next start has no injected faults.
    pub fn clear_env(&mut self) {
        self.extra_env.clear();
    }

    /// Whether the server process has ended on its own (a crash point fired).
    pub fn has_exited(&mut self) -> bool {
        self.exit_status().is_some()
    }

    /// The process id of the running `jigd`.
    pub fn pid(&self) -> u32 {
        self.child.as_ref().expect("jigd is running").id()
    }

    fn spawn(&mut self) {
        let child = Command::new(jigd())
            .arg("--home")
            .arg(self.home.path())
            .arg("--work")
            .arg(self.work.path())
            .args(&self.extra_args)
            .envs(self.extra_env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .env("JIG_TEST_SECRET", "hunter2")
            .env("JIG_DIE_WITH_PID", std::process::id().to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            // `JIG_TEST_STDERR=1` shows what the server printed (a crash, a panic).
            .stderr(match &self.log {
                Some(file) => Stdio::from(
                    std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(file)
                        .unwrap(),
                ),
                None if std::env::var_os("JIG_TEST_STDERR").is_some() => Stdio::inherit(),
                None => Stdio::null(),
            })
            .spawn()
            .unwrap();
        self.child = Some(child);
        // A connection that is accepted is not an answer: right after a `kill -9` a connect can
        // succeed (or be refused) a few milliseconds before the new server listens, so wait for a
        // real reply to `ping`.
        let started = Instant::now();
        while !self.answers_ping() {
            assert!(
                started.elapsed() < Duration::from_secs(120),
                "jigd did not start"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn answers_ping(&self) -> bool {
        let Ok(mut stream) = UnixStream::connect(self.socket()) else {
            return false;
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
        if stream
            .write_all(b"{\"id\":\"ping\",\"op\":\"ping\"}\n")
            .is_err()
        {
            return false;
        }
        let mut reply = String::new();
        BufReader::new(stream).read_line(&mut reply).is_ok() && reply.contains("\"ok\":true")
    }

    /// Starts the server again on the same home (after [`Daemon::stop`]).
    pub fn restart(&mut self) {
        self.spawn();
    }

    /// `kill -9` and start again on the same home.
    pub fn crash_and_restart(&mut self) {
        self.stop();
        self.spawn();
    }

    pub fn stop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    /// How the server ended, when it already has (`None` while it runs).
    pub fn exit_status(&mut self) -> Option<std::process::ExitStatus> {
        self.child
            .as_mut()
            .and_then(|c| c.try_wait().ok().flatten())
    }

    pub fn socket(&self) -> PathBuf {
        self.home.path().join("jigd.sock")
    }

    pub fn call_with_id(&self, id: &str, op: &str, args: Value) -> Value {
        let line = format!("{}\n", json!({"id": id, "op": op, "args": args}));
        // Under a machine loaded far beyond its cores the server can close a connection before it
        // answers (the real client says "se puede reintentar"). The request keeps its id, so asking
        // again is what a client does; only an empty reply is retried, never an error answer.
        let mut last = String::new();
        for attempt in 0..6 {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(250 * attempt));
            }
            let Ok(mut stream) = UnixStream::connect(self.socket()) else {
                continue;
            };
            if stream.write_all(line.as_bytes()).is_err() {
                continue;
            }
            let mut reply = String::new();
            let read = BufReader::new(stream).read_line(&mut reply);
            if read.is_ok() && !reply.trim().is_empty() {
                return serde_json::from_str(&reply).unwrap();
            }
            last = format!("{read:?} {reply:?}");
        }
        panic!("jigd did not answer {op} after 6 attempts: {last}");
    }

    pub fn call(&self, op: &str, args: Value) -> Value {
        self.call_with_id(&unique_id(), op, args)
    }

    /// The `result` of a request that must succeed.
    pub fn ok(&self, op: &str, args: Value) -> Value {
        let r = self.call(op, args);
        assert_eq!(r["ok"], true, "{op} failed: {r}");
        r["result"].clone()
    }

    /// The `error` of a request that must fail.
    pub fn err(&self, op: &str, args: Value) -> Value {
        let r = self.call(op, args);
        assert_eq!(r["ok"], false, "{op} should have failed: {r}");
        r["error"].clone()
    }

    pub fn import(&self, name: &str, dir: &Path, template: bool) -> Value {
        self.ok(
            "import",
            json!({"project": name, "dir": dir, "template": template}),
        )
    }

    /// Starts a task and returns `(folder id, folder path)`.
    pub fn start(&self, project: &str, task: &str, agent: &str) -> (String, PathBuf) {
        let r = self.ok(
            "start",
            json!({"project": project, "task": task, "agent": agent}),
        );
        (
            r["folder"].as_str().unwrap().to_string(),
            PathBuf::from(r["path"].as_str().unwrap()),
        )
    }

    pub fn tip(&self, project: &str) -> u64 {
        self.ok("log", json!({"project": project}))["tip"]
            .as_u64()
            .unwrap()
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn unique_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    format!(
        "test-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    )
}

/// Writes a synthetic project of 40 files plus `extra` (path, content) pairs; returns its directory.
pub fn synthetic_project(extra: &[(&str, &str)]) -> TempDir {
    let dir = tempfile::Builder::new().prefix("p").tempdir().unwrap();
    for m in 0..8 {
        for f in 0..4 {
            write(
                dir.path(),
                &format!("src/mod{m}/file{f}.rs"),
                &format!("// module {m} file {f}\nfn f{f}() {{}}\n"),
            );
        }
    }
    write(dir.path(), "README.md", "# Synthetic\n");
    write(dir.path(), ".gitignore", ".env\ntarget/\n");
    write(dir.path(), "tools/run.sh", "#!/bin/sh\necho run\n");
    jig_fs::os::set_mode(&dir.path().join("tools/run.sh"), 0o755).unwrap();
    for (path, content) in extra {
        write(dir.path(), path, content);
    }
    dir
}

pub fn write(root: &Path, rel: &str, content: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, content).unwrap();
}

pub fn read(root: &Path, rel: &str) -> String {
    std::fs::read_to_string(root.join(rel)).unwrap()
}

/// Recursively lists `(relative path, content)` of regular files, skipping `.jig` and `.ignore`.
pub fn tree(root: &Path) -> Vec<(String, Vec<u8>)> {
    // What jig generated in a working folder (the agent kit) is listed here and is not part of the tree.
    let generated: Vec<String> = std::fs::read_to_string(root.join(".jig/generated-ignore"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect();
    let is_generated = |rel: &str| {
        generated.iter().any(|g| {
            g == rel
                || g.strip_suffix('/')
                    .is_some_and(|d| rel == d || rel.starts_with(&format!("{d}/")))
        })
    };
    fn walk(
        root: &Path,
        dir: &Path,
        out: &mut Vec<(String, Vec<u8>)>,
        skip: &dyn Fn(&str) -> bool,
    ) {
        for e in std::fs::read_dir(dir).unwrap() {
            let e = e.unwrap();
            let p = e.path();
            let rel = p.strip_prefix(root).unwrap().to_string_lossy().into_owned();
            if rel == ".jig" || rel == ".ignore" || skip(&rel) {
                continue;
            }
            if e.file_type().unwrap().is_dir() {
                walk(root, &p, out, skip);
            } else {
                out.push((rel, std::fs::read(&p).unwrap()));
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out, &is_generated);
    out.sort();
    out
}

/// Sends one request line on a fresh connection and returns without waiting for the answer.
pub fn send_and_forget(socket: &Path, id: &str, op: &str, args: Value) -> UnixStream {
    let mut stream = UnixStream::connect(socket).unwrap();
    let line = format!("{}\n", json!({"id": id, "op": op, "args": args}));
    stream.write_all(line.as_bytes()).unwrap();
    stream
}

/// Whether process `pid` exists.
pub fn alive(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Waits up to `limit` for `condition`.
pub fn wait_until(limit: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let started = Instant::now();
    while started.elapsed() < limit {
        if condition() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    condition()
}

/// Somebody else's change enters now, so the next `land` to lead a batch expects company and waits
/// its window: a lone `land` does not. It moves the trunk by one.
pub fn warm_up(d: &Daemon) {
    let (folder, path) = d.start("demo", "antes", "otro-agente");
    write(&path, "warm/up.txt", "x\n");
    d.ok(
        "land",
        serde_json::json!({"folder": folder, "motive": "antes"}),
    );
}

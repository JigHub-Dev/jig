//! A real `jigd` process that can be killed with `SIGKILL` and started again on the same home.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::json;

use crate::bins::bins;
use crate::rpc::Rpc;

/// How long a freshly started `jigd` may take to answer `ping` (recovery included).
const READY_LIMIT: Duration = Duration::from_secs(60);

/// A running `jigd`; it is killed when dropped.
#[derive(Debug)]
pub struct Daemon {
    home: PathBuf,
    work: PathBuf,
    isolated_home: Option<PathBuf>,
    log: PathBuf,
    child: Option<Child>,
    starts: usize,
}

impl Daemon {
    /// Starts `jigd --home home --work work` and waits until it answers.
    ///
    /// `isolated_home` replaces `HOME` for the server; `log` receives its standard error.
    pub fn start(home: &Path, work: &Path, isolated_home: Option<&Path>, log: &Path) -> Daemon {
        let mut d = Daemon {
            home: home.to_path_buf(),
            work: work.to_path_buf(),
            isolated_home: isolated_home.map(Path::to_path_buf),
            log: log.to_path_buf(),
            child: None,
            starts: 0,
        };
        d.restart();
        d
    }

    /// The raw protocol client for this server.
    pub fn rpc(&self) -> Rpc {
        Rpc::new(&self.home)
    }

    /// The jig home.
    pub fn home(&self) -> &Path {
        &self.home
    }

    /// How many times the server has been started (the first start included).
    pub fn starts(&self) -> usize {
        self.starts
    }

    /// Starts the server (it must be stopped) and waits until it answers `ping`.
    pub fn restart(&mut self) {
        assert!(self.child.is_none(), "jigd is already running");
        let log = File::options()
            .create(true)
            .append(true)
            .open(&self.log)
            .expect("open jigd log");
        let mut cmd = Command::new(&bins().jigd);
        cmd.arg("--home")
            .arg(&self.home)
            .arg("--work")
            .arg(&self.work)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log)
            .env("JIG_DIE_WITH_PID", std::process::id().to_string());
        if let Some(home) = &self.isolated_home {
            cmd.env("HOME", home);
        }
        self.child = Some(cmd.spawn().expect("could not spawn jigd"));
        self.starts += 1;
        let started = Instant::now();
        let rpc = self.rpc();
        loop {
            if let Some(child) = self.child.as_mut()
                && let Ok(Some(status)) = child.try_wait()
            {
                panic!("jigd exited with {status}: {}", self.stderr_text());
            }
            if rpc
                .call("ready", "ping", json!({}))
                .is_ok_and(|r| r["ok"] == true)
            {
                return;
            }
            assert!(
                started.elapsed() < READY_LIMIT,
                "jigd did not answer within {READY_LIMIT:?}: {}",
                self.stderr_text()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The process id of the running server.
    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }

    /// Accumulated CPU time (user + system, seconds) and resident memory (MiB) of the running
    /// server, from `ps` (CPU time has a resolution of 10 ms).
    pub fn usage(&self) -> Option<(f64, f64)> {
        let pid = self.pid()?;
        let out = Command::new("ps")
            .args(["-o", "rss=,time=", "-p", &pid.to_string()])
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        let mut parts = text.split_whitespace();
        let rss_kb: f64 = parts.next()?.parse().ok()?;
        let time = parts.next()?;
        // `[[h:]m:]s.cc`
        let secs = time.split(':').try_fold(0.0, |acc, part| {
            part.parse::<f64>().ok().map(|v| acc * 60.0 + v)
        })?;
        Some((secs, rss_kb / 1024.0))
    }

    /// `kill -9` and wait until the process is gone (its locks are released).
    pub fn kill9(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    /// `kill -9` followed by a restart on the same home.
    pub fn crash_and_restart(&mut self) {
        self.kill9();
        self.restart();
    }

    /// What the server wrote to its standard error so far.
    pub fn stderr_text(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.kill9();
    }
}

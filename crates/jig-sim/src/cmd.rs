//! Running real `jig` client processes, with a global cap on how many run at once.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::bins::bins;

/// The most `jig` processes alive at the same time in this test process.
pub const MAX_PROCS: usize = 50;
/// A `jig` that runs longer than this is killed and reported as a failure.
const DEFAULT_LIMIT: Duration = Duration::from_secs(900);

struct Semaphore {
    free: Mutex<usize>,
    cv: Condvar,
}

fn semaphore() -> &'static Semaphore {
    static SEM: OnceLock<Semaphore> = OnceLock::new();
    SEM.get_or_init(|| Semaphore {
        free: Mutex::new(MAX_PROCS),
        cv: Condvar::new(),
    })
}

struct Permit;

impl Permit {
    fn acquire() -> Permit {
        let s = semaphore();
        let mut free = s.free.lock().unwrap_or_else(|e| e.into_inner());
        while *free == 0 {
            free = s.cv.wait(free).unwrap_or_else(|e| e.into_inner());
        }
        *free -= 1;
        Permit
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        let s = semaphore();
        *s.free.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        s.cv.notify_one();
    }
}

/// The result of one `jig` invocation.
#[derive(Debug, Clone)]
pub struct Out {
    /// Exit code (`-1` when killed by a signal or by the time limit).
    pub code: i32,
    /// Standard output.
    pub stdout: String,
    /// Standard error.
    pub stderr: String,
    /// Wall-clock time of the process.
    pub elapsed: Duration,
}

impl Out {
    /// The protocol object printed by `--json` (`Null` when stdout holds none).
    pub fn json(&self) -> Value {
        self.stdout
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .and_then(|l| serde_json::from_str(l).ok())
            .unwrap_or(Value::Null)
    }

    /// The `result` object of a successful `--json` call.
    pub fn result(&self) -> Value {
        self.json()["result"].clone()
    }

    /// The `error.code` of a failed `--json` call, if any.
    pub fn error_code(&self) -> Option<String> {
        self.json()["error"]["code"].as_str().map(str::to_string)
    }
}

/// How to launch `jig` for one agent.
#[derive(Debug, Clone)]
pub struct Jig {
    home: PathBuf,
    /// Replaces `HOME` for the client, so nothing it does can reach the real home directory.
    isolated_home: Option<PathBuf>,
    agent: String,
}

impl Jig {
    /// A launcher for the jig home `home`; `isolated_home` replaces `HOME` when given.
    pub fn new(home: &Path, isolated_home: Option<&Path>) -> Jig {
        Jig {
            home: home.to_path_buf(),
            isolated_home: isolated_home.map(Path::to_path_buf),
            agent: "agent".into(),
        }
    }

    /// The same launcher acting as `agent` (the `--agent` of `jig start`).
    pub fn as_agent(&self, agent: &str) -> Jig {
        Jig {
            agent: agent.to_string(),
            ..self.clone()
        }
    }

    /// The agent name this launcher passes to `jig start`.
    pub fn agent(&self) -> &str {
        &self.agent
    }

    /// Runs `jig <args>` in `cwd`.
    pub fn run(&self, cwd: &Path, args: &[&str]) -> Out {
        self.run_with_limit(cwd, args, DEFAULT_LIMIT)
    }

    /// Runs `jig <args>` in `cwd` and kills it if it takes longer than `limit`.
    pub fn run_with_limit(&self, cwd: &Path, args: &[&str], limit: Duration) -> Out {
        let _permit = Permit::acquire();
        let mut cmd = Command::new(&bins().jig);
        cmd.args(args)
            .current_dir(cwd)
            .env("JIG_HOME", &self.home)
            .env("JIG_JIGD", &bins().jigd)
            .env("JIG_DIE_WITH_PID", std::process::id().to_string())
            .env("JIG_AGENT", &self.agent)
            .env("JIG_NO_AUTOSTART", "1")
            .env_remove("JIG_MODEL")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(home) = &self.isolated_home {
            cmd.env("HOME", home);
        }
        let started = Instant::now();
        let child = cmd.spawn().expect("could not spawn jig");
        let pid = child.id();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(child.wait_with_output());
        });
        let output = match rx.recv_timeout(limit) {
            Ok(Ok(o)) => o,
            Ok(Err(e)) => panic!("jig failed to run: {e}"),
            Err(_) => {
                let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
                let _ = rx.recv();
                return Out {
                    code: -1,
                    stdout: String::new(),
                    stderr: format!("jig {args:?} exceeded {limit:?} and was killed"),
                    elapsed: started.elapsed(),
                };
            }
        };
        Out {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            elapsed: started.elapsed(),
        }
    }
}

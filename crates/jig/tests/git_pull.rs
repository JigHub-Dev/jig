//! `jig git pull` and `jig git mirror` against local bare repositories in temporary directories:
//! real `jig`, `jigd` and `git` processes; skipped (with a notice) when `git` is not installed.
//! Nothing here reaches the network or a repository outside the temporary directories.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Once;

use serde_json::Value;
use tempfile::TempDir;

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

fn out_of(o: std::process::Output) -> Out {
    Out {
        code: o.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
    }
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

/// The environment variables that make `git` ignore this machine's configuration.
fn isolate(cmd: &mut Command, author: &str) {
    cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", author)
        .env("GIT_AUTHOR_EMAIL", "ana@example.com")
        .env("GIT_COMMITTER_NAME", "Ana")
        .env("GIT_COMMITTER_EMAIL", "ana@example.com");
}

struct Env {
    home: TempDir,
    work: TempDir,
    scratch: TempDir,
}

impl Env {
    /// An environment, a bare "remote" with one commit, a clone of it, and project `p` imported
    /// from it; `None` without `git`.
    fn new() -> Option<Env> {
        if !Command::new("git")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
        {
            eprintln!("AVISO: git no está instalado; se salta la prueba de git pull");
            return None;
        }
        let env = Env {
            home: tempfile::Builder::new().prefix("h").tempdir().unwrap(),
            work: tempfile::Builder::new().prefix("w").tempdir().unwrap(),
            scratch: tempfile::Builder::new().prefix("s").tempdir().unwrap(),
        };
        let root = env.scratch.path();
        env.git(root, &["init", "-q", "--bare", "-b", "main", "remote.git"]);
        env.git(root, &["clone", "-q", "remote.git", "clone"]);
        env.git(&env.clone_dir(), &["checkout", "-q", "-B", "main"]);
        env.commit("a.txt", "uno\n", "primera", "Ana");
        env.ok(&[
            "git",
            "import",
            "--history",
            &env.remote(),
            "--project",
            "p",
        ]);
        Some(env)
    }

    fn remote(&self) -> String {
        self.scratch.path().join("remote.git").display().to_string()
    }

    fn clone_dir(&self) -> PathBuf {
        self.scratch.path().join("clone")
    }

    fn git_as(&self, cwd: &Path, author: &str, args: &[&str]) -> String {
        let mut cmd = Command::new("git");
        cmd.args(args).current_dir(cwd);
        isolate(&mut cmd, author);
        let o = out_of(cmd.output().unwrap());
        assert_eq!(o.code, 0, "git {args:?}: {}{}", o.stdout, o.stderr);
        o.stdout.trim().to_string()
    }

    fn git(&self, cwd: &Path, args: &[&str]) -> String {
        self.git_as(cwd, "Ana", args)
    }

    /// One commit in the clone, pushed to the remote.
    fn commit(&self, file: &str, content: &str, message: &str, author: &str) {
        let clone = self.clone_dir();
        std::fs::write(clone.join(file), content).unwrap();
        self.git(&clone, &["add", "-A"]);
        self.git_as(&clone, author, &["commit", "-q", "-m", message]);
        self.git(&clone, &["push", "-q", "origin", "main"]);
    }

    fn remote_head(&self) -> String {
        self.git(Path::new(&self.remote()), &["rev-parse", "main"])
    }

    fn jig_in(&self, cwd: &Path, args: &[&str]) -> Out {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_jig"));
        cmd.args(args)
            .current_dir(cwd)
            .env("JIG_HOME", self.home.path())
            .env("JIG_WORK", self.work.path())
            .env("JIG_JIGD", jigd_path())
            .env("JIG_DIE_WITH_PID", std::process::id().to_string())
            .env("JIG_AGENT", "prueba");
        isolate(&mut cmd, "Ana");
        out_of(cmd.output().unwrap())
    }

    fn jig(&self, args: &[&str]) -> Out {
        self.jig_in(self.scratch.path(), args)
    }

    fn ok(&self, args: &[&str]) -> Out {
        let o = self.jig(args);
        assert_eq!(o.code, 0, "jig {args:?}: {}{}", o.stdout, o.stderr);
        o
    }

    fn json(&self, args: &[&str]) -> Value {
        let mut all = vec!["--json"];
        all.extend_from_slice(args);
        let v: Value = serde_json::from_str(&self.ok(&all).stdout).unwrap();
        v["result"].clone()
    }

    /// The changes of `p`, newest first.
    fn log(&self) -> Vec<Value> {
        self.json(&["--project", "p", "log", "-n", "20"])["records"]
            .as_array()
            .unwrap()
            .clone()
    }

    fn pull(&self) -> Out {
        self.jig(&["--project", "p", "git", "pull", &self.remote()])
    }

    /// One change made and landed in jig.
    fn land(&self, file: &str, content: &str) {
        let started = self.ok(&["--project", "p", "start", file]);
        let folder = PathBuf::from(started.stdout.lines().next().unwrap().trim());
        std::fs::write(folder.join(file), content).unwrap();
        for args in [["land", "cambio en jig"].as_slice(), &["release"]] {
            let o = self.jig_in(&folder, args);
            assert_eq!(o.code, 0, "jig {args:?}: {}{}", o.stdout, o.stderr);
        }
    }

    /// What `jig git mirror set <remote> --when land` leaves behind: a test has no terminal to
    /// answer the question it asks.
    fn mirror_on(&self) {
        let remote = std::fs::canonicalize(self.remote())
            .unwrap()
            .display()
            .to_string();
        let dir = self.home.path().join("mirror-push");
        std::fs::create_dir_all(&dir).unwrap();
        self.git(&dir, &["init", "-q", "--bare", "-b", "main", "p.git"]);
        self.git(
            &dir.join("p.git"),
            &["remote", "add", "jig-mirror", &remote],
        );
        let setting = serde_json::json!({"remote": remote, "target": remote, "branch": "main", "when": "land"});
        std::fs::write(dir.join("p.json"), setting.to_string()).unwrap();
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let Ok(mut s) = UnixStream::connect(self.home.path().join("jigd.sock")) else {
            return;
        };
        if s.write_all(b"{\"id\":\"ping\",\"op\":\"ping\",\"args\":{}}\n")
            .is_err()
        {
            return;
        }
        let mut line = String::new();
        if BufReader::new(s).read_line(&mut line).is_ok()
            && let Ok(v) = serde_json::from_str::<Value>(&line)
            && let Some(pid) = v["result"]["pid"].as_u64()
        {
            let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
        }
    }
}

#[test]
fn pull_brings_only_the_new_commits_with_their_authors_and_messages() {
    let Some(env) = Env::new() else { return };
    env.commit("b.txt", "b\n", "segunda", "Berta");
    env.commit("a.txt", "dos\n", "tercera\n\ncon cuerpo", "Carla");

    let listed = env.json(&["--project", "p", "git", "pull", &env.remote(), "--dry-run"]);
    assert_eq!(listed["commits"], 2, "{listed}");
    assert_eq!(listed["would_enter"][0]["subject"], "segunda");
    assert_eq!(env.log().len(), 1);

    let o = env.pull();
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    let log = env.log();
    assert_eq!(log.len(), 3);
    assert_eq!(log[0]["motive"], "tercera\n\ncon cuerpo");
    assert_eq!(log[0]["human"], "Carla");
    assert_eq!(log[1]["motive"], "segunda");
    assert_eq!(log[1]["human"], "Berta");

    let again = env.json(&["--project", "p", "git", "pull", &env.remote()]);
    assert_eq!(again["commits"], 0, "{again}");
    assert_eq!(env.log().len(), 3);
}

#[test]
fn pull_skips_what_came_from_jig() {
    let Some(env) = Env::new() else { return };
    env.land("j.txt", "de jig\n");
    env.mirror_on();
    env.ok(&["--project", "p", "git", "mirror", "run"]);

    let back = env.json(&["--project", "p", "git", "pull", &env.remote()]);
    assert_eq!(back["commits"], 0, "{back}");
    assert_eq!(env.log().len(), 2);

    env.git(&env.clone_dir(), &["pull", "-q", "--ff-only"]);
    env.commit("r.txt", "del remoto\n", "en el remoto", "Berta");
    let next = env.json(&["--project", "p", "git", "pull", &env.remote()]);
    assert_eq!(next["commits"], 1, "{next}");
    assert_eq!(env.log().len(), 3);
}

#[test]
fn diverged_histories_are_refused_and_the_trunk_is_unchanged() {
    let Some(env) = Env::new() else { return };
    env.commit("r.txt", "r\n", "solo en el remoto", "Berta");
    env.land("j.txt", "j\n");
    let before = env.log();

    let o = env.pull();
    assert_ne!(o.code, 0, "{}", o.stdout);
    let said = format!("{}{}", o.stdout, o.stderr);
    assert!(said.contains("divergieron"), "{said}");
    assert!(said.contains("solo en el remoto"), "{said}");
    assert!(said.contains("cambio en jig"), "{said}");
    // The refusal brought the mirror up to date, which only adds its commits to the records.
    let trunk = |mut log: Vec<Value>| {
        for r in &mut log {
            let r = r.as_object_mut().unwrap();
            r.remove("git_commit");
            r.remove("git_exported");
        }
        log
    };
    assert_eq!(trunk(env.log()), trunk(before));
}

#[test]
fn an_over_long_git_author_is_truncated_on_pull() {
    let Some(env) = Env::new() else { return };
    env.commit("l.txt", "l\n", "autor largo", &"ñ".repeat(300));
    let o = env.pull();
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    let human = env.log()[0]["human"].as_str().unwrap().to_string();
    assert_eq!(human.chars().count(), 128);
}

#[test]
fn the_mirror_is_off_by_default() {
    let Some(env) = Env::new() else { return };
    let head = env.remote_head();
    env.land("j.txt", "j\n");
    let status = env.json(&["--project", "p", "git", "mirror", "status"]);
    assert_eq!(status["enabled"], false, "{status}");
    let run = env.json(&["--project", "p", "git", "mirror", "run"]);
    assert_eq!(run["pushed"], false, "{run}");
    assert_eq!(env.remote_head(), head);
}

#[test]
fn setting_or_changing_the_mirror_is_refused_without_a_person_at_a_terminal() {
    let Some(env) = Env::new() else { return };
    let remote = env.remote();
    let args = ["--project", "p", "git", "mirror", "set", remote.as_str()];
    let refused = || {
        // A pipe is no terminal, and the command of `jig_in` carries an agent's name.
        let o = env.jig(&args);
        assert_eq!(o.code, 14, "{}{}", o.stdout, o.stderr);
        assert!(o.stderr.contains("lo decide una persona"), "{}", o.stderr);
    };
    refused();
    let status = env.json(&["--project", "p", "git", "mirror", "status"]);
    assert_eq!(status["enabled"], false, "{status}");

    env.mirror_on();
    let config = env.home.path().join("mirror-push/p.json");
    let before = std::fs::read(&config).unwrap();
    refused();
    assert_eq!(std::fs::read(&config).unwrap(), before);
    env.ok(&["--project", "p", "git", "mirror", "off"]);
    assert!(!config.exists());
}

#[test]
fn the_mirror_goes_on_after_a_pulled_merge_without_forcing() {
    let Some(env) = Env::new() else { return };
    env.mirror_on();
    let clone = env.clone_dir();
    env.git(&clone, &["checkout", "-q", "-b", "rama"]);
    std::fs::write(clone.join("lado.txt"), "l\n").unwrap();
    env.git(&clone, &["add", "-A"]);
    env.git(&clone, &["commit", "-q", "-m", "lado"]);
    env.git(&clone, &["checkout", "-q", "main"]);
    env.git(&clone, &["merge", "-q", "--no-ff", "-m", "fusión", "rama"]);
    env.git(&clone, &["push", "-q", "origin", "main"]);
    let merge = env.remote_head();
    let o = env.pull();
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);

    for file in ["j.txt", "k.txt"] {
        env.land(file, "de jig\n");
        env.ok(&["--project", "p", "git", "mirror", "run"]);
        env.git(
            Path::new(&env.remote()),
            &["merge-base", "--is-ancestor", &merge, "main"],
        );
    }
    let back = env.json(&["--project", "p", "git", "pull", &env.remote()]);
    assert_eq!(back["commits"], 0, "{back}");
}

#[test]
fn a_mirror_push_is_never_forced() {
    let Some(env) = Env::new() else { return };
    env.mirror_on();
    env.commit("r.txt", "r\n", "solo en el remoto", "Berta");
    let head = env.remote_head();
    env.land("j.txt", "j\n");

    let o = env.jig(&["--project", "p", "git", "mirror", "run"]);
    assert_ne!(o.code, 0, "{}", o.stdout);
    assert!(o.stderr.contains("no se fuerza"), "{}", o.stderr);
    assert_eq!(env.remote_head(), head);
}

//! The Git bridge with what Git 3 comes with: SHA-256 names, `reftable` references and
//! `safe.bareRepository=explicit`, end to end. Real `jig`, `jigd` and `git` processes; skipped (with
//! a notice) when this `git` cannot make such repositories.

use jig_fs::os::UnixStream;
use jig_fs::os::symlink;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Once;

use serde_json::Value;
use tempfile::TempDir;

struct Env {
    home: TempDir,
    work: TempDir,
    /// The person's home: its `.gitconfig` is the only one `jig`, `jigd` and `git` read.
    user: TempDir,
    /// A directory holding `git-remote-jig`, a link to `jig`.
    bin: TempDir,
    scratch: TempDir,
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

/// Whether this `git` makes SHA-256 repositories with `reftable` (2.45 or later).
fn have_git() -> bool {
    let probe = tempfile::tempdir().unwrap();
    let made = Command::new("git")
        .args([
            "init",
            "-q",
            "--object-format=sha256",
            "--ref-format=reftable",
        ])
        .arg(probe.path())
        .output()
        .is_ok_and(|o| o.status.success());
    if !made {
        eprintln!("AVISO: este git no hace repositorios SHA-256 con reftable; se salta la prueba");
    }
    made
}

impl Env {
    /// `git3`: the person's `git` has the defaults of Git 3.
    fn new(git3: bool) -> Env {
        let temp = |prefix: &str| tempfile::Builder::new().prefix(prefix).tempdir().unwrap();
        let env = Env {
            home: temp("h"),
            work: temp("w"),
            user: temp("u"),
            bin: temp("b"),
            scratch: temp("s"),
        };
        symlink(
            env!("CARGO_BIN_EXE_jig"),
            env.bin.path().join("git-remote-jig"),
        )
        .unwrap();
        let mut config = "[user]\n\tname = Ana\n\temail = ana@example.com\n\
                          [init]\n\tdefaultBranch = main\n"
            .to_string();
        if git3 {
            config.push_str(
                "\tdefaultObjectFormat = sha256\n\tdefaultRefFormat = reftable\n\
                 [safe]\n\tbareRepository = explicit\n",
            );
        }
        std::fs::write(env.user.path().join(".gitconfig"), config).unwrap();
        env
    }

    fn isolate(&self, cmd: &mut Command) {
        let path = format!(
            "{}:{}",
            self.bin.path().display(),
            std::env::var("PATH").unwrap_or_default()
        );
        cmd.env("PATH", path)
            .env("HOME", self.user.path())
            .env("XDG_CONFIG_HOME", self.user.path())
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env_remove("GIT_CONFIG_GLOBAL")
            .env_remove("GIT_DEFAULT_HASH")
            .env_remove("GIT_DEFAULT_REF_FORMAT")
            .env("JIG_HOME", self.home.path())
            .env("JIG_WORK", self.work.path())
            .env("JIG_JIGD", jigd_path())
            .env("JIG_DIE_WITH_PID", std::process::id().to_string())
            .env("JIG_AGENT", "prueba");
    }

    fn run(&self, mut cmd: Command) -> String {
        self.isolate(&mut cmd);
        let o = cmd.output().unwrap();
        assert!(
            o.status.success(),
            "{cmd:?}: {}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        );
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    /// `git` in the folder `cwd`.
    fn git(&self, cwd: &Path, args: &[&str]) -> String {
        let mut cmd = Command::new("git");
        cmd.args(args).current_dir(cwd);
        self.run(cmd)
    }

    /// `git` in the bare repository `dir`, named: the only way with `safe.bareRepository=explicit`.
    fn bare(&self, dir: &Path, args: &[&str]) -> String {
        let mut cmd = Command::new("git");
        cmd.arg("--git-dir")
            .arg(dir)
            .args(args)
            .current_dir(self.scratch.path());
        self.run(cmd)
    }

    fn jig(&self, args: &[&str]) -> String {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_jig"));
        cmd.args(args).current_dir(self.scratch.path());
        self.run(cmd)
    }

    fn json(&self, args: &[&str]) -> Value {
        let mut all = vec!["--json"];
        all.extend_from_slice(args);
        let v: Value = serde_json::from_str(&self.jig(&all)).unwrap();
        v["result"].clone()
    }

    fn path(&self, name: &str) -> PathBuf {
        self.scratch.path().join(name)
    }

    /// `git init <args> <name>` in the scratch folder.
    fn init(&self, name: &str, args: &[&str]) -> PathBuf {
        let at = self.path(name);
        let mut all = vec!["init", "-q"];
        all.extend_from_slice(args);
        all.push(at.to_str().unwrap());
        self.git(self.scratch.path(), &all);
        at
    }

    /// Writes `file`, commits it with its name as message and returns the commit.
    fn commit(&self, repo: &Path, file: &str) -> String {
        std::fs::write(repo.join(file), format!("{file}\n")).unwrap();
        self.git(repo, &["add", "-A"]);
        self.git(repo, &["commit", "-q", "-m", file]);
        self.git(repo, &["rev-parse", "HEAD"])
    }

    /// The object and reference format of the repository `dir` (its `.git`, or a bare one).
    fn formats(&self, dir: &Path) -> String {
        let dot = dir.join(".git");
        let at = if dot.is_dir() { dot } else { dir.to_path_buf() };
        self.bare(
            &at,
            &["rev-parse", "--show-object-format", "--show-ref-format"],
        )
    }

    /// The commit of the source that `@tx` of `project` came from.
    fn origin(&self, project: &str, tx: u64) -> String {
        let tx = format!("@{tx}");
        let shown = self.json(&["--project", project, "show", &tx]);
        shown["origin_commit"].as_str().unwrap().to_string()
    }

    fn daemon_pid(&self) -> Option<u32> {
        let mut s = UnixStream::connect(self.home.path().join("jigd.sock")).ok()?;
        s.write_all(b"{\"id\":\"ping\",\"op\":\"ping\",\"args\":{}}\n")
            .ok()?;
        let mut line = String::new();
        BufReader::new(s).read_line(&mut line).ok()?;
        let v: Value = serde_json::from_str(&line).ok()?;
        v["result"]["pid"].as_u64().map(|p| p as u32)
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        if let Some(pid) = self.daemon_pid() {
            let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
        }
    }
}

const SHA256: [&str; 1] = ["--object-format=sha256"];

#[test]
fn a_sha256_repository_is_imported_pushed_from_pulled_from_and_mirrored() {
    if !have_git() {
        return;
    }
    let env = Env::new(false);
    let repo = env.init("repo", &SHA256);
    env.commit(&repo, "a");
    let head = env.commit(&repo, "b");
    assert_eq!(head.len(), 64);
    let source = repo.to_str().unwrap();
    env.jig(&["git", "import", "--history", source, "--project", "p"]);
    env.jig(&["git", "import", source, "--project", "foto"]);
    assert_eq!(env.origin("foto", 1), head);

    // The repository it came from fetches the very same commits and pushes on top of them.
    env.git(&repo, &["remote", "add", "jig", "jig::p"]);
    env.git(&repo, &["fetch", "-q", "jig"]);
    assert_eq!(env.git(&repo, &["rev-parse", "jig/main"]), head);
    let pushed = env.commit(&repo, "c");
    env.git(&repo, &["push", "-q", "jig", "main"]);
    assert_eq!(env.origin("p", 3), pushed);

    // Another one gets them too, and a clone takes the SHA-1 of the mirror.
    let other = env.init("other", &SHA256);
    env.git(&other, &["fetch", "-q", "jig::p", "main"]);
    assert_eq!(env.git(&other, &["rev-parse", "FETCH_HEAD"]), pushed);
    env.git(env.scratch.path(), &["clone", "-q", "jig::p", "clone"]);
    assert_eq!(env.formats(&env.path("clone")), "sha1\nfiles");

    // Pull from a SHA-256 remote.
    env.git(
        env.scratch.path(),
        &["clone", "-q", "--bare", "repo", "rem.git"],
    );
    let remote = env.path("rem.git");
    let pulled = env.commit(&repo, "d");
    env.git(&repo, &["push", "-q", remote.to_str().unwrap(), "main"]);
    let pull = ["--project", "p", "git", "pull", remote.to_str().unwrap()];
    assert_eq!(env.json(&pull)["commits"], 1);
    assert_eq!(env.origin("p", 4), pulled);
    assert_eq!(env.json(&pull)["commits"], 0);

    // A new folder mirrored to an empty SHA-256 repository takes its format, and every commit of
    // the source keeps its name.
    let empty = env.init("empty.git", &["--bare", "--object-format=sha256"]);
    let out = env.path("mirror");
    let push = empty.to_str().unwrap();
    env.jig(&[
        "--project",
        "p",
        "git",
        "export",
        "--push",
        push,
        out.to_str().unwrap(),
    ]);
    assert_eq!(env.formats(&out), "sha256\nfiles");
    assert_eq!(env.bare(&empty, &["rev-parse", "main"]), pulled);
}

#[test]
fn one_project_holds_commit_names_of_both_lengths() {
    if !have_git() {
        return;
    }
    let env = Env::new(false);
    let old = env.init("old", &["--object-format=sha1"]);
    env.commit(&old, "a");
    env.commit(&old, "b");
    env.jig(&[
        "git",
        "import",
        "--history",
        old.to_str().unwrap(),
        "--project",
        "p",
    ]);

    let long = env.init("long", &SHA256);
    env.git(&long, &["remote", "add", "jig", "jig::p"]);
    env.git(&long, &["fetch", "-q", "jig"]);
    env.git(&long, &["checkout", "-q", "-B", "main", "jig/main"]);
    env.commit(&long, "c");
    env.git(&long, &["push", "-q", "jig", "main"]);

    env.git(env.scratch.path(), &["clone", "-q", "jig::p", "short"]);
    let short = env.path("short");
    env.commit(&short, "d");
    env.git(&short, &["push", "-q", "origin", "main"]);

    // The SHA-256 one goes on from what the other pushed: only the new commit is converted.
    env.git(&long, &["pull", "-q", "--ff-only", "jig", "main"]);
    env.commit(&long, "e");
    env.git(&long, &["push", "-q", "jig", "main"]);

    let lengths: Vec<usize> = (1..=5).map(|tx| env.origin("p", tx).len()).collect();
    assert_eq!(lengths, [40, 40, 64, 40, 64]);
    let log = env.jig(&["--project", "p", "log"]);
    assert!(log.contains("@5"), "{log}");
    env.jig(&["--project", "p", "why", "a:1"]);
    let out = env.path("mirror");
    env.jig(&["--project", "p", "git", "export", out.to_str().unwrap()]);
    assert_eq!(env.git(&out, &["rev-list", "--count", "main"]), "5");

    // Both kinds of remote are recognized: nothing of theirs is new.
    for (from, name) in [("short", "short.git"), ("long", "long.git")] {
        env.git(env.scratch.path(), &["clone", "-q", "--bare", from, name]);
        let remote = env.path(name);
        let said = env.json(&["--project", "p", "git", "pull", remote.to_str().unwrap()]);
        assert_eq!(said["commits"], 0, "{from}: {said}");
    }
}

#[test]
fn with_the_defaults_of_git_3_every_repository_of_jig_says_what_it_is() {
    if !have_git() {
        return;
    }
    let env = Env::new(true);
    let old = env.init("old", &["--object-format=sha1", "--ref-format=files"]);
    env.commit(&old, "a");
    env.commit(&old, "b");
    let clone = [
        "clone",
        "-q",
        "--bare",
        "--ref-format=files",
        "old",
        "old.git",
    ];
    env.git(env.scratch.path(), &clone);
    let bare = env.path("old.git");
    let remote = bare.to_str().unwrap();
    // A repository with no working folder is named to git, which would not take it otherwise.
    env.jig(&["git", "import", "--history", remote, "--project", "p"]);

    // Pull: the cache it fetches into is of the remote's format, not of the default.
    env.commit(&old, "c");
    env.git(&old, &["push", "-q", remote, "main"]);
    let pull = ["--project", "p", "git", "pull", remote];
    assert_eq!(env.json(&pull)["commits"], 1);

    // What jig makes without a destination is SHA-1 with references in files.
    let out = env.path("mirror");
    env.jig(&["--project", "p", "git", "export", out.to_str().unwrap()]);
    assert_eq!(env.formats(&out), "sha1\nfiles");
    let cache = env.home.path().join("projects/p/git-mirror/p.git");
    env.jig(&["--project", "p", "git", "mirror", "--sync"]);
    assert_eq!(env.formats(&cache), "sha1\nfiles");

    // Clone and push, with the person's defaults saying otherwise.
    env.git(env.scratch.path(), &["clone", "-q", "jig::p", "clone"]);
    let cloned = env.path("clone");
    env.commit(&cloned, "d");
    env.git(&cloned, &["push", "-q", "origin", "main"]);
    let new = env.init("new", &[]);
    assert_eq!(env.formats(&new), "sha256\nreftable");
    env.git(&new, &["remote", "add", "jig", "jig::p"]);
    env.git(&new, &["fetch", "-q", "jig"]);
    env.git(&new, &["checkout", "-q", "-B", "main", "jig/main"]);
    let last = env.commit(&new, "e");
    env.git(&new, &["push", "-q", "jig", "main"]);
    assert_eq!(env.origin("p", 5), last);

    // A repository that is there keeps what it is.
    let kept = env.init("kept.git", &["--bare"]);
    env.jig(&["--project", "p", "git", "export", kept.to_str().unwrap()]);
    assert_eq!(env.formats(&kept), "sha256\nreftable");
    assert_eq!(env.bare(&kept, &["rev-list", "--count", "main"]), "5");

    // The mirror that pushes by itself, as `mirror set` leaves it, over a cache a `git init` with
    // the defaults would have made: it takes the destination's format, never pushed until then.
    let target = env.init("target.git", &["--bare", "--object-format=sha1"]);
    let url = std::fs::canonicalize(&target)
        .unwrap()
        .display()
        .to_string();
    let dir = env.home.path().join("mirror-push");
    std::fs::create_dir_all(&dir).unwrap();
    let cached = dir.join("p.git");
    env.git(&dir, &["init", "-q", "--bare", "p.git"]);
    env.bare(&cached, &["remote", "add", "jig-mirror", &url]);
    let setting =
        serde_json::json!({"remote": url, "target": url, "branch": "main", "when": "land"});
    std::fs::write(dir.join("p.json"), setting.to_string()).unwrap();
    let ran = env.json(&["--project", "p", "git", "mirror", "run"]);
    assert_eq!(ran["pushed"], true, "{ran}");
    assert_eq!(env.formats(&cached), "sha1\nfiles");
    assert_eq!(env.bare(&target, &["rev-list", "--count", "main"]), "5");
}

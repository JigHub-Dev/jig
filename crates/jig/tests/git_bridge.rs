//! The Git bridge end to end: `jig git import --history`, the round trip through the outgoing
//! mirror, and `git clone/fetch/push jig::<project>` through `git-remote-jig`. Real `jig`, `jigd`
//! and `git` processes; skipped (with a notice) when `git` is not installed.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{PermissionsExt, symlink};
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

struct Env {
    home: TempDir,
    work: TempDir,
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

fn have_git() -> bool {
    let ok = Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !ok {
        eprintln!("AVISO: git no está instalado; se salta la prueba del puente con Git");
    }
    ok
}

impl Env {
    fn new() -> Env {
        let bin = tempfile::Builder::new().prefix("b").tempdir().unwrap();
        symlink(env!("CARGO_BIN_EXE_jig"), bin.path().join("git-remote-jig")).unwrap();
        Env {
            home: tempfile::Builder::new().prefix("h").tempdir().unwrap(),
            work: tempfile::Builder::new().prefix("w").tempdir().unwrap(),
            bin,
            scratch: tempfile::Builder::new().prefix("s").tempdir().unwrap(),
        }
    }

    fn path_env(&self) -> String {
        format!(
            "{}:{}",
            self.bin.path().display(),
            std::env::var("PATH").unwrap_or_default()
        )
    }

    fn jig_as(&self, agent: &str, cwd: &Path, args: &[&str]) -> Out {
        let o = Command::new(env!("CARGO_BIN_EXE_jig"))
            .args(args)
            .current_dir(cwd)
            .env("JIG_HOME", self.home.path())
            .env("JIG_WORK", self.work.path())
            .env("JIG_JIGD", jigd_path())
            .env("JIG_DIE_WITH_PID", std::process::id().to_string())
            .env("JIG_AGENT", agent)
            .output()
            .unwrap();
        out_of(o)
    }

    fn jig(&self, args: &[&str]) -> Out {
        self.jig_as("prueba", self.scratch.path(), args)
    }

    fn json(&self, args: &[&str]) -> Value {
        let mut all = vec!["--json"];
        all.extend_from_slice(args);
        let o = self.jig(&all);
        assert_eq!(o.code, 0, "jig {args:?}: {}{}", o.stdout, o.stderr);
        let v: Value = serde_json::from_str(&o.stdout).unwrap();
        v["result"].clone()
    }

    /// `git` with the environment of the bridge: the helper on the PATH and the server's home.
    fn git(&self, cwd: &Path, args: &[&str]) -> Out {
        let o = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .env("PATH", self.path_env())
            .env("JIG_HOME", self.home.path())
            .env("JIG_WORK", self.work.path())
            .env("JIG_JIGD", jigd_path())
            .env("JIG_DIE_WITH_PID", std::process::id().to_string())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_AUTHOR_NAME", "Ana Pérez")
            .env("GIT_AUTHOR_EMAIL", "ana@example.com")
            .env("GIT_COMMITTER_NAME", "Ana Pérez")
            .env("GIT_COMMITTER_EMAIL", "ana@example.com")
            .output()
            .unwrap();
        out_of(o)
    }

    fn git_ok(&self, cwd: &Path, args: &[&str]) -> String {
        let o = self.git(cwd, args);
        assert_eq!(o.code, 0, "git {args:?}: {}{}", o.stdout, o.stderr);
        o.stdout.trim().to_string()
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

    fn sub(&self, name: &str) -> PathBuf {
        let p = self.scratch.path().join(name);
        std::fs::create_dir_all(&p).unwrap();
        p
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        if let Some(pid) = self.daemon_pid() {
            let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
        }
    }
}

fn out_of(o: std::process::Output) -> Out {
    Out {
        code: o.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
    }
}

fn write(root: &Path, rel: &str, content: &[u8]) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, content).unwrap();
}

fn commit(env: &Env, repo: &Path, message: &str, date: &str) {
    env.git_ok(repo, &["add", "-A"]);
    let o = Command::new("git")
        .args(["commit", "-q", "-m", message])
        .current_dir(repo)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Ana Pérez")
        .env("GIT_AUTHOR_EMAIL", "ana@example.com")
        .env("GIT_COMMITTER_NAME", "Ana Pérez")
        .env("GIT_COMMITTER_EMAIL", "ana@example.com")
        .env("GIT_AUTHOR_DATE", date)
        .env("GIT_COMMITTER_DATE", date)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
}

#[test]
fn a_git_upload_says_which_env_files_go_in() {
    if !have_git() {
        return;
    }
    let env = Env::new();
    let repo = env.sub("con-env");
    env.git_ok(&repo, &["init", "-q", "-b", "main"]);
    write(&repo, ".env", b"A=1\n");
    write(&repo, "a.txt", b"uno\n");
    commit(&env, &repo, "A", "2020-01-01T10:00:00+0000");
    let source = repo.to_str().unwrap();
    for (more, verb) in [(&["--dry-run"][..], "ENTRARÍAN"), (&[][..], "ENTRARON")] {
        let mut args = vec!["--project", "nuevo", "git", "upload", source];
        args.extend(more);
        let o = env.jig(&args);
        let said = format!("{}{}", o.stdout, o.stderr);
        assert_eq!(o.code, 0, "{said}");
        for needle in [verb, ".env", "[scan]"] {
            assert!(said.contains(needle), "{needle}: {said}");
        }
        assert!(!said.contains("A=1"), "{said}");
    }
}

#[test]
fn a_git_upload_over_a_project_says_its_start_and_end_in_the_diary() {
    if !have_git() {
        return;
    }
    let env = Env::new();
    let repo = env.sub("subida");
    env.git_ok(&repo, &["init", "-q", "-b", "main"]);
    write(&repo, "a.txt", b"uno\n");
    commit(&env, &repo, "A", "2020-01-01T10:00:00+0000");
    let upload = [
        "--project",
        "nuevo",
        "git",
        "upload",
        repo.to_str().unwrap(),
    ];
    assert_eq!(env.jig(&upload).code, 0);
    write(&repo, "a.txt", b"dos\n");
    commit(&env, &repo, "B", "2020-01-02T10:00:00+0000");
    assert_eq!(env.jig(&upload).code, 0);

    let page = env.json(&["--project", "nuevo", "events", "--after", "0"]);
    let said: Vec<&Value> = (page["events"].as_array().unwrap().iter())
        .filter(|e| e["type"].as_str().unwrap().starts_with("upload_"))
        .collect();
    let types: Vec<&str> = said.iter().map(|e| e["type"].as_str().unwrap()).collect();
    assert_eq!(types, ["upload_started", "upload_ended"], "{said:?}");
    assert_eq!(said[1]["upload"], said[0]["upload"]);
    assert_eq!(said[1]["outcome"], "applied");
}

/// A repository with a binary, an executable, a symlink, a rename, a merge and a deletion.
/// First-parent history of `main`: A, B, D, M, E.
fn history_repo(env: &Env) -> PathBuf {
    let repo = env.sub("origen");
    env.git_ok(&repo, &["init", "-q", "-b", "main"]);
    let bin: Vec<u8> = (0..=255u8).chain([0, 0, 255]).collect();
    write(&repo, "a.txt", b"uno\ndos\ntres\n");
    write(&repo, "bin.dat", &bin);
    write(&repo, "run.sh", b"#!/bin/sh\necho hola\n");
    std::fs::set_permissions(repo.join("run.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
    symlink("a.txt", repo.join("enlace")).unwrap();
    write(&repo, "dir/x.txt", b"x\n");
    commit(env, &repo, "A: primera", "2020-01-01T10:00:00+0000");
    env.git_ok(&repo, &["mv", "a.txt", "b.txt"]);
    write(&repo, "b.txt", b"uno\ndos\ntres\ncuatro\n");
    commit(
        env,
        &repo,
        "B: renombra y edita\n\ncon cuerpo",
        "2020-01-02T10:00:00+0000",
    );
    env.git_ok(&repo, &["checkout", "-q", "-b", "feat"]);
    write(&repo, "feat.txt", b"f\n");
    commit(env, &repo, "C: en la rama", "2020-01-03T10:00:00+0000");
    env.git_ok(&repo, &["checkout", "-q", "main"]);
    write(&repo, "d.txt", b"d\n");
    commit(env, &repo, "D: en main", "2020-01-04T10:00:00+0000");
    let o = Command::new("git")
        .args(["merge", "-q", "--no-ff", "-m", "M: une feat", "feat"])
        .current_dir(&repo)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Ana Pérez")
        .env("GIT_AUTHOR_EMAIL", "ana@example.com")
        .env("GIT_COMMITTER_NAME", "Ana Pérez")
        .env("GIT_COMMITTER_EMAIL", "ana@example.com")
        .env("GIT_AUTHOR_DATE", "2020-01-05T10:00:00+0000")
        .env("GIT_COMMITTER_DATE", "2020-01-05T10:00:00+0000")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    std::fs::remove_file(repo.join("dir/x.txt")).unwrap();
    commit(env, &repo, "E: borra", "2020-01-06T10:00:00+0000");
    repo
}

#[test]
fn import_with_history_flattens_merges_and_keeps_content_modes_dates_and_authors() {
    if !have_git() {
        return;
    }
    let env = Env::new();
    let repo = history_repo(&env);
    let imported = env.jig(&[
        "git",
        "import",
        "--history",
        repo.to_str().unwrap(),
        "--project",
        "hist",
    ]);
    assert_eq!(imported.code, 0, "{}{}", imported.stdout, imported.stderr);
    assert!(
        imported.stdout.contains("5 cambios (@1..@5)"),
        "{}",
        imported.stdout
    );

    let log = env.json(&["--project", "hist", "log", "-n", "10"]);
    let records = log["records"].as_array().unwrap();
    assert_eq!(records.len(), 5);
    let motives: Vec<&str> = records
        .iter()
        .rev()
        .map(|r| r["motive"].as_str().unwrap())
        .collect();
    assert_eq!(
        motives,
        [
            "A: primera",
            "B: renombra y edita\n\ncon cuerpo",
            "D: en main",
            "M: une feat",
            "E: borra"
        ]
    );
    // The author is who imports, never what Git declares; dates = the commit's; the first change is
    // the import.
    let first = records.last().unwrap();
    assert_eq!(first["human"], serde_json::Value::Null);
    assert_eq!(first["agent"], "prueba");
    assert_eq!(first["kind"]["type"], "import");
    assert_eq!(first["time_unix_ms"], 1_577_872_800_000u64);
    assert_eq!(records[0]["time_unix_ms"], 1_578_304_800_000u64);

    // The merge is one change that brings the branch's file; before it, the file is absent.
    let at3 = env.jig(&["--project", "hist", "cat", "@3", "feat.txt"]);
    assert_ne!(at3.code, 0);
    let at4 = env.jig(&["--project", "hist", "cat", "@4", "feat.txt"]);
    assert_eq!(at4.code, 0, "{}", at4.stderr);

    // Content, executable bit, symlink, rename and deletion at the tip, through `jig export`.
    let out = env.scratch.path().join("tip");
    let e = env.jig(&["--project", "hist", "export", out.to_str().unwrap()]);
    assert_eq!(e.code, 0, "{}{}", e.stdout, e.stderr);
    assert_eq!(
        std::fs::read(out.join("bin.dat")).unwrap(),
        std::fs::read(repo.join("bin.dat")).unwrap()
    );
    assert!(!out.join("a.txt").exists() && out.join("b.txt").is_file());
    assert!(!out.join("dir/x.txt").exists());
    assert_ne!(
        std::fs::metadata(out.join("run.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o100,
        0
    );
    assert_eq!(
        std::fs::read_link(out.join("enlace")).unwrap(),
        Path::new("a.txt")
    );

    // Back out through the mirror: same tree, and the linear prefix keeps its SHAs.
    let mirror = env.scratch.path().join("espejo");
    let x = env.jig(&[
        "--project",
        "hist",
        "git",
        "export",
        mirror.to_str().unwrap(),
    ]);
    assert_eq!(x.code, 0, "{}{}", x.stdout, x.stderr);
    assert_eq!(
        env.git_ok(&mirror, &["rev-parse", "main^{tree}"]),
        env.git_ok(&repo, &["rev-parse", "main^{tree}"])
    );
    let theirs = env.git_ok(&repo, &["rev-list", "--first-parent", "--reverse", "main"]);
    let ours = env.git_ok(&mirror, &["rev-list", "--reverse", "main"]);
    let (theirs, ours): (Vec<&str>, Vec<&str>) = (theirs.lines().collect(), ours.lines().collect());
    assert_eq!(ours.len(), 5);
    assert_eq!(&ours[..3], &theirs[..3], "A, B y D conservan su SHA");
    assert_ne!(ours[3], theirs[3], "la fusión se aplana: otro SHA");

    // Without --history: one change with the tip's tree.
    let snap = env.jig(&["git", "import", repo.to_str().unwrap(), "--project", "snap"]);
    assert_eq!(snap.code, 0, "{}{}", snap.stdout, snap.stderr);
    let log = env.json(&["--project", "snap", "log"]);
    assert_eq!(log["records"].as_array().unwrap().len(), 1);
    // A second import over the same name, or of a branch that is not there, is refused.
    let again = env.jig(&[
        "git",
        "import",
        "--history",
        repo.to_str().unwrap(),
        "--project",
        "hist",
    ]);
    assert_ne!(again.code, 0);
    let nobranch = env.jig(&[
        "git",
        "import",
        "--history",
        "--branch",
        "nada",
        repo.to_str().unwrap(),
        "--project",
        "otro",
    ]);
    assert_ne!(nobranch.code, 0);
    assert!(nobranch.stderr.contains("nada"), "{}", nobranch.stderr);
}

#[test]
fn jig_to_mirror_to_import_gives_the_same_manifests_and_authors() {
    if !have_git() {
        return;
    }
    let env = Env::new();
    let src = env.sub("fuente");
    write(&src, "a.txt", b"uno\n");
    write(&src, "bin", &[0, 1, 2, 255]);
    write(&src, "jig.toml", b"[commands]\ncheck = \"true\"\n");
    let i = env.jig(&["import", src.to_str().unwrap(), "--project", "ida"]);
    assert_eq!(i.code, 0, "{}{}", i.stdout, i.stderr);
    for (n, agent) in [("uno", "agente-a"), ("dos", "agente-b")] {
        let s = env.jig_as(
            agent,
            env.scratch.path(),
            &["start", n, "--project", "ida", "--model", "modelo-x"],
        );
        assert_eq!(s.code, 0, "{}{}", s.stdout, s.stderr);
        let folder = PathBuf::from(s.stdout.lines().next().unwrap());
        write(&folder, &format!("{n}.txt"), n.as_bytes());
        write(&folder, "a.txt", format!("uno\n{n}\n").as_bytes());
        let l = env.jig_as(agent, &folder, &["land", &format!("cambio {n}")]);
        assert_eq!(l.code, 0, "{}{}", l.stdout, l.stderr);
        env.jig_as(agent, &folder, &["release"]);
    }
    let mirror = env.scratch.path().join("m");
    assert_eq!(
        env.jig(&[
            "--project",
            "ida",
            "git",
            "export",
            mirror.to_str().unwrap()
        ])
        .code,
        0
    );
    let back = env.jig(&[
        "git",
        "import",
        "--history",
        mirror.to_str().unwrap(),
        "--project",
        "vuelta",
    ]);
    assert_eq!(back.code, 0, "{}{}", back.stdout, back.stderr);
    assert!(back.stdout.contains("todos coinciden"), "{}", back.stdout);
    let (a, b) = (
        env.json(&["--project", "ida", "log", "-n", "10"]),
        env.json(&["--project", "vuelta", "log", "-n", "10"]),
    );
    let (a, b) = (
        a["records"].as_array().unwrap(),
        b["records"].as_array().unwrap(),
    );
    assert_eq!(a.len(), 3);
    assert_eq!(b.len(), 3);
    for (x, y) in a.iter().zip(b) {
        // The author is who imports; who it was is kept as what Git says.
        assert_eq!(y["agent"], "prueba", "@{}", y["tx"]);
        assert_eq!(y["claimed"]["agent"], x["agent"], "@{}", y["tx"]);
        assert_eq!(y["claimed"]["model"], x["model"], "@{}", y["tx"]);
        assert_eq!(y["claimed"]["human"], x["human"], "@{}", y["tx"]);
        for key in ["motive", "tx"] {
            assert_eq!(x[key], y[key], "{key} de @{}", x["tx"]);
        }
        let (mx, my) = (
            env.json(&["--project", "ida", "show", &format!("@{}", x["tx"])]),
            env.json(&["--project", "vuelta", "show", &format!("@{}", y["tx"])]),
        );
        assert_eq!(mx["manifest"], my["manifest"], "manifiesto de @{}", x["tx"]);
    }
    // And the mirror of the imported project is the original mirror, commit by commit.
    let again = env.scratch.path().join("m2");
    assert_eq!(
        env.jig(&[
            "--project",
            "vuelta",
            "git",
            "export",
            again.to_str().unwrap()
        ])
        .code,
        0
    );
    assert_eq!(
        env.git_ok(&mirror, &["rev-parse", "main"]),
        env.git_ok(&again, &["rev-parse", "main"])
    );
}

#[test]
fn clone_fetch_and_push_go_through_the_normal_land() {
    if !have_git() {
        return;
    }
    let env = Env::new();
    // The trunk has an empty directory, a file with an exact mode and a check that can fail.
    let src = env.sub("fuente");
    write(
        &src,
        "jig.toml",
        b"[commands]\ncheck = \"test ! -e MALO\"\n",
    );
    write(&src, "a.txt", b"uno\n");
    write(&src, "privado", b"secreto\n");
    std::fs::set_permissions(src.join("privado"), std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::create_dir_all(src.join("vacio")).unwrap();
    let i = env.jig(&["import", src.to_str().unwrap(), "--project", "p"]);
    assert_eq!(i.code, 0, "{}{}", i.stdout, i.stderr);

    let c1 = env.scratch.path().join("c1");
    let c2 = env.scratch.path().join("c2");
    env.git_ok(
        env.scratch.path(),
        &["clone", "-q", "jig::p", c1.to_str().unwrap()],
    );
    env.git_ok(
        env.scratch.path(),
        &["clone", "-q", "jig::p", c2.to_str().unwrap()],
    );
    assert_eq!(env.git_ok(&c1, &["rev-list", "--count", "HEAD"]), "1");

    // A push of two commits enters as two changes, with the pushed SHAs, author and message.
    write(&c1, "a.txt", b"uno\ndos\n");
    write(&c1, "nuevo/b.bin", &[0, 159, 146, 150]);
    commit(&env, &c1, "primero\n\ncuerpo", "2021-03-01T10:00:00+0000");
    write(&c1, "a.txt", b"uno\ndos\ntres\n");
    commit(&env, &c1, "segundo", "2021-03-02T10:00:00+0000");
    let pushed = env.git(&c1, &["push", "origin", "main"]);
    assert_eq!(pushed.code, 0, "{}{}", pushed.stdout, pushed.stderr);
    let log = env.json(&["--project", "p", "log", "-n", "5"]);
    let records = log["records"].as_array().unwrap();
    assert_eq!(log["tip"], 3);
    assert_eq!(records[0]["motive"], "segundo");
    assert_eq!(records[1]["motive"], "primero\n\ncuerpo");
    assert_eq!(records[1]["human"], "Ana Pérez");
    let head = env.git_ok(&c1, &["rev-parse", "HEAD"]);
    let mirror = env.scratch.path().join("m");
    env.jig(&["--project", "p", "git", "export", mirror.to_str().unwrap()]);
    assert_eq!(
        env.git_ok(&mirror, &["rev-parse", "main"]),
        head,
        "el espejo reproduce los SHA empujados"
    );

    // What Git cannot hold stays: the empty directory and the exact mode.
    let tip = env.scratch.path().join("tip");
    env.jig(&["--project", "p", "export", tip.to_str().unwrap()]);
    assert!(tip.join("vacio").is_dir());
    assert_eq!(
        std::fs::metadata(tip.join("privado"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o600
    );
    assert_eq!(
        std::fs::read(tip.join("nuevo/b.bin")).unwrap(),
        [0, 159, 146, 150]
    );

    // Pushing from the clone that has not fetched: refused, with the reason on the screen.
    write(&c2, "otro.txt", b"otro\n");
    commit(&env, &c2, "desde c2", "2021-03-03T10:00:00+0000");
    let stale = env.git(&c2, &["push", "origin", "main"]);
    assert_ne!(stale.code, 0);
    assert!(stale.stderr.contains("git fetch"), "{}", stale.stderr);
    assert_eq!(env.json(&["--project", "p", "log"])["tip"], 3);

    // Fetch is incremental: only the two new changes come, then rebase and push the rest.
    let fetched = env.git(&c2, &["fetch", "origin"]);
    assert_eq!(fetched.code, 0, "{}{}", fetched.stdout, fetched.stderr);
    assert_eq!(
        env.git_ok(&c2, &["rev-list", "--count", "origin/main"]),
        "3"
    );
    env.git_ok(&c2, &["rebase", "-q", "origin/main"]);
    assert_eq!(env.git(&c2, &["push", "origin", "main"]).code, 0);
    assert_eq!(env.json(&["--project", "p", "log"])["tip"], 4);

    // A commit the server's check rejects is refused and the trunk does not move.
    write(&c2, "MALO", b"x\n");
    commit(&env, &c2, "rompe el check", "2021-03-04T10:00:00+0000");
    let bad = env.git(&c2, &["push", "origin", "main"]);
    assert_ne!(bad.code, 0);
    assert!(bad.stderr.contains("no entró"), "{}", bad.stderr);
    assert_eq!(env.json(&["--project", "p", "log"])["tip"], 4);

    // Not a fast-forward, other branches and deletions are refused.
    env.git_ok(&c2, &["reset", "-q", "--hard", "HEAD~1"]);
    env.git_ok(&c2, &["checkout", "-q", "-b", "otra"]);
    assert_ne!(env.git(&c2, &["push", "origin", "otra"]).code, 0);
    assert_ne!(env.git(&c2, &["push", "origin", ":main"]).code, 0);
    env.git_ok(&c1, &["reset", "-q", "--hard", "HEAD~1"]);
    write(&c1, "z.txt", b"z\n");
    commit(&env, &c1, "histórico distinto", "2021-03-05T10:00:00+0000");
    let forced = env.git(&c1, &["push", "--force", "origin", "main"]);
    assert_ne!(forced.code, 0, "{}{}", forced.stdout, forced.stderr);

    // A change made in jig arrives with the next fetch.
    let s = env.jig_as(
        "agente",
        env.scratch.path(),
        &["start", "t", "--project", "p"],
    );
    let folder = PathBuf::from(s.stdout.lines().next().unwrap());
    write(&folder, "desde-jig.txt", b"jig\n");
    assert_eq!(
        env.jig_as("agente", &folder, &["land", "desde jig"]).code,
        0
    );
    env.jig_as("agente", &folder, &["release"]);
    env.git_ok(&c2, &["checkout", "-q", "main"]);
    env.git_ok(&c2, &["fetch", "-q", "origin"]);
    assert_eq!(
        env.git_ok(&c2, &["rev-list", "--count", "origin/main"]),
        "5"
    );
    assert_eq!(
        env.git_ok(&c2, &["log", "-1", "--format=%s", "origin/main"]),
        "desde jig"
    );
}

#[test]
fn an_upload_to_a_project_with_nothing_takes_the_scan_rules_that_arrive() {
    if !have_git() {
        return;
    }
    let env = Env::new();
    let repo = env.sub("origen");
    env.git_ok(&repo, &["init", "-q", "-b", "main"]);
    // Split so that this file carries no token shape.
    let key = concat!("ghp", "_0123456789abcdefghijABCDEFGHIJ012345");
    write(
        &repo,
        "jig.toml",
        b"[scan]\nenv = \"block\"\nkeys = \"block\"\n",
    );
    write(&repo, ".env", b"A=1\n");
    write(&repo, "id.pem", b"x\n");
    write(&repo, "a.txt", format!("one\n{key}\n").as_bytes());
    write(&repo, "b.txt", b"b\n");
    commit(&env, &repo, "A: todo", "2020-01-01T10:00:00+0000");
    let source = repo.to_str().unwrap();
    let held = [".env", "id.pem", "a.txt"];
    let check = |project: &str, said: Option<Out>| {
        if let Some(o) = said {
            let said = format!("{}{}", o.stdout, o.stderr);
            assert_eq!(o.code, 0, "{project}: {said}");
            for path in held {
                assert!(said.contains(path), "{project} {path}: {said}");
            }
            assert!(said.contains("scan.allow"), "{project}: {said}");
            assert!(!said.contains(key), "{project}: {said}");
        }
        for path in held {
            let o = env.jig(&["--project", project, "cat", path]);
            assert_ne!(o.code, 0, "{project}: {path} entered");
        }
        let o = env.jig(&["--project", project, "cat", "b.txt"]);
        assert_eq!(o.code, 0, "{project}: {}{}", o.stdout, o.stderr);
    };
    let empty = env.sub("vacio");
    let o = env.jig(&["--project", "vacio", "init", empty.to_str().unwrap()]);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    for project in ["vacio", "nuevo"] {
        let o = env.jig(&["--project", project, "git", "upload", source]);
        check(project, Some(o));
    }
    let o = env.jig(&["git", "import", source, "--project", "importado"]);
    check("importado", Some(o));

    // A folder that becomes a project is held to the same.
    let folder = env.sub("carpeta");
    for name in ["jig.toml", "a.txt", "b.txt"] {
        std::fs::copy(repo.join(name), folder.join(name)).unwrap();
    }
    let o = env.jig(&["--project", "carpeta", "init", folder.to_str().unwrap()]);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    check("carpeta", None);

    // With `warn` everything enters and what is written inside files is said.
    write(&repo, "jig.toml", b"[scan]\nkeys = \"warn\"\n");
    commit(&env, &repo, "B: avisa", "2020-01-02T10:00:00+0000");
    let o = env.jig(&["--project", "avisado", "git", "upload", source]);
    let said = format!("{}{}", o.stdout, o.stderr);
    assert_eq!(o.code, 0, "{said}");
    assert!(said.contains("aviso: a.txt:2"), "{said}");
    assert!(!said.contains(key), "{said}");
    let o = env.jig(&["--project", "avisado", "cat", "a.txt"]);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
}

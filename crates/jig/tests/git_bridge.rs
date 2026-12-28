//! The Git bridge end to end: `jig git import --history`, the round trip through the outgoing
//! mirror, and `git clone/fetch/push jig::<project>` through `git-remote-jig`. Real `jig`, `jigd`
//! and `git` processes; skipped (with a notice) when `git` is not installed.

use jig_fs::os::UnixStream;
use jig_fs::os::symlink;
use std::io::{BufRead, BufReader, Write};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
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
fn a_git_upload_says_what_submodules_and_lfs_leave_behind() {
    if !have_git() {
        return;
    }
    let env = Env::new();
    let repo = env.sub("con-submodulo");
    env.git_ok(&repo, &["init", "-q", "-b", "main"]);
    write(&repo, "a.txt", b"uno\n");
    write(
        &repo,
        ".gitattributes",
        b"*.bin filter=lfs diff=lfs merge=lfs -text\n",
    );
    write(
        &repo,
        "datos.bin",
        b"version https://git-lfs.github.com/spec/v1\noid sha256:0000000000000000000000000000000000000000000000000000000000000000\nsize 5\n",
    );
    write(
        &repo,
        ".gitmodules",
        b"[submodule \"lib\"]\n\tpath = vendor/lib\n\turl = ../lib\n",
    );
    std::fs::create_dir_all(repo.join("vendor/lib")).unwrap();
    let pointed = "1111111111111111111111111111111111111111";
    let gitlink = format!("160000,{pointed},vendor/lib");
    env.git_ok(&repo, &["update-index", "--add", "--cacheinfo", &gitlink]);
    commit(&env, &repo, "A", "2020-01-01T10:00:00+0000");
    let source = repo.to_str().unwrap();
    for more in [&["--dry-run"][..], &[][..]] {
        let mut args = vec!["--project", "nuevo", "--json", "git", "upload", source];
        args.extend(more);
        let o = env.jig(&args);
        assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
        serde_json::from_str::<Value>(&o.stdout).unwrap();
        for needle in ["vendor/lib", "datos.bin"] {
            assert!(o.stderr.contains(needle), "{needle}: {}", o.stderr);
        }
        assert!(!o.stderr.contains("a.txt"), "{}", o.stderr);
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

/// Writes a tree object byte by byte, with the modes exactly as given: `git mktree` would mend them.
fn raw_tree(env: &Env, repo: &Path, entries: &[(&str, &str, &str)]) -> String {
    let mut bytes = Vec::new();
    for (mode, name, id) in entries {
        bytes.extend_from_slice(format!("{mode} {name}\0").as_bytes());
        bytes.extend(
            (0..id.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&id[i..i + 2], 16).unwrap()),
        );
    }
    let file = env.scratch.path().join("tree.raw");
    std::fs::write(&file, bytes).unwrap();
    let file = file.to_str().unwrap();
    env.git_ok(
        repo,
        &["hash-object", "-t", "tree", "--literally", "-w", file],
    )
}

/// What Git says each commit of `main` holds, oldest first.
fn trees_of(env: &Env, repo: &Path) -> Vec<String> {
    let commits = env.git_ok(repo, &["rev-list", "--reverse", "--first-parent", "HEAD"]);
    (commits.lines())
        .map(|c| env.git_ok(repo, &["ls-tree", "-r", c]))
        .collect()
}

/// Redis has, since `b435f64510a0`, folders stored as `040000`, which Git reads as any folder.
#[test]
fn a_git_upload_reads_the_old_tree_modes_as_git_does() {
    if !have_git() {
        return;
    }
    let env = Env::new();
    let repo = env.sub("modos");
    env.git_ok(&repo, &["init", "-q", "-b", "main"]);
    let blob = |text: &str| {
        write(&env.sub("blobs"), "b", text.as_bytes());
        let file = env.sub("blobs").join("b");
        env.git_ok(&repo, &["hash-object", "-w", file.to_str().unwrap()])
    };
    let (one, two, three) = (blob("uno\n"), blob("dos\n"), blob("tres\n"));
    let tree = |entries: &[(&str, &str, &str)]| raw_tree(&env, &repo, entries);
    let mut parent: Option<String> = None;
    let mut add = |root: String, message: &str| {
        let mut args = vec!["commit-tree", root.as_str(), "-m", message];
        if let Some(p) = &parent {
            args.extend(["-p", p.as_str()]);
        }
        let made = env.git_ok(&repo, &args);
        env.git_ok(&repo, &["update-ref", "refs/heads/main", &made]);
        parent = Some(made);
    };
    let d = tree(&[("100644", "x", &one)]);
    add(tree(&[("40000", "d", &d), ("100644", "f", &one)]), "A");
    // The redis case: the folder is padded and holds the same, and another file changes.
    add(tree(&[("040000", "d", &d), ("100644", "f", &two)]), "B");
    // A padded folder whose content changes, with a padded one inside and old file modes.
    let inner = tree(&[("100664", "y", &two)]);
    let d2 = tree(&[
        ("040000", "in", &inner),
        ("100775", "run", &three),
        ("100644", "x", &one),
    ]);
    add(tree(&[("040000", "d", &d2), ("100664", "f", &two)]), "C");
    let source = repo.to_str().unwrap();
    let upload = |project: &str| {
        let o = env.jig(&["--project", project, "git", "upload", source]);
        assert_eq!(o.code, 0, "{project}: {}{}", o.stdout, o.stderr);
    };
    let same = |project: &str| {
        let url = format!("jig::{project}");
        let out = env.sub("clones").join(project);
        let _ = std::fs::remove_dir_all(&out);
        env.git_ok(
            &env.sub("clones"),
            &["clone", "-q", &url, out.to_str().unwrap()],
        );
        assert_eq!(trees_of(&env, &out), trees_of(&env, &repo), "{project}");
    };
    upload("nuevo");
    same("nuevo");

    // Over a project: from a padded tree to another one, and a folder that only now is padded.
    let e = tree(&[("100644", "z", &three)]);
    add(
        tree(&[
            ("040000", "d", &d),
            ("040000", "e", &e),
            ("100644", "f", &three),
        ]),
        "D",
    );
    upload("nuevo");
    same("nuevo");

    let o = env.jig(&[
        "--project",
        "importado",
        "git",
        "import",
        source,
        "--history",
    ]);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    same("importado");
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
    jig_fs::os::set_mode(&repo.join("run.sh"), 0o755).unwrap();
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
        imported.stdout.contains("Importado @5") && imported.stdout.contains("5 cambios (@1..@5)"),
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
    #[cfg(unix)]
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
    // A mirror keeps of a mode only whether the file may be run, so the trunk that can come back
    // whole is one of ordinary files: set here, or a umask of 002 would let the group write them.
    let write = |root: &Path, rel: &str, content: &[u8]| {
        write(root, rel, content);
        jig_fs::os::set_mode(&root.join(rel), 0o644).unwrap();
    };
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
    assert!(
        back.stdout.contains("Jig-Manifest coincide en los "),
        "{}",
        back.stdout
    );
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

/// A mode Git does not keep makes the trailer differ, and so does a file changed in the mirror: the
/// warning must not pass for a check of the content.
#[test]
fn a_manifest_that_does_not_match_is_not_said_to_hold_the_same_content() {
    if !have_git() {
        return;
    }
    let env = Env::new();
    let src = env.sub("fuente");
    write(&src, "a.txt", b"uno\n");
    jig_fs::os::set_mode(&src.join("a.txt"), 0o664).unwrap();
    let i = env.jig(&["import", src.to_str().unwrap(), "--project", "ida"]);
    assert_eq!(i.code, 0, "{}{}", i.stdout, i.stderr);
    let mirror = env.scratch.path().join("m");
    let dest = mirror.to_str().unwrap();
    let e = env.jig(&["--project", "ida", "git", "export", dest]);
    assert_eq!(e.code, 0, "{}{}", e.stdout, e.stderr);

    let brought = |project: &str| {
        let back = env.jig(&["git", "import", "--history", dest, "--project", project]);
        assert_eq!(back.code, 0, "{}{}", back.stdout, back.stderr);
        for said in [
            "no coincide en 1 de 1 cambios: @1",
            "El contenido no se ha comprobado",
        ] {
            assert!(back.stdout.contains(said), "{project}: {}", back.stdout);
        }
        assert!(!back.stdout.contains("todos coinciden"), "{}", back.stdout);
    };
    brought("modo");
    let original = env.git_ok(&mirror, &["rev-parse", "HEAD"]);
    // The message, and with it the trailer, stays as it was.
    let amend = ["commit", "-q", "--amend", "--no-edit"];
    write(&mirror, "a.txt", b"otro\n");
    env.git_ok(&mirror, &["add", "a.txt"]);
    env.git_ok(&mirror, &amend);
    brought("contenido");
    env.git_ok(&mirror, &["reset", "-q", "--hard", &original]);
    env.git_ok(&mirror, &["update-index", "--chmod=+x", "a.txt"]);
    env.git_ok(&mirror, &amend);
    brought("ejecutable");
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
    jig_fs::os::set_mode(&src.join("privado"), 0o600).unwrap();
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
    assert!(jig_fs::os::has_mode(
        &std::fs::metadata(tip.join("privado")).unwrap(),
        0o600
    ));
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

/// What a commit holds arrives in a new project, `.gitignore` or not; what stays out is named.
#[test]
fn an_import_takes_what_git_versions_and_names_what_it_leaves() {
    if !have_git() {
        return;
    }
    let env = Env::new();
    let repo = env.sub("repo");
    env.git_ok(&repo, &["init", "-q", "-b", "main"]);
    let write = |path: &str, bytes: &[u8]| std::fs::write(repo.join(path), bytes).unwrap();
    write(".gitignore", b"*.log\n");
    write(".jigignore", b"local.txt\n");
    write("fijo.log", b"fijo\n");
    write("local.txt", b"mio\n");
    write("a.txt", b"uno\n");
    write("herramienta", b"\x7fELF\x02\x01\x01\0\0\0\0\0\0\0\0\0");
    symlink("../fuera", repo.join("enlace")).unwrap();
    symlink("a.txt", repo.join("dentro")).unwrap();
    env.git_ok(&repo, &["add", "-f", "."]);
    env.git_ok(&repo, &["commit", "-q", "-m", "a"]);
    let source = repo.to_str().unwrap();

    // Also the first upload, into a project that does not exist and into one made empty before it.
    let empty = env.sub("vacio-carpeta");
    let o = env.jig(&["--project", "vacio", "init", empty.to_str().unwrap()]);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    for (project, args) in [
        ("hist", &["git", "import", "--history", source][..]),
        ("snap", &["git", "import", source][..]),
        ("nuevo", &["git", "upload", source][..]),
        ("vacio", &["git", "upload", source][..]),
    ] {
        let o = env.jig(&[&["--project", project][..], args].concat());
        let said = format!("{}{}", o.stdout, o.stderr);
        assert_eq!(o.code, 0, "{said}");
        for left in ["herramienta", "ELF", "enlace", "local.txt"] {
            assert!(said.contains(left), "{project}: {left}: {said}");
        }
        assert!(!said.contains("fijo.log"), "{project}: {said}");
        for path in ["fijo.log", "a.txt"] {
            let o = env.jig(&["--project", project, "cat", path]);
            assert_eq!(o.code, 0, "{project}: {path}: {}{}", o.stdout, o.stderr);
        }
        for path in ["herramienta", "enlace", "local.txt"] {
            let o = env.jig(&["--project", project, "cat", path]);
            assert_ne!(o.code, 0, "{project}: {path} entered");
        }
        let mirror = env.sub(&format!("espejo-{project}"));
        let o = env.jig(&[
            "--project",
            project,
            "git",
            "export",
            mirror.to_str().unwrap(),
        ]);
        assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
        assert_eq!(
            env.git_ok(&mirror, &["ls-tree", "--name-only", "main"]),
            ".gitignore\n.jigignore\na.txt\ndentro\nfijo.log"
        );
    }

    // In a folder, what the trunk holds is versioned whatever `.gitignore` says, as in Git: a change
    // elsewhere leaves it, its own changes and its deletion go in, and a new ignored file does not.
    let cat = |path: &str| env.jig(&["--project", "hist", "cat", path]);
    let start = |task: &str| {
        let started = env.json(&["--project", "hist", "start", task]);
        PathBuf::from(started["path"].as_str().unwrap())
    };
    let ok = |folder: &Path, args: &[&str]| {
        let o = env.jig_as("prueba", folder, args);
        assert_eq!(o.code, 0, "{args:?}: {}{}", o.stdout, o.stderr);
        o.stdout
    };
    let folder = start("toca");
    let other = start("a la vez");
    std::fs::write(folder.join("a.txt"), "dos\n").unwrap();
    ok(&folder, &["land", "cambia a"]);
    assert_eq!(cat("fijo.log").stdout, "fijo\n");

    std::fs::write(folder.join("fijo.log"), "editado\n").unwrap();
    std::fs::write(folder.join("nuevo.log"), "no entra\n").unwrap();
    let status = ok(&folder, &["status"]);
    assert!(
        status.contains("fijo.log") && !status.contains("nuevo.log"),
        "{status}"
    );
    ok(&folder, &["land", "cambia fijo"]);
    assert_eq!(cat("fijo.log").stdout, "editado\n");
    assert_ne!(
        cat("nuevo.log").code,
        0,
        "an ignored file that is new entered"
    );

    // The other folder is brought up to date with it, and can discard its own changes to it.
    ok(&other, &["sync"]);
    let read = |folder: &Path| std::fs::read_to_string(folder.join("fijo.log")).unwrap();
    assert_eq!(read(&other), "editado\n");
    std::fs::remove_file(other.join("fijo.log")).unwrap();
    ok(&other, &["discard", "fijo.log"]);
    assert_eq!(read(&other), "editado\n");

    std::fs::remove_file(folder.join("fijo.log")).unwrap();
    ok(&folder, &["land", "borra fijo"]);
    assert_ne!(cat("fijo.log").code, 0, "the deletion did not enter");
    ok(&other, &["sync"]);
    assert!(!other.join("fijo.log").exists());
    assert_eq!(cat("a.txt").stdout, "dos\n");

    // A later upload does not bring a change of a file of this kind, and says which one stayed.
    write("fijo.log", b"nuevo\n");
    write("a.txt", b"seis\n");
    env.git_ok(&repo, &["add", "-f", "fijo.log", "a.txt"]);
    env.git_ok(&repo, &["commit", "-q", "-m", "b"]);
    let o = env.jig(&["--project", "vacio", "git", "upload", source]);
    let said = format!("{}{}", o.stdout, o.stderr);
    assert_eq!(o.code, 0, "{said}");
    assert!(said.contains("fijo.log"), "{said}");
    let o = env.jig(&["--project", "vacio", "cat", "fijo.log"]);
    assert_eq!(o.stdout, "fijo\n", "{}", o.stderr);
}

/// Whatever `git diff-tree` got to answer, a git that ends before the last commit, or ends badly,
/// leaves no project.
#[cfg(unix)]
#[test]
fn an_import_whose_git_fails_halfway_creates_nothing() {
    if !have_git() {
        return;
    }
    let env = Env::new();
    let repo = history_repo(&env);
    let real = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|d| d.join("git"))
        .find(|p| p.is_file())
        .unwrap();
    let real = real.display();
    // It answers two commits and ends well; or it answers all of them and ends badly.
    let stops = format!(
        "n=0; while [ $n -lt 4 ] && IFS= read -r l; do printf '%s\\n' \"$l\"; n=$((n+1)); done | {real} \"$@\"; exit 0"
    );
    let fails = format!("{real} \"$@\"; exit 1");
    for (name, instead) in [("cortado", stops), ("acabamal", fails)] {
        let fake = env.sub(name);
        let script = format!(
            "#!/bin/sh\ncase \" $* \" in *\" diff-tree \"*) {instead};; esac\nexec {real} \"$@\"\n"
        );
        write(&fake, "git", script.as_bytes());
        jig_fs::os::set_mode(&fake.join("git"), 0o755).unwrap();
        let path = format!("{}:{}", fake.display(), env.path_env());
        let o = Command::new(env!("CARGO_BIN_EXE_jig"))
            .args(["git", "import", "--history", repo.to_str().unwrap()])
            .args(["--project", name])
            .current_dir(env.scratch.path())
            .env("PATH", path)
            .env("JIG_HOME", env.home.path())
            .env("JIG_WORK", env.work.path())
            .env("JIG_JIGD", jigd_path())
            .env("JIG_DIE_WITH_PID", std::process::id().to_string())
            .env("JIG_AGENT", "prueba")
            .output()
            .unwrap();
        let o = out_of(o);
        assert_ne!(o.code, 0, "{name}: {}{}", o.stdout, o.stderr);
        assert!(o.stderr.contains("diff-tree"), "{name}: {}", o.stderr);
        let log = env.jig(&["--project", name, "log"]);
        assert_ne!(log.code, 0, "{name} exists: {}", log.stdout);
    }
}

/// A history that cannot enter is refused before it is converted or sent.
/// A bare repository holding `stream`: names no disk would hold together fit in it.
fn streamed(env: &Env, name: &str, stream: &str) -> PathBuf {
    let repo = env.sub(name);
    env.git_ok(&repo, &["init", "-q", "--bare"]);
    // On a disk that folds names, fast-import would otherwise take two spellings for one file.
    env.git_ok(&repo, &["config", "core.ignorecase", "false"]);
    env.git_ok(&repo, &["config", "core.precomposeunicode", "false"]);
    let mut git = Command::new("git")
        .args(["fast-import", "--quiet"])
        .current_dir(&repo)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    git.stdin
        .take()
        .unwrap()
        .write_all(stream.as_bytes())
        .unwrap();
    assert!(git.wait().unwrap().success());
    env.git_ok(&repo, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    repo
}

/// One commit of a `fast-import` stream, on `main`, after the one before.
fn streamed_commit(n: u32, changes: &str) -> String {
    format!("commit refs/heads/main\ncommitter A <a@x> {n} +0000\ndata 1\nm\n{changes}\n")
}

/// The file `path` with `text`, in a `fast-import` stream.
fn put(path: &str, text: &str) -> String {
    format!("M 100644 inline {path}\ndata {}\n{text}\n", text.len())
}

#[test]
fn two_names_that_are_one_on_some_disk_are_said_before_anything_is_sent() {
    if !have_git() {
        return;
    }
    let env = Env::new();
    let stream = [
        streamed_commit(1, &(put("a.txt", "a\n") + &put("MIGRATION", "uno\n"))),
        streamed_commit(2, &put("migration", "dos\n")),
        // Fixed afterwards: the commit that had both is still in the history.
        streamed_commit(3, "D migration\n"),
    ]
    .concat();
    let repo = streamed(&env, "choque", &stream);
    let second = env.git_ok(&repo, &["rev-parse", "main~1"]);
    let held = env.git_ok(&repo, &["ls-tree", "--name-only", &second]);
    assert_eq!(held, "MIGRATION\na.txt\nmigration");
    let path = repo.to_str().unwrap();
    let import = ["git", "import", "--history", path, "--project", "choque"];
    let dry = ["--project", "choque", "git", "upload", "--dry-run", path];
    let upload = ["--project", "choque", "git", "upload", path];
    for args in [&import[..], &dry, &upload] {
        let o = env.jig(args);
        assert_eq!(o.code, 1, "{args:?}: {}{}", o.stdout, o.stderr);
        for said in [&second[..12], "\"MIGRATION\"", "\"migration\"", "--history"] {
            assert!(o.stderr.contains(said), "{said}: {}", o.stderr);
        }
        let mut json = vec!["--json"];
        json.extend(args);
        let o = env.jig(&json);
        assert_eq!(o.code, 1, "{args:?}: {}{}", o.stdout, o.stderr);
        let v: Value = serde_json::from_str(&o.stdout).unwrap();
        assert_eq!(v["error"]["code"], "CaseCollision", "{v}");
        // Only this machine names the commit: the server never got the history.
        assert_eq!(v["error"]["details"]["commit"], second.as_str(), "{v}");
        let paths = serde_json::json!(["MIGRATION", "migration"]);
        assert_eq!(v["error"]["details"]["paths"], paths, "{v}");
    }
    assert_ne!(env.jig(&["--project", "choque", "log"]).code, 0);
    // What it says to do works: the tip no longer has both.
    env.json(&["git", "import", path, "--project", "choque"]);

    // The tip itself still has both.
    let stream = [
        streamed_commit(1, &put("Dir/a", "a\n")),
        streamed_commit(2, &put("dir/b", "b\n")),
    ]
    .concat();
    let repo = streamed(&env, "puntas", &stream);
    let path = repo.to_str().unwrap();
    for args in [&["--history"][..], &[]] {
        let mut all = vec!["--json", "git", "import", path, "--project", "puntas"];
        all.extend(args);
        let o = env.jig(&all);
        assert_eq!(o.code, 1, "{args:?}: {}{}", o.stdout, o.stderr);
        let v: Value = serde_json::from_str(&o.stdout).unwrap();
        assert_eq!(v["error"]["code"], "CaseCollision", "{v}");
        assert!(v["error"]["details"]["commit"].is_string(), "{v}");
    }
}

#[test]
fn a_history_the_server_takes_is_not_refused_for_its_names() {
    if !have_git() {
        return;
    }
    let env = Env::new();
    let elf = "\u{7f}ELF\u{2}\u{1}\u{1}\0\0\0\0\0\0\0\0\0";
    let stream = [
        // A compiled binary, which the server leaves out, and then its source's name.
        streamed_commit(1, &(put("Tool", elf) + &put("Readme", "r\n"))),
        streamed_commit(2, &put("tool", "#!/bin/sh\n")),
        // What `.jigignore` leaves out at the time, though the rule goes later.
        streamed_commit(
            3,
            &(put(".jigignore", "/notas/\n") + &put("notas/x", "x\n")),
        ),
        streamed_commit(4, &put("Notas/y", "y\n")),
        streamed_commit(5, "D .jigignore\n"),
        // One name respelled within a commit.
        streamed_commit(6, &(String::from("D Readme\n") + &put("README", "r\n"))),
        streamed_commit(7, "M 120000 inline Enlace\ndata 6\nREADME\n"),
    ]
    .concat();
    let repo = streamed(&env, "pasa", &stream);
    let held = env.git_ok(&repo, &["ls-tree", "-r", "--name-only", "main~5"]);
    assert_eq!(held, "Readme\nTool\ntool");
    let path = repo.to_str().unwrap();
    let done = env.json(&["git", "import", "--history", path, "--project", "pasa"]);
    assert_eq!(done["commits"], 7, "{done}");
}

#[test]
fn a_history_file_over_the_cap_of_the_server_is_said_before_anything_is_sent() {
    if !have_git() {
        return;
    }
    let env = Env::new();
    write(env.home.path(), "jigd.toml", b"[intake]\nland_max_mb = 1\n");
    // The history file names each content in some 110 bytes: 17,000 are over 1 MiB, 6,000 are not.
    let files = |n: u32| -> String {
        (0..n)
            .map(|n| put(&format!("d{}/f{n}", n / 500), &n.to_string()))
            .collect()
    };
    let repo = streamed(&env, "gordo", &streamed_commit(1, &files(17_000)));
    let path = repo.to_str().unwrap();
    for args in [&["--history"][..], &[]] {
        let mut all = vec!["--json", "git", "import", path, "--project", "gordo"];
        all.extend(args);
        let o = env.jig(&all);
        assert_eq!(o.code, 2, "{args:?}: {}{}", o.stdout, o.stderr);
        let v: Value = serde_json::from_str(&o.stdout).unwrap();
        assert_eq!(v["error"]["details"]["reason"], "land_too_large", "{v}");
        assert_eq!(v["error"]["details"]["max"], 1 << 20, "{v}");
        // Only this machine says how big it is.
        assert!(
            v["error"]["details"]["bytes"].as_u64().unwrap() > 1 << 20,
            "{v}"
        );
    }
    let upload = ["--project", "gordo", "git", "upload", "--dry-run", path];
    let o = env.jig(&upload);
    assert_eq!(o.code, 2, "{}{}", o.stdout, o.stderr);
    assert!(o.stderr.contains("1048576"), "{}", o.stderr);
    assert_ne!(env.jig(&["--project", "gordo", "log"]).code, 0);

    let repo = streamed(&env, "cabe", &streamed_commit(1, &files(6_000)));
    let path = repo.to_str().unwrap();
    env.json(&["git", "import", "--history", path, "--project", "cabe"]);
}

#[test]
fn an_import_with_more_objects_than_one_upload_holds_says_so_first() {
    if !have_git() {
        return;
    }
    let env = Env::new();
    let repo = env.sub("enorme");
    env.git_ok(&repo, &["init", "-q", "--bare"]);
    // One commit with as many files as an upload holds, each one different.
    let mut stream = String::from("commit refs/heads/main\ncommitter A <a@x> 1 +0000\ndata 0\n");
    for n in 0..200_000 {
        let text = n.to_string();
        let size = text.len();
        // In directories: git takes a minute to build one tree with all of them.
        let dir = n / 1000;
        stream.push_str(&format!(
            "M 100644 inline d{dir}/f{n}\ndata {size}\n{text}\n"
        ));
    }
    let mut git = Command::new("git")
        .args(["fast-import", "--quiet"])
        .current_dir(&repo)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    git.stdin
        .take()
        .unwrap()
        .write_all(stream.as_bytes())
        .unwrap();
    assert!(git.wait().unwrap().success());
    env.git_ok(&repo, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    let path = repo.to_str().unwrap();
    for history in [&["--history"][..], &[]] {
        let mut args = vec!["git", "import", path, "--project", "enorme"];
        args.extend(history);
        let o = env.jig(&args);
        assert_ne!(o.code, 0, "{}{}", o.stdout, o.stderr);
        // The commit, its trees (the top one and 200) and its files.
        assert!(o.stderr.contains("200202"), "{}", o.stderr);
    }
    assert_ne!(env.jig(&["--project", "enorme", "log"]).code, 0);
}

/// Stops the server of `env`: the next command starts one that reads `jigd.toml` again.
fn stop_server(env: &Env) {
    let Some(pid) = env.daemon_pid() else { return };
    let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
    while env.daemon_pid().is_some() {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

fn bytes_under(dir: &Path) -> u64 {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    entries
        .map(|e| match e.metadata() {
            Ok(m) if m.is_dir() => bytes_under(&e.path()),
            Ok(m) => m.len(),
            Err(_) => 0,
        })
        .sum()
}

/// A repository with one commit of `n` different files.
fn files_repo(env: &Env, name: &str, n: u32) -> PathBuf {
    let files: String = (0..n)
        .map(|n| put(&format!("d{}/f{n}", n / 500), &n.to_string()))
        .collect();
    streamed(env, name, &streamed_commit(1, &files))
}

#[test]
fn the_cap_on_objects_is_the_one_the_server_says_and_raising_it_lets_more_in() {
    if !have_git() {
        return;
    }
    let env = Env::new();
    write(
        env.home.path(),
        "jigd.toml",
        b"[intake]\nhistory_objects_max = 1000\n",
    );
    let repo = files_repo(&env, "topado", 1_100);
    let path = repo.to_str().unwrap();
    for history in [&["--history"][..], &[]] {
        let mut all = vec!["--json", "git", "import", path, "--project", "topado"];
        all.extend(history);
        let o = env.jig(&all);
        assert_eq!(o.code, 2, "{history:?}: {}{}", o.stdout, o.stderr);
        let v: Value = serde_json::from_str(&o.stdout).unwrap();
        // The commit, its trees (the top one and 3) and its files.
        let details = &v["error"]["details"];
        assert_eq!(details["objects"], 1105, "{v}");
        assert_eq!(details["max_files"], 1000, "{v}");
    }
    let upload = ["--project", "topado", "git", "upload", "--dry-run", path];
    let o = env.jig(&upload);
    assert_eq!(o.code, 2, "{}{}", o.stdout, o.stderr);
    assert!(o.stderr.contains("1000"), "{}", o.stderr);
    // Nothing was sent and nothing was made.
    assert!(!env.home.path().join("uploads/.history").exists());
    assert_ne!(env.jig(&["--project", "topado", "log"]).code, 0);

    stop_server(&env);
    write(
        env.home.path(),
        "jigd.toml",
        b"[intake]\nhistory_objects_max = 2000\n",
    );
    env.json(&["git", "import", "--history", path, "--project", "topado"]);
}

#[test]
fn a_history_whose_trees_alone_pass_what_the_server_holds_is_said_before_anything_is_sent() {
    if !have_git() {
        return;
    }
    let env = Env::new();
    write(
        env.home.path(),
        "jigd.toml",
        b"[intake]\nimport_max_mb = 1\n",
    );
    // Each commit changes one of 500 files of one directory: its tree, of some 18 KiB, is new.
    let mut stream = String::new();
    for n in 1..=80u32 {
        let files: String = if n == 1 {
            (0..500)
                .map(|f| put(&format!("d/file{f:03}"), "x"))
                .collect()
        } else {
            put("d/file000", &n.to_string())
        };
        stream.push_str(&streamed_commit(n, &files));
    }
    let repo = streamed(&env, "arboles", &stream);
    let path = repo.to_str().unwrap();
    let o = env.jig(&[
        "--json",
        "git",
        "import",
        "--history",
        path,
        "--project",
        "arboles",
    ]);
    assert_eq!(o.code, 13, "{}{}", o.stdout, o.stderr);
    let v: Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(v["error"]["code"], "QuotaExceeded", "{v}");
    assert_eq!(v["error"]["details"]["max"], 1 << 20, "{v}");
    assert!(
        v["error"]["details"]["bytes"].as_u64().unwrap() > 1 << 20,
        "{v}"
    );
    assert!(!env.home.path().join("uploads/.history").exists());
    assert_ne!(env.jig(&["--project", "arboles", "log"]).code, 0);
}

#[test]
fn an_import_cut_halfway_leaves_no_project_and_entering_again_repeats_nothing() {
    if !have_git() {
        return;
    }
    let env = Env::new();
    // Files that do not compress and enough of them to take many requests.
    let mut noise = 1u64;
    let mut stream = String::new();
    for n in 1..=40u32 {
        let files: String = (0..100)
            .map(|f| {
                let text: String = (0..1_000)
                    .map(|_| {
                        noise = noise
                            .wrapping_mul(6_364_136_223_846_793_005)
                            .wrapping_add(1);
                        format!("{noise:016x}")
                    })
                    .collect();
                put(&format!("d{n}/f{f}"), &text)
            })
            .collect();
        stream.push_str(&streamed_commit(n, &files));
    }
    let repo = streamed(&env, "largo", &stream);
    let path = repo.to_str().unwrap();
    let import = ["git", "import", "--history", path, "--project", "largo"];
    let start = || {
        Command::new(env!("CARGO_BIN_EXE_jig"))
            .args(import)
            .current_dir(env.scratch.path())
            .env("JIG_HOME", env.home.path())
            .env("JIG_WORK", env.work.path())
            .env("JIG_JIGD", jigd_path())
            .env("JIG_DIE_WITH_PID", std::process::id().to_string())
            .env("JIG_AGENT", "prueba")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap()
    };
    let waiting = env.home.path().join("uploads/.history");
    let projects = env.home.path().join("projects");
    let staged = || {
        let entries = std::fs::read_dir(&projects).into_iter().flatten().flatten();
        entries
            .filter(|e| e.file_name().to_string_lossy().ends_with(".stage"))
            .count()
    };
    let until = |client: &mut std::process::Child, met: &mut dyn FnMut() -> bool| {
        while !met() {
            assert!(client.try_wait().unwrap().is_none(), "it ended first");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    };
    let gone = || assert_ne!(env.jig(&["--project", "largo", "log"]).code, 0);
    // The client dies with part of it sent.
    let mut client = start();
    until(&mut client, &mut || bytes_under(&waiting) > 0);
    client.kill().unwrap();
    client.wait().unwrap();
    gone();
    // The server dies while the rest is sent, and then while it builds the project.
    let sent = bytes_under(&waiting);
    let mut sending = || bytes_under(&waiting) > sent;
    let mut building = || staged() > 0;
    for met in [&mut sending as &mut dyn FnMut() -> bool, &mut building] {
        let mut client = start();
        until(&mut client, met);
        let pid = env.daemon_pid().unwrap().to_string();
        let _ = Command::new("kill").args(["-9", &pid]).status();
        client.kill().unwrap();
        client.wait().unwrap();
        stop_server(&env);
        gone();
    }

    // What was being applied when the server died is dropped and said, once: the server does not
    // try again what may have brought it down. The next time it is sent whole.
    let mut all = vec!["--json"];
    all.extend(import);
    let dropped = env.jig(&all);
    assert!(
        dropped.stdout.contains("history_apply_crashed"),
        "{}{}",
        dropped.stdout,
        dropped.stderr
    );
    gone();
    env.json(&import);
    // One change per commit, each once.
    let newest = || env.json(&["--project", "largo", "log"])["records"][0]["tx"].clone();
    assert_eq!(newest(), 40);
    let again = env.jig(&import);
    assert_ne!(again.code, 0, "{}{}", again.stdout, again.stderr);
    assert_eq!(newest(), 40);
    // What the cuts left half built is gone.
    assert_eq!(staged(), 0);
}

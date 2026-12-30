//! End-to-end tests of `jig`: real `jig` and `jigd` processes with temporary homes and folders roots.

use jig_fs::os::UnixStream;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Once;

use serde_json::Value;
use tempfile::TempDir;

#[cfg(target_os = "macos")]
mod volume;

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

struct Env {
    home: TempDir,
    work: TempDir,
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
    assert!(jigd.is_file(), "jigd not found at {}", jigd.display());
    jigd
}

impl Env {
    fn new() -> Env {
        Env {
            home: tempfile::Builder::new().prefix("h").tempdir().unwrap(),
            work: tempfile::Builder::new().prefix("w").tempdir().unwrap(),
        }
    }

    fn jig_in(&self, cwd: &Path, args: &[&str], autostart: bool) -> Out {
        self.jig_full(cwd, args, autostart, Some("agente-prueba"), &[])
    }

    /// Runs `jig` with an optional agent id (`JIG_AGENT`) and extra environment variables.
    fn jig_full(
        &self,
        cwd: &Path,
        args: &[&str],
        autostart: bool,
        agent: Option<&str>,
        extra_env: &[(&str, &str)],
    ) -> Out {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_jig"));
        cmd.args(args)
            .current_dir(cwd)
            .env("JIG_HOME", self.home.path())
            .env("JIG_WORK", self.work.path())
            .env("JIG_JIGD", jigd_path())
            .env("JIG_DIE_WITH_PID", std::process::id().to_string())
            .env_remove("JIG_AGENT")
            .env_remove("JIG_NO_AUTOSTART")
            .envs(extra_env.iter().copied());
        if let Some(agent) = agent {
            cmd.env("JIG_AGENT", agent);
        }
        if !autostart {
            cmd.env("JIG_NO_AUTOSTART", "1");
        }
        let o = cmd.output().unwrap();
        Out {
            code: o.status.code().unwrap(),
            stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
        }
    }

    fn jig(&self, cwd: &Path, args: &[&str]) -> Out {
        self.jig_in(cwd, args, true)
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

    fn kill_daemon(&self) {
        if let Some(pid) = self.daemon_pid() {
            let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }

    /// Imports a small synthetic project and returns its directory.
    fn project(&self, extra: &[(&str, &str)]) -> TempDir {
        let dir = tempfile::Builder::new().prefix("p").tempdir().unwrap();
        for i in 0..30 {
            write(
                dir.path(),
                &format!("src/m{}/f{}.txt", i / 5, i % 5),
                &format!("file {i}\n"),
            );
        }
        write(dir.path(), ".gitignore", ".env\n");
        for (p, c) in extra {
            write(dir.path(), p, c);
        }
        dir
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        self.kill_daemon();
    }
}

#[test]
fn a_git_verb_prints_its_jig_way_and_nothing_else() {
    let env = Env::new();
    let o = env.jig_in(env.work.path(), &["commit", "-m", "x"], false);
    assert_eq!(o.code, 2);
    assert!(
        o.stderr.contains("jig land") && !o.stderr.contains("uso: jig <"),
        "{}",
        o.stderr
    );
    assert!(o.stdout.is_empty());
}

#[test]
fn help_of_a_command_needs_no_server() {
    let env = Env::new();
    for args in [&["land", "--help"][..], &["sync", "-h"], &["help", "init"]] {
        let o = env.jig_in(env.work.path(), args, false);
        assert_eq!(o.code, 0, "{args:?}: {}", o.stderr);
        assert!(o.stdout.starts_with("jig "), "{args:?}: {}", o.stdout);
    }
    assert!(env.daemon_pid().is_none());
}

#[test]
fn version_names_the_server_only_when_it_is_up() {
    let env = Env::new();
    let own = format!("jig {}", env!("CARGO_PKG_VERSION"));
    for lang in ["es", "en"] {
        let speaking = [("JIG_LANG", lang)];
        let down = env.jig_full(env.work.path(), &["--version"], true, None, &speaking);
        assert_eq!(down.code, 0, "{}", down.stderr);
        let lines: Vec<&str> = down.stdout.lines().collect();
        assert_eq!(lines.len(), 2, "{}", down.stdout);
        assert!(lines[0] == own || lines[0].starts_with(&format!("{own} (trunk @")));
        assert_eq!(lines[1], "jigd: does not answer");
    }
    assert!(env.daemon_pid().is_none(), "version started jigd");
    let src = env.project(&[]);
    let imported = env.jig(
        env.work.path(),
        &["import", src.path().to_str().unwrap(), "--project", "demo"],
    );
    assert_eq!(imported.code, 0, "{}", imported.stderr);
    let up = env.jig(env.work.path(), &["version"]);
    assert!(
        up.stdout
            .contains(&format!("jigd {}", env!("CARGO_PKG_VERSION"))),
        "{}",
        up.stdout
    );
}

/// `jig init` in a directory named `name` with `files`, then `jig start` for an agent; returns the
/// main folder and the work folder.
fn init(env: &Env, base: &Path, name: &str, files: &[&str]) -> (PathBuf, PathBuf) {
    let src = base.join(name);
    std::fs::create_dir_all(&src).unwrap();
    for f in files {
        write(&src, f, "x\n");
    }
    let o = env.jig(&src, &["init"]);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert!(
        o.stdout.contains(&format!("proyecto {name} creado")),
        "{}",
        o.stdout
    );
    let main = PathBuf::from(o.stdout.lines().next().unwrap());
    assert_eq!(
        std::fs::canonicalize(&main).unwrap(),
        std::fs::canonicalize(&src).unwrap(),
        "{}",
        o.stdout
    );
    assert!(src.join(".jig/folder.json").is_file(), "{}", o.stdout);
    let started = env.jig(&src, &["start", "primer cambio", "--project", name]);
    assert_eq!(started.code, 0, "{}{}", started.stdout, started.stderr);
    let folder = PathBuf::from(started.stdout.lines().next().unwrap());
    (src, folder)
}

#[test]
fn release_of_unlanded_work_needs_discard() {
    let env = Env::new();
    let base = tempfile::tempdir().unwrap();
    let (_, folder) = init(&env, base.path(), "suelta", &["a.txt"]);
    write(&folder, "a.txt", "mio\n");
    let refused = env.jig(&folder, &["release"]);
    assert_eq!(refused.code, 16, "{}{}", refused.stdout, refused.stderr);
    for needle in ["1 archivo sin entrar", "a.txt", "jig release --discard"] {
        assert!(
            refused.stderr.contains(needle),
            "{needle}: {}",
            refused.stderr
        );
    }
    let asked = env.jig(&folder, &["release", "--json"]);
    assert_eq!(asked.code, 16, "{}", asked.stdout);
    assert!(asked.stdout.contains("\"Unlanded\""), "{}", asked.stdout);
    assert_eq!(read(&folder, "a.txt"), "mio\n");
    let elsewhere = env.jig(&folder, &["status", "--discard"]);
    assert_eq!(elsewhere.code, 2, "{}", elsewhere.stderr);
    let gone = env.jig(&folder, &["release", "--discard"]);
    assert_eq!(gone.code, 0, "{}", gone.stderr);
    assert!(gone.stdout.contains("Liberada"), "{}", gone.stdout);
}

#[test]
fn init_takes_an_empty_directory_and_one_with_files() {
    let env = Env::new();
    let base = tempfile::tempdir().unwrap();
    let (_, empty) = init(&env, base.path(), "vacio", &[]);
    write(&empty, "primero.txt", "hola\n");
    let landed = env.jig(&empty, &["land", "primer archivo"]);
    assert_eq!(landed.code, 0, "{}{}", landed.stdout, landed.stderr);

    let (src, full) = init(&env, base.path(), "lleno", &["a.txt", "d/b.txt"]);
    assert_eq!(read(&full, "d/b.txt"), "x\n");
    // With two projects, the imported directory still says which one is meant.
    let log = env.jig(&src.join("d"), &["log"]);
    assert_eq!(log.code, 0, "{}", log.stderr);
    let again = env.jig(&src, &["init"]);
    assert_ne!(again.code, 0);
    assert!(again.stderr.contains("jig status"), "{}", again.stderr);
    let inside = env.jig(&full, &["init"]);
    assert_eq!(inside.code, 2, "{}", inside.stderr);
}

#[cfg(unix)]
#[test]
fn open_prints_the_folder_and_hands_it_to_the_editor() {
    let env = Env::new();
    let base = tempfile::tempdir().unwrap();
    let (src, folder) = init(&env, base.path(), "demo", &["a.txt"]);
    let here = env.jig(&folder, &["open"]);
    let shown = |o: &Out| std::fs::canonicalize(o.stdout.trim()).unwrap();
    let real = std::fs::canonicalize(&folder).unwrap();
    assert_eq!(shown(&here), real, "{}", here.stderr);
    for target in ["1", "primer"] {
        let o = env.jig(&src, &["open", target]);
        assert_eq!(shown(&o), real, "{target}: {}", o.stderr);
    }
    assert_eq!(env.jig(&src, &["open", "nada"]).code, 2);

    // A stand-in `code`, alone on the PATH.
    let bin = tempfile::tempdir().unwrap();
    let marker = bin.path().join("abierto");
    let code = bin.path().join("code");
    std::fs::write(
        &code,
        format!("#!/bin/sh\necho \"$1\" > '{}'\n", marker.display()),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&code, std::fs::Permissions::from_mode(0o755)).unwrap();
    let o = env.jig_full(
        &folder,
        &["open", "--code"],
        true,
        Some("agente-prueba"),
        &[("PATH", bin.path().to_str().unwrap())],
    );
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(
        std::fs::canonicalize(std::fs::read_to_string(&marker).unwrap().trim()).unwrap(),
        real
    );
}

#[test]
fn without_a_terminal_no_agent_is_made_up() {
    let env = Env::new();
    let src = env.project(&[]);
    let imported = env.jig(
        env.work.path(),
        &["import", src.path().to_str().unwrap(), "--project", "demo"],
    );
    assert_eq!(imported.code, 0, "{}", imported.stderr);
    let start = || {
        env.jig_full(
            env.work.path(),
            &["start", "misma tarea"],
            true,
            None,
            &[("USER", "alguien")],
        )
    };
    let (a, b) = (start(), start());
    assert_eq!((a.code, b.code), (0, 0), "{}{}", a.stderr, b.stderr);
    assert_ne!(a.stdout.lines().next(), b.stdout.lines().next());
}

#[test]
fn update_without_an_address_says_it_is_not_configured() {
    let env = Env::new();
    let run = |args: &[&str]| {
        env.jig_full(
            env.work.path(),
            args,
            false,
            None,
            &[("JIG_UPDATE_URL", "")],
        )
    };
    let o = run(&["update"]);
    assert_eq!(o.code, 2, "{}", o.stderr);
    assert!(o.stderr.contains("no está configurada"), "{}", o.stderr);
    let j = run(&["update", "--check", "--json"]);
    let v: Value = serde_json::from_str(&j.stdout).unwrap();
    assert_eq!(v["status"], "unconfigured");
}

fn write(root: &Path, rel: &str, content: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, content).unwrap();
}

fn read(root: &Path, rel: &str) -> String {
    std::fs::read_to_string(root.join(rel)).unwrap()
}

/// Imports and starts a task; returns the folder path (the first line of `jig start`).
fn start(env: &Env, project: &Path, name: &str, task: &str) -> PathBuf {
    let out = env.jig(project, &["start", task, "--project", name]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    PathBuf::from(out.stdout.lines().next().unwrap())
}

#[test]
fn full_session_import_start_edit_test_land_log_show_cat_export() {
    let env = Env::new();
    let project = env.project(&[(
        "jig.toml",
        "[commands]\ntest = \"cat src/m0/f0.txt\"\ncheck = \"true\"\n",
    )]);
    let imported = env.jig(
        project.path(),
        &["import", ".", "--project", "demo", "--template"],
    );
    assert_eq!(imported.code, 0, "{}", imported.stderr);
    assert!(
        imported
            .stdout
            .starts_with("Importado @1  demo · 32 archivos"),
        "{}",
        imported.stdout
    );

    let folder = start(&env, project.path(), "demo", "cambiar el primer archivo");
    assert!(folder.starts_with(env.work.path()));
    assert!(read(&folder, ".jig/env").contains("JIG_FOLDER=demo-01"));

    write(&folder, "src/m0/f0.txt", "edited\n");
    write(&folder, "notes.md", "nota\n");
    let status = env.jig(&folder, &["status"]);
    assert_eq!(status.code, 0);
    assert!(
        status.stdout.contains("2 cambios por entrar"),
        "{}",
        status.stdout
    );
    assert!(status.stdout.contains("M src/m0/f0.txt"));
    assert!(status.stdout.contains("A notes.md"));

    let test = env.jig(&folder, &["test", "--full"]);
    assert_eq!(test.code, 0, "{}{}", test.stdout, test.stderr);
    assert!(
        test.stdout.starts_with("edited\n"),
        "the test command's output is shown as is"
    );
    assert!(test.stdout.contains("Pasó  pruebas · código 0"));
    assert!(test.stdout.contains("comprobante guardado"));

    let landed = env.jig(&folder, &["land", "primer", "cambio"]);
    assert_eq!(landed.code, 0, "{}{}", landed.stdout, landed.stderr);
    assert!(landed.stdout.starts_with("Entró @2 "), "{}", landed.stdout);
    assert!(
        landed.stdout.starts_with("Entró @2  primer cambio\n")
            && landed.stdout.contains("2 archivos: 1 modificado, 1 nuevo"),
        "{}",
        landed.stdout
    );
    assert!(
        landed.stdout.contains("check pasó en "),
        "{}",
        landed.stdout
    );

    let log = env.jig(&folder, &["log"]);
    assert!(log.stdout.contains("@2 ") && log.stdout.contains("primer cambio"));
    assert!(log.stdout.contains("@1 ") && log.stdout.contains("importación inicial"));
    let show = env.jig(&folder, &["show", "@2"]);
    assert!(show.stdout.contains("tarea: cambiar el primer archivo"));
    assert!(show.stdout.contains("agente-prueba · demo-01"));
    let cat = env.jig(&folder, &["cat", "@2", "src/m0/f0.txt"]);
    assert_eq!(cat.stdout, "edited\n");
    let old = env.jig(&folder, &["cat", "@1", "src/m0/f0.txt"]);
    assert_eq!(old.stdout, "file 0\n");

    let dest = env.work.path().join("out");
    let exp = env.jig(&folder, &["export", "@2", dest.to_str().unwrap()]);
    assert_eq!(exp.code, 0, "{}", exp.stderr);
    assert_eq!(read(&dest, "notes.md"), "nota\n");
    assert_eq!(read(&dest, "src/m0/f0.txt"), "edited\n");

    let folders = env.jig(&folder, &["folders"]);
    assert!(folders.stdout.contains("demo-01  busy"));
    let release = env.jig(&folder, &["release"]);
    assert!(release.stdout.contains("Liberada  demo-01"));
    let photos = env.jig(&folder, &["photos"]);
    assert!(
        photos.stdout.starts_with("Fotos  demo-01\n"),
        "{}",
        photos.stdout
    );
    // The photo `start` leaves is stored as `rebase`, and is not called that.
    let first = photos.stdout.lines().nth(1).unwrap_or_default();
    assert!(first.contains("  inicio  "), "{}", photos.stdout);
    let english = env.jig_full(&folder, &["photos"], true, None, &[("JIG_LANG", "en")]);
    let first = english.stdout.lines().nth(1).unwrap_or_default();
    assert!(first.contains("  start  "), "{}", english.stdout);
    assert!(!english.stdout.contains("rebase"), "{}", english.stdout);
}

/// What jig wrote down is Spanish; with `JIG_LANG=en` it is read in English wherever it is shown.
#[test]
fn in_english_what_jig_wrote_down_is_read_in_english() {
    let env = Env::new();
    let config = "[verify]\nmode = \"manual\"\n[commands]\ntest = \"sh t.sh\"\n";
    let project = env.project(&[("jig.toml", config), ("t.sh", "exit 0\n")]);
    let english = |cwd: &Path, args: &[&str]| {
        let o = env.jig_full(cwd, args, true, Some("a"), &[("JIG_LANG", "en")]);
        let all = format!("{}{}", o.stdout, o.stderr);
        for spanish in [
            "verde completo (",
            "batería",
            "repetición",
            "culpable",
            "revertido",
            "older jig",
        ] {
            assert!(!all.contains(spanish), "{args:?}: {all}");
        }
        (all, o.stdout)
    };
    english(project.path(), &["import", ".", "--project", "demo"]);
    let (_, started) = english(project.path(), &["start", "round tax", "--project", "demo"]);
    let folder = PathBuf::from(started.lines().next().unwrap());
    let (green, _) = english(&folder, &["verify", "--now", "--wait"]);
    assert!(green.starts_with("Green @1  all tests passed"), "{green}");
    let (status, _) = english(&folder, &["status"]);
    assert!(status.contains("trunk @1 · green"), "{status}");
    let (test, _) = english(&folder, &["test"]);
    assert!(test.contains("jig land"), "{test}");

    write(&folder, "t.sh", "echo AssertionError\nexit 1\n");
    let (release, _) = english(&folder, &["release"]);
    assert!(release.contains("jig release --discard"), "{release}");
    english(&folder, &["land", "round tax"]);
    let (red, _) = english(&folder, &["verify", "--now", "--wait"]);
    assert!(
        red.contains("broke a test · reverted as @3") && red.contains(" runs in "),
        "{red}"
    );
    let (log, _) = english(&folder, &["log"]);
    assert!(log.contains("reverted: AssertionError"), "{log}");
}

/// `verify --now --wait --json` answers with one JSON line, green or red, and its exit code says which.
#[test]
fn verify_wait_with_json_prints_json_green_or_red() {
    let env = Env::new();
    let config = "[verify]\nmode = \"manual\"\n[commands]\ntest = \"sh t.sh\"\n";
    let project = env.project(&[("jig.toml", config), ("t.sh", "exit 0\n")]);
    env.jig(project.path(), &["import", ".", "--project", "demo"]);
    let started = env.jig(project.path(), &["start", "t", "--project", "demo"]);
    let folder = PathBuf::from(started.stdout.lines().next().unwrap());
    let read = |args: &[&str]| {
        let o = env.jig(&folder, args);
        let v: Value = serde_json::from_str(o.stdout.trim())
            .unwrap_or_else(|e| panic!("{args:?} is not JSON ({e}): {}", o.stdout));
        (o.code, v)
    };
    let (code, green) = read(&["--json", "verify", "--now", "--wait"]);
    assert_eq!((code, &green["ok"]), (0, &Value::Bool(true)), "{green}");

    write(&folder, "t.sh", "exit 1\n");
    env.jig(&folder, &["land", "t"]);
    let (code, red) = read(&["--json", "verify", "--now", "--wait"]);
    assert_eq!(code, 1, "{red}");
    assert_eq!(red["ok"], true, "{red}");
}

#[test]
fn json_output_is_the_protocol_object() {
    let env = Env::new();
    let project = env.project(&[]);
    env.jig(project.path(), &["import", ".", "--project", "demo"]);
    let out = env.jig(project.path(), &["--json", "log", "--project", "demo"]);
    assert_eq!(out.code, 0);
    let v: Value = serde_json::from_str(out.stdout.trim()).unwrap();
    assert_eq!(v["ok"], true);
    assert_eq!(v["result"]["tip"], 1);
    let missing = env.jig(
        project.path(),
        &["--json", "show", "@9", "--project", "demo"],
    );
    assert_eq!(missing.code, 1);
    let v: Value = serde_json::from_str(missing.stdout.trim()).unwrap();
    assert_eq!(v["ok"], false);
    assert_eq!(v["error"]["code"], "NotFound");
}

#[test]
fn conflicts_exit_with_3_leave_the_trunk_alone_and_resolve_works() {
    let env = Env::new();
    let project = env.project(&[]);
    env.jig(
        project.path(),
        &["import", ".", "--project", "demo", "--template"],
    );
    let one = start(&env, project.path(), "demo", "uno");
    let two = start(&env, project.path(), "demo", "dos");
    assert_ne!(one, two);
    write(&one, "src/m0/f0.txt", "uno\n");
    write(&two, "src/m0/f0.txt", "dos\n");
    assert_eq!(env.jig(&one, &["land", "uno"]).code, 0);

    let conflict = env.jig(&two, &["land", "dos"]);
    assert_eq!(conflict.code, 3);
    assert!(
        conflict.stderr.contains("No entró  1 archivo choca con @2"),
        "{}",
        conflict.stderr
    );
    assert!(
        conflict
            .stderr
            .contains("src/m0/f0.txt  línea 1 · @2 agente-prueba «uno» · marcado en el archivo"),
        "{}",
        conflict.stderr
    );
    assert!(
        conflict.stderr.contains("tuyo    dos"),
        "{}",
        conflict.stderr
    );
    assert!(
        conflict.stderr.contains("tronco  uno"),
        "{}",
        conflict.stderr
    );
    assert!(
        conflict.stderr.contains("quita las marcas")
            && conflict
                .stderr
                .contains("y luego jig resolve src/m0/f0.txt")
            && conflict.stderr.contains("--theirs descarta TODO lo tuyo"),
        "{}",
        conflict.stderr
    );
    assert!(read(&two, "src/m0/f0.txt").contains("<<<<<<< mine"));
    let log = env.jig(&two, &["log"]);
    assert!(log.stdout.starts_with("demo @2"), "{}", log.stdout);

    let status = env.jig(&two, &["status"]);
    assert!(
        status.stdout.starts_with("Choque  1 archivo por arreglar"),
        "{}",
        status.stdout
    );
    let sync = env.jig(&two, &["sync"]);
    assert_eq!(sync.code, 3, "sync with open conflicts exits 3");

    let bad = env.jig(&two, &["resolve", "src/m0/f1.txt", "--mine"]);
    assert_eq!(bad.code, 2);
    let mine = env.jig(&two, &["resolve", "src/m0/f0.txt", "--mine"]);
    assert_eq!(mine.code, 0, "{}", mine.stderr);
    assert!(
        mine.stdout.contains("sin choques abiertos"),
        "{}",
        mine.stdout
    );
    let landed = env.jig(&two, &["land", "dos con mi versión"]);
    assert!(landed.stdout.starts_with("Entró @3 "), "{}", landed.stdout);
    assert_eq!(env.jig(&two, &["cat", "src/m0/f0.txt"]).stdout, "dos\n");

    write(&one, "src/m1/f1.txt", "uno otra vez\n");
    write(&two, "src/m1/f1.txt", "dos otra vez\n");
    env.jig(&one, &["land", "uno 2"]);
    assert_eq!(env.jig(&two, &["land", "dos 2"]).code, 3);
    assert_eq!(
        env.jig(&two, &["resolve", "src/m1/f1.txt", "--theirs"])
            .code,
        0
    );
    assert_eq!(read(&two, "src/m1/f1.txt"), "uno otra vez\n");
}

#[test]
fn a_clash_about_names_is_told_as_one_by_the_real_client_in_both_languages() {
    let env = Env::new();
    let project = env.project(&[]);
    env.jig(
        project.path(),
        &["import", ".", "--project", "demo", "--template"],
    );
    let one = start(&env, project.path(), "demo", "uno");
    let two = start(&env, project.path(), "demo", "dos");
    let rename = |root: &Path, to: &str| {
        std::fs::rename(root.join("src/m0/f0.txt"), root.join(to)).unwrap();
    };
    rename(&one, "src/m0/uno.txt");
    rename(&two, "src/m0/dos.txt");
    assert_eq!(env.jig(&one, &["land", "uno"]).code, 0);
    let refused = env.jig_full(
        &two,
        &["land", "dos"],
        true,
        Some("agente-prueba"),
        &[("JIG_LANG", "es")],
    );
    assert_eq!(refused.code, 3, "{}", refused.stderr);
    assert!(
        refused.stderr.contains("choques de nombres")
            && !refused.stderr.contains("TODOS tus cambios"),
        "{}",
        refused.stderr
    );
    let done = env.jig_full(
        &two,
        &["resolve", "src/m0/dos.txt", "--theirs"],
        true,
        Some("agente-prueba"),
        &[("JIG_LANG", "en")],
    );
    assert_eq!(done.code, 0, "{}{}", done.stdout, done.stderr);
    assert!(
        done.stdout.contains("--theirs: keeps src/m0/uno.txt.") && !done.stdout.contains("lines"),
        "{}",
        done.stdout
    );
}

#[test]
fn a_failing_check_exits_with_4_and_shows_its_output() {
    let env = Env::new();
    let project = env.project(&[(
        "jig.toml",
        "[commands]\ncheck = \"echo 'error[E0425]: no compila' >&2; exit 2\"\n",
    )]);
    env.jig(project.path(), &["import", ".", "--project", "demo"]);
    let folder = start(&env, project.path(), "demo", "romper");
    write(&folder, "a.txt", "a\n");
    let out = env.jig(&folder, &["land", "rompe"]);
    assert_eq!(out.code, 4);
    assert!(
        out.stderr.contains("check falló con código 2"),
        "{}",
        out.stderr
    );
    assert!(out.stderr.contains("error[E0425]: no compila"));
    let log = env.jig(&folder, &["--json", "log"]);
    let v: Value = serde_json::from_str(log.stdout.trim()).unwrap();
    assert_eq!(v["result"]["tip"], 1);
}

#[test]
fn usage_errors_and_missing_folder_marker_exit_with_2() {
    let env = Env::new();
    let plain = tempfile::tempdir().unwrap();
    let out = env.jig(plain.path(), &["status"]);
    assert_eq!(out.code, 2);
    // What happened, and the one thing to do next.
    assert_eq!(out.stderr.lines().count(), 2, "{}", out.stderr);
    assert!(out.stderr.contains("no tiene .jig/folder.json"));
    assert!(
        out.stderr.contains("\n  siguiente: jig start"),
        "{}",
        out.stderr
    );
    assert_eq!(env.jig(plain.path(), &["frobnicate"]).code, 2);
    assert_eq!(env.jig(plain.path(), &["land"]).code, 2);
    assert_eq!(env.jig(plain.path(), &["import", "."]).code, 2);
    let no_projects = env.jig(plain.path(), &["log"]);
    assert_eq!(no_projects.code, 2);
    assert!(no_projects.stderr.contains("No hay proyectos"));
}

#[test]
fn a_push_from_a_loose_folder_picks_no_project() {
    let env = Env::new();
    let project = env.project(&[]);
    env.jig(project.path(), &["import", ".", "--project", "demo"]);
    let loose = tempfile::tempdir().unwrap();
    for args in [
        &["push", "--dry-run"][..],
        &["push", "--check-tip"][..],
        &["push", "https://h.test", "otro", "--confirm", "x"][..],
    ] {
        let out = env.jig(loose.path(), args);
        assert_eq!(out.code, 2, "{}{}", out.stdout, out.stderr);
        for needle in ["--project", "demo", "jig init"] {
            assert!(out.stderr.contains(needle), "{needle}: {}", out.stderr);
        }
    }
    for (dir, args) in [
        (
            loose.path(),
            &["push", "--dry-run", "--project", "demo"][..],
        ),
        (project.path(), &["push", "--dry-run"][..]),
    ] {
        let out = env.jig(dir, args);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    }
}

#[test]
fn an_unreachable_server_exits_with_5_and_autostart_can_be_disabled() {
    let env = Env::new();
    let dir = tempfile::tempdir().unwrap();
    let out = env.jig_in(dir.path(), &["log", "--project", "demo"], false);
    assert_eq!(out.code, 5);
    assert!(out.stderr.contains("No se pudo hablar con jigd"));
    assert!(
        !env.home.path().join("jigd.sock").exists(),
        "nothing was started"
    );
    let started = env.jig(dir.path(), &["log", "--project", "demo"]);
    assert_eq!(
        started.code, 1,
        "the server started and answered NotFound: {}",
        started.stderr
    );
    assert!(env.home.path().join("jigd.sock").exists());
}

#[test]
fn jig_test_runs_with_the_folder_env_and_reports_failures() {
    let env = Env::new();
    let project = env.project(&[]);
    env.jig(project.path(), &["import", ".", "--project", "demo"]);
    let folder = start(&env, project.path(), "demo", "entorno");
    let ok = env.jig(
        &folder,
        &[
            "test",
            "--",
            "sh",
            "-c",
            "echo slot=$JIG_SLOT folder=$JIG_FOLDER base=$JIG_PORT_BASE",
        ],
    );
    assert_eq!(ok.code, 0, "{}{}", ok.stdout, ok.stderr);
    assert!(
        ok.stdout.contains("slot=1 folder=demo-01 base=20010"),
        "{}",
        ok.stdout
    );
    let fail = env.jig(&folder, &["test", "--", "sh", "-c", "echo roto; exit 3"]);
    assert_eq!(fail.code, 1);
    assert!(fail.stdout.contains("roto"));
    assert!(
        fail.stdout.contains("Falló  pruebas · código 3"),
        "{}",
        fail.stdout
    );
    let none = env.jig(&folder, &["test", "--full"]);
    assert_eq!(none.code, 2);
    assert!(none.stderr.contains("No hay comando de pruebas"));
    let light = env.jig(&folder, &["test"]);
    assert_eq!(light.code, 0, "{}{}", light.stdout, light.stderr);
    assert!(
        light.stdout.contains("No hay nada ligero que correr") && light.stdout.contains("jig land"),
        "{}",
        light.stdout
    );
    let changing = env.jig(
        &folder,
        &["test", "--", "sh", "-c", "echo x >> touched.txt"],
    );
    assert!(
        changing
            .stdout
            .contains("sin comprobante (la carpeta cambió o no se pudo guardar)"),
        "{}",
        changing.stdout
    );
    let receipts = env.home.path().join("projects/demo/receipts");
    let dirs: Vec<_> = std::fs::read_dir(receipts)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(dirs.len(), 1, "both runs probed the same content");
    assert_eq!(std::fs::read_dir(&dirs[0]).unwrap().count(), 2);
}

#[test]
fn start_reports_other_folders_zones_and_the_same_task_returns_the_same_folder() {
    let env = Env::new();
    let project = env.project(&[]);
    env.jig(project.path(), &["import", ".", "--project", "demo"]);
    let one = start(&env, project.path(), "demo", "primera");
    write(&one, "src/m0/f0.txt", "changed\n");
    env.jig(&one, &["status"]);
    env.jig(&one, &["--json", "sync"]);
    let again = env.jig(project.path(), &["start", "primera", "--project", "demo"]);
    assert_eq!(again.stdout.lines().next().unwrap(), one.to_str().unwrap());
    assert!(again.stdout.contains("ya la tenías"));
    let second = env.jig(
        project.path(),
        &["start", "segunda", "--project", "demo", "--agent", "otro"],
    );
    // `start` only counts the folders of others; which they are and their files, `jig folders`.
    assert!(
        second
            .stdout
            .contains("1 carpeta con cambios sin entrar · jig folders la lista"),
        "{}",
        second.stdout
    );
    assert!(
        !second.stdout.contains("demo-01") && !second.stdout.contains("src/m0/f0.txt"),
        "{}",
        second.stdout
    );
    let folders = env.jig(project.path(), &["folders", "--project", "demo"]);
    for said in ["demo-01", "\"primera\"", "src/m0/f0.txt"] {
        assert!(folders.stdout.contains(said), "{said}: {}", folders.stdout);
    }
}

#[test]
fn the_server_dies_between_commands_and_jig_starts_it_again() {
    let env = Env::new();
    let project = env.project(&[]);
    env.jig(project.path(), &["import", ".", "--project", "demo"]);
    let folder = start(&env, project.path(), "demo", "reinicio");
    write(&folder, "a.txt", "antes\n");
    assert_eq!(env.jig(&folder, &["land", "antes del corte"]).code, 0);
    write(&folder, "b.txt", "borrador\n");
    let pid = env.daemon_pid().unwrap();
    env.kill_daemon();
    assert!(env.daemon_pid().is_none());
    let status = env.jig(&folder, &["status"]);
    assert_eq!(status.code, 0, "{}", status.stderr);
    assert!(status.stdout.contains("A b.txt"));
    assert_ne!(env.daemon_pid().unwrap(), pid);
    let landed = env.jig(&folder, &["land", "después del corte"]);
    assert!(landed.stdout.starts_with("Entró @3 "), "{}", landed.stdout);
}

#[test]
fn a_new_project_says_which_env_files_entered_or_stayed_out() {
    let env = Env::new();
    let project = env.project(&[]);
    write(project.path(), "config/.env", "TOKEN=1");
    write(project.path(), ".gitignore", "");
    let out = env.jig(project.path(), &["import", ".", "--project", "demo"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    for needle in ["ENTRARON", "config/.env", ".gitignore", "[scan]"] {
        assert!(out.stdout.contains(needle), "{needle}: {}", out.stdout);
    }
    assert!(!out.stdout.contains("TOKEN"), "{}", out.stdout);
    write(project.path(), "jig.toml", "[scan]\nenv = \"block\"\n");
    let out = env.jig(project.path(), &["import", ".", "--project", "otro"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    for needle in ["NO entr", "config/.env (", "): lo bloquea [scan]"] {
        assert!(out.stdout.contains(needle), "{needle}: {}", out.stdout);
    }
    assert!(!out.stdout.contains("TOKEN"), "{}", out.stdout);
}

#[test]
fn an_autostarted_server_does_not_inherit_the_environment_of_the_agent_that_started_it() {
    let env = Env::new();
    // The check can see a variable only if jigd itself holds it and the project passes it through.
    let project = env.project(&[(
        "jig.toml",
        "[commands]\nenv_passthrough = [\"AGENT_API_KEY_FOR_TEST\"]\ncheck = \"test -z \\\"$AGENT_API_KEY_FOR_TEST\\\"\"\n",
    )]);
    let secret = [("AGENT_API_KEY_FOR_TEST", "not-a-real-key")];
    let first = env.jig_full(
        project.path(),
        &["import", ".", "--project", "demo", "--template"],
        true,
        Some("a1"),
        &secret,
    );
    assert_eq!(first.code, 0, "{}{}", first.stdout, first.stderr);
    let started = env.jig_full(
        project.path(),
        &["start", "tarea", "--project", "demo"],
        true,
        Some("a1"),
        &secret,
    );
    assert_eq!(started.code, 0, "{}{}", started.stdout, started.stderr);
    let folder = PathBuf::from(started.stdout.lines().next().unwrap());
    write(&folder, "nuevo.txt", "x\n");
    let landed = env.jig_full(&folder, &["land", "entra"], true, Some("a1"), &secret);
    assert_eq!(
        landed.code, 0,
        "the server inherited the agent's secret: {}{}",
        landed.stdout, landed.stderr
    );
}

#[test]
fn land_refuses_a_mass_deletion_until_it_is_asked_for_explicitly() {
    let env = Env::new();
    let project = env.project(&[]);
    env.jig(project.path(), &["import", ".", "--project", "demo"]);
    let folder = start(&env, project.path(), "demo", "limpiar");
    for i in 0..25 {
        std::fs::remove_file(folder.join(format!("src/m{}/f{}.txt", i / 5, i % 5))).unwrap();
    }
    let refused = env.jig(&folder, &["land", "borro mucho"]);
    assert_eq!(refused.code, 2, "{}{}", refused.stdout, refused.stderr);
    assert!(
        refused.stderr.contains("--allow-mass-delete"),
        "{}",
        refused.stderr
    );
    assert!(refused.stderr.contains("25"), "{}", refused.stderr);
    let forced = env.jig(&folder, &["land", "borro mucho", "--allow-mass-delete"]);
    assert_eq!(forced.code, 0, "{}{}", forced.stdout, forced.stderr);
    assert!(forced.stdout.starts_with("Entró @2"), "{}", forced.stdout);
}

#[test]
fn without_an_agent_id_two_starts_of_the_same_task_get_different_folders() {
    let env = Env::new();
    let project = env.project(&[]);
    let anonymous = |args: &[&str]| env.jig_full(project.path(), args, true, None, &[]);
    assert_eq!(anonymous(&["import", ".", "--project", "demo"]).code, 0);
    let first = anonymous(&["start", "misma tarea", "--project", "demo"]);
    let second = anonymous(&["start", "misma tarea", "--project", "demo"]);
    assert_eq!(first.code, 0, "{}{}", first.stdout, first.stderr);
    assert_eq!(second.code, 0, "{}{}", second.stdout, second.stderr);
    assert_ne!(
        first.stdout.lines().next(),
        second.stdout.lines().next(),
        "two agents with the same task text shared a folder"
    );
    // With an explicit agent the same task comes back to the same folder.
    let named = |args: &[&str]| env.jig_full(project.path(), args, true, Some("claude-1"), &[]);
    let a = named(&["start", "otra tarea", "--project", "demo"]);
    let b = named(&["start", "otra tarea", "--project", "demo"]);
    assert_eq!(a.stdout.lines().next(), b.stdout.lines().next());
}

/// A folder's marker names the real server's home and socket. An explicit `JIG_HOME` or `--home` must still win: a
/// harness that runs `jig` against its own home from a directory inside a folder (the lab of the real-project test lives
/// under the work folder) must never reach the real server (found when `real_project` created a project in the real home).
#[test]
fn an_explicit_home_wins_over_the_folder_marker() {
    let real = Env::new();
    let project = real.project(&[]);
    let imported = real.jig(
        project.path(),
        &["import", ".", "--project", "demo", "--template"],
    );
    assert_eq!(imported.code, 0, "{}", imported.stderr);
    let folder = start(&real, project.path(), "demo", "tarea");
    let marker = read(&folder, ".jig/folder.json");
    assert!(marker.contains(&real.home.path().to_string_lossy().into_owned()));

    // Another home, no server there, no autostart: the marker's server must not be reached.
    let other = Env::new();
    let out = other.jig_in(&folder, &["folders"], false);
    assert_eq!(
        out.code, 5,
        "reached the marker's server: {}{}",
        out.stdout, out.stderr
    );
    assert!(!other.home.path().join("jigd.sock").exists());

    // With `--home` it is the same.
    let flagged = real.jig_full(
        &folder,
        &["folders", "--home", &other.home.path().to_string_lossy()],
        false,
        None,
        &[("JIG_HOME", &other.home.path().to_string_lossy())],
    );
    assert_eq!(flagged.code, 5, "{}{}", flagged.stdout, flagged.stderr);

    // The folder's own home keeps working from inside the folder.
    let own = real.jig(&folder, &["folders"]);
    assert_eq!(own.code, 0, "{}{}", own.stdout, own.stderr);
}

const NINE: &str = "l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nl9\n";

#[test]
fn land_leads_with_the_result_names_the_check_and_keeps_the_notes_file_out() {
    let env = Env::new();
    let project = env.project(&[("jig.toml", "[commands]\ncheck = \"true\"\n")]);
    env.jig(
        project.path(),
        &["import", ".", "--project", "demo", "--template"],
    );
    let folder = start(&env, project.path(), "demo", "con nota");
    write(&folder, "src/m0/f0.txt", "cambiado\n");
    write(&folder, "nota.md", "# Por qué\nporque sí\n");
    let landed = env.jig(&folder, &["land", "cambia f0", "--notes-file", "nota.md"]);
    assert_eq!(landed.code, 0, "{}{}", landed.stdout, landed.stderr);
    let lines: Vec<&str> = landed.stdout.lines().collect();
    assert_eq!(lines[0], "Entró @2  cambia f0", "{}", landed.stdout);
    assert!(
        landed.stdout.contains("1 archivo modificado"),
        "{}",
        landed.stdout
    );
    assert!(
        landed
            .stdout
            .contains("tu archivo de notas nota.md no entró"),
        "{}",
        landed.stdout
    );
    assert!(landed.stdout.contains("--notes -"), "{}", landed.stdout);
    assert!(
        landed.stdout.contains("check pasó en ") && landed.stdout.contains(" ms: true"),
        "{}",
        landed.stdout
    );
    assert!(!folder.join("nota.md").exists());
    let shown = env.jig(&folder, &["show", "@2"]);
    assert!(shown.stdout.contains("porque sí"), "{}", shown.stdout);
    assert!(!shown.stdout.contains("A nota.md"), "{}", shown.stdout);
    assert!(
        env.jig(&folder, &["status"])
            .stdout
            .contains("Nada que entrar")
    );

    let released = env.jig(&folder, &["release"]);
    assert!(!released.stdout.contains("foto"), "{}", released.stdout);
    let again = env.jig(project.path(), &["start", "otra", "--project", "demo"]);
    assert!(
        again.stdout.contains("lista en @2 · otra") && again.stdout.contains("limpia · "),
        "{}",
        again.stdout
    );
}

#[test]
fn a_conflict_is_marked_only_where_it_clashes_and_every_way_out_says_what_it_drops() {
    let env = Env::new();
    let project = env.project(&[("doc.txt", NINE)]);
    env.jig(
        project.path(),
        &["import", ".", "--project", "demo", "--template"],
    );
    let one = start(&env, project.path(), "demo", "uno");
    let two = start(&env, project.path(), "demo", "dos");
    write(
        &one,
        "doc.txt",
        &NINE.replace("l2", "ONE").replace("l5", "FIVE-A"),
    );
    write(
        &two,
        "doc.txt",
        &NINE.replace("l5", "FIVE-B").replace("l8", "TWO"),
    );
    assert_eq!(env.jig(&one, &["land", "uno cambia doc"]).code, 0);

    let sync = env.jig(&two, &["sync"]);
    assert_eq!(sync.code, 3, "{}{}", sync.stdout, sync.stderr);
    assert!(
        sync.stdout
            .starts_with("Choque  al día con @2 · 1 archivo por arreglar"),
        "{}",
        sync.stdout
    );
    assert!(
        sync.stdout.contains("tuyo sin entrar: 1 archivo"),
        "{}",
        sync.stdout
    );
    assert!(
        sync.stdout
            .contains("doc.txt  línea 5 · @2 agente-prueba «uno cambia doc»"),
        "{}",
        sync.stdout
    );
    assert!(
        sync.stdout.contains("jig resolve doc.txt"),
        "{}",
        sync.stdout
    );
    assert!(
        sync.stdout.contains("--theirs descarta TODO lo tuyo"),
        "{}",
        sync.stdout
    );
    let marked = read(&two, "doc.txt");
    assert_eq!(marked.matches("<<<<<<< mine").count(), 1, "{marked}");
    assert!(
        marked.contains("l1\nONE\nl3") && marked.ends_with("l6\nl7\nTWO\nl9\n"),
        "{marked}"
    );

    let refused = env.jig(&two, &["resolve", "doc.txt"]);
    assert_eq!(refused.code, 2);
    assert!(
        refused.stderr.contains("todavía tiene marcas"),
        "{}",
        refused.stderr
    );
    let theirs = env.jig(&two, &["resolve", "doc.txt", "--theirs"]);
    assert_eq!(theirs.code, 0, "{}", theirs.stderr);
    assert!(
        theirs
            .stdout
            .contains("descartados 2 tramos de tu trabajo (+2 −2 líneas)"),
        "{}",
        theirs.stdout
    );
    assert_eq!(
        read(&two, "doc.txt"),
        NINE.replace("l2", "ONE").replace("l5", "FIVE-A")
    );

    let topic = env.jig(&two, &["help", "conflictos"]);
    assert!(
        topic
            .stdout
            .contains("jig resolve <ruta>   cierra el archivo"),
        "{}",
        topic.stdout
    );
    assert!(topic.stdout.contains("Último recurso"), "{}", topic.stdout);
}

#[test]
fn jig_diff_shows_the_draft_and_a_landed_change() {
    let env = Env::new();
    let project = env.project(&[("doc.txt", NINE)]);
    env.jig(
        project.path(),
        &["import", ".", "--project", "demo", "--template"],
    );
    let folder = start(&env, project.path(), "demo", "diff");
    write(&folder, "doc.txt", &NINE.replace("l5", "FIVE"));
    write(&folder, "otro.txt", "hola\n");
    let draft = env.jig(&folder, &["diff"]);
    assert_eq!(draft.code, 0, "{}{}", draft.stdout, draft.stderr);
    assert!(
        draft
            .stdout
            .starts_with("2 archivos  +2 -1  borrador contra su base @1"),
        "{}",
        draft.stdout
    );
    assert!(draft.stdout.contains("-l5\n+FIVE\n"), "{}", draft.stdout);
    let one = env.jig(&folder, &["diff", "otro.txt"]);
    assert!(
        one.stdout.contains("(solo otro.txt)") && !one.stdout.contains("doc.txt"),
        "{}",
        one.stdout
    );
    assert_eq!(env.jig(&folder, &["land", "dos cambios"]).code, 0);
    let by_tx = env.jig(&folder, &["diff", "@2"]);
    let by_show = env.jig(&folder, &["show", "@2", "--diff"]);
    assert_eq!(by_tx.stdout, by_show.stdout);
    assert!(
        by_tx.stdout.contains("\notro.txt  +1 -0") && by_tx.stdout.contains("+FIVE"),
        "{}",
        by_tx.stdout
    );
    let filtered = env.jig(&folder, &["diff", "@2", "doc.txt"]);
    assert!(!filtered.stdout.contains("otro.txt"), "{}", filtered.stdout);
}

#[test]
fn jig_diff_ranges_renames_stat_all_and_no_photo_per_call() {
    let env = Env::new();
    let body: String = (0..20).map(|n| format!("contenido {n}\n")).collect();
    let project = env.project(&[("doc.txt", NINE), ("viejo.txt", &body)]);
    env.jig(
        project.path(),
        &["import", ".", "--project", "demo", "--template"],
    );
    let folder = start(&env, project.path(), "demo", "diff modos");

    // Two draft diffs in a row, with an edit between them, record no photo of their own.
    let photos = |env: &Env| env.jig(&folder, &["photos"]).stdout.lines().count();
    let before = photos(&env);
    write(&folder, "doc.txt", &NINE.replace("l5", "FIVE"));
    let a = env.jig(&folder, &["diff"]);
    let b = env.jig(&folder, &["diff"]);
    assert_eq!(a.stdout, b.stdout);
    write(&folder, "doc.txt", &NINE.replace("l5", "CINCO"));
    assert_eq!(env.jig(&folder, &["diff"]).code, 0);
    assert_eq!(photos(&env), before);

    // A rename with two edits, and a range over two changes.
    std::fs::remove_file(folder.join("viejo.txt")).unwrap();
    write(
        &folder,
        "nuevo.txt",
        &body
            .replace("contenido 2\n", "X\n")
            .replace("contenido 7\n", "Y\n"),
    );
    assert_eq!(env.jig(&folder, &["land", "uno"]).code, 0);
    write(&folder, "otro.txt", "hola\n");
    assert_eq!(env.jig(&folder, &["land", "dos"]).code, 0);
    let one = env.jig(&folder, &["diff", "@2"]);
    assert!(
        one.stdout.contains("viejo.txt → nuevo.txt (")
            && one.stdout.contains("-contenido 2\n+X\n")
            && !one.stdout.contains("otro.txt"),
        "{}",
        one.stdout
    );
    let range = env.jig(&folder, &["diff", "@1..@3"]);
    assert_eq!(range.code, 0, "{}{}", range.stdout, range.stderr);
    assert!(
        range.stdout.starts_with("3 archivos  +")
            && range.stdout.contains("@1..@3")
            && range.stdout.contains("\notro.txt  +")
            && range.stdout.contains("-l5\n+CINCO\n"),
        "{}",
        range.stdout
    );
    let open = env.jig(&folder, &["diff", "@2.."]);
    assert!(
        open.stdout.starts_with("otro.txt  +") && open.stdout.contains("(diferencia neta)"),
        "{}",
        open.stdout
    );
    assert_ne!(env.jig(&folder, &["diff", "@x..@2"]).code, 0);

    // --stat is only the list; --all is every text, and they exclude each other.
    let stat = env.jig(&folder, &["diff", "@1..@3", "--stat"]);
    assert!(
        stat.stdout.contains("M +1 -1  doc.txt")
            && stat.stdout.contains("R +2 -2  viejo.txt → nuevo.txt")
            && !stat.stdout.contains("@@"),
        "{}",
        stat.stdout
    );
    let all = env.jig(&folder, &["diff", "@1..@3", "--all"]);
    assert_eq!(all.code, 0, "{}{}", all.stdout, all.stderr);
    assert!(
        all.stdout.contains("@@") && all.stdout.contains("otro.txt"),
        "{}",
        all.stdout
    );
    assert_ne!(env.jig(&folder, &["diff", "--stat", "--all"]).code, 0);
}

#[test]
fn jig_diff_with_many_files_lists_all_and_says_how_to_ask_for_the_rest() {
    let env = Env::new();
    let project = env.project(&[("a.txt", "a\n")]);
    env.jig(
        project.path(),
        &["import", ".", "--project", "demo", "--template"],
    );
    let folder = start(&env, project.path(), "demo", "muchos");
    for i in 0..8 {
        let body: String = (0..4000)
            .map(|n| format!("archivo {i} línea {n}\n"))
            .collect();
        write(&folder, &format!("big/f{i}.txt"), &body);
    }
    let cut = env.jig(&folder, &["diff"]);
    assert_eq!(cut.code, 0, "{}{}", cut.stdout, cut.stderr);
    assert!(
        cut.stdout.contains("recortado: sin texto por el tope")
            && cut.stdout.contains("jig diff --all")
            && cut.stdout.contains("jig diff --stat"),
        "{}",
        &cut.stdout[cut.stdout.len().saturating_sub(900)..]
    );
    for i in 0..8 {
        assert!(cut.stdout.contains(&format!("big/f{i}.txt")), "falta f{i}");
    }
    let all = env.jig(&folder, &["diff", "--all"]);
    assert!(!all.stdout.contains("recortado"), "{}", all.stdout.len());
    let headed = |l: &&str| l.starts_with("big/f") && l.contains("  +");
    assert_eq!(all.stdout.lines().filter(headed).count(), 8);
    let json = env.jig(&folder, &["diff", "--all", "--json"]);
    let v: serde_json::Value = serde_json::from_str(json.stdout.trim()).unwrap();
    assert_eq!(v["result"]["files"].as_array().unwrap().len(), 8);
}

#[test]
fn log_searches_the_reasons_of_a_trunk_other_than_the_folders() {
    let env = Env::new();
    let project = env.project(&[]);
    let imported = env.jig(
        project.path(),
        &["import", ".", "--project", "demo", "--template"],
    );
    assert_eq!(imported.code, 0, "{}", imported.stderr);
    let folder = start(&env, project.path(), "demo", "en principal");
    let made = env.jig(
        &folder,
        &[
            "trunk",
            "create",
            "v1",
            "--from",
            "principal@1",
            "--purpose",
            "arreglos",
        ],
    );
    assert_eq!(made.code, 0, "{}{}", made.stdout, made.stderr);
    let out = env.jig(
        project.path(),
        &["--trunk", "v1", "--project", "demo", "start", "en v1"],
    );
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let other = PathBuf::from(out.stdout.lines().next().unwrap());
    write(&other, "src/azul.txt", "x\n");
    let landed = env.jig(&other, &["land", "arregla el sello azul"]);
    assert_eq!(landed.code, 0, "{}{}", landed.stdout, landed.stderr);

    let found = env.jig(&folder, &["log", "--trunk", "v1", "--text", "SELLO azul"]);
    assert_eq!(found.code, 0, "{}{}", found.stdout, found.stderr);
    assert!(
        found.stdout.contains("arregla el sello azul"),
        "{}",
        found.stdout
    );
    let here = env.jig(&folder, &["log", "--text", "sello azul"]);
    assert!(
        !here.stdout.contains("arregla el sello azul"),
        "{}",
        here.stdout
    );
}

#[test]
fn jigd_says_its_version_and_an_older_server_is_said_to_be_older() {
    let o = Command::new(jigd_path()).arg("--version").output().unwrap();
    assert!(o.status.success(), "{o:?}");
    let said = String::from_utf8_lossy(&o.stdout);
    let own = format!("jigd {}", env!("CARGO_PKG_VERSION"));
    assert!(said.starts_with(&own), "{said}");

    let env = Env::new();
    let src = env.project(&[]);
    let imported = env.jig(
        env.work.path(),
        &["import", src.path().to_str().unwrap(), "--project", "demo"],
    );
    assert_eq!(imported.code, 0, "{}", imported.stderr);
    // The server that runs here says no release: it is older than a `jig` of one.
    let newer = [("JIG_ASSUME_BUILT_FROM", "99999")];
    let o = env.jig_full(env.work.path(), &["--version"], true, None, &newer);
    assert!(o.stderr.contains("anterior a este jig"), "{}", o.stderr);
    assert_eq!(o.stdout.lines().count(), 2, "{}", o.stdout);
    let same = env.jig(env.work.path(), &["--version"]);
    assert!(
        !same.stderr.contains("anterior a este jig"),
        "{}",
        same.stderr
    );
}

#[test]
fn git_upload_without_git_says_that_git_is_needed() {
    let env = Env::new();
    let repo = tempfile::tempdir().unwrap();
    let none = tempfile::tempdir().unwrap();
    let path = [("PATH", none.path().to_str().unwrap())];
    let o = env.jig_full(
        env.work.path(),
        &[
            "git",
            "upload",
            repo.path().to_str().unwrap(),
            "--project",
            "demo",
        ],
        true,
        None,
        &path,
    );
    assert_ne!(o.code, 0);
    assert!(
        o.stderr
            .contains("necesitas git instalado para subir un repositorio git"),
        "{}",
        o.stderr
    );
    assert!(!o.stderr.contains("os error"), "{}", o.stderr);
}

#[test]
fn init_and_import_say_which_files_were_left_out() {
    let env = Env::new();
    let base = tempfile::tempdir().unwrap();
    let src = base.path().join("grande");
    std::fs::create_dir_all(src.join("datos")).unwrap();
    write(&src, "a.txt", "x\n");
    std::fs::write(src.join("datos/peso.csv"), vec![b'a'; 11 << 20]).unwrap();
    let dir = src.to_str().unwrap();
    // `init` makes its directory a jig folder: the `--json` one takes another copy.
    let other = base.path().join("grande-json");
    std::fs::create_dir_all(other.join("datos")).unwrap();
    write(&other, "a.txt", "x\n");
    std::fs::write(other.join("datos/peso.csv"), vec![b'a'; 11 << 20]).unwrap();
    let said = env.jig(base.path(), &["import", dir, "--project", "otro"]);
    assert_eq!(said.code, 0, "{}{}", said.stdout, said.stderr);
    for needle in ["NO entr", "datos/peso.csv (11,0 MiB)", "max_file_bytes"] {
        assert!(said.stdout.contains(needle), "{needle}: {}", said.stdout);
    }
    let said = env.jig(&src, &["init"]);
    assert_eq!(said.code, 0, "{}{}", said.stdout, said.stderr);
    for needle in ["NO entr", "datos/peso.csv (11,0 MiB)", "max_file_bytes"] {
        assert!(said.stdout.contains(needle), "{needle}: {}", said.stdout);
    }
    let other = other.to_str().unwrap();
    // The import first: afterwards `init` leaves the directory as a main folder.
    for args in [
        &["import", other, "--project", "cuatro", "--json"][..],
        &["init", other, "--project", "tres", "--json"][..],
    ] {
        let said = env.jig(base.path(), args);
        let reply: Value = serde_json::from_str(&said.stdout).unwrap();
        let left = &reply["result"]["excluded"][0];
        assert_eq!(left["path"], "datos/peso.csv", "{reply}");
        assert_eq!(left["size"], 11 << 20, "{reply}");
    }
}

#[test]
fn init_says_which_symlinks_leave_the_folder() {
    let env = Env::new();
    let base = tempfile::tempdir().unwrap();
    let src = base.path().join("enlaces");
    std::fs::create_dir_all(&src).unwrap();
    write(base.path(), "fuera.txt", "x\n");
    write(&src, "a.txt", "x\n");
    jig_fs::os::symlink("a.txt", src.join("dentro")).unwrap();
    jig_fs::os::symlink("../fuera.txt", src.join("sale")).unwrap();
    let said = env.jig(&src, &["init"]);
    assert_eq!(said.code, 0, "{}{}", said.stdout, said.stderr);
    for needle in [
        "NO entr",
        "sale: es un enlace simbólico que sale del proyecto",
    ] {
        assert!(said.stdout.contains(needle), "{needle}: {}", said.stdout);
    }
    assert!(!said.stdout.contains("max_file_bytes"), "{}", said.stdout);
    let other = base.path().join("enlaces-json");
    std::fs::create_dir_all(&other).unwrap();
    write(&other, "a.txt", "x\n");
    jig_fs::os::symlink("../fuera.txt", other.join("sale")).unwrap();
    let dir = other.to_str().unwrap();
    let said = env.jig(base.path(), &["init", dir, "--project", "otro", "--json"]);
    let reply: Value = serde_json::from_str(&said.stdout).unwrap();
    assert_eq!(reply["result"]["excluded_count"], 1, "{reply}");
    let left = &reply["result"]["excluded"][0];
    assert_eq!(left["path"], "sale", "{reply}");
    assert_eq!(left["link"], true, "{reply}");
}

#[test]
fn what_a_client_decides_on_comes_as_data() {
    let env = Env::new();
    let dir = tempfile::tempdir().unwrap();
    let out = env.jig(dir.path(), &["--version", "--json"]);
    let v: Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(v["name"], "jig", "{v}");
    assert_eq!(v["version"], env!("CARGO_PKG_VERSION"), "{v}");
    assert!(v.as_object().unwrap().contains_key("trunk_tx"), "{v}");

    let out = env.jig(dir.path(), &["frobnicate", "--json"]);
    assert_eq!(out.code, 2);
    assert_eq!(out.stderr, "comando desconocido: frobnicate; jig help\n");
    let v: Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(v["error"]["details"]["reason"], "unknown_command", "{v}");
    // A wrong use of a command that exists is not that.
    let out = env.jig(dir.path(), &["land", "--json"]);
    assert_eq!(out.stdout, "");

    let server = ["log", "--project", "demo", "--server", "https://h.test"];
    let out = env.jig(dir.path(), &[&server[..], &["--json"]].concat());
    assert_eq!(out.code, 2, "{}{}", out.stdout, out.stderr);
    let v: Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(v["error"]["details"]["reason"], "not_signed_in", "{v}");
    assert_eq!(
        v["error"]["details"]["next"], "jig login https://h.test",
        "{v}"
    );
}

/// `jig` in Spanish, whatever the machine speaks.
#[cfg(target_os = "macos")]
fn es(env: &Env, cwd: &Path, args: &[&str]) -> Out {
    env.jig_full(
        cwd,
        args,
        true,
        Some("agente-prueba"),
        &[("JIG_LANG", "es")],
    )
}

#[cfg(target_os = "macos")]
fn ok(out: Out) -> String {
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    out.stdout
}

#[cfg(target_os = "macos")]
fn says_full(out: Out) {
    let text = format!("{}{}", out.stdout, out.stderr);
    assert_ne!(out.code, 0, "{text}");
    assert!(
        text.contains("no queda sitio en el disco") && text.contains("libera espacio"),
        "{text}"
    );
}

/// A home or a folder on a disk of 40 MB.
#[cfg(target_os = "macos")]
fn env_on(home: Option<&volume::Volume>, work: &volume::Volume) -> Env {
    let on = |dir: std::path::PathBuf, prefix: &str| {
        tempfile::Builder::new()
            .prefix(prefix)
            .tempdir_in(dir)
            .unwrap()
    };
    Env {
        home: on(
            home.map_or_else(|| "/tmp".into(), volume::Volume::path),
            "h",
        ),
        work: on(work.path(), "w"),
    }
}

/// Big enough not to fit in what a full disk has left.
#[cfg(target_os = "macos")]
fn big(seed: u32) -> String {
    let mut x = seed;
    (0..60_000)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            format!("{x:08x}\n")
        })
        .collect()
}

#[test]
#[cfg(target_os = "macos")]
#[ignore = "mounts a disk image and fills it"]
fn a_full_disk_in_land_sync_and_release_is_said_and_nothing_is_lost() {
    let disk = volume::Volume::new();
    let env = env_on(Some(&disk), &disk);
    let src = env.project(&[]);
    ok(es(
        &env,
        env.work.path(),
        &["import", src.path().to_str().unwrap(), "--project", "demo"],
    ));
    let start = |task: &str| {
        let out = ok(es(
            &env,
            env.work.path(),
            &["--project", "demo", "start", task],
        ));
        PathBuf::from(out.lines().next().unwrap())
    };
    let (mine, other) = (start("uno"), start("dos"));
    write(&mine, "nuevo.txt", &big(7));

    disk.fill();
    says_full(es(&env, &mine, &["land", "grande"]));
    let status = ok(es(&env, &mine, &["status"]));
    assert!(status.contains("nuevo.txt"), "{status}");
    assert_eq!(
        std::fs::read_to_string(mine.join("nuevo.txt")).unwrap(),
        big(7)
    );
    disk.empty();
    let log = ok(es(&env, &mine, &["log"]));
    assert!(log.contains("@1") && !log.contains("@2"), "{log}");
    ok(es(&env, &mine, &["land", "grande"]));
    assert_eq!(ok(es(&env, &mine, &["cat", "nuevo.txt"])), big(7));

    write(&other, "src/m0/f0.txt", "lo mio\n");
    disk.fill();
    says_full(es(&env, &other, &["sync"]));
    disk.empty();
    ok(es(&env, &other, &["sync"]));
    assert_eq!(
        std::fs::read_to_string(other.join("nuevo.txt")).unwrap(),
        big(7)
    );
    assert_eq!(
        std::fs::read_to_string(other.join("src/m0/f0.txt")).unwrap(),
        "lo mio\n"
    );
    let status = ok(es(&env, &other, &["status"]));
    assert!(
        status.contains("1 modificado") || status.contains("src/m0/f0.txt"),
        "{status}"
    );
    assert!(!status.contains("jig-tmp"), "{status}");

    // A `jigd` that cannot even start says it too.
    env.kill_daemon();
    disk.fill();
    says_full(es(&env, &other, &["status"]));
    disk.empty();
    ok(es(&env, &other, &["status"]));
}

#[test]
#[cfg(target_os = "macos")]
#[ignore = "mounts a disk image and fills it"]
fn with_a_full_disk_status_answers_and_release_discard_makes_room() {
    let disk = volume::Volume::new();
    let env = env_on(Some(&disk), &disk);
    let src = env.project(&[]);
    ok(es(
        &env,
        env.work.path(),
        &["import", src.path().to_str().unwrap(), "--project", "demo"],
    ));
    let start = |task: &str| {
        let out = ok(es(
            &env,
            env.work.path(),
            &["--project", "demo", "start", task],
        ));
        PathBuf::from(out.lines().next().unwrap())
    };
    let (mine, clean) = (start("uno"), start("dos"));
    write(&mine, "nuevo.txt", &big(7));
    write(&mine, "src/m0/f0.txt", "cambiado\n");

    disk.fill();
    for (folder, parts) in [
        (&mine, &["nuevo.txt", "src/m0/f0.txt", "no queda sitio"][..]),
        (&clean, &["Borrador vac", "no queda sitio"][..]),
    ] {
        let status = ok(es(&env, folder, &["status"]));
        for part in parts {
            assert!(status.contains(part), "{part}: {status}");
        }
        assert!(!status.contains("jig land"), "{status}");
    }
    // Without `--discard` the draft stays where it is.
    let kept = es(&env, &mine, &["release"]);
    assert_ne!(kept.code, 0, "{}", kept.stdout);
    assert!(
        kept.stderr.contains("no se solt") && kept.stderr.contains("nuevo.txt"),
        "{}",
        kept.stderr
    );
    assert_eq!(
        std::fs::read_to_string(mine.join("nuevo.txt")).unwrap(),
        big(7)
    );

    let gone = ok(es(&env, &mine, &["release", "--discard"]));
    assert!(
        gone.contains("liberada") && gone.contains("se borr"),
        "{gone}"
    );
    assert!(!mine.exists(), "the folder is still there");
    disk.empty();
    let again = start("tres");
    assert!(again.join("src/m0/f0.txt").is_file());
    assert!(!again.join("nuevo.txt").exists());
    let status = ok(es(&env, &again, &["status"]));
    assert!(status.contains("Nada que entrar"), "{status}");
}

#[test]
#[cfg(target_os = "macos")]
#[ignore = "mounts a disk image and fills it"]
fn a_full_disk_in_start_leaves_no_half_folder() {
    let disk = volume::Volume::new();
    // The home on another disk: the files of the folder are copied, not shared.
    let env = env_on(None, &disk);
    let big_file = big(11);
    let src = env.project(&[("grande.txt", &big_file)]);
    ok(es(
        &env,
        env.work.path(),
        &["import", src.path().to_str().unwrap(), "--project", "demo"],
    ));
    disk.fill();
    says_full(es(
        &env,
        env.home.path(),
        &["--project", "demo", "start", "uno"],
    ));
    disk.empty();
    let folder = env.work.path().join("demo/demo-01");
    assert!(!folder.exists(), "half a folder was left");
    let out = ok(es(
        &env,
        env.work.path(),
        &["--project", "demo", "start", "uno"],
    ));
    let folder = PathBuf::from(out.lines().next().unwrap());
    assert_eq!(
        std::fs::read_to_string(folder.join("grande.txt")).unwrap(),
        big_file
    );
}

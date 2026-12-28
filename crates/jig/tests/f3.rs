//! F3 end to end: `jig board`, the zone notices and the resolver through the real `jig` and `jigd`
//! (docs/F3-CONTRATO.md §A.13 and §B.4). The resolvers are the `fake-*.sh` scripts: no model is called.

use jig_fs::os::UnixStream;
use std::io::{BufRead, BufReader, Write};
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

    fn jig(&self, cwd: &Path, agent: &str, args: &[&str]) -> Out {
        self.jig_full(cwd, args, true, Some(agent), &[])
    }

    fn kill_daemon(&self) {
        let pid = UnixStream::connect(self.home.path().join("jigd.sock"))
            .ok()
            .and_then(|mut s| {
                s.write_all(b"{\"id\":\"ping\",\"op\":\"ping\",\"args\":{}}\n")
                    .ok()?;
                let mut line = String::new();
                BufReader::new(s).read_line(&mut line).ok()?;
                let v: Value = serde_json::from_str(&line).ok()?;
                v["result"]["pid"].as_u64()
            });
        if let Some(pid) = pid {
            let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
        }
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        self.kill_daemon();
    }
}

fn write(root: &Path, rel: &str, content: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, content).unwrap();
}

fn read(root: &Path, rel: &str) -> String {
    std::fs::read_to_string(root.join(rel)).unwrap()
}

fn resolvers() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../resolvers")
}

fn project(extra: &[(&str, &str)]) -> TempDir {
    let dir = tempfile::Builder::new().prefix("p").tempdir().unwrap();
    write(dir.path(), ".gitignore", ".env\n");
    write(dir.path(), "crates/a/x.rs", "fn x() {}\n");
    write(dir.path(), "crates/b/z.rs", "fn z() {}\n");
    write(dir.path(), "docs/d.md", "doc\n");
    for (p, c) in extra {
        write(dir.path(), p, c);
    }
    dir
}

fn start(env: &Env, project: &Path, agent: &str, task: &str) -> PathBuf {
    let out = env.jig(project, agent, &["start", task, "--project", "demo"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    PathBuf::from(out.stdout.lines().next().unwrap())
}

#[test]
fn board_start_sync_and_status_tell_the_facts_about_other_folders() {
    let env = Env::new();
    let p = project(&[]);
    let imported = env.jig(
        p.path(),
        "dueno",
        &["import", ".", "--project", "demo", "--template"],
    );
    assert_eq!(imported.code, 0, "{}", imported.stderr);
    let empty = env.jig(p.path(), "dueno", &["board", "--project", "demo"]);
    assert_eq!(empty.code, 0, "{}", empty.stderr);
    assert!(
        empty.stdout.contains("carpetas en uso: 0")
            && !empty.stdout.contains("zonas con dos o más carpetas"),
        "{}",
        empty.stdout
    );

    let ana = start(&env, p.path(), "ana", "tarea de ana");
    write(&ana, "crates/a/x.rs", "fn x() { 1 }\n");
    write(&ana, "docs/d.md", "doc ana\n");
    // Ana's folder is photographed by her own commands.
    assert_eq!(env.jig(&ana, "ana", &["sync"]).code, 0);
    let beto = start(&env, p.path(), "beto", "tarea de beto");
    write(&beto, "crates/a/x.rs", "fn x() { 2 }\n");
    let status = env.jig(&beto, "beto", &["status"]);
    assert_eq!(status.code, 0, "{}", status.stderr);
    assert!(
        status
            .stdout
            .contains("ojo: ana también cambia crates/a/x.rs (misma ruta, "),
        "{}",
        status.stdout
    );

    // The board reads each folder's latest photo (a `sync`, `test` or `land` takes one).
    assert_eq!(env.jig(&beto, "beto", &["sync"]).code, 0);
    let board = env.jig(p.path(), "dueno", &["board", "--project", "demo"]);
    assert_eq!(board.code, 0, "{}", board.stderr);
    for needle in [
        "demo @1  carpetas en uso: 2",
        "demo-01  agente ana  «tarea de ana»  base @1  lleva 2 archivos en crates/a (1), docs (1)",
        "demo-02  agente beto",
        "zonas con dos o más carpetas a la vez:",
        "crates/a: demo-01 (ana, 1 archivo), demo-02 (beto, 1 archivo); el mismo archivo: crates/a/x.rs",
        "cambios recientes del tronco por zona:",
    ] {
        assert!(
            board.stdout.contains(needle),
            "missing {needle:?}:\n{}",
            board.stdout
        );
    }
    let json = env.jig(p.path(), "dueno", &["board", "--project", "demo", "--json"]);
    let parsed: Value = serde_json::from_str(&json.stdout).unwrap();
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["result"]["hot_zones"][0]["zone"], "crates/a");

    // A third task is told there are folders with unlanded changes, and nothing is held back.
    let out = env.jig(
        p.path(),
        "carla",
        &["start", "tarea de carla", "--project", "demo"],
    );
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(
        out.stdout
            .contains("2 carpetas con cambios sin entrar · jig folders las lista"),
        "{}",
        out.stdout
    );
    // Their names, tasks and files are what `jig folders` says.
    let folders = env.jig(p.path(), "carla", &["folders", "--project", "demo"]);
    for needle in ["demo-01", "tarea de ana", "crates/a/x.rs", "demo-02"] {
        assert!(
            folders.stdout.contains(needle),
            "missing {needle:?}:\n{}",
            folders.stdout
        );
    }
    // `jig test` shows the same notice for the draft that touches what another folder changes.
    let test = env.jig_full(&beto, &["test", "--", "true"], true, Some("beto"), &[]);
    assert_eq!(test.code, 0, "{}{}", test.stdout, test.stderr);
    assert!(
        test.stdout
            .contains("ojo: ana también cambia crates/a/x.rs"),
        "{}",
        test.stdout
    );
}

fn resolver_project(command: &str) -> TempDir {
    let toml = format!(
        "[commands]\ncheck = \"true\"\ntest = \"for f in tests/*_test.sh; do [ -f \\\"$f\\\" ] || continue; sh \\\"$f\\\" || exit 1; done\"\n[resolver]\nenabled = true\ncommand = \"sh {}/{command}\"\nmax_attempts = 1\n",
        resolvers().display()
    );
    project(&[
        ("jig.toml", &toml),
        ("app.conf", "name=app\nmode=basic\nlog=info\n"),
    ])
}

fn edit(folder: &Path, agent: &str, mode: &str) {
    let text = read(folder, "app.conf").replace("mode=basic", &format!("mode={mode}"));
    write(folder, "app.conf", &text);
    write(
        folder,
        &format!("tests/{agent}_test.sh"),
        &format!("grep -q {mode} app.conf\n"),
    );
}

#[test]
fn land_says_who_resolved_the_conflict_and_what_became_of_it() {
    let env = Env::new();
    let p = resolver_project("fake-good.sh");
    assert_eq!(
        env.jig(
            p.path(),
            "dueno",
            &["import", ".", "--project", "demo", "--template"]
        )
        .code,
        0
    );
    let (fa, fb) = (
        start(&env, p.path(), "ana", "poner alpha"),
        start(&env, p.path(), "beto", "poner beta"),
    );
    edit(&fa, "ana", "alpha");
    edit(&fb, "beto", "beta");
    assert_eq!(env.jig(&fa, "ana", &["land", "pone", "alpha"]).code, 0);
    let landed = env.jig(&fb, "beto", &["land", "pone", "beta"]);
    assert_eq!(landed.code, 0, "{}{}", landed.stdout, landed.stderr);
    assert!(landed.stdout.starts_with("Entró @3 "), "{}", landed.stdout);
    assert!(
        landed.stdout.contains("el resolutor arregló el choque en app.conf (intento 1 de 1): conservé las líneas del tronco y las del autor"),
        "{}",
        landed.stdout
    );
    assert!(
        landed
            .stdout
            .contains("chocaba con @2 «pone alpha» (agente ana)"),
        "{}",
        landed.stdout
    );
    assert_eq!(
        read(&fb, "app.conf"),
        "name=app\nmode=alpha\nmode=beta\nlog=info\n"
    );
    let shown = env.jig(&fb, "beto", &["show"]);
    assert!(
        shown.stdout.contains("resuelto por el resolutor"),
        "{}",
        shown.stdout
    );
    assert!(shown.stdout.contains("beto · demo-02"), "{}", shown.stdout);
}

#[test]
fn a_resolver_that_fails_comes_back_with_the_normal_report_and_what_it_tried() {
    let env = Env::new();
    let p = resolver_project("fake-markers.sh");
    assert_eq!(
        env.jig(
            p.path(),
            "dueno",
            &["import", ".", "--project", "demo", "--template"]
        )
        .code,
        0
    );
    let (fa, fb) = (
        start(&env, p.path(), "ana", "poner alpha"),
        start(&env, p.path(), "beto", "poner beta"),
    );
    edit(&fa, "ana", "alpha");
    edit(&fb, "beto", "beta");
    assert_eq!(env.jig(&fa, "ana", &["land", "pone", "alpha"]).code, 0);
    let failed = env.jig(&fb, "beto", &["land", "pone", "beta"]);
    assert_eq!(failed.code, 3, "{}{}", failed.stdout, failed.stderr);
    let text = failed.stderr;
    assert!(text.contains("No entró  1 archivo choca con @2"), "{text}");
    assert!(
        text.contains("app.conf  línea 2 · @2 ana «pone alpha»")
            && text.contains("tuyo    mode=beta")
            && text.contains("tronco  mode=alpha"),
        "{text}"
    );
    assert!(text.contains("el resolutor lo intentó (1 intento) y no pudo: intento 1: dejó marcas de choque («listo (pero dejé las marcas)»)"), "{text}");
    assert!(
        text.contains("el tronco no cambió · tu carpeta conserva tus versiones"),
        "{text}"
    );
    assert_eq!(read(&fb, "app.conf"), "name=app\nmode=beta\nlog=info\n");
}

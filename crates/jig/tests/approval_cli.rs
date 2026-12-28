//! Contract F5 from the command line: real `jig` and `jigd` processes with temporary homes.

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
    jigd
}

impl Env {
    fn new() -> Env {
        Env {
            home: tempfile::Builder::new().prefix("h").tempdir().unwrap(),
            work: tempfile::Builder::new().prefix("w").tempdir().unwrap(),
        }
    }

    /// Runs `jig`; `agent` is `JIG_AGENT` (none: a person at a terminal).
    fn jig(&self, cwd: &Path, args: &[&str], agent: Option<&str>) -> Out {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_jig"));
        cmd.args(args)
            .current_dir(cwd)
            .env("JIG_HOME", self.home.path())
            .env("JIG_WORK", self.work.path())
            .env("JIG_JIGD", jigd_path())
            .env("JIG_DIE_WITH_PID", std::process::id().to_string())
            .env_remove("JIG_AGENT")
            .env_remove("JIG_NO_AUTOSTART");
        if let Some(agent) = agent {
            cmd.env("JIG_AGENT", agent);
        }
        let o = cmd.output().unwrap();
        Out {
            code: o.status.code().unwrap(),
            stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
        }
    }

    fn kill_daemon(&self) {
        let Ok(mut s) = UnixStream::connect(self.home.path().join("jigd.sock")) else {
            return;
        };
        let _ = s.write_all(b"{\"id\":\"ping\",\"op\":\"ping\",\"args\":{}}\n");
        let mut line = String::new();
        let _ = BufReader::new(s).read_line(&mut line);
        if let Some(pid) = serde_json::from_str::<Value>(&line)
            .ok()
            .and_then(|v| v["result"]["pid"].as_u64())
        {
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

const CONFIG: &str =
    "[approval]\n\n[[approval.zones]]\nname = \"dinero\"\npaths = [\"money/**\"]\n";

fn imported(env: &Env) -> TempDir {
    let dir = tempfile::Builder::new().prefix("p").tempdir().unwrap();
    write(dir.path(), "jig.toml", CONFIG);
    write(dir.path(), "money/ledger.txt", "uno\ndos\n");
    write(dir.path(), "src/a.txt", "a\n");
    let out = env.jig(
        dir.path(),
        &["import", ".", "--project", "demo", "--template"],
        Some("setup"),
    );
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    dir
}

fn start(env: &Env, project: &Path, task: &str, agent: &str) -> PathBuf {
    let out = env.jig(project, &["start", task, "--project", "demo"], Some(agent));
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    PathBuf::from(out.stdout.lines().next().unwrap())
}

#[test]
fn a_pending_land_exits_six_and_a_person_approves_it_from_the_terminal() {
    let env = Env::new();
    let project = imported(&env);
    let folder = start(&env, project.path(), "tocar el libro", "agente-uno");
    write(&folder, "money/ledger.txt", "uno\ndos\ntres\n");
    let landed = env.jig(&folder, &["land", "añade una línea"], Some("agente-uno"));
    assert_eq!(landed.code, 6, "{}{}", landed.stdout, landed.stderr);
    assert!(
        landed.stdout.contains("Pendiente A1  espera a una persona"),
        "{}",
        landed.stdout
    );
    assert!(landed.stdout.contains("zona «dinero»"));
    assert!(
        landed.stdout.contains("carpeta demo-01 libre")
            && landed
                .stdout
                .contains("siguiente: jig start \"otra tarea\""),
        "{}",
        landed.stdout
    );

    // The agent cannot approve it; a person (no JIG_AGENT) can.
    let own = env.jig(&folder, &["approve", "A1"], Some("agente-uno"));
    assert_ne!(own.code, 0);
    assert!(
        own.stderr.contains("nadie aprueba su propio cambio"),
        "{}",
        own.stderr
    );
    let listed = env.jig(
        project.path(),
        &["approvals", "--project", "demo", "--all"],
        None,
    );
    assert!(
        listed.stdout.contains("A1 [espera a una persona]"),
        "{}",
        listed.stdout
    );
    let approved = env.jig(
        project.path(),
        &["approve", "A1", "--project", "demo", "--by", "Ana"],
        None,
    );
    assert_eq!(approved.code, 0, "{}{}", approved.stdout, approved.stderr);
    assert!(
        approved.stdout.contains("Aprobado A1  entró como @2"),
        "{}",
        approved.stdout
    );
    let shown = env.jig(project.path(), &["show", "@2", "--project", "demo"], None);
    assert!(shown.stdout.contains("añade una línea"), "{}", shown.stdout);
    // The author hears it at its next start.
    let next = env.jig(
        project.path(),
        &["start", "otra", "--project", "demo"],
        Some("agente-uno"),
    );
    assert!(
        next.stdout.contains("tu cambio A1 aprobado: entró como @2"),
        "{}",
        next.stdout
    );
}

#[test]
fn a_rejection_reaches_the_author_with_its_reason_and_reclaim_brings_the_change_back() {
    let env = Env::new();
    let project = imported(&env);
    let folder = start(&env, project.path(), "tocar el libro", "agente-uno");
    write(&folder, "money/ledger.txt", "uno\ndos\ntres\n");
    assert_eq!(
        env.jig(&folder, &["land", "cambio"], Some("agente-uno"))
            .code,
        6
    );
    let no_reason = env.jig(project.path(), &["reject", "A1", "--project", "demo"], None);
    assert_eq!(no_reason.code, 2);
    let rejected = env.jig(
        project.path(),
        &[
            "reject",
            "A1",
            "demasiado",
            "arriesgado",
            "--project",
            "demo",
            "--by",
            "Ana",
        ],
        None,
    );
    assert_eq!(rejected.code, 0, "{}{}", rejected.stdout, rejected.stderr);
    let next = env.jig(
        project.path(),
        &["start", "otra", "--project", "demo"],
        Some("agente-uno"),
    );
    assert!(
        next.stdout.contains("tu cambio A1 rechazado"),
        "{}",
        next.stdout
    );
    assert!(
        next.stdout.contains("demasiado arriesgado"),
        "{}",
        next.stdout
    );
    let folder = PathBuf::from(next.stdout.lines().next().unwrap());
    let reclaimed = env.jig(&folder, &["reclaim", "A1"], Some("agente-uno"));
    assert_eq!(
        reclaimed.code, 0,
        "{}{}",
        reclaimed.stdout, reclaimed.stderr
    );
    assert_eq!(
        std::fs::read_to_string(folder.join("money/ledger.txt")).unwrap(),
        "uno\ndos\ntres\n"
    );
    // The tronco never moved.
    let log = env.jig(project.path(), &["log", "--project", "demo"], None);
    assert!(!log.stdout.contains("@2 "), "{}", log.stdout);
}

#[test]
fn the_board_address_shows_its_token_only_when_asked() {
    let env = Env::new();
    let project = imported(&env);
    let plain = env.jig(
        project.path(),
        &["dash", "--project", "demo", "--no-open"],
        None,
    );
    assert_eq!(plain.code, 0, "{}{}", plain.stdout, plain.stderr);
    assert!(
        plain.stdout.contains("http://127.0.0.1:"),
        "{}",
        plain.stdout
    );
    assert!(!plain.stdout.contains("#token="));
    let full = env.jig(project.path(), &["dash", "--print-token"], None);
    assert_eq!(full.code, 0);
    let token = std::fs::read_to_string(env.home.path().join("dash.token")).unwrap();
    assert!(
        full.stdout.trim().contains(&format!("#token={token}")),
        "{}",
        full.stdout
    );
}

/// Review RB12: what an agent wrote in a motive or a task never acts on the terminal of the person
/// who decides: no escape sequence, no carriage return, no fake line.
#[test]
fn control_sequences_in_agent_text_never_reach_the_terminal() {
    let env = Env::new();
    let project = imported(&env);
    let refused = env.jig(
        project.path(),
        &["start", "tarea \u{1b}[2Jborra", "--project", "demo"],
        Some("agente-uno"),
    );
    assert_ne!(refused.code, 0, "{}", refused.stdout);
    let folder = start(&env, project.path(), "tarea \u{202e}borra", "agente-uno");
    write(&folder, "money/ledger.txt", "uno\ndos\ntres\n");
    let refused = env.jig(&folder, &["land", "inocente\u{1b}[31m"], Some("agente-uno"));
    assert_ne!(refused.code, 0, "{}", refused.stdout);
    let motive = "inocente\nA9 [aprobado por Ana] \u{202e}oculto";
    let landed = env.jig(&folder, &["land", motive], Some("agente-uno"));
    assert_eq!(landed.code, 6, "{}{}", landed.stdout, landed.stderr);
    for text in [
        landed.stdout.clone(),
        env.jig(
            project.path(),
            &["approvals", "--project", "demo", "--all"],
            None,
        )
        .stdout,
        env.jig(
            project.path(),
            &["approvals", "A1", "--project", "demo"],
            None,
        )
        .stdout,
        env.jig(project.path(), &["board", "--project", "demo"], None)
            .stdout,
    ] {
        for bad in ['\u{1b}', '\r', '\u{7}', '\u{202e}'] {
            assert!(
                !text.contains(bad),
                "{bad:?} reached the terminal:\n{text:?}"
            );
        }
        assert!(
            !text.lines().any(|l| l.starts_with("A9 ")),
            "a motive faked a line:\n{text}"
        );
    }
    let listed = env.jig(
        project.path(),
        &["approvals", "--project", "demo", "--all"],
        None,
    );
    assert!(
        listed.stdout.contains("\\u{1b}[31m") || listed.stdout.contains("inocente"),
        "{}",
        listed.stdout
    );
}

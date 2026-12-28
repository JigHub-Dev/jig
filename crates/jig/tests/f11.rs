//! F11 end to end: `jig repair`, `jig verify` and `jig show` through the real `jig` and `jigd` (docs/F11-CONTRATO.md).
//! The repairers are the `fake-repair-*.sh` scripts: no model is called.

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

fn resolvers() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../resolvers")
}

const BATTERY: &str = r#"names="$*"
if [ -z "$names" ]; then
  for f in tests/*_test.sh; do
    [ -f "$f" ] && names="$names $(basename "$f" _test.sh)::checks"
  done
fi
fail=0
for n in $names; do
  base="${n%%::*}"
  f="tests/${base}_test.sh"
  [ -f "$f" ] || continue
  if ! sh "$f" >/dev/null 2>&1; then
    echo "test $n ... FAILED"; echo "---- $n stdout ----"
    echo "thread '$n' panicked at $f:1:1:"; fail=1
  fi
done
exit $fail
"#;

/// A project with a battery that fails while `src/c1.txt` has BREAK, and `script` as the repairer
/// (taken from `[resolver]`, so `[repair]` stays off and only `--once` runs it).
fn project(script: &str) -> TempDir {
    let toml = format!(
        "[commands]\ntest = \"sh tests.sh\"\ncheck = \"true\"\n[verify]\nenabled = true\nmode = \"manual\"\npoll_ms = 50\nfailure_format = \"cargo\"\nrerun = \"sh tests.sh {{tests_space}}\"\n[resolver]\nenabled = false\ncommand = \"sh {}/{script}\"\n",
        resolvers().display()
    );
    let dir = tempfile::Builder::new().prefix("p").tempdir().unwrap();
    write(dir.path(), "jig.toml", &toml);
    write(dir.path(), "tests.sh", BATTERY);
    write(dir.path(), "src/seed.txt", "ok\n");
    dir
}

fn eventually(what: &str, mut ok: impl FnMut() -> bool) {
    let started = std::time::Instant::now();
    while started.elapsed() < std::time::Duration::from_secs(60) {
        if ok() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    panic!("{what}");
}

/// Imports the project, makes the import green and lands a change that breaks `c1`, which the verifier reverts.
/// Returns the reverted change.
fn broken_and_reverted(env: &Env, p: &Path) -> u64 {
    let imported = env.jig(
        p,
        "dueno",
        &["import", ".", "--project", "demo", "--template"],
    );
    assert_eq!(imported.code, 0, "{}", imported.stderr);
    assert_eq!(
        env.jig(p, "dueno", &["verify", "--now", "--project", "demo"])
            .code,
        0
    );
    eventually("the import is green", || {
        env.jig(p, "dueno", &["verify", "--project", "demo"])
            .stdout
            .contains("Verde @1  ")
    });
    let folder = start(env, p, "ana", "poner c1");
    write(&folder, "src/c1.txt", "BREAK\n");
    write(
        &folder,
        "tests/c1_test.sh",
        "# checks\nif grep -q BREAK src/c1.txt; then exit 1; fi\n",
    );
    let landed = env.jig(&folder, "ana", &["land", "agrega c1"]);
    assert_eq!(landed.code, 0, "{}{}", landed.stdout, landed.stderr);
    assert_eq!(
        env.jig(p, "dueno", &["verify", "--now", "--project", "demo"])
            .code,
        0
    );
    eventually("the change is reverted", || {
        env.jig(p, "dueno", &["verify", "--project", "demo"])
            .stdout
            .contains("@2 rompió una prueba · revertido como @3")
    });
    2
}

fn start(env: &Env, project: &Path, agent: &str, task: &str) -> PathBuf {
    let out = env.jig(project, agent, &["start", task, "--project", "demo"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    PathBuf::from(out.stdout.lines().next().unwrap())
}

#[test]
fn start_prints_the_folder_first_even_with_a_reversion_to_tell() {
    let env = Env::new();
    let p = project("fake-repair-good.sh");
    broken_and_reverted(&env, p.path());
    let out = env.jig(
        p.path(),
        "ana",
        &["start", "otra tarea", "--project", "demo"],
    );
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let first = Path::new(out.stdout.lines().next().unwrap());
    assert!(first.join(".jig").is_dir(), "{}", out.stdout);
    assert!(out.stdout.contains("fue revertido en @3"), "{}", out.stdout);
}

#[test]
fn with_repair_off_jig_repair_says_how_to_turn_it_on_and_once_runs_one_attempt() {
    let env = Env::new();
    let p = project("fake-repair-good.sh");
    let n = broken_and_reverted(&env, p.path());
    // Nothing was repaired by itself and jig verify has no repairs section.
    let verify = env.jig(p.path(), "dueno", &["verify", "--project", "demo"]);
    assert!(!verify.stdout.contains("Reparaciones"), "{}", verify.stdout);
    // The plain command refuses and explains.
    let off = env.jig(
        p.path(),
        "dueno",
        &["repair", &format!("@{n}"), "--project", "demo"],
    );
    assert_ne!(off.code, 0);
    assert!(
        off.stderr.contains("[repair]") && off.stderr.contains("--once"),
        "{}",
        off.stderr
    );
    // `--once --wait`: queued, then the result, and the card of the new change says what the server checked.
    let once = env.jig(
        p.path(),
        "dueno",
        &[
            "repair",
            &format!("@{n}"),
            "--once",
            "--wait",
            "--project",
            "demo",
        ],
    );
    assert_eq!(once.code, 0, "{}{}", once.stdout, once.stderr);
    assert!(
        once.stdout.contains("En cola  reparación de @2"),
        "{}",
        once.stdout
    );
    assert!(
        once.stdout.contains("reparación de @2 entró como @4"),
        "{}",
        once.stdout
    );
    let show = env.jig(p.path(), "dueno", &["show", "@4", "--project", "demo"]);
    for needle in [
        "reparación automática de @2 (revertido en @3)",
        "check: pasó",
        "rerun: pasó",
        "sh tests.sh c1::checks",
        "no se borró ni se saltó ninguna de las pruebas que fallaron",
        "reparado tras la reversión @3",
    ] {
        assert!(
            show.stdout.contains(needle),
            "missing {needle:?}:\n{}",
            show.stdout
        );
    }
    assert!(
        show.stdout.contains("reaplica a @2") || show.stdout.contains("reaplica"),
        "{}",
        show.stdout
    );
    let after = env.jig(p.path(), "dueno", &["verify", "--project", "demo"]);
    assert!(
        after.stdout.contains("reparación de @2 entró como @4"),
        "{}",
        after.stdout
    );
}

#[test]
fn a_repair_that_fails_is_told_with_how_to_go_on_by_hand() {
    let env = Env::new();
    let p = project("fake-repair-nofix.sh");
    let n = broken_and_reverted(&env, p.path());
    let failed = env.jig(
        p.path(),
        "dueno",
        &[
            "repair",
            &format!("@{n}"),
            "--once",
            "--wait",
            "--project",
            "demo",
        ],
    );
    assert_eq!(failed.code, 1, "{}{}", failed.stdout, failed.stderr);
    assert!(
        failed
            .stdout
            .contains("reparación de @2 falló: las pruebas que fallaron siguen fallando"),
        "{}",
        failed.stdout
    );
    assert!(
        failed
            .stdout
            .contains("para retomarlo a mano: jig reapply @2"),
        "{}",
        failed.stdout
    );
    let verify = env.jig(p.path(), "dueno", &["verify", "--project", "demo"]);
    assert!(verify.stdout.contains("Reparaciones"), "{}", verify.stdout);
    assert!(
        verify.stdout.contains("jig reapply @2"),
        "{}",
        verify.stdout
    );
    let board = env.jig(p.path(), "dueno", &["board", "--project", "demo"]);
    assert!(
        board.stdout.contains("reparación de @2 falló"),
        "{}",
        board.stdout
    );
    // The usage errors are plain.
    let usage = env.jig(p.path(), "dueno", &["repair", "--project", "demo"]);
    assert_eq!(usage.code, 2, "{}", usage.stderr);
    assert!(
        usage.stderr.contains("uso: jig repair @N"),
        "{}",
        usage.stderr
    );
}

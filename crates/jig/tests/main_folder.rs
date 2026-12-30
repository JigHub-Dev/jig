//! The main folder of a project, with real `jig` and `jigd` processes: `init` leaves the directory
//! as it is, an agent lands from a folder of its own, and the main folder follows.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Once;
use std::time::{Duration, Instant};

use tempfile::TempDir;

struct Env {
    home: TempDir,
    work: TempDir,
}

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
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

    fn jig(&self, cwd: &Path, args: &[&str]) -> Out {
        let o = Command::new(env!("CARGO_BIN_EXE_jig"))
            .args(args)
            .current_dir(cwd)
            .env("JIG_HOME", self.home.path())
            .env("JIG_WORK", self.work.path())
            .env("JIG_JIGD", jigd_path())
            .env("JIG_DIE_WITH_PID", std::process::id().to_string())
            .env("JIG_AGENT", "agente-prueba")
            .env_remove("JIG_NO_AUTOSTART")
            .env_remove("JIG_FOLDER_PATH")
            .output()
            .unwrap();
        Out {
            code: o.status.code().unwrap(),
            stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
        }
    }

    fn must(&self, cwd: &Path, args: &[&str]) -> String {
        let o = self.jig(cwd, args);
        assert_eq!(o.code, 0, "jig {args:?}: {}{}", o.stdout, o.stderr);
        o.stdout
    }
}

fn read(root: &Path, rel: &str) -> String {
    std::fs::read_to_string(root.join(rel)).unwrap()
}

#[test]
fn init_then_a_land_from_an_agent_reaches_the_main_folder() {
    let env = Env::new();
    let base = tempfile::tempdir().unwrap();
    let main = base.path().join("demo");
    std::fs::create_dir(&main).unwrap();
    std::fs::write(main.join("a.txt"), "uno\n").unwrap();

    let said = env.must(&main, &["init"]);
    let first = PathBuf::from(said.lines().next().unwrap());
    assert_eq!(
        std::fs::canonicalize(first).unwrap(),
        std::fs::canonicalize(&main).unwrap(),
        "{said}"
    );
    assert_eq!(read(&main, "a.txt"), "uno\n");

    let started = env.must(&main, &["start", "cambiar el texto"]);
    let folder = PathBuf::from(started.lines().next().unwrap());
    assert_ne!(
        std::fs::canonicalize(&folder).unwrap(),
        std::fs::canonicalize(&main).unwrap()
    );
    std::fs::write(folder.join("a.txt"), "dos\n").unwrap();
    env.must(&folder, &["land", "dos"]);

    let limit = Instant::now() + Duration::from_secs(30);
    while read(&main, "a.txt") != "dos\n" {
        assert!(
            Instant::now() < limit,
            "the main folder did not follow: {}",
            env.jig(&main, &["status"]).stdout
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    let status = env.must(&main, &["status"]);
    assert!(status.contains("es tu carpeta principal"), "{status}");

    let released = env.jig(&main, &["release"]);
    assert_ne!(released.code, 0, "{}", released.stdout);
    assert_eq!(read(&main, "a.txt"), "dos\n");

    // Detached and adopted again, not one byte of the person's changes.
    env.must(&main, &["main", "--forget"]);
    assert!(!main.join(".jig").exists());
    std::fs::write(main.join("a.txt"), "mio\n").unwrap();
    let adopted = env.must(&main, &["main", ".", "--project", "demo"]);
    assert!(adopted.contains("a.txt"), "{adopted}");
    assert_eq!(read(&main, "a.txt"), "mio\n");
}

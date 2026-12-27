//! Two folders of one machine about to clash, end to end: real `jig` and `jigd`, hook inputs by hand.

use jig_fs::os::UnixListener;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::Once;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;

#[allow(dead_code)]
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

    fn command(&self, cwd: &Path, args: &[&str], agent: Option<&str>) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_jig"));
        cmd.args(args)
            .current_dir(cwd)
            .env("JIG_HOME", self.home.path())
            .env("JIG_WORK", self.work.path())
            .env("JIG_JIGD", jigd_path())
            .env("JIG_DIE_WITH_PID", std::process::id().to_string())
            .env_remove("JIG_AGENT")
            .env_remove("JIG_NO_AUTOSTART");
        if let Some(a) = agent {
            cmd.env("JIG_AGENT", a);
        }
        cmd
    }

    fn run(&self, cwd: &Path, args: &[&str], agent: &str) -> Out {
        let o = self.command(cwd, args, Some(agent)).output().unwrap();
        Out {
            code: o.status.code().unwrap(),
            stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
        }
    }

    fn jig(&self, cwd: &Path, args: &[&str]) -> Out {
        self.run(cwd, args, "agente")
    }

    /// `jig hook <event>` with `input` on the standard input; returns the output and how long it took.
    fn hook(&self, event: &str, input: &str, no_server: bool) -> (Out, Duration) {
        let mut cmd = self.command(Path::new("/"), &["hook", event], Some("agente"));
        if no_server {
            cmd.env("JIG_HOME", self.home.path().join("nobody-home"));
        }
        let started = Instant::now();
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let o = child.wait_with_output().unwrap();
        (
            Out {
                code: o.status.code().unwrap(),
                stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
            },
            started.elapsed(),
        )
    }

    fn kill_daemon(&self) {
        let _ = Command::new("pkill")
            .args(["-f", &format!("jigd --home {}", self.home.path().display())])
            .status();
    }

    fn project(&self, extra: &[(&str, &str)]) -> TempDir {
        let dir = tempfile::Builder::new().prefix("p").tempdir().unwrap();
        write(dir.path(), "src/a.txt", "uno\ndos\ntres\n");
        write(dir.path(), "README.md", "# demo\n");
        for (p, c) in extra {
            write(dir.path(), p, c);
        }
        dir
    }

    /// Imports a project and starts a task; returns the folder.
    fn folder(&self, extra: &[(&str, &str)], task: &str) -> (TempDir, PathBuf) {
        let p = self.project(extra);
        let imp = self.jig(p.path(), &["import", ".", "--project", "demo"]);
        assert_eq!(imp.code, 0, "{}{}", imp.stdout, imp.stderr);
        let s = self.jig(p.path(), &["start", task, "--project", "demo"]);
        assert_eq!(s.code, 0, "{}{}", s.stdout, s.stderr);
        let path = PathBuf::from(s.stdout.lines().next().unwrap());
        (p, path)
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

const CODE: &str = "use std::fmt;\n\npub fn land(x: u8) -> u8 {\n    let y = x + 1;\n    y\n}\n\n// Filler so that the hunks stay apart.\n//\n//\n//\n\npub fn status(x: u8) -> u8 {\n    let z = x * 2;\n    z\n}\n";

struct Two {
    env: Env,
    _project: TempDir,
    a: PathBuf,
    b: PathBuf,
}

fn two(extra: &[(&str, &str)]) -> Two {
    let env = Env::new();
    let mut files = vec![
        ("src/lib.rs", CODE),
        ("docs/notes.md", "# notes\n\nfn land() {\n    one\n}\n"),
        ("src/gen.rs", "// @generated\nfn land() {\n    one();\n}\n"),
    ];
    files.extend_from_slice(extra);
    if !files.iter().any(|(path, _)| *path == "jig.toml") {
        files.push(("jig.toml", "[clash]\nnotices = true\n"));
    }
    let (project, a) = env.folder(&files, "uno");
    let s = env.run(
        project.path(),
        &["start", "dos", "--project", "demo"],
        "otro",
    );
    assert_eq!(s.code, 0, "{}{}", s.stdout, s.stderr);
    let b = PathBuf::from(s.stdout.lines().next().unwrap());
    assert_ne!(a, b);
    Two {
        env,
        _project: project,
        a,
        b,
    }
}

fn context(out: &Out) -> String {
    serde_json::from_str::<Value>(out.stdout.trim())
        .ok()
        .and_then(|v| {
            v["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .map(str::to_string)
        })
        .unwrap_or_default()
}

impl Two {
    fn tool(&self, event: &str, tool: &str, folder: &Path, tool_input: Value) -> String {
        let name = if event == "pre-tool-use" {
            "PreToolUse"
        } else {
            "PostToolUse"
        };
        // The session sits outside the folders, as when one session drives several.
        let input = json!({"hook_event_name": name, "tool_name": tool, "cwd": "/", "session_id": "s",
                           "tool_input": tool_input});
        let _ = folder;
        let (out, _) = self.env.hook(event, &input.to_string(), false);
        assert_eq!(out.code, 0, "{}", out.stderr);
        context(&out)
    }

    /// An `Edit` of `rel`, then its hook.
    fn edit(&self, folder: &Path, rel: &str, from: &str, to: &str) -> String {
        let path = folder.join(rel);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains(from), "{from}");
        std::fs::write(&path, text.replacen(from, to, 1)).unwrap();
        self.tool("post-tool-use", "Edit", folder, json!({"file_path": path}))
    }

    fn command(&self, folder: &Path) -> String {
        let command = format!("cd {} && ls", folder.display());
        self.tool("pre-tool-use", "Bash", folder, json!({"command": command}))
    }

    /// What `jig clash-refresh` does, run here so that the test waits for it.
    fn refresh(&self, folder: &Path) {
        let out = self
            .env
            .jig(folder, &["clash-refresh", &folder.to_string_lossy()]);
        assert_eq!(out.code, 0, "{}", out.stderr);
    }
}

#[test]
fn the_same_function_is_told_at_the_edit_and_once() {
    let t = two(&[]);
    assert_eq!(t.edit(&t.a, "src/lib.rs", "x + 1", "x + 2"), "");
    let told = t.edit(&t.b, "src/lib.rs", "x + 1", "x + 3");
    println!("{told}");
    assert!(told.contains("«fn land» en «src/lib.rs»"), "{told}");
    assert!(told.contains("(agente «agente», tarea «uno»)"), "{told}");
    assert_eq!(told.lines().count(), 1);
    // The other side hears it at its next command, once; neither hears it again.
    let first = t.command(&t.a);
    assert!(
        first.contains("«fn land»") && first.contains("«otro»"),
        "{first}"
    );
    assert_eq!(t.command(&t.a), "");
    assert_eq!(t.edit(&t.b, "src/lib.rs", "x + 3", "x + 4"), "");
    assert_eq!(t.command(&t.b), "");
}

#[test]
fn other_functions_imports_generated_files_and_documents_are_silent() {
    let t = two(&[]);
    for (rel, from, a, b) in [
        (
            "src/lib.rs",
            "use std::fmt;",
            "use std::io;",
            "use std::fs;",
        ),
        ("docs/notes.md", "one", "two", "three"),
        ("src/gen.rs", "one();", "two();", "three();"),
    ] {
        assert_eq!(t.edit(&t.a, rel, from, a), "", "{rel}");
        assert_eq!(t.edit(&t.b, rel, from, b), "", "{rel}");
    }
    assert_eq!(t.edit(&t.a, "src/lib.rs", "x + 1", "x + 2"), "");
    assert_eq!(t.edit(&t.b, "src/lib.rs", "x * 2", "x * 3"), "");
    assert_eq!(t.command(&t.a), "");
}

#[test]
fn an_edit_made_by_a_script_is_seen_by_the_refresh() {
    let t = two(&[]);
    assert_eq!(t.edit(&t.a, "src/lib.rs", "x * 2", "x * 3"), "");
    write(&t.b, "src/lib.rs", &CODE.replace("x * 2", "x * 4"));
    t.refresh(&t.b);
    assert!(t.command(&t.b).contains("«fn status»"));
}

#[test]
fn an_undone_edit_is_not_told() {
    let t = two(&[]);
    assert_eq!(t.edit(&t.a, "src/lib.rs", "x + 1", "x + 2"), "");
    write(&t.a, "src/lib.rs", CODE);
    assert_eq!(t.edit(&t.b, "src/lib.rs", "x + 1", "x + 3"), "");
}

#[test]
fn what_the_trunk_took_in_is_told_to_whoever_has_the_function_open() {
    let t = two(&[]);
    assert_eq!(
        t.edit(&t.b, "src/lib.rs", "let y = x + 1;", "let y = x + 9;"),
        ""
    );
    write(&t.a, "src/lib.rs", &CODE.replace("x + 1", "x + 2"));
    let land = t.env.run(&t.a, &["land", "cambio"], "agente");
    assert_eq!(land.code, 0, "{}{}", land.stdout, land.stderr);
    t.refresh(&t.b);
    let told = t.command(&t.b);
    println!("{told}");
    assert!(
        told.contains("entró en el tronco") && told.contains("«fn land»"),
        "{told}"
    );
    assert!(told.contains("jig sync"));
    t.refresh(&t.b);
    assert_eq!(t.command(&t.b), "");
    // Whoever landed has nothing left to clash with.
    assert_eq!(t.command(&t.a), "");
}

#[test]
fn a_trunk_change_to_another_function_is_silent() {
    let t = two(&[]);
    assert_eq!(t.edit(&t.b, "src/lib.rs", "x * 2", "x * 3"), "");
    write(&t.a, "src/lib.rs", &CODE.replace("x + 1", "x + 2"));
    assert_eq!(t.env.run(&t.a, &["land", "cambio"], "agente").code, 0);
    t.refresh(&t.b);
    assert_eq!(t.command(&t.b), "");
}

#[test]
fn it_is_off_until_a_project_asks_and_one_folder_can_turn_it_off() {
    // A `jig.toml` that says nothing about it.
    let t = two(&[("jig.toml", "[agent_kit]\nlanguage = \"es\"\n")]);
    let settings = std::fs::read_to_string(t.a.join(".claude/settings.local.json")).unwrap();
    assert!(!settings.contains("post-tool-use"), "{settings}");
    assert_eq!(t.edit(&t.a, "src/lib.rs", "x + 1", "x + 2"), "");
    assert_eq!(t.edit(&t.b, "src/lib.rs", "x + 1", "x + 3"), "");
    assert_eq!(t.command(&t.a), "");
    // Off costs nothing: no hook after a command or an edit, and nothing written or started.
    assert!(!settings.contains("PostToolUse"), "{settings}");
    assert!(!t.env.home.path().join("clash").exists());
    drop(t);

    let t = two(&[]);
    let settings = std::fs::read_to_string(t.a.join(".claude/settings.local.json")).unwrap();
    assert!(settings.contains("post-tool-use"), "{settings}");
    write(&t.b, ".jig/clash-off", "");
    assert_eq!(t.edit(&t.a, "src/lib.rs", "x + 1", "x + 2"), "");
    assert_eq!(t.edit(&t.b, "src/lib.rs", "x + 1", "x + 3"), "");
    assert_eq!(t.command(&t.a), "");
}

/// The cost that must not come back: a command with nothing new, and an edit of a document, ask
/// `jigd` for nothing.
#[test]
fn a_hook_with_nothing_new_asks_jigd_for_nothing() {
    let t = two(&[]);
    t.edit(&t.a, "src/lib.rs", "x + 1", "x + 2");
    t.edit(&t.b, "src/lib.rs", "x + 1", "x + 3");
    t.command(&t.a);
    t.command(&t.b);
    std::thread::sleep(Duration::from_millis(1500));
    t.env.kill_daemon();
    std::thread::sleep(Duration::from_millis(500));
    let socket = jig_fs::socket_path(t.env.home.path());
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket).unwrap();
    let asked = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&asked);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            counted.fetch_add(1, Ordering::SeqCst);
            drop(stream);
        }
    });
    assert_eq!(t.command(&t.a), "");
    assert_eq!(t.command(&t.b), "");
    assert_eq!(t.edit(&t.a, "docs/notes.md", "one", "two"), "");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(asked.load(Ordering::SeqCst), 0);
}

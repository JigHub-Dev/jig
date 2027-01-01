//! F6 end to end: the hooks, the light `jig test`, the card commands and the help, with real `jig` and
//! `jigd` processes. No model is involved: the hook inputs are JSON written by hand.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Once;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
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

#[test]
fn print_permissions_never_writes() {
    let env = Env::new();
    let (_p, folder) = env.folder(&[], "algo");
    std::fs::create_dir_all(folder.join(".cursor")).unwrap();
    let settings = folder.join(".claude/settings.local.json");
    let before = std::fs::read_to_string(&settings).unwrap();
    let r = env.jig(&folder, &["agent-kit", "install", "--print-permissions"]);
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    assert!(r.stdout.contains("land *)") && r.stdout.contains("cli-config.json"));
    assert_eq!(std::fs::read_to_string(&settings).unwrap(), before);
    for never in [
        ".cursor/rules",
        ".cursor/hooks.json",
        ".cursor/cli.json",
        ".cursor/permissions.json",
        ".claude/settings.json",
    ] {
        assert!(!folder.join(never).exists(), "{never}");
    }
}

fn write(root: &Path, rel: &str, content: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, content).unwrap();
}

fn pre(command: &str, cwd: &Path) -> String {
    json!({"hook_event_name": "PreToolUse", "tool_name": "Bash", "cwd": cwd, "session_id": "s",
           "tool_input": {"command": command}})
    .to_string()
}

fn denied(out: &Out) -> Option<String> {
    let v: Value = serde_json::from_str(out.stdout.trim()).ok()?;
    let h = &v["hookSpecificOutput"];
    (h["hookEventName"] == "PreToolUse" && h["permissionDecision"] == "deny")
        .then(|| h["permissionDecisionReason"].as_str().unwrap().to_string())
}

#[test]
fn pre_tool_use_blocks_git_in_a_folder_and_says_the_jig_equivalent() {
    let env = Env::new();
    let (_p, folder) = env.folder(&[], "algo");
    for (cmd, needle) in [
        ("git commit -am x", "jig land"),
        ("cd src && git add .", "jig land"),
        ("FOO=1 command git push origin main", "remotos"),
        ("git status", "jig status"),
        ("git log --oneline | head", "jig log"),
        ("bash -c 'git checkout -b x'", "ramas"),
        ("echo ok && git stash", "ramas"),
        ("git blame src/a.txt", "jig why"),
    ] {
        let (out, took) = env.hook("pre-tool-use", &pre(cmd, &folder), false);
        assert_eq!(out.code, 0, "{cmd}: {}", out.stderr);
        let reason =
            denied(&out).unwrap_or_else(|| panic!("{cmd} should be denied: {:?}", out.stdout));
        assert!(reason.contains(needle), "{cmd}: {reason}");
        assert!(took < Duration::from_millis(1500), "{cmd} took {took:?}");
    }
    // Text that only mentions git, and uses that are harmless, pass in silence.
    for cmd in [
        "echo git commit",
        "rg 'git push' .",
        "cat <<EOF\ngit commit\nEOF",
        "git --version",
        "git diff --no-index a b",
        "jig status",
        "ls",
    ] {
        let (out, _) = env.hook("pre-tool-use", &pre(cmd, &folder), false);
        assert_eq!((out.code, out.stdout.as_str()), (0, ""), "{cmd}");
    }
    // Outside a jig folder nothing is touched, even a write.
    let outside = tempfile::tempdir().unwrap();
    let (out, _) = env.hook(
        "pre-tool-use",
        &pre("git commit -m x", outside.path()),
        false,
    );
    assert_eq!((out.code, out.stdout.as_str()), (0, ""));
    // A command that leaves the folder first, or points git elsewhere, is not blocked.
    let (out, _) = env.hook(
        "pre-tool-use",
        &pre(
            &format!("git -C {} commit", outside.path().display()),
            &folder,
        ),
        false,
    );
    assert_eq!(out.stdout, "");
    let (out, _) = env.hook(
        "pre-tool-use",
        &pre(
            &format!("cd {} && git commit", outside.path().display()),
            &folder,
        ),
        false,
    );
    assert_eq!(out.stdout, "");
}

#[test]
fn an_agent_reads_and_builds_in_the_main_folder_and_writes_in_its_own() {
    let env = Env::new();
    let dirs = tempfile::tempdir().unwrap();
    let (main, own) = (dirs.path().join("main"), dirs.path().join("own"));
    for (root, info) in [(&main, r#"{"main":true}"#), (&own, "{}")] {
        let marker = json!({"folder": "p-00", "project": "p", "home": env.home.path()});
        write(root, ".jig/folder.json", &marker.to_string());
        write(root, ".jig/agent-kit.json", info);
    }
    write(&main, ".gitignore", "target/\n");
    let call = |tool: &str, input: Value| {
        let event = json!({"cwd": main, "tool_name": tool, "tool_input": input});
        denied(&env.hook("pre-tool-use", &event.to_string(), false).0)
    };
    let why = call("Edit", json!({"file_path": main.join("a.rs")})).unwrap();
    assert!(why.contains("jig start"), "{why}");
    assert!(call("Edit", json!({"file_path": own.join("a.rs")})).is_none());
    assert!(call("Write", json!({"file_path": main.join("target/x")})).is_none());
    for command in [
        "echo x > a.rs",
        "sed -i '' s/a/b/ a.rs",
        "rm a.rs",
        "cargo fmt",
        "git checkout .",
    ] {
        assert!(
            call("Bash", json!({"command": command})).is_some(),
            "{command}"
        );
    }
    let there = format!("cd {} && echo x > a.rs", own.display());
    for command in [
        there.as_str(),
        "rg x",
        "jig start \"t\"",
        "cargo build",
        "python3 guion.py",
        "./guion.sh",
        "gh pr list",
        "docker ps",
    ] {
        assert!(
            call("Bash", json!({"command": command})).is_none(),
            "{command}"
        );
    }
    let input = json!({"cwd": main}).to_string();
    let (start, _) = env.hook("session-start", &input, false);
    assert!(start.stdout.contains("jig start") && !start.stdout.contains("jig land"));
    assert_eq!(env.hook("stop", &input, false).0.stdout, "");

    // Cursor runs the hooks of Claude Code with its own names of the tools.
    assert!(call("Shell", json!({"command": "rm a.rs"})).is_some());
    // Every other tool is told no its own way, and only for the main folder.
    let patch = |root: &Path| {
        format!(
            "*** Begin Patch\n*** Add File: {}\n",
            root.join("n").display()
        )
    };
    let events = |root: &Path| {
        let file = root.join("a.rs");
        [
            (
                "guard-cursor",
                json!({"cwd": root, "tool_name": "Write", "tool_input": {"file_path": file}}),
                "\"permission\":\"deny\"",
            ),
            (
                "guard-codex",
                json!({"cwd": root, "tool_name": "apply_patch", "tool_input": {"command": patch(root)}}),
                "\"permissionDecision\":\"deny\"",
            ),
            (
                "guard-gemini",
                json!({"cwd": root, "tool_name": "run_shell_command", "tool_input": {"command": "rm a.rs"}}),
                "\"decision\":\"deny\"",
            ),
            (
                "guard-copilot",
                json!({"cwd": root, "toolName": "create", "toolArgs": json!({"path": file}).to_string()}),
                "\"permissionDecision\":\"deny\"",
            ),
            (
                "guard-opencode",
                json!({"cwd": root, "tool": "edit", "input": {"path": "a.rs"}}),
                "jig start",
            ),
        ]
    };
    for (event, input, no) in events(&main) {
        let out = env.hook(event, &input.to_string(), false).0.stdout;
        assert!(
            out.contains(no) && out.contains("jig start"),
            "{event}: {out}"
        );
    }
    for (event, input, _) in events(&own) {
        assert_eq!(
            env.hook(event, &input.to_string(), false).0.stdout,
            "",
            "{event}"
        );
    }

    // A write with no file jig knows how to read is refused in the main folder only; reading never.
    for (tool, denies) in [("Write", true), ("Read", false)] {
        for (root, there) in [(&main, denies), (&own, false)] {
            let input = json!({"cwd": root, "tool_name": tool, "tool_input": {"target": "a.rs"}});
            let out = env.hook("guard-cursor", &input.to_string(), false).0.stdout;
            assert_eq!(!out.is_empty(), there, "{tool}: {out}");
        }
    }

    // The folder's own marker is not for an agent, ignored by jig as it is.
    assert!(
        call(
            "Write",
            json!({"file_path": main.join(".jig/agent-kit.json")})
        )
        .is_some()
    );
    write(&main, ".jig/guard-off", "");
    assert!(call("Edit", json!({"file_path": main.join("a.rs")})).is_none());
    for (event, input, _) in events(&main) {
        assert_eq!(
            env.hook(event, &input.to_string(), false).0.stdout,
            "",
            "{event}"
        );
    }
    assert_eq!(env.hook("session-start", &input, false).0.stdout, "");
    // No agent turns it off: this test has no terminal, as an agent has none.
    let off = env.jig(&own, &["main", "--guard", "off", "--project", "p"]);
    assert_eq!(off.code, 2, "{}", off.stderr);
    let out = env.jig(&own, &["agent-kit", "uninstall", "--global"]);
    assert_eq!(out.code, 2, "{}", out.stderr);
}

#[test]
fn the_hook_never_approves_a_command_by_itself() {
    let env = Env::new();
    let (_p, folder) = env.folder(&[], "algo");
    write(
        &folder,
        ".jig/agent-kit.json",
        r#"{"subagents": {"enabled": true}, "inject_identity": true}"#,
    );
    // The rewritten command of a sub-agent's line, or nothing when the line stays as it is.
    let answer = |command: &str| -> Option<String> {
        let input = json!({"hook_event_name": "PreToolUse", "tool_name": "Bash", "cwd": folder,
            "session_id": "s", "agent_id": "a1", "agent_type": "general-purpose",
            "tool_input": {"command": command}})
        .to_string();
        let (out, _) = env.hook("pre-tool-use", &input, false);
        assert!(
            !out.stdout.contains("\"allow\""),
            "{command}: {}",
            out.stdout
        );
        if out.stdout.is_empty() {
            return None;
        }
        let v: Value = serde_json::from_str(out.stdout.trim()).unwrap();
        let line = v["hookSpecificOutput"]["updatedInput"]["command"].as_str();
        Some(
            line.unwrap_or_else(|| panic!("{command}: {}", out.stdout))
                .to_string(),
        )
    };
    // A line that cannot take the folder as an option gets the identity in front.
    let first = answer("jig log && jig diff").unwrap();
    assert!(
        first.starts_with("export JIG_AGENT=") && first.ends_with("; jig log && jig diff"),
        "{first}"
    );
    let own = first.split("JIG_FOLDER_PATH='").nth(1).unwrap();
    let own = own.split('\'').next().unwrap().to_string();
    // One working command keeps the start a permission rule names.
    for (line, expected) in [
        (
            format!("cd {own} && jig status"),
            format!("jig status --folder-path '{own}'"),
        ),
        (
            format!("cd {own} && ~/.jig/bin/jig land \"a && b\" 2>&1"),
            format!("~/.jig/bin/jig land --folder-path '{own}' \"a && b\" 2>&1"),
        ),
        (
            "jig log -n 3".to_string(),
            format!("jig log --folder-path '{own}' -n 3"),
        ),
    ] {
        assert_eq!(answer(&line).as_deref(), Some(expected.as_str()), "{line}");
    }
    // Inside its folder the marker names the agent: the line is not touched.
    for line in [
        format!("cd {own} && jig test -- sh -c 'echo x'"),
        format!("cd {own} && jig status && jig log"),
        format!("cd {own} && jig land x --notes-file n.md"),
    ] {
        assert_eq!(answer(&line), None, "{line}");
    }
    // The rewritten command does what the line said, from the parent's folder.
    let out = env.jig(&folder, &["status", "--folder-path", &own, "--json"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let theirs = env.jig(Path::new(&own), &["status", "--json"]);
    let draft = |text: &str| serde_json::from_str::<Value>(text).unwrap()["result"].clone();
    assert_eq!(draft(&out.stdout), draft(&theirs.stdout));
    // Only the folder the command runs in, or one made from it.
    let out = env.jig(
        Path::new(&own),
        &["status", "--folder-path", folder.to_str().unwrap()],
    );
    assert!(
        out.code != 0 && out.stderr.contains("--folder-path"),
        "{}",
        out.stderr
    );
}

/// Projects `demo` and `other`, a folder of `agente` in `demo`, one of `bob` in `other` and one of
/// `carol` in `demo`, each with a draft.
fn neighbours(env: &Env) -> (TempDir, PathBuf, PathBuf, PathBuf) {
    let (p, mine) = env.folder(&[("docs/GUIA.md", "como se trabaja\n")], "a");
    assert_eq!(
        env.jig(p.path(), &["import", ".", "--project", "other"])
            .code,
        0
    );
    let start = |project: &str, agent: &str| {
        let s = env.run(
            env.home.path(),
            &["--project", project, "start", "t"],
            agent,
        );
        assert_eq!(s.code, 0, "{}{}", s.stdout, s.stderr);
        let folder = PathBuf::from(s.stdout.lines().next().unwrap());
        write(&folder, &format!("{agent}.txt"), "borrador\n");
        folder
    };
    let (bob, carol) = (start("other", "bob"), start("demo", "carol"));
    write(&mine, "mio.txt", "mio\n");
    (p, mine, bob, carol)
}

fn id_of(folder: &Path) -> String {
    let marker = std::fs::read(folder.join(".jig/folder.json")).unwrap();
    let marker: Value = serde_json::from_slice(&marker).unwrap();
    marker["folder"].as_str().unwrap().to_string()
}

#[test]
fn from_a_folder_only_its_own_work_is_written() {
    let env = Env::new();
    let (_p, mine, bob, carol) = neighbours(&env);
    let (his, hers) = (id_of(&bob), id_of(&carol));
    // A marker planted inside the folder that claims to be a child of it.
    let mut planted: Value =
        serde_json::from_slice(&std::fs::read(mine.join(".jig/folder.json")).unwrap()).unwrap();
    planted["folder"] = json!(his);
    planted["project"] = json!("other");
    planted["parent_folder"] = json!(id_of(&mine));
    write(&mine, "sub/.jig/folder.json", &planted.to_string());
    let sub = mine.join("sub");
    let sub = sub.to_str().unwrap();
    for args in [
        vec!["land", "x", "--folder", &his, "--agent", "bob"],
        vec!["land", "x", "--folder", &hers],
        vec!["land", "x", "--folder", &hers, "--agent", "carol"],
        vec!["release", "--folder", &his, "--agent", "bob"],
        vec!["release", "--folder", &hers, "--agent", "carol"],
        vec!["sync", "--folder", &hers],
        vec!["start", "y", "--project", "other"],
        vec!["land", "x", "--agent", "carol"],
        vec!["land", "x", "--folder-path", sub, "--agent", "bob"],
        vec![
            "land",
            "x",
            "--folder-path",
            sub,
            "--folder",
            &his,
            "--agent",
            "bob",
        ],
        vec!["start", "q", "--folder-path", sub],
        vec!["resolve", "a.txt", "--folder", &hers],
    ] {
        let out = env.jig(&mine, &args);
        assert!(out.code != 0, "{args:?}: {}", out.stdout);
    }
    for project in ["demo", "other"] {
        let log = env.jig(&mine, &["log", "--project", project, "--json"]);
        let log: Value = serde_json::from_str(&log.stdout).unwrap();
        assert_eq!(log["result"]["tip"], 1, "{log}");
    }
    for folder in [&bob, &carol] {
        assert!(folder.join(".jig/folder.json").is_file());
    }
}

#[test]
fn what_is_read_beyond_the_folder_is_the_persons_to_limit() {
    let env = Env::new();
    let (_p, mine, bob, carol) = neighbours(&env);
    let (his, hers) = (id_of(&bob), id_of(&carol));
    let guide = ["cat", "--project", "other", "docs/GUIA.md"];
    let elsewhere: [&[&str]; 4] = [
        &guide,
        &["log", "--project", "other"],
        &["status", "--folder", &his],
        &["status", "--folder", &hers],
    ];
    let allowed = |args: &[&str]| env.run(&mine, args, "").code == 0;
    // By default, as always.
    for args in elsewhere {
        assert!(allowed(args), "{args:?}");
    }
    for (setting, open) in [
        ("\"own\"", [false, false, false, false]),
        ("[\"other\"]", [true, true, true, false]),
        ("17", [false, false, false, false]),
        ("\"all\"", [true, true, true, true]),
    ] {
        std::fs::write(
            env.home.path().join("jigd.toml"),
            format!("agent_reads = {setting}\n"),
        )
        .unwrap();
        for (args, open) in elsewhere.iter().zip(open) {
            let out = env.run(&mine, args, "");
            assert_eq!(out.code == 0, open, "{setting} {args:?}: {}", out.stderr);
            assert!(open || out.stderr.contains("agent_reads"), "{}", out.stderr);
        }
        assert!(allowed(&["cat", "docs/GUIA.md"]), "{setting}");
        assert!(allowed(&["status"]), "{setting}");
    }
}

#[test]
fn one_session_with_a_name_per_task_works_and_a_person_recovers_a_folder() {
    let env = Env::new();
    let (p, _first) = env.folder(&[], "base");
    let start = |cwd: &Path, agent: &str| {
        let s = env.run(cwd, &["--project", "demo", "start", agent], agent);
        assert_eq!(s.code, 0, "{}{}", s.stdout, s.stderr);
        PathBuf::from(s.stdout.lines().next().unwrap())
    };
    let a = start(p.path(), "tarea-a");
    // The second is started from inside the first.
    let b = start(&a, "tarea-b");
    write(&a, "a.txt", "a\n");
    write(&b, "b.txt", "b\n");
    let a_id = id_of(&a);
    let cross: [&[&str]; 2] = [
        &["land", "x", "--folder", &a_id],
        &["release", "--folder", &a_id],
    ];
    for args in cross {
        assert!(env.run(&b, args, "tarea-b").code != 0, "{args:?}");
    }
    assert!(env.run(&a, &["land", "x"], "tarea-b").code != 0);
    for (folder, agent) in [(&a, "tarea-a"), (&b, "tarea-b")] {
        let out = env.run(folder, &["land", agent], agent);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    }
    let out = env.run(&a, &["release"], "tarea-a");
    assert_eq!(out.code, 0, "{}", out.stderr);
    // Its agent is gone: a person, with no name, from outside any folder, lands and takes back its
    // folder by saying where it is.
    write(&b, "colgado.txt", "x\n");
    let outside = tempfile::tempdir().unwrap();
    for args in [&["land", "rescatado"][..], &["release"]] {
        let out = env
            .command(outside.path(), args, None)
            .env("JIG_FOLDER_PATH", &b)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn start_runs_no_setup_of_a_home_or_a_marker_someone_prepared() {
    let env = Env::new();
    let marks = tempfile::tempdir().unwrap();
    let ran = marks.path().join("setup");
    let toml = format!("[commands]\nsetup = \"touch {}\"\n", ran.display());
    let (_p, folder) = env.folder(&[("jig.toml", &toml)], "a");
    std::fs::remove_file(&ran).unwrap();
    let other = tempfile::tempdir().unwrap();
    let home = other.path().to_str().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let mut cmd = env.command(
        outside.path(),
        &["start", "t", "--home", home, "--project", "demo"],
        Some("agente"),
    );
    let out = cmd
        .env_remove("JIG_HOME")
        .env("HOME", outside.path())
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && said.contains("--home"), "{said}");
    // A downloaded tree that names the real home, with a folder that exists and one that does not.
    let marker = std::fs::read(folder.join(".jig/folder.json")).unwrap();
    let mut marker: Value = serde_json::from_slice(&marker).unwrap();
    for id in [id_of(&folder), "demo-77".to_string()] {
        marker["folder"] = json!(id);
        write(outside.path(), ".jig/folder.json", &marker.to_string());
        let out = env.jig(outside.path(), &["start", "from download"]);
        assert!(out.code != 0, "{id}: {}", out.stdout);
    }
    assert!(!ran.exists());
}

#[test]
fn no_command_starts_or_reaches_a_jigd_of_an_unknown_home() {
    let user = tempfile::tempdir().unwrap();
    let prepared = tempfile::tempdir().unwrap();
    let env = Env::new();
    let home = prepared.path().to_str().unwrap();
    for args in [
        &["log", "--project", "x"][..],
        &["cat", "--project", "x", "a"],
        &["why", "--project", "x", "a"],
        &["diff", "--project", "x", "@1"],
        &["show", "@1", "--project", "x"],
        &["health"],
        &["service", "install"],
        &["clone", "https://a.invalid/x"],
        &["login", "https://a.invalid"],
    ] {
        let mut args = args.to_vec();
        args.extend(["--home", home]);
        let out = env
            .command(user.path(), &args, None)
            .env_remove("JIG_HOME")
            .env("HOME", user.path())
            .output()
            .unwrap();
        // 2 (wrong use); `clone` and `login` end with 1, as for all their errors.
        let code = if matches!(args[0], "clone" | "login") {
            1
        } else {
            2
        };
        assert_eq!(out.status.code(), Some(code), "{args:?}");
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(
            said.contains(&format!("JIG_HOME={home} ")),
            "{args:?}: {said}"
        );
    }
    assert_eq!(std::fs::read_dir(prepared.path()).unwrap().count(), 0);
}

#[test]
fn every_way_of_writing_ones_own_home_is_accepted() {
    let user = tempfile::tempdir().unwrap();
    let set = tempfile::tempdir().unwrap();
    let env = Env::new();
    let own = user.path().join(".jig");
    std::fs::create_dir_all(own.join("remotes/host:1")).unwrap();
    let link = user.path().join("enlace");
    jig_fs::os::symlink(&own, &link).unwrap();
    let to_clone = user.path().join("enlace-clon");
    jig_fs::os::symlink(own.join("remotes/host:1"), &to_clone).unwrap();
    let text = |p: &Path| p.to_str().unwrap().to_string();
    for home in [
        text(&own),
        format!("{}/", text(&own)),
        "~/.jig".to_string(),
        "~/.jig/".to_string(),
        text(&link),
        text(&to_clone),
        text(&own.join("remotes/host:1")),
        text(set.path()),
        format!("{}/", text(set.path())),
        text(&set.path().join("remotes/host:1")),
    ] {
        let out = env
            .command(
                user.path(),
                &["folders", "--project", "x", "--home", &home],
                None,
            )
            .env("HOME", user.path())
            .env("JIG_HOME", set.path())
            .env("JIG_NO_AUTOSTART", "1")
            .output()
            .unwrap();
        // No server there: it is asked for, not refused.
        let said = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(5), "{home}: {said}");
    }
}

#[test]
fn notes_are_read_from_a_plain_file_of_one_name() {
    let env = Env::new();
    let (_p, folder) = env.folder(&[], "a");
    let other = tempfile::tempdir().unwrap();
    std::fs::write(other.path().join("secret"), "no").unwrap();
    write(&folder, "nuevo.txt", "hola\n");
    std::fs::hard_link(other.path().join("secret"), folder.join("hard")).unwrap();
    let pipe = folder.join("fifo");
    assert!(
        Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .unwrap()
            .success()
    );
    for source in ["hard", "fifo"] {
        let out = env.jig(&folder, &["land", "x", "--notes-file", source]);
        assert!(
            out.code != 0 && out.stderr.contains("--notes -"),
            "{source}: {} {}",
            out.stdout,
            out.stderr
        );
    }
}

#[test]
fn a_copy_of_a_folder_marker_does_not_act_on_the_folder() {
    let env = Env::new();
    let (_p, folder) = env.folder(&[], "algo");
    write(&folder, "borrador.txt", "a medias\n");
    let marker: Value =
        serde_json::from_slice(&std::fs::read(folder.join(".jig/folder.json")).unwrap()).unwrap();
    let downloaded = tempfile::tempdir().unwrap();
    let mut relative = String::new();
    for _ in std::fs::canonicalize(downloaded.path())
        .unwrap()
        .components()
        .skip(1)
    {
        relative.push_str("../");
    }
    let home = std::fs::canonicalize(env.home.path()).unwrap();
    relative.push_str(home.strip_prefix("/").unwrap().to_str().unwrap());
    for home in [marker["home"].clone(), json!(relative)] {
        let mut copy = marker.clone();
        copy["home"] = home;
        write(downloaded.path(), ".jig/folder.json", &copy.to_string());
        for args in [vec!["status"], vec!["land", "ajeno"], vec!["release"]] {
            let out = env.jig(downloaded.path(), &args);
            assert!(out.code != 0, "{args:?}: {}", out.stdout);
        }
    }
    let log = env.jig(&folder, &["log", "--json"]);
    assert!(!log.stdout.contains("ajeno"), "{}", log.stdout);
    assert_eq!(env.jig(&folder, &["land", "propio"]).code, 0);
}

#[test]
fn a_new_agent_name_has_nothing_a_shell_reads() {
    let env = Env::new();
    let (_p, _folder) = env.folder(&[], "algo");
    let start = |agent: &str, task: &str| {
        env.run(
            env.home.path(),
            &["--project", "demo", "start", task],
            agent,
        )
    };
    for (agent, proposed) in [
        ("x'; touch y; '", "x---touch-y---"),
        ("peque\u{f1}as", "pequenas"),
    ] {
        let out = start(agent, "otra");
        assert!(
            out.code != 0 && out.stderr.contains(proposed),
            "{agent}: {} {}",
            out.stdout,
            out.stderr
        );
    }
    assert_eq!(start("pequenas", "otra").code, 0);
}

#[test]
fn in_a_folder_the_working_commands_keep_its_server_and_read_its_files() {
    let env = Env::new();
    let (_p, folder) = env.folder(&[], "algo");
    let other = tempfile::tempdir().unwrap();
    for args in [
        vec!["status", "--home", other.path().to_str().unwrap()],
        vec!["log", "--server", "https://a.invalid"],
        vec!["land", "x", "--server", "https://a.invalid"],
    ] {
        let out = env.jig(&folder, &args);
        assert!(out.code != 0, "{args:?}: {}", out.stdout);
    }
    let out = env.jig(&folder, &["log", "--server", "https://a.invalid"]);
    assert!(
        out.stderr.contains("no se admite --server"),
        "{}",
        out.stderr
    );
    let mut cmd = env.command(&folder, &["status"], Some("agente"));
    let o = cmd.env("JIG_HOME", other.path()).output().unwrap();
    let said = String::from_utf8_lossy(&o.stderr);
    assert!(!o.status.success() && said.contains("JIG_HOME"), "{said}");
    // The folder's own home is not another one.
    let own_home = env.home.path().to_str().unwrap().to_string();
    let out = env.jig(&folder, &["status", "--home", &own_home]);
    assert_eq!(out.code, 0, "{}", out.stderr);

    let secret = other.path().join("secret");
    std::fs::write(&secret, "no").unwrap();
    jig_fs::os::symlink(&secret, folder.join("link.md")).unwrap();
    write(&folder, "nuevo.txt", "hola\n");
    for source in [
        secret.to_str().unwrap(),
        "link.md",
        "/dev/stdin",
        "falta.md",
    ] {
        let out = env.jig(&folder, &["land", "x", "--notes-file", source]);
        assert!(
            out.code != 0 && out.stderr.contains("--notes -"),
            "{source}: {} {}",
            out.stdout,
            out.stderr
        );
    }
    std::fs::remove_file(folder.join("link.md")).unwrap();
    write(&folder, "notas.md", "porque sí\n");
    let out = env.jig(&folder, &["land", "x", "--notes-file", "notas.md"]);
    assert_eq!(out.code, 0, "{} {}", out.stdout, out.stderr);
}

#[test]
fn hooks_never_break_the_session() {
    let env = Env::new();
    let (_p, folder) = env.folder(&[], "algo");
    for (event, input) in [
        ("pre-tool-use", ""),
        ("pre-tool-use", "no es json"),
        ("pre-tool-use", "{}"),
        ("pre-tool-use", r#"{"tool_name": "Bash"}"#),
        (
            "pre-tool-use",
            r#"{"tool_name": "Read", "tool_input": {"command": "git commit"}}"#,
        ),
        ("session-start", ""),
        ("session-start", "[1,2"),
        ("stop", "\u{0}\u{1}"),
        ("evento-raro", "{}"),
    ] {
        let (out, took) = env.hook(event, input, false);
        assert_eq!(out.code, 0, "{event} {input:?}: {}", out.stderr);
        assert_eq!(out.stdout, "", "{event} {input:?}");
        assert!(took < Duration::from_millis(2000), "{event} took {took:?}");
    }
    // A huge command line is read within the budget.
    let huge = format!("echo {}", "x".repeat(2_000_000));
    let (out, took) = env.hook("pre-tool-use", &pre(&huge, &folder), false);
    assert_eq!((out.code, out.stdout.as_str()), (0, ""));
    assert!(took < Duration::from_millis(2000), "{took:?}");
}

/// What an agent reads from a hook follows the project's kit, not what the client speaks.
#[test]
fn hook_notices_are_in_the_language_of_the_kit_whatever_the_client_speaks() {
    for (kit, client, said) in [
        (
            "en",
            "es",
            [
                "You are in jig folder",
                "Draft: 1 files not entered yet.",
                "files are not entered in",
            ],
        ),
        (
            "es",
            "en",
            [
                "Estás en la carpeta de jig",
                "Borrador: 1 archivos sin entrar.",
                "archivos sin entrar en",
            ],
        ),
    ] {
        let env = Env::new();
        let toml = format!("[agent_kit]\nlanguage = \"{kit}\"\n");
        let (_p, folder) = env.folder(&[("jig.toml", &toml)], "task");
        write(&folder, "src/new.txt", "x\n");
        let hook = |event: &str, input: &str| -> String {
            let mut child = env
                .command(Path::new("/"), &["hook", event], Some("agente"))
                .env("JIG_LANG", client)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(input.as_bytes())
                .unwrap();
            String::from_utf8_lossy(&child.wait_with_output().unwrap().stdout).into_owned()
        };
        let start = hook(
            "session-start",
            &json!({"hook_event_name": "SessionStart", "cwd": folder}).to_string(),
        );
        let stop = hook(
            "stop",
            &json!({"hook_event_name": "Stop", "cwd": folder}).to_string(),
        );
        let git = hook("pre-tool-use", &pre("git commit -m x", &folder));
        assert!(start.contains(said[0]), "{start}");
        assert!(start.contains(said[1]), "{start}");
        assert!(stop.contains(said[2]), "{stop}");
        assert!(git.contains("jig land"), "{git}");
        if kit == "en" {
            for text in [&start, &stop, &git] {
                assert!(
                    !text.contains(['á', 'é', 'í', 'ó', 'ú', 'ñ', '«']),
                    "{text}"
                );
            }
        } else {
            assert!(
                !start.contains("Draft:") && !start.contains("Notice:"),
                "{start}"
            );
            assert!(!stop.contains("not entered"), "{stop}");
        }
    }
}

#[test]
fn session_start_and_stop_report_facts_and_survive_a_missing_server() {
    let env = Env::new();
    let (_p, folder) = env.folder(&[], "arreglar el cálculo");
    let input =
        json!({"hook_event_name": "SessionStart", "source": "startup", "cwd": folder}).to_string();
    let (out, took) = env.hook("session-start", &input, false);
    assert_eq!(out.code, 0);
    let v: Value = serde_json::from_str(out.stdout.trim()).unwrap();
    assert_eq!(v["hookSpecificOutput"]["hookEventName"], "SessionStart");
    let text = v["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    for needle in [
        "demo-01",
        "arreglar el cálculo",
        "Base @1",
        "tronco @1",
        "Aquí no hay Git",
        "Borrador: 0",
    ] {
        assert!(text.contains(needle), "{needle} in {text}");
    }
    assert!(took < Duration::from_millis(1500), "{took:?}");
    // With a draft, the Stop hook warns (a message, never a decision).
    write(&folder, "src/nuevo.txt", "x\n");
    let stop =
        json!({"hook_event_name": "Stop", "cwd": folder, "stop_hook_active": false}).to_string();
    let (out, _) = env.hook("stop", &stop, false);
    let v: Value = serde_json::from_str(out.stdout.trim()).unwrap();
    assert!(
        v["systemMessage"].as_str().unwrap().contains("jig land"),
        "{v}"
    );
    assert!(v.get("decision").is_none() && v.get("continue").is_none());
    let (out, _) = env.hook("session-start", &input, false);
    assert!(out.stdout.contains("Borrador: 1"), "{}", out.stdout);
    // The server gone: the hook still answers inside its budget and never starts the server.
    env.kill_daemon();
    std::thread::sleep(Duration::from_millis(300));
    let started = Instant::now();
    let mut cmd = env.command(Path::new("/"), &["hook", "session-start"], Some("agente"));
    cmd.env("JIG_NO_AUTOSTART", "")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let o = child.wait_with_output().unwrap();
    assert!(
        started.elapsed() < Duration::from_millis(2000),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(o.status.code(), Some(0));
    let text = String::from_utf8_lossy(&o.stdout);
    assert!(
        text.contains("jigd no respondió") || text.contains("Borrador"),
        "{text}"
    );
    let (out, _) = env.hook("stop", &stop, false);
    assert_eq!(
        (out.code, out.stdout.as_str()),
        (0, ""),
        "no server: no warning, no failure"
    );
}

#[test]
fn the_project_can_block_full_test_batteries_but_never_a_specific_test() {
    let env = Env::new();
    let toml = "[agent_kit]\nblock_test_commands = [\"make test\", \"cargo test --workspace\", \"npx playwright test\"]\n";
    let (_p, folder) = env.folder(&[("jig.toml", toml)], "algo");
    for cmd in [
        "make test",
        "cargo test --workspace -j 4",
        "cd src && make test",
        "heavy=1 make test ARGS=x",
        "npx playwright test",
    ] {
        let (out, _) = env.hook("pre-tool-use", &pre(cmd, &folder), false);
        let reason = denied(&out).unwrap_or_else(|| panic!("{cmd} should be blocked"));
        assert!(reason.contains("no corren la batería completa"), "{reason}");
    }
    for cmd in [
        "cargo test -p jig-core parses",
        "make test-unit",
        "make build",
        "echo make test",
        "rg 'make test' .",
        "go test ./pkg/money -run TestX",
    ] {
        let (out, _) = env.hook("pre-tool-use", &pre(cmd, &folder), false);
        assert_eq!(out.stdout, "", "{cmd} must pass");
    }
    // Off by default: a project without the key blocks nothing.
    let env2 = Env::new();
    let (_p2, folder2) = env2.folder(&[], "algo");
    let (out, _) = env2.hook("pre-tool-use", &pre("make test", &folder2), false);
    assert_eq!(out.stdout, "");
}

#[test]
fn jig_test_is_light_by_default_and_full_on_request() {
    let env = Env::new();
    let toml = "[commands]\ntest = \"echo BATERIA >> ran.txt; echo bateria\"\ncheck = \"echo COMPILA >> ran.txt; echo compila\"\n";
    let (_p, folder) = env.folder(&[("jig.toml", toml)], "algo");
    let light = env.jig(&folder, &["test"]);
    assert_eq!(light.code, 0, "{}{}", light.stdout, light.stderr);
    assert!(
        light.stdout.contains("compila") && !light.stdout.contains("bateria"),
        "{}",
        light.stdout
    );
    assert!(
        light.stdout.contains("Pasó  comprobación ligera"),
        "{}",
        light.stdout
    );
    assert!(
        !light.stdout.contains("el servidor prueba después") && light.stdout.contains("jig land")
    );
    let full = env.jig(&folder, &["test", "--full"]);
    assert_eq!(full.code, 0, "{}{}", full.stdout, full.stderr);
    assert!(
        full.stdout.contains("bateria") && full.stdout.contains("Pasó  pruebas"),
        "{}",
        full.stdout
    );
    let ran = std::fs::read_to_string(folder.join("ran.txt")).unwrap();
    assert_eq!(ran, "COMPILA\nBATERIA\n");
    // A project that declares a quick command gets that one.
    let toml = "[commands]\ntest = \"echo BATERIA >> ran.txt\"\ncheck = \"echo COMPILA >> ran.txt\"\nagent_test = \"echo RAPIDA >> ran.txt\"\n";
    let env2 = Env::new();
    let (_p2, folder2) = env2.folder(&[("jig.toml", toml)], "algo");
    assert_eq!(env2.jig(&folder2, &["test"]).code, 0);
    assert_eq!(
        std::fs::read_to_string(folder2.join("ran.txt")).unwrap(),
        "RAPIDA\n"
    );
    // A failing light check says what to do next.
    let toml = "[commands]\ncheck = \"echo roto; exit 3\"\n";
    let env3 = Env::new();
    let (_p3, folder3) = env3.folder(&[("jig.toml", toml)], "algo");
    let bad = env3.jig(&folder3, &["test"]);
    assert_eq!(bad.code, 1);
    assert!(
        bad.stdout.contains("Falló  comprobación ligera") && bad.stdout.contains("repite jig test"),
        "{}",
        bad.stdout
    );
}

#[test]
fn the_cycle_can_be_followed_reading_only_the_output() {
    let env = Env::new();
    let (_p, folder) = env.folder(&[], "cambiar a");
    let start = env.jig(&folder, &["status"]);
    assert!(start.stdout.contains("Nada que entrar"), "{}", start.stdout);
    write(&folder, "src/a.txt", "uno\nDOS\ntres\n");
    let status = env.jig(&folder, &["status"]);
    assert!(
        status.stdout.contains("jig land"),
        "status names the next step: {}",
        status.stdout
    );
    write(&folder, "nota.md", "# Por qué\n- porque sí\n- 12 ms\n");
    let landed = env.jig(
        &folder,
        &[
            "land",
            "pone DOS en mayúsculas",
            "--notes-file",
            "nota.md",
            "--follows",
            "@1",
        ],
    );
    assert_eq!(landed.code, 0, "{}{}", landed.stdout, landed.stderr);
    assert!(
        landed.stdout.contains("jig show @2") && landed.stdout.contains("jig release"),
        "{}",
        landed.stdout
    );
    let shown = env.jig(&folder, &["show", "@2"]);
    assert_eq!(shown.code, 0, "{}", shown.stderr);
    for needle in [
        "Lo que dice el agente",
        "  | - porque sí",
        "da seguimiento a @1",
        "Lo que comprobó el servidor",
        "check: el servidor no lo corrió",
        "siguiente: jig show @2 --diff",
    ] {
        assert!(
            shown.stdout.contains(needle),
            "{needle} in\n{}",
            shown.stdout
        );
    }
    let json: Value =
        serde_json::from_str(&env.jig(&folder, &["show", "@2", "--json"]).stdout).unwrap();
    assert_eq!(
        json["result"]["agent_says"]["notes"]["text"],
        "# Por qué\n- porque sí\n- 12 ms\n"
    );
    // jig why on a line.
    let why = env.jig(&folder, &["why", "src/a.txt:2"]);
    assert_eq!(why.code, 0, "{}", why.stderr);
    assert!(
        why.stdout.contains("@2") && why.stdout.contains("pone DOS en mayúsculas"),
        "{}",
        why.stdout
    );
    let why1 = env.jig(&folder, &["why", "src/a.txt:1"]);
    assert!(why1.stdout.contains("la introdujo @1"), "{}", why1.stdout);
    assert_eq!(env.jig(&folder, &["why", "src/a.txt:9"]).code, 2);
    assert_eq!(env.jig(&folder, &["why", "nada.txt"]).code, 1);
    // A review concern, seen by the author, closed.
    let rev = env.run(
        &folder,
        &[
            "note",
            "@2",
            "falta probar el caso vacío",
            "--kind",
            "review-concern",
        ],
        "revisora",
    );
    assert_eq!(rev.code, 0, "{}{}", rev.stdout, rev.stderr);
    assert!(rev.stdout.contains("N1") && rev.stdout.contains("--resolve"));
    let status = env.run(&folder, &["status"], "agente");
    assert!(
        status
            .stdout
            .contains("Nota de revisión abierta N1 sobre @2")
            && status.stdout.contains("jig note @2 --resolve N1"),
        "{}",
        status.stdout
    );
    let board = env.jig(&folder, &["board"]);
    assert!(board.stdout.contains("N1"), "{}", board.stdout);
    let closed = env.jig(&folder, &["note", "@2", "--resolve", "N1"]);
    assert_eq!(closed.code, 0, "{}{}", closed.stdout, closed.stderr);
    assert!(
        !env.jig(&folder, &["status"])
            .stdout
            .contains("Nota de revisión abierta")
    );
    // Terminal control sequences in agent text are refused at the door.
    let evil = env.jig(&folder, &["note", "@2", "hola\u{1b}[2Jmundo"]);
    assert_ne!(evil.code, 0);
    let shown = env.jig(&folder, &["show", "@2"]);
    assert!(
        !shown.stdout.contains('\u{1b}') && !shown.stdout.contains("mundo"),
        "{:?}",
        shown.stdout
    );
    // Log with filters and marks.
    let log = env.jig(&folder, &["log", "src/a.txt"]);
    assert!(
        log.stdout.contains("@2") && log.stdout.contains("con notas"),
        "{}",
        log.stdout
    );
    let other = env.jig(&folder, &["log", "README.md"]);
    assert!(
        other.stdout.contains("@1") && !other.stdout.contains("@2  "),
        "{}",
        other.stdout
    );
    let by = env.jig(&folder, &["log", "--agent", "agente", "--since", "1h"]);
    assert!(by.stdout.contains("@2"), "{}", by.stdout);
    // Bad usage.
    assert_eq!(
        env.jig(&folder, &["land", "x", "--notes-file", "no-existe.md"])
            .code,
        2
    );
    assert_eq!(env.jig(&folder, &["note", "@2"]).code, 2);
    assert_eq!(env.jig(&folder, &["why"]).code, 2);
}

#[test]
fn help_topics_and_the_kit_commands_answer() {
    let env = Env::new();
    let (_p, folder) = env.folder(&[], "algo");
    let h = env.jig(&folder, &["help"]);
    assert_eq!(h.code, 0);
    assert!(!h.stdout.contains("No compiles") && h.stdout.contains("jig land"));
    for topic in [
        "ciclo",
        "choques",
        "revertidos",
        "aprobaciones",
        "notas",
        "ficha",
        "pruebas",
        "codigos",
        "kit",
    ] {
        let t = env.jig(&folder, &["help", topic]);
        assert_eq!(t.code, 0, "{topic}");
        assert!(!t.stdout.starts_with("No hay ayuda"), "{topic}");
    }
    let kit = env.jig(&folder, &["agent-kit", "install"]);
    assert_eq!(kit.code, 0, "{}{}", kit.stdout, kit.stderr);
    assert!(
        kit.stdout.contains(".claude/rules/jig-agent-kit.md"),
        "{}",
        kit.stdout
    );
    let show = env.jig(&folder, &["agent-kit", "show"]);
    assert!(show.stdout.contains("<!-- jig:begin -->"));
    assert_eq!(env.jig(Path::new("/"), &["agent-kit", "install"]).code, 2);
    let start = env.jig(&folder, &["start", "algo", "--project", "demo"]);
    assert!(
        start
            .stdout
            .contains("sin pruebas automáticas: nadie prueba tu cambio"),
        "{}",
        start.stdout
    );
}

#[test]
fn verification_modes_and_the_export_gate() {
    let env = Env::new();
    // Manual: nothing runs by itself; `jig verify --now` asks; the export gate runs it when needed.
    let toml = "[commands]\ntest = \"echo run >> ../battery.log; test ! -e src/break\"\n[verify]\nauto_revert = false\n";
    let (p, folder) = env.folder(&[("jig.toml", toml)], "algo");
    let log = folder.parent().unwrap().join("battery.log");
    write(&folder, "src/b.txt", "b\n");
    assert_eq!(env.jig(&folder, &["land", "uno"]).code, 0);
    std::thread::sleep(Duration::from_millis(1500));
    assert!(
        !log.exists(),
        "manual mode never runs the battery by itself"
    );
    let v = env.jig(&folder, &["verify"]);
    assert!(
        v.stdout.contains("modo manual") && v.stdout.contains("jig verify --now"),
        "{}",
        v.stdout
    );
    let dest = tempfile::tempdir().unwrap();
    let out = dest.path().join("entrega");
    let gated = env.jig(
        &folder,
        &["export", "--green", "--verify", out.to_str().unwrap()],
    );
    assert_eq!(gated.code, 0, "{}{}", gated.stdout, gated.stderr);
    assert!(out.join("src/b.txt").exists());
    assert!(std::fs::read_to_string(&log).unwrap().lines().count() >= 1);
    let after = env.jig(&folder, &["verify"]);
    assert!(after.stdout.contains("Verde @"), "{}", after.stdout);
    let asked = env.jig(&folder, &["verify", "--now"]);
    assert_eq!(asked.code, 0);
    assert!(
        asked.stdout.contains("Pedida  verificación de la punta"),
        "{}",
        asked.stdout
    );
    assert_eq!(
        env.jig(&folder, &["export", "--verify", out.to_str().unwrap()])
            .code,
        2,
        "--verify goes with --green"
    );
    // A tip that fails is not exported.
    write(&folder, "src/break", "x\n");
    assert_eq!(env.jig(&folder, &["land", "rompe las pruebas"]).code, 0);
    let out2 = dest.path().join("rota");
    let refused = env.jig(
        &folder,
        &["export", "--green", "--verify", out2.to_str().unwrap()],
    );
    assert_ne!(refused.code, 0, "{}", refused.stdout);
    assert!(!out2.exists());
    assert!(
        refused.stdout.contains("no pasa las pruebas")
            || refused.stderr.contains("no pasa las pruebas")
            || refused.stderr.contains("pruebas"),
        "{}{}",
        refused.stdout,
        refused.stderr
    );
    let _ = p;
}

#[test]
fn a_red_trunk_shows_the_stretch_of_the_log_that_matters() {
    let env = Env::new();
    let toml = "[commands]\ntest = \"sh t.sh\"\n[verify]\nauto_revert = false\n";
    let script = r#"i=0; while [ $i -lt 200 ]; do echo "relleno-$i."; i=$((i+1)); done
echo "test x::roto ... FAILED"
echo "thread 'x::roto' panicked at src/x.rs:1:1:"
printf 'rojo \033[31m brillante\n'
while [ $i -lt 400 ]; do echo "relleno-$i."; i=$((i+1)); done
echo FIN-DEL-REGISTRO
exit 1
"#;
    let (_p, folder) = env.folder(&[("jig.toml", toml), ("t.sh", script)], "algo");
    let waited = env.jig(&folder, &["verify", "--now", "--wait"]);
    let shown = env.jig(&folder, &["verify"]);
    for out in [&waited.stdout, &shown.stdout] {
        assert!(out.contains("nunca hubo un @verde"), "{out}");
        assert!(out.contains("│ thread 'x::roto' panicked at"), "{out}");
        assert!(out.contains("│ FIN-DEL-REGISTRO"), "{out}");
        assert!(!out.contains("relleno-100."), "only what matters: {out}");
        let log = out
            .lines()
            .filter(|l| l.trim_start().starts_with('│'))
            .count();
        assert!((10..=40).contains(&log), "{log} lines: {out}");
        assert!(
            !out.contains('\u{1b}') && out.contains("\\u{1b}[31m"),
            "control characters are shown, never sent: {out:?}"
        );
    }
}

#[test]
fn waiting_for_a_verification_ends_when_no_runner_takes_it() {
    let env = Env::new();
    // In this process: only the transport may say who a runner is, never a socket client.
    let policy = jig_server::ServerPolicy {
        host_only: true,
        ..Default::default()
    };
    let server = std::sync::Arc::new(
        jig_server::Server::open_with(env.home.path(), env.work.path(), policy).unwrap(),
    );
    let listener = server.bind().unwrap();
    let serving = std::sync::Arc::clone(&server);
    std::thread::spawn(move || serving.serve(listener));
    let toml = "[commands]\ntest = \"true\"\n[verify]\nauto_revert = false\n";
    let (_p, folder) = env.folder(&[("jig.toml", toml)], "algo");
    write(&folder, "src/b.txt", "b\n");
    assert_eq!(env.jig(&folder, &["land", "uno"]).code, 0);
    let dest = tempfile::tempdir().unwrap();
    let out = dest.path().join("entrega");
    let export = ["export", "--green", "--verify", out.to_str().unwrap()];

    let expect = |args: &[&str], needle: &str| {
        let began = std::time::Instant::now();
        let got = env.jig(&folder, args);
        assert_ne!(got.code, 0, "{args:?}: {}", got.stdout);
        let said = format!("{}{}", got.stdout, got.stderr);
        assert!(said.contains(needle), "{args:?}: {said}");
        assert!(began.elapsed() < Duration::from_secs(30), "{args:?}");
    };
    expect(&["verify", "--now", "--wait"], "no hay runner");
    expect(&export, "no hay runner");

    // A runner that is connected and never comes back for the job.
    let allow = ["runner", "allow", "", "runner:mudo"];
    assert_eq!(env.jig(&folder, &allow).code, 0);
    let claim = json!({"id": "", "op": "runner_claim", "args": {},
        "runner": {"sub": "runner:mudo", "scopes": ["project:demo:run"]}});
    let answer = server.handle_value(claim);
    assert_eq!(answer["ok"], true, "{answer}");

    expect(
        &["verify", "--now", "--wait", "--queue-timeout", "2"],
        "a tiempo",
    );
    let mut timed = export.to_vec();
    timed.extend(["--queue-timeout", "2"]);
    expect(&timed, "a tiempo");
    assert!(!out.exists());
}

/// `JIG_FOLDER` is the folder's id, set for the project's own commands (and so for the verifier's runs): `jig` must
/// not read it as a path (P14 names the folder of a sub-agent with `JIG_FOLDER_PATH`).
#[test]
fn jig_ignores_the_folder_id_variable_the_project_commands_get() {
    let env = Env::new();
    let toml = "[commands]\ncheck = \"echo COMPILA\"\n";
    let (_p, folder) = env.folder(&[("jig.toml", toml)], "algo");
    let mut cmd = env.command(&folder, &["test"], Some("agente"));
    cmd.env("JIG_FOLDER", "algo-01");
    let o = cmd.output().unwrap();
    assert_eq!(
        o.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(
        String::from_utf8_lossy(&o.stdout).contains("COMPILA")
            || String::from_utf8_lossy(&o.stdout).contains("compila")
    );
}

#[test]
fn with_agents_test_false_jig_test_refuses_and_says_why() {
    let env = Env::new();
    let toml = "[commands]\ncheck = \"echo COMPILA\"\n[verify]\nagents_test = false\n";
    let (_p, folder) = env.folder(&[("jig.toml", toml)], "algo");
    let message = "no corras pruebas; las corre el servidor antes del release";
    for args in [&["test"][..], &["test", "--full"], &["test", "--", "true"]] {
        let o = env.jig(&folder, args);
        assert_eq!(o.code, 8, "{args:?}: {} {}", o.stdout, o.stderr);
        assert!(o.stderr.contains(message), "{args:?}: {}", o.stderr);
        assert!(!o.stdout.contains("COMPILA"));
    }
    let o = env.jig(&folder, &["status"]);
    assert!(o.stdout.contains(message), "{}", o.stdout);
}

/// The server refuses a peer it cannot identify, one that exited among them: `jig` (and its hooks)
/// always waits for the reply, so a script that runs it and leaves at once is never taken for one.
#[test]
fn many_short_lived_jigs_and_hooks_are_all_served() {
    let env = Env::new();
    let (_p, folder) = env.folder(&[], "algo");
    std::thread::scope(|s| {
        for _ in 0..8 {
            s.spawn(|| {
                for _ in 0..15 {
                    let o = env.jig(&folder, &["status"]);
                    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
                    let input = format!("{{\"cwd\": \"{}\"}}", folder.display());
                    let (h, _) = env.hook("session-start", &input, false);
                    let said = format!("{}{}{}{}", o.stdout, o.stderr, h.stdout, h.stderr);
                    assert!(!said.contains("no se pudo identificar"), "{said}");
                }
            });
        }
    });
    let log = std::fs::read_to_string(env.home.path().join("activity.log")).unwrap_or_default();
    assert!(!log.contains("unidentified_peer"), "{log}");
}

#[test]
fn accepting_green_rules_without_a_terminal_is_refused_for_anyone() {
    let env = Env::new();
    let toml = "[commands]\ncheck = \"true\"\n";
    let (_p, folder) = env.folder(&[("jig.toml", toml)], "algo");
    let args = ["verify", "--accept-rules", "@1", "--reason", "x"];
    // A pipe is no terminal, with an agent's name or without one.
    for agent in [None, Some("a1")] {
        let o = env.command(&folder, &args, agent).output().unwrap();
        let said = String::from_utf8_lossy(&o.stderr);
        assert_eq!(o.status.code(), Some(14), "{agent:?}: {said}");
        assert!(said.contains("lo decide una persona"), "{said}");
        assert!(said.contains("terminal"), "{said}");
    }
}

fn answer(env: &Env, cwd: &Path, args: &[&str]) -> Value {
    let o = env.jig(cwd, args);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    serde_json::from_str::<Value>(&o.stdout).unwrap()["result"].clone()
}

#[test]
fn why_in_a_folder_is_about_its_draft() {
    let env = Env::new();
    let (p, folder) = env.folder(&[], "cambiar a");
    write(&folder, "src/a.txt", "cero\nuno\ndos\ntres\n");
    let mine = answer(&env, &folder, &["why", "src/a.txt:1", "--json"]);
    assert_eq!(mine["line"]["draft"], true, "{mine}");
    let kept = answer(&env, &folder, &["why", "src/a.txt:3", "--json"]);
    assert_eq!(kept["line"]["tx"], 1, "{kept}");
    assert_eq!(kept["line"]["text"], "dos", "{kept}");
    let said = env.jig(&folder, &["why", "src/a.txt:1"]);
    assert!(
        said.stdout.contains("sin entrar todavía"),
        "{}",
        said.stdout
    );
    let id = id_of(&folder);
    let outside = answer(
        &env,
        p.path(),
        &["why", "src/a.txt:1", "--folder", &id, "--json"],
    );
    assert_eq!(outside["line"]["draft"], true, "{outside}");
    let trunk = answer(
        &env,
        p.path(),
        &["why", "src/a.txt:1", "--project", "demo", "--json"],
    );
    assert_eq!(trunk["line"]["text"], "uno", "{trunk}");
}

#[test]
fn projects_lists_what_the_server_has() {
    let env = Env::new();
    let (p, folder) = env.folder(&[], "mirar");
    let listed = answer(&env, p.path(), &["projects", "--json"]);
    assert_eq!(listed["projects"], json!(["demo"]), "{listed}");
    assert_eq!(env.jig(&folder, &["projects"]).stdout, "demo\n");
}

#[test]
fn status_no_photo_leaves_the_photos_as_they_were() {
    let env = Env::new();
    let (_p, folder) = env.folder(&[], "mirar");
    write(&folder, "src/a.txt", "uno\nDOS\ntres\n");
    let photos = || answer(&env, &folder, &["photos", "--json"])["photos"].clone();
    let before = photos();
    let status = answer(&env, &folder, &["status", "--no-photo", "--json"]);
    assert!(
        status["draft"].to_string().contains("src/a.txt"),
        "{status}"
    );
    assert_eq!(photos(), before);
    assert_eq!(env.jig(&folder, &["log", "--no-photo"]).code, 2);
}

#[test]
fn show_json_diff_brings_the_card_and_the_hunks_at_once() {
    let env = Env::new();
    let (_p, folder) = env.folder(&[], "cambiar a");
    write(&folder, "src/a.txt", "uno\nDOS\ntres\n");
    assert_eq!(env.jig(&folder, &["land", "pone DOS"]).code, 0);
    let shown = answer(&env, &folder, &["show", "@2", "--diff", "--json"]);
    assert_eq!(shown["motive"], "pone DOS", "{shown}");
    assert_eq!(shown["changes"][0]["path"], "src/a.txt", "{shown}");
    let file = &shown["diff"]["files"][0];
    assert!(file.get("diff").is_none(), "{shown}");
    assert_eq!(file["hunks"][0]["old_start"], 1, "{shown}");
    assert_eq!(
        file["hunks"][0]["lines"][1],
        json!({"kind": "del", "text": "dos"}),
        "{shown}"
    );
    let all = answer(&env, &folder, &["show", "@2", "--diff", "--all", "--json"]);
    assert_eq!(all["diff"]["files"][0]["hunks"], file["hunks"], "{all}");
}

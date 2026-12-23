//! A `jig land` whose answer is lost and that is run again by hand enters once.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// `jigd` next to `jig`, built if this run did not build it.
fn jigd_path() -> PathBuf {
    let jigd = PathBuf::from(env!("CARGO_BIN_EXE_jig")).with_file_name("jigd");
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let mut build = Command::new(cargo);
    build
        .args(["build", "-p", "jigd", "--bin", "jigd"])
        .current_dir(env!("CARGO_MANIFEST_DIR"));
    if jigd.parent().is_some_and(|d| d.ends_with("release")) {
        build.arg("--release");
    }
    assert!(build.status().unwrap().success(), "could not build jigd");
    jigd
}

struct Machine {
    tmp: tempfile::TempDir,
    jigd: PathBuf,
}

impl Machine {
    fn command(&self, dir: &Path, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_jig"));
        c.args(args)
            .current_dir(dir)
            .env("JIG_HOME", self.tmp.path().join("home"))
            .env("JIG_WORK", self.tmp.path().join("work"))
            .env("JIG_JIGD", &self.jigd)
            .env("JIG_AGENT", "a1")
            .env("JIG_DIE_WITH_PID", std::process::id().to_string())
            .env_remove("JIG_NO_AUTOSTART")
            .env_remove("JIG_FOLDER_PATH");
        c
    }

    fn must(&self, dir: &Path, args: &[&str]) -> String {
        let out: Output = self.command(dir, args).output().unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "jig {args:?}: {text}");
        text
    }

    fn tip(&self) -> u64 {
        let text = self.must(self.tmp.path(), &["log", "--project", "demo", "--json"]);
        let said: Value = serde_json::from_str(&text).unwrap();
        said["tip"]
            .as_u64()
            .or_else(|| said["result"]["tip"].as_u64())
            .unwrap_or_else(|| panic!("no tip in {text}"))
    }

    /// A project `demo` whose check says it is running and takes three seconds.
    fn with_demo() -> (Machine, PathBuf) {
        let m = Machine {
            tmp: tempfile::tempdir().unwrap(),
            jigd: jigd_path(),
        };
        let root = m.tmp.path().canonicalize().unwrap();
        let project = root.join("p");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("a.txt"), "a\n").unwrap();
        std::fs::write(
            project.join("jig.toml"),
            format!(
                "[subagents]\nenabled = true\n[commands]\ncheck = \"touch '{}'; sleep 3\"\n",
                m.tmp.path().join("running").display()
            ),
        )
        .unwrap();
        m.must(
            &root,
            &["import", project.to_str().unwrap(), "--project", "demo"],
        );
        (m, root)
    }

    fn start(&self, root: &Path, task: &str, agent: &str) -> PathBuf {
        let out = self
            .command(root, &["start", task, "--project", "demo"])
            .env("JIG_AGENT", agent)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{text}");
        PathBuf::from(text.lines().next().unwrap())
    }

    /// The folder of the sub-agent `a1/sub`, made from `parent` as the hook of its start does.
    fn child(&self, parent: &Path) -> PathBuf {
        let socket = jig_fs::socket_path(&self.tmp.path().join("home"));
        let mut stream = UnixStream::connect(socket).unwrap();
        let request = json!({"id": "child", "op": "child", "args": {
            "action": "start", "folder": parent.file_name().unwrap().to_str().unwrap(),
            "agent": "a1", "agent_path": "a1/sub", "agent_parent": "a1", "session": "s"}});
        stream.write_all(format!("{request}\n").as_bytes()).unwrap();
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line).unwrap();
        let answer: Value = serde_json::from_str(&line).unwrap();
        let path = answer["result"]["path"].as_str();
        PathBuf::from(path.unwrap_or_else(|| panic!("no child: {line}")))
    }

    /// Starts `jig <args>` in `dir` and kills it once the check runs: no answer for it. The request
    /// must be waiting in `landing`, the folder whose work it is.
    fn lose_the_answer(&self, dir: &Path, args: &[&str], landing: &Path) {
        let running = self.tmp.path().join("running");
        let _ = std::fs::remove_file(&running);
        let mut land = self
            .command(dir, args)
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(self.tmp.path().join("lost.err")).unwrap())
            .spawn()
            .unwrap();
        let started = Instant::now();
        while !running.exists() {
            assert!(
                started.elapsed() < Duration::from_secs(60) && land.try_wait().unwrap().is_none(),
                "no check ran: {}",
                std::fs::read_to_string(self.tmp.path().join("lost.err")).unwrap()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        land.kill().unwrap();
        land.wait().unwrap();
        assert!(landing.join(".jig/land-request.json").is_file());
    }
}

#[test]
fn a_land_repeated_by_hand_after_a_lost_answer_enters_once() {
    let (m, root) = Machine::with_demo();
    let folder = m.start(&root, "uno", "a1");
    let base = m.tip();

    // Repeated while the server is still working on the first one.
    std::fs::write(folder.join("a.txt"), "b\n").unwrap();
    m.lose_the_answer(&folder, &["land", "m"], &folder);
    let again = m.must(&folder, &["land", "m"]);
    assert!(again.contains(&format!("@{}", base + 1)), "{again}");
    assert_eq!(m.tip(), base + 1);
    assert!(!folder.join(".jig/land-request.json").exists());

    // Repeated after the first one finished.
    std::fs::write(folder.join("a.txt"), "c\n").unwrap();
    m.lose_the_answer(&folder, &["land", "n"], &folder);
    let waited = Instant::now();
    while m.tip() == base + 1 {
        assert!(waited.elapsed() < Duration::from_secs(60), "never entered");
        std::thread::sleep(Duration::from_millis(100));
    }
    let again = m.must(&folder, &["land", "n"]);
    assert!(again.contains(&format!("@{}", base + 2)), "{again}");
    assert_eq!(m.tip(), base + 2);

    // A new edit is a new land, even with the same reason.
    std::fs::write(folder.join("a.txt"), "d\n").unwrap();
    m.must(&folder, &["land", "n"]);
    assert_eq!(m.tip(), base + 3);
}

/// A parent landing the folder of a child leaves the request where a `land` inside it would.
#[test]
fn a_land_of_a_childs_folder_is_repeated_from_either_side() {
    let (m, root) = Machine::with_demo();
    let parent = m.start(&root, "uno", "a1");
    let child = m.child(&parent);
    let id = child.file_name().unwrap().to_str().unwrap();
    let base = m.tip();
    let by_parent = ["land", "m", "--folder", id];

    // Lost from the parent, repeated inside the child.
    std::fs::write(child.join("a.txt"), "b\n").unwrap();
    m.lose_the_answer(&parent, &by_parent, &child);
    let again = m
        .command(&child, &["land", "m"])
        .env("JIG_AGENT", "a1/sub")
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&again.stderr).into_owned()
        + &String::from_utf8_lossy(&again.stdout);
    assert!(
        again.status.success() && said.contains(&format!("@{}", base + 1)),
        "{said}"
    );
    assert_eq!(m.tip(), base + 1);

    // Lost from the parent, repeated from the parent.
    std::fs::write(child.join("a.txt"), "c\n").unwrap();
    m.lose_the_answer(&parent, &by_parent, &child);
    let again = m.must(&parent, &by_parent);
    assert!(again.contains(&format!("@{}", base + 2)), "{again}");
    assert_eq!(m.tip(), base + 2);
    assert!(!child.join(".jig/land-request.json").exists());
}

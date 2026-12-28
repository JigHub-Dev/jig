//! `jigd` killed half way through a `start`, for real: the process aborts at a named point
//! (`JIG_FAULT`) and the next server must not take what it left for a folder.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const FILES: usize = 300;

fn jigd_path() -> PathBuf {
    let jigd = Path::new(env!("CARGO_BIN_EXE_jig")).with_file_name("jigd");
    let mut build = Command::new(env!("CARGO"));
    build.args(["build", "-p", "jigd", "--bin", "jigd"]);
    if !cfg!(debug_assertions) {
        build.arg("--release");
    }
    assert!(build.status().unwrap().success(), "could not build jigd");
    jigd
}

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn command(home: &Path, cwd: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_jig"));
    command
        .args(args)
        .current_dir(cwd)
        .env("JIG_HOME", home)
        .env("JIG_NO_AUTOSTART", "1")
        .env("JIG_AGENT", "a1")
        .env_remove("JIG_FAULT");
    command
}

fn jig(home: &Path, cwd: &Path, args: &[&str]) -> Output {
    command(home, cwd, args).output().unwrap()
}

fn said(out: &Output) -> String {
    format!(
        "{:?} {}{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn serve(jigd: &Path, root: &Path, fault: Option<&str>) -> Server {
    let home = root.join("home");
    let mut command = Command::new(jigd);
    command
        .arg("--home")
        .arg(&home)
        .arg("--work")
        .arg(root.join("work"))
        .env("JIG_DIE_WITH_PID", std::process::id().to_string())
        .env_remove("JIG_FAULT")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(fault) = fault {
        command.env("JIG_FAULT", fault);
    }
    let server = Server(command.spawn().unwrap());
    let started = Instant::now();
    while !jig(&home, root, &["health"]).status.success() {
        assert!(started.elapsed() < Duration::from_secs(60), "jigd is mute");
        std::thread::sleep(Duration::from_millis(20));
    }
    server
}

#[test]
fn a_start_cut_half_way_leaves_no_folder_and_the_next_one_is_whole() {
    let jigd = jigd_path();
    for point in ["start_placed", "start_ready"] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (home, src) = (root.join("home"), root.join("src"));
        for i in 0..FILES {
            let dir = src.join(format!("d{}", i % 7));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(format!("f{i}.txt")), format!("file {i}\n")).unwrap();
        }
        let start = ["--project", "demo", "start", "task"];
        {
            let mut dying = serve(&jigd, &root, Some(point));
            let import = jig(
                &home,
                &root,
                &["import", src.to_str().unwrap(), "--project", "demo"],
            );
            assert!(import.status.success(), "{}", said(&import));
            // The client waits for a server that comes back: it is not waited for.
            let mut client = command(&home, &root, &start)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            assert!(!dying.0.wait().unwrap().success(), "{point}");
            let _ = client.kill();
            let _ = client.wait();
        }
        let folder = root.join("work/demo/demo-01");
        assert!(folder.exists(), "{point}: cut before anything was made");

        let _server = serve(&jigd, &root, None);
        let listed = jig(&home, &root, &["--project", "demo", "folders", "--json"]);
        assert!(listed.status.success(), "{}", said(&listed));
        assert!(!said(&listed).contains("demo-01"), "{}", said(&listed));
        assert!(!folder.exists(), "{point}: the half made folder stayed");

        let out = jig(&home, &root, &start);
        assert!(out.status.success(), "{point}: {}", said(&out));
        for i in 0..FILES {
            let path = folder.join(format!("d{}/f{i}.txt", i % 7));
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                format!("file {i}\n")
            );
        }
        let status = jig(&home, &folder, &["status", "--json"]);
        assert!(status.status.success(), "{}", said(&status));
        assert!(!said(&status).contains(".txt"), "{}", said(&status));
    }
}

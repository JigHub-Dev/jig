//! `jig undo <photo> <path>...` against a `jigd` that brings single paths back, and against one that
//! does not: that one is told nothing and the folder stays as it was.

#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

fn jig(home: &Path, cwd: &Path, args: &[&str]) -> (bool, String, String) {
    let o = Command::new(env!("CARGO_BIN_EXE_jig"))
        .args(args)
        .current_dir(cwd)
        .env("JIG_HOME", home.join("h"))
        .env("JIG_WORK", home.join("w"))
        .env(
            "JIG_JIGD",
            Path::new(env!("CARGO_BIN_EXE_jig")).with_file_name("jigd"),
        )
        .env("JIG_DIE_WITH_PID", std::process::id().to_string())
        .env("JIG_AGENT", "a")
        .env_remove("JIG_REMOTE")
        .env_remove("JIG_FOLDER_PATH")
        .output()
        .unwrap();
    (
        o.status.success(),
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

/// How the `jigd` in front behaves.
#[derive(Clone, Copy)]
enum Old {
    /// Announces no `restore_paths`.
    NoCapability,
    /// Announces it and answers that it does not know the operation.
    UnknownOp,
}

/// Stands where `jigd` listens, passes everything on to it except what an older one would not know,
/// and notes the operations it was asked for.
fn older(home: &Path, old: Old) -> Arc<Mutex<Vec<String>>> {
    let front = jig_fs::socket_path(&home.join("h"));
    let real = front.with_extension("real");
    std::fs::rename(&front, &real).unwrap();
    let listener = UnixListener::bind(&front).unwrap();
    let asked = Arc::new(Mutex::new(Vec::new()));
    let noted = Arc::clone(&asked);
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let (real, noted) = (real.clone(), Arc::clone(&noted));
            std::thread::spawn(move || pass(client.unwrap(), &real, old, &noted));
        }
    });
    asked
}

fn pass(client: UnixStream, real: &Path, old: Old, noted: &Mutex<Vec<String>>) {
    let mut server = UnixStream::connect(real).unwrap();
    let mut answers = BufReader::new(server.try_clone().unwrap());
    let mut back = client.try_clone().unwrap();
    for line in BufReader::new(client).lines() {
        let Ok(line) = line else { return };
        let request: Value = serde_json::from_str(&line).unwrap();
        let op = request["op"].as_str().unwrap().to_string();
        noted.lock().unwrap().push(op.clone());
        let answer = if op == "restore_paths" {
            let error = json!({"code": "InvalidArgument", "message": "unknown operation",
                "details": {"reason": "unknown_op"}});
            json!({"id": request["id"], "ok": false, "error": error}).to_string()
        } else {
            writeln!(server, "{line}").unwrap();
            let mut answer = String::new();
            answers.read_line(&mut answer).unwrap();
            let mut answer: Value = serde_json::from_str(&answer).unwrap();
            if op == "ping"
                && matches!(old, Old::NoCapability)
                && let Some(all) = answer["result"]["capabilities"].as_array_mut()
            {
                all.retain(|c| c != "restore_paths");
            }
            answer.to_string()
        };
        if writeln!(back, "{answer}").is_err() {
            return;
        }
    }
}

/// A project with an open folder, a snapshot of it and a file deleted since.
fn with_a_deleted_file(home: &Path) -> (PathBuf, String) {
    let source = home.join("src");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("a.txt"), "uno\n").unwrap();
    std::fs::write(source.join("b.txt"), "dos\n").unwrap();
    let must = |cwd: &Path, args: &[&str]| {
        let (ok, out, err) = jig(home, cwd, args);
        assert!(ok, "{args:?}: {out}{err}");
        out
    };
    must(
        home,
        &["import", source.to_str().unwrap(), "--project", "demo"],
    );
    let out = must(home, &["--project", "demo", "start", "t"]);
    let folder = PathBuf::from(out.lines().next().unwrap());
    std::fs::write(folder.join("a.txt"), "uno\nfoto\n").unwrap();
    must(&folder, &["status"]);
    let listed: Value = serde_json::from_str(&must(&folder, &["--json", "photos"])).unwrap();
    let photo = (listed["result"]["photos"].as_array().unwrap().iter())
        .filter_map(|p| p["photo"].as_u64())
        .max()
        .unwrap();
    std::fs::remove_file(folder.join("a.txt")).unwrap();
    std::fs::write(folder.join("b.txt"), "dos\nahora\n").unwrap();
    (folder, photo.to_string())
}

#[test]
fn jig_undo_with_a_path_brings_back_only_that() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let (folder, photo) = with_a_deleted_file(&home);
    let (ok, out, err) = jig(&home, &folder, &["undo", &photo, "a.txt"]);
    assert!(ok, "{out}{err}");
    assert!(out.contains("a.txt"), "{out}");
    let read = |name: &str| std::fs::read_to_string(folder.join(name)).unwrap();
    assert_eq!(read("a.txt"), "uno\nfoto\n");
    assert_eq!(read("b.txt"), "dos\nahora\n");
}

#[test]
fn a_jigd_that_cannot_is_told_nothing_and_the_whole_folder_is_not_gone_back() {
    for old in [Old::NoCapability, Old::UnknownOp] {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        let (folder, photo) = with_a_deleted_file(&home);
        let asked = older(&home, old);
        let (ok, out, err) = jig(&home, &folder, &["undo", &photo, "a.txt"]);
        assert!(!ok, "{out}{err}");
        assert!(err.contains("jig update"), "{out}{err}");
        assert!(!folder.join("a.txt").exists());
        assert_eq!(
            std::fs::read_to_string(folder.join("b.txt")).unwrap(),
            "dos\nahora\n"
        );
        let asked = asked.lock().unwrap().clone();
        assert!(!asked.contains(&"undo".to_string()), "{asked:?}");
        assert_eq!(
            asked.contains(&"restore_paths".to_string()),
            matches!(old, Old::UnknownOp),
            "{asked:?}"
        );
    }
}

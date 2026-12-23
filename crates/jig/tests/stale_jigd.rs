//! A `jigd` of an older release is replaced by the newer CLI, unless it is not `jig`'s to stop.

use std::path::Path;
use std::process::{Command, Stdio};

fn jigd() -> std::path::PathBuf {
    Path::new(env!("CARGO_BIN_EXE_jig")).with_file_name("jigd")
}

/// `jig` as of release `release` (none: a build that says no release, like the `jigd` it starts).
fn jig(home: &Path, cwd: &Path, release: Option<&str>, args: &[&str]) -> (String, String) {
    let mut c = Command::new(env!("CARGO_BIN_EXE_jig"));
    c.args(args)
        .current_dir(cwd)
        .env("JIG_HOME", home.join("h"))
        .env("JIG_WORK", home.join("w"))
        .env("JIG_JIGD", jigd())
        .env("JIG_DIE_WITH_PID", std::process::id().to_string())
        .env("JIG_AGENT", "a")
        .env_remove("JIG_REMOTE")
        .env_remove("JIG_FOLDER_PATH")
        .env_remove("JIG_STOP_STALE")
        .env_remove("JIG_ASSUME_BUILT_FROM");
    if let Some(release) = release {
        c.env("JIG_ASSUME_BUILT_FROM", release);
    }
    let o = c.output().unwrap();
    let out = String::from_utf8_lossy(&o.stdout).into_owned();
    let err = String::from_utf8_lossy(&o.stderr).into_owned();
    assert!(o.status.success(), "{args:?}: {out}{err}");
    (out, err)
}

/// The process id of the `jigd` listening.
fn pid(home: &Path) -> u32 {
    let socket = jig_fs::socket_path(&home.join("h"));
    let stream = jig_fs::connect_socket(&socket).unwrap();
    jig_fs::peer_pid(&stream).unwrap()
}

/// A project with an open folder that holds an edit not landed.
fn with_draft(home: &Path) -> std::path::PathBuf {
    let source = home.join("src");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("a.txt"), "uno\n").unwrap();
    jig(
        home,
        home,
        None,
        &["import", source.to_str().unwrap(), "--project", "demo"],
    );
    let (out, _) = jig(home, home, None, &["--project", "demo", "start", "t"]);
    let folder = std::path::PathBuf::from(out.lines().next().unwrap());
    std::fs::write(folder.join("a.txt"), "uno\nborrador\n").unwrap();
    folder
}

#[test]
fn an_older_jigd_is_replaced_and_the_draft_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let folder = with_draft(&home);
    let before = pid(&home);
    let (out, err) = jig(&home, &folder, Some("304"), &["status"]);
    assert!(err.contains("sustituyo el jigd"), "{err}");
    assert!(out.contains("a.txt"), "{out}");
    assert_ne!(pid(&home), before);
    let draft = std::fs::read_to_string(folder.join("a.txt")).unwrap();
    assert_eq!(draft, "uno\nborrador\n");
    jig(&home, &folder, Some("304"), &["land", "entra"]);
    // The one started now says no release either: it is not stopped again and again.
    let after = pid(&home);
    let (_, err) = jig(&home, &folder, Some("304"), &["status"]);
    assert!(err.contains("igual de viejo"), "{err}");
    assert_eq!(pid(&home), after);
}

#[test]
fn a_jigd_that_jig_did_not_start_is_only_warned_about() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    // As a service runs it: with its own `--work`.
    let mut service = Command::new(jigd())
        .arg("--home")
        .arg(home.join("h"))
        .arg("--work")
        .arg(home.join("w"))
        .env("JIG_DIE_WITH_PID", std::process::id().to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let socket = jig_fs::socket_path(&home.join("h"));
    for _ in 0..200 {
        if jig_fs::connect_socket(&socket).is_ok() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let (_, err) = jig(&home, &home, Some("304"), &["projects"]);
    assert!(err.contains("No se toca"), "{err}");
    assert!(service.try_wait().unwrap().is_none());
    service.kill().unwrap();
    service.wait().unwrap();
}

//! A home too long for a unix socket: `jigd` listens at a short private path and `jig` finds it.
#![cfg(unix)]

use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::process::Command;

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

#[test]
fn a_very_long_home_still_works() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("h".repeat(80)).join("o".repeat(80));
    let project = tmp.path().join("p");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("a.txt"), "a\n").unwrap();
    let jig = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_jig"))
            .args(args)
            .current_dir(tmp.path())
            .env("JIG_HOME", &home)
            .env("JIG_WORK", tmp.path().join("work"))
            .env("JIG_JIGD", jigd_path())
            .env("JIG_DIE_WITH_PID", std::process::id().to_string())
            .env_remove("JIG_NO_AUTOSTART")
            .output()
            .unwrap()
    };
    let init = jig(&["import", project.to_str().unwrap(), "--project", "demo"]);
    assert!(
        init.status.success(),
        "{}{}",
        String::from_utf8_lossy(&init.stdout),
        String::from_utf8_lossy(&init.stderr)
    );
    let socket = jig_fs::socket_path(&home);
    assert!(jig_fs::is_short_socket(&socket), "{}", socket.display());
    let meta = std::fs::metadata(&socket).unwrap();
    assert_eq!(meta.mode() & 0o777, 0o600);
    assert_eq!(
        std::fs::metadata(socket.parent().unwrap()).unwrap().mode() & 0o777,
        0o700
    );
    // Stopped, it takes its socket with it.
    let stream = std::os::unix::net::UnixStream::connect(&socket).unwrap();
    let pid = jig_fs::peer_pid(&stream).unwrap();
    drop(stream);
    assert!(
        Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status()
            .unwrap()
            .success()
    );
    let started = std::time::Instant::now();
    while socket.exists() && started.elapsed() < std::time::Duration::from_secs(20) {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(!socket.exists(), "{}", socket.display());
}

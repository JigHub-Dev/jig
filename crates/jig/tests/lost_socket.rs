//! A `jigd` that holds its home and does not listen: what a person is told.

use std::process::Command;
use std::time::Duration;

#[test]
fn a_server_without_its_socket_is_said_as_such() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().canonicalize().unwrap().join("home");
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&home)
            .unwrap();
    }
    let lock = std::fs::File::create(home.join("jigd.lock")).unwrap();
    assert!(jig_fs::lock_exclusive_within(&lock, Duration::from_secs(5)).unwrap());
    let out = Command::new(env!("CARGO_BIN_EXE_jig"))
        .args(["log", "--project", "demo"])
        .current_dir(tmp.path())
        .env("JIG_HOME", &home)
        .env("JIG_DIE_WITH_PID", std::process::id().to_string())
        .env_remove("JIG_NO_AUTOSTART")
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(5), "{said}");
    assert!(said.contains("no responde en su socket"), "{said}");
    assert!(said.contains("Siguiente paso"), "{said}");
    assert!(!said.contains("Busy"), "{said}");
}

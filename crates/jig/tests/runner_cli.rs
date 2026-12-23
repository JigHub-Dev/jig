//! `jig runner` started with `--tasks-unconfined` says at once that tasks run without isolation.

use std::process::Command;

#[test]
fn tasks_unconfined_warns_on_stderr_and_in_the_log() {
    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("token");
    std::fs::write(&token, "x").unwrap();
    let run = |flags: &[&str], home: &str| {
        let home = dir.path().join(home);
        let out = Command::new(env!("CARGO_BIN_EXE_jig"))
            .args(["runner", "https://127.0.0.1:1", "--once", "--token-file"])
            .arg(&token)
            .arg("--dir")
            .arg(&home)
            .args(flags)
            .env("HOME", dir.path())
            .output()
            .unwrap();
        let log = std::fs::read_to_string(home.join("runner.log")).unwrap_or_default();
        (String::from_utf8_lossy(&out.stderr).into_owned(), log)
    };
    let (err, log) = run(&["--tasks", "--tasks-unconfined"], "unconfined");
    assert!(
        err.starts_with("jig runner: AVISO: --tasks-unconfined"),
        "{err}"
    );
    assert!(err.contains("sin aislamiento"), "{err}");
    assert!(log.contains("sin aislamiento"), "{log}");
    // Each start adds its line.
    let (_, log) = run(&["--tasks", "--tasks-unconfined"], "unconfined");
    assert_eq!(log.matches("sin aislamiento").count(), 2, "{log}");

    let (err, log) = run(&[], "plain");
    assert!(!err.contains("AVISO"), "{err}");
    assert!(log.is_empty(), "{log}");
}

//! What `jigd` says about its own command line, without starting a server.

use std::process::{Command, Output};

fn jigd(lang: &str, args: &[&str]) -> Output {
    let home = std::env::temp_dir().join(format!("jigd-cli-{}", std::process::id()));
    Command::new(env!("CARGO_BIN_EXE_jigd"))
        .args(args)
        .env("JIG_LANG", lang)
        .env("JIG_HOME", &home)
        .output()
        .expect("jigd runs")
}

#[test]
fn help_is_short_names_the_options_and_leaves_with_0() {
    for (lang, usage) in [("es", "Uso: jigd"), ("en", "Usage: jigd")] {
        for flag in ["--help", "-h"] {
            let out = jigd(lang, &[flag]);
            let said = String::from_utf8_lossy(&out.stdout);
            assert_eq!(out.status.code(), Some(0), "{said}");
            assert!(said.contains(usage), "{said}");
            for option in [
                "--home",
                "--work",
                "--net-config",
                "--dash",
                "--max-connections",
                "--read-timeout-ms",
                "--replan-limit",
                "--activity-max-bytes",
                "--idle-exit",
                "--version",
            ] {
                assert!(said.contains(option), "{option}: {said}");
            }
            assert!(out.stderr.is_empty());
        }
    }
}

#[test]
fn the_version_and_an_unknown_argument() {
    for (lang, unknown) in [("es", "argumento desconocido"), ("en", "unknown argument")] {
        let out = jigd(lang, &["--version"]);
        assert_eq!(out.status.code(), Some(0));
        assert!(String::from_utf8_lossy(&out.stdout).starts_with("jigd "));
        let out = jigd(lang, &["--nope"]);
        assert_eq!(out.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&out.stderr).contains(unknown));
    }
}

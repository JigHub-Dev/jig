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
        let line = match option_env!("JIG_BUILD_TX") {
            Some(tx) => format!(
                "jigd {} (trunk @{})\n",
                env!("CARGO_PKG_VERSION"),
                tx.trim_start_matches('@')
            ),
            None => format!("jigd {}\n", env!("CARGO_PKG_VERSION")),
        };
        assert_eq!(String::from_utf8_lossy(&out.stdout), line);
        for args in [["--version", "--json"], ["--json", "--version"]] {
            let out = jigd(lang, &args);
            assert_eq!(out.status.code(), Some(0));
            let said = String::from_utf8_lossy(&out.stdout);
            let start = format!(
                "{{\"name\":\"jigd\",\"version\":\"{}\",\"trunk_tx\":",
                env!("CARGO_PKG_VERSION")
            );
            assert!(said.starts_with(&start), "{said}");
        }
        let out = jigd(lang, &["--nope"]);
        assert_eq!(out.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&out.stderr).contains(unknown));
    }
}

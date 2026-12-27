//! `tools/install.sh` refuses a system it has no package for (only Linux x86_64 with a new enough glibc and
//! macOS arm64 have one) before it downloads or writes anything, and says how to build from source.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

/// What `uname -s`, `uname -m` and `sysctl -n sysctl.proc_translated` say (empty: sysctl fails).
type System = (&'static str, &'static str, &'static str);

const LINUX: System = ("Linux", "x86_64", "");

/// Runs the installer as on `system` (what `uname -s` and `-m` say) where `getconf` and `ldd` answer with
/// `getconf` and `ldd` (shell commands). `curl` only leaves the address asked for in `home` and fails.
fn install(home: &Path, system: System, getconf: &str, ldd: &str) -> Output {
    let fake = home.join("fake");
    std::fs::create_dir_all(&fake).unwrap();
    let mark = home.join("downloaded");
    let curl = format!("echo \"$2\" >> '{}'; exit 22", mark.display());
    let uname = format!(
        "case $1 in -s) echo {} ;; -m) echo {} ;; esac",
        system.0, system.1
    );
    let sysctl = match system.2 {
        "" => "exit 1".to_string(),
        translated => {
            format!("[ \"$*\" = '-n sysctl.proc_translated' ] && echo {translated}")
        }
    };
    for (name, body) in [
        ("sysctl", sysctl.as_str()),
        ("uname", uname.as_str()),
        ("getconf", getconf),
        ("ldd", ldd),
        ("curl", curl.as_str()),
    ] {
        let path = fake.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/install.sh");
    Command::new("sh")
        .arg(script)
        .env_clear()
        .env("PATH", format!("{}:/usr/bin:/bin", fake.display()))
        .env("HOME", home)
        .env("JIG_VERSION", "1")
        .env("JIG_DOWNLOAD_BASE", "http://downloads.invalid")
        .output()
        .unwrap()
}

fn refused(system: System, getconf: &str, ldd: &str, says: &[&str]) {
    let home = tempfile::tempdir().unwrap();
    let out = install(home.path(), system, getconf, ldd);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{err}");
    let source = [
        "git clone https://github.com/jighub-dev/jig && cd jig",
        "cargo build --release -p jig -p jigd",
        "cp target/release/jig target/release/jigd ~/.jig/bin/",
    ];
    for text in says.iter().chain(&source) {
        assert!(err.contains(text), "{err}");
    }
    assert!(!home.path().join("downloaded").exists(), "{err}");
    assert!(!home.path().join(".jig").exists(), "{err}");
}

#[test]
fn an_old_glibc_is_refused_before_anything_happens() {
    for old in ["2.31", "2.35", "2.38", "2.4", "1.99"] {
        refused(
            LINUX,
            &format!("echo 'glibc {old}'"),
            "exit 1",
            &[
                "este sistema es demasiado viejo: jig necesita glibc ≥ 2.39",
                "hace falta Ubuntu 24.04 o algo igual de nuevo",
                &format!("tienes {old}"),
            ],
        );
    }
    // Without getconf, ldd says the version.
    refused(
        LINUX,
        "exit 1",
        "echo 'ldd (Debian GLIBC 2.28-10) 2.28'",
        &["jig necesita glibc ≥ 2.39", "tienes 2.28"],
    );
    // A system without glibc.
    refused(
        LINUX,
        "exit 1",
        "echo 'musl libc (x86_64)' >&2; exit 1",
        &["jig necesita glibc ≥ 2.39"],
    );
}

#[test]
fn a_new_enough_glibc_goes_on_to_download() {
    for new in ["2.39", "2.43", "3.0"] {
        downloads(
            LINUX,
            &format!("echo 'glibc {new}'"),
            "jig-linux-x86_64.tar.gz",
        );
    }
    downloads(("Darwin", "arm64", ""), "exit 1", "jig-macos-arm64.tar.gz");
    // Under Rosetta an Apple silicon Mac says x86_64.
    downloads(
        ("Darwin", "x86_64", "1"),
        "exit 1",
        "jig-macos-arm64.tar.gz",
    );
}

fn downloads(system: System, getconf: &str, package: &str) {
    let home = tempfile::tempdir().unwrap();
    let out = install(home.path(), system, getconf, "exit 1");
    let err = String::from_utf8_lossy(&out.stderr);
    let asked = std::fs::read_to_string(home.path().join("downloaded")).unwrap_or_default();
    assert_eq!(
        asked.lines().next(),
        Some(format!("http://downloads.invalid/1/{package}").as_str()),
        "{getconf}: {err}"
    );
}

#[test]
fn a_system_without_a_package_is_told_to_build_from_source() {
    for system in [
        // An Intel Mac: sysctl does not know the name, or says 0.
        ("Darwin", "x86_64", ""),
        ("Darwin", "x86_64", "0"),
        ("Linux", "aarch64", ""),
        ("Linux", "arm64", ""),
    ] {
        refused(
            system,
            "echo 'glibc 2.43'",
            "exit 1",
            &["no hay paquete ya compilado para"],
        );
    }
}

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
        .env("LANG", "es_ES.UTF-8")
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
    for old in ["2.30", "2.28", "2.17", "2.4", "1.99"] {
        refused(
            LINUX,
            &format!("echo 'glibc {old}'"),
            "exit 1",
            &[
                "este sistema es demasiado viejo: jig necesita glibc ≥ 2.31",
                "hace falta Ubuntu 20.04 o algo igual de nuevo",
                &format!("tienes {old}"),
            ],
        );
    }
    // Without getconf, ldd says the version.
    refused(
        LINUX,
        "exit 1",
        "echo 'ldd (Debian GLIBC 2.28-10) 2.28'",
        &["jig necesita glibc ≥ 2.31", "tienes 2.28"],
    );
    // A system without glibc.
    refused(
        LINUX,
        "exit 1",
        "echo 'musl libc (x86_64)' >&2; exit 1",
        &["jig necesita glibc ≥ 2.31"],
    );
}

#[test]
fn a_new_enough_glibc_goes_on_to_download() {
    for new in ["2.31", "2.39", "2.43", "3.0"] {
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

/// A package whose `jig --version` says `jig` and `jigd` of the same release, served by a fake `curl`.
fn package(home: &Path, name: &str) -> std::path::PathBuf {
    let dir = home.join("pkg");
    std::fs::create_dir_all(&dir).unwrap();
    let said = "printf 'jig 1 (trunk @2)\\njigd 1 (trunk @2)\\n'";
    for name in ["jig", "jigd"] {
        executable(&dir.join(name), said);
    }
    let sh = format!(
        "cd '{}' && tar -czf {name} jig jigd && (shasum -a 256 {name} || sha256sum {name}) > {name}.sha256 2>/dev/null",
        dir.display()
    );
    let done = Command::new("sh").args(["-c", &sh]).status().unwrap();
    assert!(done.success());
    dir
}

fn executable(path: &Path, body: &str) {
    std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// `install.sh --update` on a Mac with the given `launchctl`, over a LaunchAgent with a label of its own.
fn update_with_service(launchctl: &str) -> (Output, String) {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let fake = home.join("fake");
    std::fs::create_dir_all(&fake).unwrap();
    let pkg = package(&home, "jig-macos-arm64.tar.gz");
    let asked = home.join("launchctl.log");
    executable(
        &fake.join("uname"),
        "case $1 in -s) echo Darwin ;; -m) echo arm64 ;; esac",
    );
    executable(
        &fake.join("curl"),
        &format!("cp '{}'/\"${{2##*/}}\" \"$4\"", pkg.display()),
    );
    executable(
        &fake.join("launchctl"),
        &format!("echo \"$*\" >> '{}'\n{launchctl}", asked.display()),
    );
    let agents = home.join("Library/LaunchAgents");
    std::fs::create_dir_all(&agents).unwrap();
    std::fs::write(
        agents.join("dev.test.other.plist"),
        format!(
            "<string>{}/.jig/bin/jigd</string>\n<string>{}/.jig</string>\n",
            home.display(),
            home.display()
        ),
    )
    .unwrap();
    let out = Command::new("sh")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/install.sh"))
        .arg("--update")
        .env_clear()
        .env("PATH", format!("{}:/usr/bin:/bin", fake.display()))
        .env("HOME", &home)
        .env("LANG", "es_ES.UTF-8")
        .env("JIG_VERSION", "2")
        .env("JIG_DOWNLOAD_BASE", "http://downloads.invalid")
        .output()
        .unwrap();
    (out, std::fs::read_to_string(asked).unwrap_or_default())
}

#[test]
fn an_update_restarts_the_service_that_is_installed() {
    let (out, asked) = update_with_service("exit 0");
    let said = String::from_utf8_lossy(&out.stdout);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{said}{err}");
    assert!(
        asked
            .lines()
            .any(|l| l.starts_with("kickstart -k gui/") && l.ends_with("/dev.test.other")),
        "{asked}"
    );
    assert!(
        said.contains("Se reinició el servicio dev.test.other"),
        "{said}"
    );
    assert!(!said.contains("No se instaló ningún servicio"), "{said}");
}

#[test]
fn an_update_that_cannot_restart_the_service_says_how() {
    let (out, _) = update_with_service("[ \"$1\" = print ]");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{err}");
    assert!(
        err.contains("Reinícialo así: launchctl kickstart -k gui/"),
        "{err}"
    );
}

/// A first install on `os` (what `uname -s` says) by someone whose `$SHELL` is `shell`, with `extra` in
/// front of the usual PATH. Answers what it said, after checking that no file of theirs was written.
fn first_install(os: &str, shell: &str, extra: Option<&str>) -> String {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let fake = home.join("fake");
    std::fs::create_dir_all(&fake).unwrap();
    let (machine, name) = match os {
        "Darwin" => ("arm64", "jig-macos-arm64.tar.gz"),
        _ => ("x86_64", "jig-linux-x86_64.tar.gz"),
    };
    let pkg = package(&home, name);
    executable(
        &fake.join("uname"),
        &format!("case $1 in -s) echo {os} ;; -m) echo {machine} ;; esac"),
    );
    executable(&fake.join("getconf"), "echo 'glibc 2.43'");
    executable(
        &fake.join("curl"),
        &format!("cp '{}'/\"${{2##*/}}\" \"$4\"", pkg.display()),
    );
    let mut path = format!("{}:/usr/bin:/bin", fake.display());
    if let Some(extra) = extra {
        path = format!("{}/{extra}:{path}", home.display());
    }
    let out = Command::new("sh")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/install.sh"))
        .env_clear()
        .env("PATH", path)
        .env("HOME", &home)
        .env("SHELL", shell)
        .env("LANG", "es_ES.UTF-8")
        .env("JIG_VERSION", "1")
        .env("JIG_DOWNLOAD_BASE", "http://downloads.invalid")
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{said}{err}");
    for file in [
        ".zshrc",
        ".bashrc",
        ".bash_profile",
        ".profile",
        ".config/fish",
    ] {
        assert!(!home.join(file).exists(), "{file}: {said}");
    }
    said
}

const EXPORT: &str = "export PATH=\"$HOME/.jig/bin:$PATH\"";

#[test]
fn the_path_line_is_the_one_of_the_persons_shell() {
    for (os, shell, file) in [
        ("Darwin", "/bin/zsh", "~/.zshrc"),
        ("Linux", "/usr/bin/zsh", "~/.zshrc"),
        ("Darwin", "/bin/bash", "~/.bash_profile"),
        ("Linux", "/bin/bash", "~/.bashrc"),
    ] {
        let said = first_install(os, shell, None);
        let keep = format!("  echo '{EXPORT}' >> {file}\n");
        assert!(said.contains(&keep), "{os} {shell}: {said}");
        assert!(
            said.contains(&format!("esta terminal:\n  {EXPORT}\n")),
            "{os} {shell}: {said}"
        );
    }
    let said = first_install("Linux", "/usr/bin/fish", None);
    assert!(said.contains("  fish_add_path ~/.jig/bin\n"), "{said}");
    assert!(said.contains("~/.config/fish/config.fish"), "{said}");
    assert!(!said.contains("export "), "{said}");
}

#[test]
fn nothing_is_said_about_a_path_that_already_has_it() {
    let said = first_install("Linux", "/bin/bash", Some(".jig/bin"));
    assert!(!said.contains("PATH"), "{said}");
}

/// What the installer says to an unknown option with the locale `locale`, on an `os` whose
/// `defaults` lists `system_language` first.
fn said_in(locale: &[(&str, &str)], os: &str, system_language: &str) -> String {
    let dir = tempfile::tempdir().unwrap();
    executable(&dir.path().join("uname"), &format!("echo {os}"));
    executable(
        &dir.path().join("defaults"),
        &format!("printf '(\\n    \"{system_language}\",\\n    \"en-US\"\\n)\\n'"),
    );
    let out = Command::new("sh")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/install.sh"))
        .arg("--nope")
        .env_clear()
        .env("PATH", format!("{}:/usr/bin:/bin", dir.path().display()))
        .env("HOME", dir.path())
        .envs(locale.iter().copied())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn it_speaks_spanish_only_on_a_system_in_spanish() {
    let spanish = "opción desconocida: --nope";
    let english = "unknown option: --nope";
    let es = ("LANG", "es_CO.UTF-8");
    for (locale, os, system, says) in [
        (vec![es], "Linux", "en-US", spanish),
        (
            vec![("LC_MESSAGES", "en_US.UTF-8"), es],
            "Linux",
            "es-ES",
            english,
        ),
        (vec![("LC_ALL", "C"), es], "Darwin", "es-ES", english),
        (vec![("LANG", "fr_FR.UTF-8")], "Darwin", "es-ES", english),
        (vec![], "Darwin", "es-CO", spanish),
        (vec![], "Darwin", "en-GB", english),
        (vec![], "Linux", "es-ES", english),
    ] {
        let said = said_in(&locale, os, system);
        assert!(said.contains(says), "{locale:?} {os} {system}: {said}");
    }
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

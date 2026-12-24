//! While `jig service` works, or when a service is installed for the home, no command starts a loose
//! `jigd`; `install` waits for the old job to be gone and tries `bootstrap` again. `launchctl` is a
//! script here: the machine's services are never touched.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

fn jigd() -> PathBuf {
    Path::new(env!("CARGO_BIN_EXE_jig")).with_file_name("jigd")
}

/// `jig` for the home `root/h` of a user whose home directory is `root`.
fn command(root: &Path, args: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_jig"));
    c.args(args)
        .current_dir(root)
        .env("HOME", root)
        .env("JIG_HOME", root.join("h"))
        .env("JIG_WORK", root.join("w"))
        .env("JIG_JIGD", jigd())
        .env("JIG_DIE_WITH_PID", std::process::id().to_string())
        .env("JIG_SERVICE_WAIT_S", "1")
        .env_remove("JIG_NO_AUTOSTART")
        .env_remove("JIG_REMOTE")
        .env_remove("JIG_FOLDER_PATH");
    c
}

fn said(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

fn listening(root: &Path) -> bool {
    jig_fs::connect_socket(&jig_fs::socket_path(&root.join("h"))).is_ok()
}

fn scratch() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("h")).unwrap();
    (dir, root)
}

#[test]
fn no_jigd_is_started_over_an_installed_service() {
    let (_dir, root) = scratch();
    let home = root.join("h");
    let home = home.display();
    let (units, name, text) = if cfg!(target_os = "macos") {
        (
            root.join("Library/LaunchAgents"),
            "dev.jig.test-race.plist",
            format!(
                "<string>/x/jigd</string>\n        <string>--home</string>\n        <string>{home}</string>\n"
            ),
        )
    } else {
        (
            root.join(".config/systemd/user"),
            "dev.jig.test-race.service",
            format!("ExecStart=/x/jigd --home {home} --work /x/w\n"),
        )
    };
    std::fs::create_dir_all(&units).unwrap();
    std::fs::write(units.join(name), text).unwrap();
    let o = command(&root, &["log", "--project", "x"]).output().unwrap();
    let text = said(&o);
    assert!(!o.status.success(), "{text}");
    assert!(
        text.contains("no se arranca otro suelto") && text.contains("--label dev.jig.test-race"),
        "{text}"
    );
    assert!(!listening(&root));
}

#[test]
fn a_command_waits_while_jig_service_works() {
    let (_dir, root) = scratch();
    let lock = std::fs::File::create(root.join("h/service.lock")).unwrap();
    assert!(jig_fs::try_lock_exclusive(&lock).unwrap());
    let mut child = command(&root, &["log", "--project", "x"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    assert!(child.try_wait().unwrap().is_none());
    assert!(!listening(&root));
    drop(lock);
    child.wait().unwrap();
    assert!(listening(&root));
}

/// A `launchctl` that keeps its state in `$SHIM_STATE`, answers error 5 to the first
/// `$SHIM_FAILS` `bootstrap`s and notes one made while the old process still lives.
#[cfg(target_os = "macos")]
const LAUNCHCTL: &str = r#"#!/bin/sh
S="$SHIM_STATE"
case "$1" in
print)
    case "$2" in
    gui/*/*)
        [ -f "$S/loaded" ] || exit 113
        printf '\tstate = running\n\tpid = %s\n' "$(cat "$S/pid")"
        ;;
    user/*) exit 113 ;;
    esac
    ;;
bootout)
    [ -f "$S/jigd" ] && kill "$(cat "$S/jigd")" 2>/dev/null
    rm -f "$S/loaded"
    ;;
bootstrap)
    [ -f "$S/old" ] && kill -0 "$(cat "$S/old")" 2>/dev/null && : > "$S/early"
    n=$(($(cat "$S/tries" 2>/dev/null || echo 0) + 1))
    echo "$n" > "$S/tries"
    if [ "$n" -le "$SHIM_FAILS" ]; then
        echo "Bootstrap failed: 5: Input/output error" >&2
        exit 5
    fi
    "$SHIM_JIGD" --home "$JIG_HOME" --work "$JIG_WORK" </dev/null >/dev/null 2>&1 &
    echo $! > "$S/jigd"
    echo $! > "$S/pid"
    : > "$S/loaded"
    ;;
esac
exit 0
"#;

#[cfg(target_os = "macos")]
fn service(root: &Path, action: &str, fails: u32) -> Output {
    use std::os::unix::fs::PermissionsExt;
    let bin = root.join("shim");
    let state = root.join("state");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    let script = bin.join("launchctl");
    std::fs::write(&script, LAUNCHCTL).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:/usr/bin:/bin", bin.display());
    let daemon = jigd();
    let mut args = vec!["service", action, "--label", "dev.jig.test-shim"];
    args.extend(["--bin", daemon.to_str().unwrap()]);
    command(root, &args)
        .env("PATH", path)
        .env("SHIM_STATE", state)
        .env("SHIM_FAILS", fails.to_string())
        .env("SHIM_JIGD", &daemon)
        .output()
        .unwrap()
}

#[cfg(target_os = "macos")]
#[test]
fn install_waits_for_the_old_job_and_tries_bootstrap_again() {
    let (_dir, root) = scratch();
    let state = root.join("state");
    std::fs::create_dir(&state).unwrap();
    // A loaded job whose process (nobody's child, so it is reaped) takes 2 s to end.
    let old = Command::new("/bin/sh")
        .args(["-c", "/bin/sleep 2 >/dev/null 2>&1 & echo $!"])
        .output()
        .unwrap();
    std::fs::write(state.join("old"), &old.stdout).unwrap();
    std::fs::write(state.join("pid"), &old.stdout).unwrap();
    std::fs::write(state.join("loaded"), "").unwrap();
    let o = service(&root, "install", 2);
    assert!(o.status.success(), "{}", said(&o));
    assert!(!state.join("early").exists());
    let tries = std::fs::read_to_string(state.join("tries")).unwrap();
    assert_eq!(tries.trim(), "3");
    assert!(listening(&root));
    let o = service(&root, "uninstall", 0);
    assert!(o.status.success(), "{}", said(&o));
    assert!(!listening(&root));
}

#[cfg(target_os = "macos")]
#[test]
fn an_install_that_cannot_load_says_what_next_and_leaves_no_loose_jigd() {
    let (_dir, root) = scratch();
    let o = service(&root, "install", 99);
    let text = said(&o);
    assert!(!o.status.success(), "{text}");
    assert!(
        text.contains("Siguiente paso: repite jig service install"),
        "{text}"
    );
    let o = command(&root, &["log", "--project", "x"]).output().unwrap();
    assert!(
        said(&o).contains("no se arranca otro suelto"),
        "{}",
        said(&o)
    );
    assert!(!listening(&root));
}

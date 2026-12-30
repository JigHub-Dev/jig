//! The `jigd` of a home, run as a service of the machine, starts the `jigd` of each copy of a
//! server that has `land`s waiting for the network, so that they are sent after a restart with
//! nobody running anything. It decides from disk, opening no project, and starts them as `jig` does.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use jig_fs::os::CommandExt;
use jig_runner::remote::has_session;

use crate::trust::SERVER_FILE;

/// The machine is left to finish starting before the first copy, and each one before the next.
const FIRST: Duration = Duration::from_secs(60);
const BETWEEN: Duration = Duration::from_secs(30);
/// How long a `jigd` just started has to listen.
const ANSWER: Duration = Duration::from_secs(20);
/// What the `jigd` of a copy gets of this process's environment, as when `jig` starts it.
const KEPT_ENV: [&str; 8] = [
    "PATH",
    "HOME",
    "LANG",
    "TMPDIR",
    "USER",
    "JIG_DIE_WITH_PID",
    "JIG_TOKEN_FILE",
    "JIG_CA_FILE",
];

/// Whether this process was started by launchd or systemd. A `jigd` that `jig` starts is a child of
/// `jig` and gets none of systemd's variables.
pub fn run_by_service() -> bool {
    #[cfg(target_os = "macos")]
    {
        std::os::unix::process::parent_id() == 1
    }
    #[cfg(target_os = "linux")]
    {
        std::env::var_os("INVOCATION_ID").is_some()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        false
    }
}

/// The homes of the copies under `home` that have a session and something still to be sent by
/// itself. A stopped queue, or one so old that a person is asked first, does not count.
pub fn waiting_copies(home: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(home.join("remotes"))
        .into_iter()
        .flatten()
        .flatten()
        // A link could lead to a home that is not one of ours.
        .filter(|entry| entry.file_type().is_ok_and(|t| t.is_dir()))
        .map(|entry| entry.path())
        .filter(|copy| {
            copy.join(SERVER_FILE).is_file()
                && has_session(copy)
                && crate::land_queue::copy_waits(copy)
        })
        .collect();
    found.sort();
    found
}

/// Starts, one at a time and only once, the `jigd` of the copies of [`waiting_copies`], apart from
/// the caller. One that does not start is noted and left until this `jigd` starts again.
pub fn wake_copies(home: &Path) {
    // The home of a copy has no copies of its own.
    if home.join(SERVER_FILE).is_file() {
        return;
    }
    let home = home.to_path_buf();
    let _ = std::thread::Builder::new()
        .name("jig-wake".into())
        .spawn(move || {
            std::thread::sleep(FIRST);
            for copy in waiting_copies(&home) {
                if jig_fs::connect_socket(&jig_fs::socket_path(&copy)).is_ok() {
                    continue;
                }
                if let Err(why) = start(&copy) {
                    eprintln!(
                        "jigd: no arrancó el jigd de la copia {} (lo que tiene en cola sigue esperando): {why}",
                        copy.display()
                    );
                }
                std::thread::sleep(BETWEEN);
            }
        });
}

/// This same binary, with the arguments `jig` gives the `jigd` of a copy.
fn start(copy: &Path) -> Result<(), String> {
    let program = std::env::current_exe().map_err(|e| e.to_string())?;
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(copy.join("jigd.err"))
        .map_err(|e| e.to_string())?;
    let kept = std::env::vars_os().filter(|(k, _)| {
        k.to_str()
            .is_some_and(|k| KEPT_ENV.contains(&k) || k.starts_with("LC_"))
    });
    let mut child = Command::new(program)
        .env_clear()
        .envs(kept)
        .arg("--work")
        .arg(copy.join("work"))
        .arg("--idle-exit")
        .arg(jig_types::CLONE_IDLE_EXIT_S)
        .arg("--home")
        .arg(copy)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log)
        // Its own group, as `jig` starts it.
        .process_group(0)
        .spawn()
        .map_err(|e| e.to_string())?;
    let socket = jig_fs::socket_path(copy);
    let started = Instant::now();
    let outcome = loop {
        if jig_fs::connect_socket(&socket).is_ok() {
            break Ok(());
        }
        if let Ok(Some(status)) = child.try_wait()
            && !status.success()
        {
            break Err(format!("{status}; {}", copy.join("jigd.err").display()));
        }
        if started.elapsed() > ANSWER {
            break Err(format!("no responde; {}", copy.join("jigd.err").display()));
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    // Reaped when it ends.
    std::thread::spawn(move || child.wait());
    outcome
}

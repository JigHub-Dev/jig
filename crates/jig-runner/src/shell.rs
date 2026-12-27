//! Running project commands (`check`, `relocate`, `setup`, the battery) inside a folder.

// lang:file

use jig_fs::os::AsRawFd;
use jig_fs::os::CommandExt;
use jig_types::tr;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use jig_fs::{Sweeper, kill_process_group, pid_record, pid_record_matches, process_identity};

use jig_types::Result;

use crate::capture::Capture;

/// How long the output reader may take to see end-of-file after the command's process group was
/// killed; a process that escaped the group (`setsid`) and still holds the pipe is given up on.
const DRAIN_WAIT: Duration = Duration::from_secs(2);
/// Variables of the server's own environment every command may see.
const ENV_ALLOW: [&str; 5] = ["PATH", "HOME", "LANG", "TMPDIR", "USER"];
/// Folder (under a working folder's `.jig/`) that holds one file per command still running.
pub const PID_DIR: &str = "pids";

/// The outcome of a finished command.
#[derive(Debug, Clone)]
pub struct CommandOutcome {
    /// Exit code (`-1` when killed by a signal).
    pub exit_code: i32,
    /// The tail of stdout and stderr interleaved, preceded by the failure lines the tail no longer holds.
    pub output: String,
    /// Wall-clock duration.
    pub duration_ms: u64,
    /// Whether the command was killed for exceeding its time limit.
    pub timed_out: bool,
}

impl CommandOutcome {
    /// Whether the command exited with code 0.
    pub fn success(&self) -> bool {
        self.exit_code == 0 && !self.timed_out
    }
}

/// The permission to run a project's command (P16 §3). `jigd` does not create one with `host_only`, so a
/// forgotten path cannot run anything.
#[derive(Debug, Clone, Copy)]
pub struct ExecPermit(());

impl ExecPermit {
    /// For whoever decided that this machine runs project commands.
    pub fn grant() -> ExecPermit {
        ExecPermit(())
    }
}

/// What to run and how: see [`run_shell`].
pub struct RunSpec<'a> {
    /// Without it there is no command.
    pub permit: ExecPermit,
    /// The shell command line (`sh -c`).
    pub command: &'a str,
    /// Working directory.
    pub dir: &'a Path,
    /// Variables of the folder (`JIG_*`, `GOFLAGS`); they win over everything else.
    pub env: &'a [(String, String)],
    /// Extra names of the server's environment the project allows (`env_passthrough`).
    pub passthrough: &'a [String],
    /// Time limit; the whole process group is killed when it elapses.
    pub timeout: Option<Duration>,
    /// Where to record the process group while it runs (the folder's `.jig/pids`).
    pub pid_dir: Option<PathBuf>,
    /// Kills the command as soon as it reads `true` (`jig verify --cancel`).
    pub cancel: Option<&'a AtomicBool>,
}

/// The environment a command gets: nothing of the server's, except an allow-list.
fn clean_env(spec: &RunSpec<'_>) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    let allowed = |name: &str| {
        ENV_ALLOW.contains(&name)
            || name.starts_with("LC_")
            || spec.passthrough.iter().any(|p| p == name)
    };
    let mut env: Vec<(std::ffi::OsString, std::ffi::OsString)> = std::env::vars_os()
        .filter(|(k, _)| k.to_str().is_some_and(allowed))
        .collect();
    for (k, v) in spec.env {
        env.retain(|(name, _)| name.to_str() != Some(k.as_str()));
        env.push((k.into(), v.into()));
    }
    env
}

/// Runs `sh -c command` with a cleared environment (see [`clean_env`]).
///
/// The command runs in its own process group. When it ends, or when `timeout` elapses, the whole
/// group is killed, so a command that leaves a background process behind cannot hold the folder (the
/// output reader would otherwise wait for an end-of-file that never comes). Only the last
/// tail of the output and the lines that report a failure are kept in memory (see [`Capture`]). A process that escaped the group keeps its
/// pipe but is no longer waited for.
pub fn run_shell(spec: &RunSpec<'_>) -> Result<CommandOutcome> {
    run_shell_tee(spec, None)
}

/// Who reads the output while the command runs.
pub type Tee = Box<dyn Fn(&[u8]) + Send>;

/// [`run_shell`] that also hands every piece of output to `tee` as it arrives. `tee` must not block:
/// the command would wait for it. It may be called after this returns, by a process that escaped.
pub fn run_shell_tee(spec: &RunSpec<'_>, tee: Option<Tee>) -> Result<CommandOutcome> {
    let started = Instant::now();
    let (mut reader, writer) = std::io::pipe()?;
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(spec.command)
        .current_dir(spec.dir)
        .env_clear()
        .envs(clean_env(spec))
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(writer.try_clone()?)
        .stderr(writer);
    let mut child = cmd.spawn()?;
    drop(cmd);
    // Whoever holds the write end of the output pipe, or was seen below the leader, belongs to this
    // command even after leaving its process group (`setsid`): the time limit kills them too.
    let mut sweeper = Sweeper::new(child.id());
    sweeper.watch_pipe(reader.as_raw_fd());
    let pid_file = spec.pid_dir.as_ref().and_then(|dir| {
        let file = dir.join(child.id().to_string());
        std::fs::create_dir_all(dir)
            .and_then(|()| std::fs::write(&file, pid_record(child.id(), spec.command)))
            .ok()
            .map(|()| file)
    });
    let tail = Arc::new(Mutex::new(Capture::default()));
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let sink = Arc::clone(&tail);
    std::thread::spawn(move || {
        let mut chunk = [0u8; 8192];
        while let Ok(n) = reader.read(&mut chunk) {
            if n == 0 {
                break;
            }
            sink.lock()
                .unwrap_or_else(|e| e.into_inner())
                .feed(&chunk[..n]);
            if let Some(tee) = &tee {
                tee(&chunk[..n]);
            }
        }
        let _ = done_tx.send(());
    });
    let mut timed_out = false;
    let mut polls = 0u32;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if spec.timeout.is_some_and(|limit| started.elapsed() >= limit) {
            timed_out = true;
            sweeper.kill_all();
            break child.wait()?;
        }
        if spec.cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
            sweeper.kill_all();
            break child.wait()?;
        }
        if polls.is_multiple_of(WALK_EVERY) {
            sweeper.refresh();
        }
        polls = polls.wrapping_add(1);
        std::thread::sleep(POLL);
    };
    // The leader is gone; anything it left in the group goes too. While a member lives the group id
    // cannot be reused, so this cannot reach an unrelated process.
    kill_process_group(child.id());
    let _ = done_rx.recv_timeout(DRAIN_WAIT);
    if let Some(file) = pid_file {
        let _ = std::fs::remove_file(file);
    }
    let output = tail.lock().unwrap_or_else(|e| e.into_inner()).finish();
    Ok(CommandOutcome {
        exit_code: status.code().unwrap_or(-1),
        output,
        duration_ms: started.elapsed().as_millis() as u64,
        timed_out,
    })
}

/// How often a running command is checked for exit and for its deadline.
const POLL: Duration = Duration::from_millis(20);
/// Every how many polls the descendants of the command are recorded (every 100 ms).
const WALK_EVERY: u32 = 5;

/// Kills the process groups of commands a dead server left running in `folder` (their pid files are
/// in `<folder>/.jig/pids`); returns how many groups were killed.
///
/// A group is only killed when the process with the recorded id is the very one that was started (same
/// start time, see [`jig_fs::process_identity`]), so a recycled process id is never signalled. A live
/// process that does not match is left alone and reported on stderr. A group whose leader already
/// exited cannot be told apart from an unrelated one and is left alone.
pub fn reap_leftovers(folder: &Path) -> usize {
    let dir = folder.join(".jig").join(PID_DIR);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return 0;
    };
    let mut killed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let recorded = std::fs::read_to_string(&path).unwrap_or_default();
        let pid = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok());
        if let Some(pid) = pid {
            if pid_record_matches(pid, &recorded) {
                kill_process_group(pid);
                killed += 1;
            } else if process_identity(pid).is_some() {
                eprintln!(
                    "{}",
                    tr!(
                            es: "jig: no mato el grupo {pid}: el proceso con ese id no es el que anotó {}",
                            en: "jig: not killing group {pid}: the process with that id is not the one {} recorded",
                        path.display()
                    )
                );
            }
        }
        let _ = std::fs::remove_file(path);
    }
    killed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec<'a>(command: &'a str, dir: &'a Path, timeout: Option<Duration>) -> RunSpec<'a> {
        RunSpec {
            permit: ExecPermit::grant(),
            command,
            dir,
            env: &[],
            passthrough: &[],
            timeout,
            pid_dir: None,
            cancel: None,
        }
    }

    fn alive(pid: &str) -> bool {
        Command::new("kill")
            .args(["-0", pid.trim()])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    #[test]
    fn a_background_process_neither_hangs_the_run_nor_survives_it() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("bg.pid");
        let command = format!("sleep 300 & echo $! > {}; echo done", marker.display());
        let started = Instant::now();
        let out = run_shell(&spec(&command, dir.path(), Some(Duration::from_secs(60)))).unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
        assert!(out.success() && out.output.contains("done"));
        let pid = std::fs::read_to_string(&marker).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while alive(&pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!alive(&pid), "the background process is still running");
    }

    #[test]
    fn a_process_that_escaped_its_group_does_not_hold_the_run_forever() {
        let dir = tempfile::tempdir().unwrap();
        // perl's setsid puts the sleeper in another session, out of reach of the group kill.
        let command = "perl -e 'use POSIX; if (fork() == 0) { POSIX::setsid(); exec \"sleep\", \"20\" }'; echo parent-done";
        let started = Instant::now();
        let out = run_shell(&spec(command, dir.path(), None)).unwrap();
        assert!(out.output.contains("parent-done"));
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "waited for a pipe an escaped process still holds: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_process_that_left_the_group_is_killed_when_the_time_limit_expires() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("escaped.pid");
        // The sleeper leaves the group (setsid) and keeps the pipe; the shell then waits past the limit.
        let command = format!(
            "perl -e 'use POSIX; my $p = fork(); if ($p == 0) {{ POSIX::setsid(); exec \"sleep\", \"300\" }} open F, \">{}\"; print F $p; close F'; sleep 120",
            marker.display()
        );
        let started = Instant::now();
        let out = run_shell(&spec(
            &command,
            dir.path(),
            Some(Duration::from_millis(1500)),
        ))
        .unwrap();
        assert!(out.timed_out);
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "{:?}",
            started.elapsed()
        );
        let pid = std::fs::read_to_string(&marker).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while alive(&pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!alive(&pid), "the escaped process survived the time limit");
    }

    #[test]
    fn output_is_capped_to_its_tail_while_it_is_produced() {
        let dir = tempfile::tempdir().unwrap();
        let out = run_shell(&spec(
            "i=0; while [ $i -lt 40000 ]; do echo \"line $i of a very long and noisy output ----------\"; i=$((i+1)); done",
            dir.path(),
            Some(Duration::from_secs(60)),
        ))
        .unwrap();
        assert!(out.success());
        assert!(
            out.output.len() <= crate::capture::TAIL,
            "{}",
            out.output.len()
        );
        assert!(out.output.contains("line 39999 of"), "the tail is kept");
        assert!(!out.output.contains("line 0 of"), "the head is dropped");
    }

    #[test]
    fn a_command_that_outlives_its_limit_is_killed_with_its_children() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("child.pid");
        let command = format!("sleep 120 & echo $! > {}; wait", marker.display());
        let started = Instant::now();
        let out = run_shell(&spec(
            &command,
            dir.path(),
            Some(Duration::from_millis(500)),
        ))
        .unwrap();
        assert!(out.timed_out && !out.success());
        assert!(started.elapsed() < Duration::from_secs(8));
        let pid = std::fs::read_to_string(&marker).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while alive(&pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!alive(&pid));
    }

    #[test]
    fn the_environment_is_cleared_except_the_allow_list_the_folder_and_the_passthrough() {
        let dir = tempfile::tempdir().unwrap();
        // Cargo sets these for the test process: none is on the allow-list.
        assert!(std::env::var_os("CARGO_PKG_NAME").is_some());
        let folder_env = vec![("JIG_FOLDER".to_string(), "demo-01".to_string())];
        let mut s = spec("env", dir.path(), None);
        s.env = &folder_env;
        let out = run_shell(&s).unwrap();
        assert!(out.output.contains("PATH="), "{}", out.output);
        assert!(out.output.contains("HOME="));
        assert!(out.output.contains("JIG_FOLDER=demo-01"));
        assert!(!out.output.contains("CARGO_PKG_NAME"), "{}", out.output);
        assert!(!out.output.contains("CARGO_MANIFEST_DIR"));

        let pass = vec!["CARGO_PKG_NAME".to_string()];
        let mut s = spec("env", dir.path(), None);
        s.passthrough = &pass;
        let out = run_shell(&s).unwrap();
        assert!(
            out.output
                .contains(concat!("CARGO_PKG_NAME=", env!("CARGO_PKG_NAME"))),
            "{}",
            out.output
        );
        assert!(!out.output.contains("CARGO_MANIFEST_DIR"));
    }

    #[test]
    fn leftover_command_groups_are_found_by_their_pid_files_and_killed() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().to_path_buf();
        let pid_dir = folder.join(".jig").join(PID_DIR);
        let runner = {
            let (folder, pid_dir) = (folder.clone(), pid_dir.clone());
            std::thread::spawn(move || {
                let mut s = spec("sleep 120; true", &folder, None);
                s.pid_dir = Some(pid_dir);
                run_shell(&s).unwrap()
            })
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        while std::fs::read_dir(&pid_dir).map_or(true, |mut d| d.next().is_none())
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(reap_leftovers(&folder), 1);
        let out = runner.join().unwrap();
        assert_eq!(out.exit_code, -1, "killed by a signal");
        assert!(std::fs::read_dir(&pid_dir).unwrap().next().is_none());
        // Nothing left to kill, and a stale file naming an unrelated live process kills nothing.
        std::fs::write(pid_dir.join(std::process::id().to_string()), "sleep 120").unwrap();
        assert_eq!(reap_leftovers(&folder), 0);
    }

    #[test]
    fn a_recycled_pid_with_another_start_time_is_not_killed() {
        let dir = tempfile::tempdir().unwrap();
        let pid_dir = dir.path().join(".jig").join(PID_DIR);
        std::fs::create_dir_all(&pid_dir).unwrap();
        let mut other = Command::new("sh")
            .args(["-c", "sleep 30; true"])
            .process_group(0)
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        let file = pid_dir.join(other.id().to_string());
        // Same id and same command line, another start time; and a record without any.
        for record in ["@start=1\nsleep 30; true", "sleep 30; true"] {
            std::fs::write(&file, record).unwrap();
            assert_eq!(reap_leftovers(dir.path()), 0, "{record}");
            assert!(other.try_wait().unwrap().is_none(), "it was killed");
            assert!(!file.exists());
        }
        std::fs::write(&file, pid_record(other.id(), "sleep 30; true")).unwrap();
        assert_eq!(reap_leftovers(dir.path()), 1);
        assert!(!other.wait().unwrap().success());
    }
}

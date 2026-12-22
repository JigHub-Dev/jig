//! Running the project's test command for `jig test`: output passed through, time limit, whole tree killed.

use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Command as Process, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use jig_fs::Sweeper;

use crate::term::Escaped;

/// How often the command is checked for exit and for its deadline.
const POLL: Duration = Duration::from_millis(20);
/// Every how many polls the descendants of the command are recorded (every 100 ms).
const WALK_EVERY: u32 = 5;
/// How long the output copiers may take to see end-of-file once the command ended.
const DRAIN_WAIT: Duration = Duration::from_secs(2);

/// Copies everything from `from` to `to` until end-of-file, then signals `done`.
fn forward(
    mut from: impl Read + Send + 'static,
    mut to: impl Write + Send + 'static,
    done: mpsc::Sender<()>,
) {
    std::thread::spawn(move || {
        let mut chunk = [0u8; 8192];
        while let Ok(n) = from.read(&mut chunk) {
            if n == 0 || to.write_all(&chunk[..n]).is_err() {
                break;
            }
            let _ = to.flush();
        }
        // Whatever the writer still holds goes out before the end is said.
        drop(to);
        let _ = done.send(());
    });
}

/// Runs `process` in its own process group with its output forwarded to ours; `Ok(None)` when `limit`
/// elapsed and the command was killed. With `foreign` (a command someone else named) the output is
/// escaped instead of passed through. The kill reaches the whole tree: the group, every descendant seen
/// while it ran and every process that still holds its output pipes, so a child that called `setsid`
/// does not survive the limit (contract F4 §8).
pub fn run_with_timeout(
    process: &mut Process,
    limit: Duration,
    foreign: bool,
) -> std::io::Result<Option<ExitStatus>> {
    let started = Instant::now();
    let (out_r, out_w) = std::io::pipe()?;
    let (err_r, err_w) = std::io::pipe()?;
    let mut sweeper_fds = [out_r.as_raw_fd(), err_r.as_raw_fd()].to_vec();
    process
        .process_group(0)
        .stdout(Stdio::from(out_w))
        .stderr(Stdio::from(err_w));
    let spawned = process.spawn();
    // The command now owns the write ends; this process must not keep any, or end-of-file never comes.
    process.stdout(Stdio::inherit()).stderr(Stdio::inherit());
    let mut child = spawned?;
    let mut sweeper = Sweeper::new(child.id());
    for fd in sweeper_fds.drain(..) {
        sweeper.watch_pipe(fd);
    }
    let (done_tx, done_rx) = mpsc::channel();
    if foreign {
        forward(out_r, Escaped::new(std::io::stdout()), done_tx.clone());
        forward(err_r, Escaped::new(std::io::stderr()), done_tx);
    } else {
        forward(out_r, std::io::stdout(), done_tx.clone());
        forward(err_r, std::io::stderr(), done_tx);
    }
    let mut polls = 0u32;
    let result = loop {
        if let Some(status) = child.try_wait()? {
            break Some(status);
        }
        if started.elapsed() >= limit {
            sweeper.kill_all();
            child.wait()?;
            break None;
        }
        if polls.is_multiple_of(WALK_EVERY) {
            sweeper.refresh();
        }
        polls = polls.wrapping_add(1);
        std::thread::sleep(POLL);
    };
    // Let the last of the output through; a process that escaped and still holds a pipe is given up on.
    let deadline = Instant::now() + DRAIN_WAIT;
    for _ in 0..2 {
        let wait = deadline.saturating_duration_since(Instant::now());
        if done_rx.recv_timeout(wait).is_err() {
            break;
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alive(pid: &str) -> bool {
        Process::new("kill")
            .args(["-0", pid.trim()])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    #[test]
    fn a_normal_command_returns_its_status() {
        let mut p = Process::new("sh");
        p.arg("-c").arg("exit 3");
        let status = run_with_timeout(&mut p, Duration::from_secs(30), false)
            .unwrap()
            .unwrap();
        assert_eq!(status.code(), Some(3));
    }

    #[test]
    fn the_time_limit_kills_a_process_that_left_the_group() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("escaped.pid");
        let script = format!(
            "perl -e 'use POSIX; my $p = fork(); if ($p == 0) {{ POSIX::setsid(); exec \"sleep\", \"300\" }} open F, \">{}\"; print F $p; close F'; sleep 120",
            marker.display()
        );
        let mut p = Process::new("sh");
        p.arg("-c").arg(script);
        let started = Instant::now();
        let status = run_with_timeout(&mut p, Duration::from_millis(1500), false).unwrap();
        assert!(status.is_none(), "the limit elapsed");
        assert!(
            started.elapsed() < Duration::from_secs(10),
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
}

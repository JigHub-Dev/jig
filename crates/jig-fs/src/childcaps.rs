//! Limits on the processes a server starts over content it did not write.
//!
//! Memory, CPU time and file size are resource limits set between `fork` and `exec`, so whatever
//! the process starts inherits them. The wall-clock deadline is a thread that kills every process
//! group started under the scope: each child leads its own and says its number through a file.

use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// What each process of a scope may use.
#[derive(Debug, Clone, Copy)]
pub struct ChildCaps {
    /// Bytes of address space (only Linux applies it).
    pub memory: u64,
    /// Seconds of CPU time.
    pub cpu_s: u64,
    /// Bytes the biggest file it writes may have.
    pub file: u64,
    /// How willing the Linux out-of-memory killer is to pick it (-1000 to 1000).
    pub oom_score_adj: i32,
}

/// The limits and the deadline of the processes started while it lives.
pub struct ChildScope {
    caps: ChildCaps,
    pids: File,
    fired: Arc<AtomicBool>,
    stop: Option<Sender<()>>,
    watch: Option<JoinHandle<()>>,
}

impl ChildScope {
    /// `record` is a new file of the caller's own where the children say who they are.
    pub fn new(caps: ChildCaps, record: &Path, deadline: Instant) -> std::io::Result<ChildScope> {
        let pids = OpenOptions::new().append(true).create(true).open(record)?;
        let fired = Arc::new(AtomicBool::new(false));
        let (stop, stopped) = channel::<()>();
        let record = record.to_path_buf();
        let late = Arc::clone(&fired);
        let watch = std::thread::Builder::new()
            .name("child-deadline".into())
            .spawn(move || {
                let left = deadline.saturating_duration_since(Instant::now());
                if stopped.recv_timeout(left) != Err(RecvTimeoutError::Timeout) {
                    return;
                }
                late.store(true, Ordering::SeqCst);
                // Also the ones started after the deadline.
                loop {
                    kill_recorded(&record);
                    if stopped.recv_timeout(Duration::from_millis(50))
                        != Err(RecvTimeoutError::Timeout)
                    {
                        return;
                    }
                }
            })?;
        Ok(ChildScope {
            caps,
            pids,
            fired,
            stop: Some(stop),
            watch: Some(watch),
        })
    }

    /// Whether the deadline passed and the children were killed.
    pub fn expired(&self) -> bool {
        self.fired.load(Ordering::SeqCst)
    }

    pub fn caps(&self) -> ChildCaps {
        self.caps
    }

    /// Puts the limits on the process `cmd` starts. `cmd` is spawned while `self` lives.
    pub fn limit(&self, cmd: &mut Command) {
        let caps = self.caps;
        let record = self.pids.as_raw_fd();
        cmd.process_group(0);
        // SAFETY: the hook runs between `fork` and `exec` and only makes system calls on values
        // that were copied into it; it allocates nothing.
        unsafe {
            cmd.pre_exec(move || {
                apply(caps, record);
                Ok(())
            });
        }
    }
}

impl Drop for ChildScope {
    fn drop(&mut self) {
        self.stop = None;
        if let Some(watch) = self.watch.take() {
            let _ = watch.join();
        }
    }
}

fn kill_recorded(record: &Path) {
    let mut bytes = Vec::new();
    if File::open(record)
        .and_then(|mut f| f.read_to_end(&mut bytes))
        .is_err()
    {
        return;
    }
    for pid in bytes.as_chunks::<4>().0 {
        crate::kill_process_group(u32::from_ne_bytes(*pid));
    }
}

/// A limit the system refuses is left as it was: the others still hold.
macro_rules! lower {
    ($resource:expr, $soft:expr, $hard:expr) => {{
        let mut now = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        if libc::getrlimit($resource, &mut now) == 0 {
            let top = now.rlim_max;
            now.rlim_cur = ($soft as libc::rlim_t).min(top);
            now.rlim_max = ($hard as libc::rlim_t).min(top);
            libc::setrlimit($resource, &now);
        }
    }};
}

/// Only async-signal-safe calls.
unsafe fn apply(caps: ChildCaps, record: i32) {
    // SAFETY: plain system calls on local values and on NUL-terminated literals.
    unsafe {
        let pid = (libc::getpid() as u32).to_ne_bytes();
        libc::write(record, pid.as_ptr().cast(), pid.len());
        lower!(libc::RLIMIT_AS, caps.memory, caps.memory);
        lower!(libc::RLIMIT_CPU, caps.cpu_s, caps.cpu_s.saturating_add(2));
        lower!(libc::RLIMIT_FSIZE, caps.file, caps.file);
        lower!(libc::RLIMIT_CORE, 0, 0);
        #[cfg(target_os = "linux")]
        {
            let fd = libc::open(
                c"/proc/self/oom_score_adj".as_ptr(),
                libc::O_WRONLY | libc::O_CLOEXEC,
            );
            if fd >= 0 {
                let mut text = [0u8; 8];
                let mut n = caps.oom_score_adj.clamp(0, 1000);
                let mut at = text.len();
                loop {
                    at -= 1;
                    text[at] = b'0' + (n % 10) as u8;
                    n /= 10;
                    if n == 0 {
                        break;
                    }
                }
                libc::write(fd, text[at..].as_ptr().cast(), text.len() - at);
                libc::close(fd);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    fn caps() -> ChildCaps {
        ChildCaps {
            memory: 1 << 30,
            cpu_s: 60,
            file: 1 << 30,
            oom_score_adj: 900,
        }
    }

    fn run(caps: ChildCaps, limit: Duration, script: &str) -> (std::process::Output, bool) {
        let tmp = tempfile::tempdir().unwrap();
        let scope =
            ChildScope::new(caps, &tmp.path().join("pids"), Instant::now() + limit).unwrap();
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", script]).current_dir(tmp.path());
        scope.limit(&mut cmd);
        let out = cmd.output().unwrap();
        (out, scope.expired())
    }

    #[test]
    fn the_deadline_kills_the_child_and_what_it_started() {
        let started = Instant::now();
        let (out, expired) = run(caps(), Duration::from_millis(300), "sleep 30 & sleep 30");
        assert!(expired && !out.status.success());
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn the_cpu_limit_ends_a_child_that_spins() {
        let one = ChildCaps { cpu_s: 1, ..caps() };
        let (out, expired) = run(one, Duration::from_secs(30), "while :; do :; done");
        assert!(!expired);
        assert!(out.status.signal().is_some(), "{:?}", out.status);
    }

    #[test]
    fn the_file_limit_stops_a_child_that_writes_too_much() {
        let small = ChildCaps {
            file: 1 << 16,
            ..caps()
        };
        let script = "head -c 1048576 /dev/zero > big";
        assert!(
            !run(small, Duration::from_secs(30), script)
                .0
                .status
                .success()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_child_is_the_first_choice_of_the_out_of_memory_killer() {
        let (out, _) = run(
            caps(),
            Duration::from_secs(30),
            "cat /proc/self/oom_score_adj",
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "900");
    }
}

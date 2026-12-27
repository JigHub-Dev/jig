//! Tracking and sweeping the processes a command left behind (contract F4 §8).
//!
//! A process group is enough to kill a command's children, but a child that calls `setsid` leaves the
//! group and survives the kill. The sweep finds those by two independent signals:
//!
//! 1. **Descendants seen while the command ran**: [`Sweeper::refresh`] records the children of the
//!    leader (recursively, `proc_listchildpids`) with their start time, so a recycled pid is never
//!    mistaken for the original. A process seen once is killed even after its parent exited and it was
//!    re-parented to `launchd`.
//! 2. **The pipes the command was given**: every descendant inherits the output pipe unless it closes it,
//!    and `proc_pidfdinfo` tells which pipe an open descriptor belongs to, for every process of the user.
//!    [`Sweeper::watch_pipe`] registers the reader end we keep; whoever holds its other end is ours,
//!    however it got there, and however late it was spawned.
//!
//! A pipe handle is a kernel address: once the write end is destroyed the address can be given to a new
//! pipe of anybody. So the sweeper keeps its own copy of the reader end and only looks for holders while
//! that reader still reports the watched handle as its peer (checked before and after matching a pid).
//!
//! An environment marker (`JIG_RUN_TOKEN` read through `sysctl KERN_PROCARGS2`) was tried first and does
//! not work: macOS hands out the environment of other processes only to root (measured on macOS 27: the
//! arguments come back, the environment does not).
//!
//! On Linux both signals come from `/proc` (parent in `stat`, pipes as `pipe:[inode]` in `fd/`). On other
//! platforms only the process group is killed.

use std::collections::BTreeMap;
#[cfg(unix)]
use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd, RawFd};
/// Pipes are not watched here: the tree of processes is what is swept.
#[cfg(windows)]
type OwnedFd = std::os::windows::io::OwnedHandle;

/// What a command's cancellation must find: the leader, the descendants seen, the pipes it holds.
#[derive(Debug)]
pub struct Sweeper {
    leader: u32,
    /// A copy of the reader end of each watched pipe and the kernel handle of its write end.
    pipes: Vec<(OwnedFd, u64)>,
    /// pid -> start time (microseconds since the epoch) of every descendant seen.
    seen: BTreeMap<u32, u64>,
}

impl Sweeper {
    /// A sweeper for the command whose group leader is `leader`.
    pub fn new(leader: u32) -> Sweeper {
        Sweeper {
            leader,
            pipes: Vec::new(),
            seen: BTreeMap::new(),
        }
    }

    /// Watches the pipe whose **read end** is `reader` (a descriptor of this process): any process
    /// that holds its write end belongs to the command.
    #[cfg(windows)]
    pub fn watch_pipe<T>(&mut self, _reader: T) {}

    #[cfg(unix)]
    pub fn watch_pipe(&mut self, reader: RawFd) {
        // SAFETY: the caller passes a descriptor of this process that is open during the call.
        let Ok(copy) = unsafe { BorrowedFd::borrow_raw(reader) }.try_clone_to_owned() else {
            return;
        };
        if let Some(peer) = imp::pipe_peer(std::process::id(), copy.as_raw_fd()) {
            self.pipes.push((copy, peer));
        }
    }

    /// Records the descendants of the leader that exist now.
    pub fn refresh(&mut self) {
        let me = std::process::id();
        let mut queue = vec![self.leader];
        let mut visited = 0usize;
        while let Some(parent) = queue.pop() {
            visited += 1;
            if visited > MAX_TREE {
                break;
            }
            for child in imp::children(parent) {
                if child != self.leader && child != me && !self.seen.contains_key(&child) {
                    if let Some(start) = imp::start_time(child) {
                        self.seen.insert(child, start);
                    }
                    queue.push(child);
                }
            }
        }
    }

    /// The processes of this user, other than this one, that hold the write end of a watched pipe.
    pub fn pipe_holders(&self) -> Vec<u32> {
        let live = self.live_pipes();
        if live.is_empty() {
            return Vec::new();
        }
        let me = std::process::id();
        let candidates: Vec<u32> = imp::all_pids()
            .into_iter()
            .filter(|&pid| pid != me && imp::holds_pipe(pid, &live))
            .collect();
        // A write end that is still there now was there while each candidate was matched.
        candidates
            .into_iter()
            .filter(|&pid| imp::holds_pipe(pid, &self.live_pipes()))
            .collect()
    }

    /// The watched handles whose write end still exists (a gone one may name somebody else's pipe).
    fn live_pipes(&self) -> Vec<u64> {
        let me = std::process::id();
        self.pipes
            .iter()
            .filter(|(reader, peer)| imp::pipe_peer(me, raw(reader)) == Some(*peer))
            .map(|&(_, peer)| peer)
            .collect()
    }

    /// Kills the leader's group, every recorded descendant that is still the same process and every
    /// process that holds a watched pipe. Returns how many processes **besides the group** were killed
    /// (the escapees).
    pub fn kill_all(&mut self) -> usize {
        // One last look: whatever was spawned since the last refresh and still has a parent chain.
        self.refresh();
        crate::kill_process_group(self.leader);
        let me = std::process::id();
        let mut killed = 0;
        for (&pid, &start) in &self.seen {
            if pid != me && imp::start_time(pid) == Some(start) && imp::kill(pid) {
                killed += 1;
            }
        }
        for pid in self.pipe_holders() {
            if !self.seen.contains_key(&pid) && imp::kill(pid) {
                killed += 1;
            }
        }
        killed
    }
}

#[cfg(unix)]
fn raw(fd: &OwnedFd) -> RawFd {
    fd.as_raw_fd()
}

#[cfg(windows)]
fn raw(_fd: &OwnedFd) -> i32 {
    -1
}

/// What tells the live process `pid` apart from any other one that had or will have the same id: its
/// start time (on Linux with the boot it counts from). `None` when it does not exist or cannot be read.
pub fn process_identity(pid: u32) -> Option<String> {
    let start = imp::start_time(pid)?;
    #[cfg(target_os = "linux")]
    {
        let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap_or_default();
        Some(format!("{}:{start}", boot.trim()))
    }
    #[cfg(not(target_os = "linux"))]
    {
        Some(start.to_string())
    }
}

/// First line of a pid file that carries the identity of its process.
const PID_RECORD_START: &str = "@start=";

/// The content of the pid file of `pid`: its identity (see [`process_identity`]) and then `command`.
/// Without an identity only the command is written, and such a file never gets anything killed.
pub fn pid_record(pid: u32, command: &str) -> String {
    match process_identity(pid) {
        Some(identity) => format!("{PID_RECORD_START}{identity}\n{command}"),
        None => command.to_string(),
    }
}

/// Whether the live process `pid` is the one the pid file `record` was written for.
pub fn pid_record_matches(pid: u32, record: &str) -> bool {
    let recorded = record
        .strip_prefix(PID_RECORD_START)
        .and_then(|rest| rest.lines().next());
    recorded.is_some() && recorded == process_identity(pid).as_deref()
}

/// The most processes one tree walk visits.
const MAX_TREE: usize = 4096;

#[cfg(target_os = "macos")]
mod imp {
    use std::os::raw::c_void;

    /// Room for the pids of one call: far above any realistic process table.
    const PID_SLOTS: usize = 16384;
    /// Room for the descriptors of one process.
    const FD_SLOTS: usize = 4096;
    /// `sizeof(struct pipe_fdinfo)`: `proc_fileinfo` (24) + `pipe_info` (vinfo_stat 136, two handles, status).
    const PIPE_FDINFO: usize = 184;
    /// Offset of `pipe_handle` and `pipe_peerhandle` inside `struct pipe_fdinfo`.
    const HANDLE_AT: usize = 24 + 136;
    const PEER_AT: usize = HANDLE_AT + 8;
    /// `PROC_PIDFDPIPEINFO` (libc does not export it).
    const PROC_PIDFDPIPEINFO: i32 = 6;

    fn pids_from(buf: &[i32]) -> Vec<u32> {
        // Pid 0 (the kernel) is listed first, and the unused tail is zero: skip both.
        buf.iter().filter(|&&p| p > 0).map(|&p| p as u32).collect()
    }

    pub(super) fn all_pids() -> Vec<u32> {
        let mut buf = vec![0i32; PID_SLOTS];
        // SAFETY: the buffer is valid for `PID_SLOTS * 4` writable bytes and the size passed says so.
        let n = unsafe {
            libc::proc_listallpids(
                buf.as_mut_ptr().cast::<c_void>(),
                (PID_SLOTS * std::mem::size_of::<i32>()) as i32,
            )
        };
        if n <= 0 {
            return Vec::new();
        }
        pids_from(&buf)
    }

    pub(super) fn children(parent: u32) -> Vec<u32> {
        let mut buf = vec![0i32; 1024];
        // SAFETY: as above; a zeroed buffer is read skipping zeros, whichever way the call reports its
        // result (a count or a byte length).
        let n = unsafe {
            libc::proc_listchildpids(
                parent as libc::pid_t,
                buf.as_mut_ptr().cast::<c_void>(),
                (buf.len() * std::mem::size_of::<i32>()) as i32,
            )
        };
        if n <= 0 {
            return Vec::new();
        }
        pids_from(&buf)
    }

    /// Start time of `pid` in microseconds, `None` when it does not exist.
    pub(super) fn start_time(pid: u32) -> Option<u64> {
        // SAFETY: `info` is plain data that `proc_pidinfo` fills; the size passed is its size.
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
        let n = unsafe {
            libc::proc_pidinfo(
                pid as i32,
                libc::PROC_PIDTBSDINFO,
                0,
                (&mut info as *mut libc::proc_bsdinfo).cast::<c_void>(),
                size,
            )
        };
        (n == size).then(|| info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec)
    }

    pub(super) fn kill(pid: u32) -> bool {
        // SAFETY: `kill` has no memory-safety preconditions.
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) == 0 }
    }

    /// The `(handle, peer handle)` of the pipe behind descriptor `fd` of `pid`.
    fn pipe_handles(pid: u32, fd: i32) -> Option<(u64, u64)> {
        let mut buf = [0u8; PIPE_FDINFO + 64];
        // SAFETY: the buffer is valid for the size passed.
        let n = unsafe {
            libc::proc_pidfdinfo(
                pid as i32,
                fd,
                PROC_PIDFDPIPEINFO,
                buf.as_mut_ptr().cast::<c_void>(),
                buf.len() as i32,
            )
        };
        if (n as usize) < PEER_AT + 8 {
            return None;
        }
        let word = |at: usize| u64::from_ne_bytes(buf[at..at + 8].try_into().unwrap_or([0; 8]));
        Some((word(HANDLE_AT), word(PEER_AT)))
    }

    /// The kernel handle of the other end of the pipe behind descriptor `fd` of `pid`.
    pub(super) fn pipe_peer(pid: u32, fd: i32) -> Option<u64> {
        pipe_handles(pid, fd)
            .map(|(_, peer)| peer)
            .filter(|&p| p != 0)
    }

    /// The descriptors of `pid` that are pipes.
    fn pipe_fds(pid: u32) -> Vec<i32> {
        let mut buf = vec![
            libc::proc_fdinfo {
                proc_fd: 0,
                proc_fdtype: 0
            };
            FD_SLOTS
        ];
        // SAFETY: the buffer is valid for the size passed; entries are plain data.
        let n = unsafe {
            libc::proc_pidinfo(
                pid as i32,
                libc::PROC_PIDLISTFDS,
                0,
                buf.as_mut_ptr().cast::<c_void>(),
                (FD_SLOTS * std::mem::size_of::<libc::proc_fdinfo>()) as i32,
            )
        };
        if n <= 0 {
            return Vec::new();
        }
        let count = n as usize / std::mem::size_of::<libc::proc_fdinfo>();
        buf.iter()
            .take(count)
            .filter(|f| f.proc_fdtype == libc::PROX_FDTYPE_PIPE as u32)
            .map(|f| f.proc_fd)
            .collect()
    }

    /// Whether `pid` holds a descriptor whose pipe handle is one of `handles`.
    pub(super) fn holds_pipe(pid: u32, handles: &[u64]) -> bool {
        pipe_fds(pid)
            .into_iter()
            .filter_map(|fd| pipe_handles(pid, fd))
            .any(|(handle, _)| handles.contains(&handle))
    }
}

/// Linux: the same two signals read from `/proc`. A pipe has one inode for both of its ends, so the
/// watched handle is that inode and a holder is a process with a descriptor of it **open for writing**
/// (the reader end this process keeps does not count).
#[cfg(target_os = "linux")]
mod imp {
    use crate::linux;

    pub(super) fn all_pids() -> Vec<u32> {
        linux::all_pids()
    }
    pub(super) fn children(parent: u32) -> Vec<u32> {
        linux::children(parent)
    }
    /// Start time in clock ticks since boot, `None` when the process does not exist.
    pub(super) fn start_time(pid: u32) -> Option<u64> {
        linux::stat(pid).map(|s| s.start_ticks)
    }
    pub(super) fn kill(pid: u32) -> bool {
        // SAFETY: `kill` has no memory-safety preconditions.
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) == 0 }
    }
    /// The inode of the pipe behind descriptor `fd` of `pid`, which is also the handle of its other end.
    pub(super) fn pipe_peer(pid: u32, fd: i32) -> Option<u64> {
        linux::pipe_fd(pid, u32::try_from(fd).ok()?).map(|(inode, _)| inode)
    }
    /// Whether `pid` holds the write end of one of the pipes `handles`.
    pub(super) fn holds_pipe(pid: u32, handles: &[u64]) -> bool {
        linux::fds(pid)
            .into_iter()
            .filter_map(|fd| linux::pipe_fd(pid, fd))
            .any(|(inode, writable)| writable && handles.contains(&inode))
    }
}

#[cfg(windows)]
mod imp {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
    use windows_sys::Win32::System::Threading as th;

    pub(super) fn all_pids() -> Vec<u32> {
        crate::peer::process_table()
            .into_iter()
            .map(|p| p.0)
            .collect()
    }
    pub(super) fn children(parent: u32) -> Vec<u32> {
        crate::peer::process_table()
            .into_iter()
            .filter(|p| p.1 == parent && p.0 != parent)
            .map(|p| p.0)
            .collect()
    }
    /// When it was created, in 100 ns ticks.
    pub(super) fn start_time(pid: u32) -> Option<u64> {
        let zero = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut made, mut ended, mut kernel, mut user) = (zero, zero, zero, zero);
        // SAFETY: a handle that is checked and closed, and four values the call writes.
        unsafe {
            let process = th::OpenProcess(th::PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if process.is_null() {
                return None;
            }
            let ok = th::GetProcessTimes(process, &mut made, &mut ended, &mut kernel, &mut user);
            CloseHandle(process);
            (ok != 0).then(|| crate::sys::ticks(made))
        }
    }
    pub(super) fn kill(pid: u32) -> bool {
        crate::terminate(pid)
    }
    pub(super) fn pipe_peer(_pid: u32, _fd: i32) -> Option<u64> {
        None
    }
    pub(super) fn holds_pipe(_pid: u32, _handles: &[u64]) -> bool {
        false
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
mod imp {
    pub(super) fn all_pids() -> Vec<u32> {
        Vec::new()
    }
    pub(super) fn children(_parent: u32) -> Vec<u32> {
        Vec::new()
    }
    pub(super) fn start_time(_pid: u32) -> Option<u64> {
        None
    }
    pub(super) fn kill(_pid: u32) -> bool {
        false
    }
    pub(super) fn pipe_peer(_pid: u32, _fd: i32) -> Option<u64> {
        None
    }
    pub(super) fn holds_pipe(_pid: u32, _handles: &[u64]) -> bool {
        false
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    fn alive(pid: u32) -> bool {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    fn wait_gone(pids: &[u32]) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if pids.iter().all(|&p| !alive(p)) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    /// Starts `sh -c script` as a group leader whose output goes to a pipe we keep the reader of.
    fn launch(script: &str) -> (std::process::Child, Sweeper, std::io::PipeReader) {
        let (reader, writer) = std::io::pipe().unwrap();
        let child = Command::new("sh")
            .arg("-c")
            .arg(script)
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(writer.try_clone().unwrap())
            .stderr(writer)
            .spawn()
            .unwrap();
        let mut sweeper = Sweeper::new(child.id());
        sweeper.watch_pipe(reader.as_raw_fd());
        (child, sweeper, reader)
    }

    const ESCAPE: &str =
        "perl -e 'use POSIX; if (fork() == 0) { POSIX::setsid(); exec \"sleep\", \"300\" }'";

    #[test]
    fn the_pipe_peer_of_a_reader_is_the_handle_its_holders_report() {
        let (reader, writer) = std::io::pipe().unwrap();
        let mut s = Sweeper::new(0);
        s.watch_pipe(reader.as_raw_fd());
        assert_eq!(s.pipes.len(), 1, "the reader's peer handle is found");
        // This process holds the writer too, so it is its own holder (and `pipe_holders` skips it).
        assert!(imp::holds_pipe(std::process::id(), &s.live_pipes()));
        assert!(s.pipe_holders().is_empty());
        drop(writer);
        // Its address is free for anybody's next pipe: it must not be looked for any more.
        #[cfg(target_os = "macos")]
        assert!(s.live_pipes().is_empty());
    }

    #[test]
    fn a_process_that_left_the_group_with_setsid_is_killed() {
        let (mut child, mut sweeper, _reader) = launch(&format!("{ESCAPE}; sleep 300"));
        std::thread::sleep(Duration::from_millis(400));
        sweeper.refresh();
        let holders = sweeper.pipe_holders();
        assert!(
            holders.len() >= 2,
            "the leader and the escaped sleeper: {holders:?}"
        );
        let killed = sweeper.kill_all();
        let _ = child.wait();
        assert!(wait_gone(&holders), "still alive: {holders:?}");
        assert!(killed >= 1, "the escapee is counted: {killed}");
    }

    #[test]
    fn an_escapee_reparented_to_launchd_is_found_by_its_pipe() {
        // The leader exits at once, so the sleeper is an orphan nobody ever listed as a child.
        let (mut child, mut sweeper, _reader) = launch(ESCAPE);
        let _ = child.wait();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut found = sweeper.pipe_holders();
        while found.is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
            found = sweeper.pipe_holders();
        }
        assert!(!found.is_empty(), "the orphan holds the output pipe");
        sweeper.kill_all();
        assert!(wait_gone(&found), "still alive: {found:?}");
    }

    #[test]
    fn a_descendant_seen_while_running_is_killed_after_its_parent_left() {
        // The sleeper closes its output (`>/dev/null`), so only the tree walk can know it.
        let script = "perl -e 'use POSIX; if (fork() == 0) { POSIX::setsid(); open STDOUT, \">/dev/null\"; open STDERR, \">/dev/null\"; exec \"sleep\", \"300\" } sleep 1'";
        let (mut child, mut sweeper, _reader) = launch(script);
        std::thread::sleep(Duration::from_millis(300));
        sweeper.refresh();
        assert!(!sweeper.seen.is_empty(), "the walk saw the sleeper");
        let seen: Vec<u32> = sweeper.seen.keys().copied().collect();
        let _ = child.wait();
        sweeper.kill_all();
        assert!(wait_gone(&seen), "still alive: {seen:?}");
    }

    #[test]
    fn unrelated_processes_are_left_alone() {
        let mut other = Command::new("sleep")
            .arg("300")
            .process_group(0)
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        let (mut child, mut sweeper, _reader) = launch("sleep 300");
        std::thread::sleep(Duration::from_millis(200));
        sweeper.kill_all();
        let _ = child.wait();
        assert!(alive(other.id()), "an unrelated process must survive");
        other.kill().unwrap();
        other.wait().unwrap();
    }
}

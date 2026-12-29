//! A mark on the processes of an agent run (the resolver, the repairer) that they cannot drop:
//! every descendant inherits it, whatever it does with its parents, group, session or descriptors.
//!
//! * Linux: a hard `RLIMIT_LOCKS` (a limit the kernel no longer applies) below the server's own.
//!   Raising a hard limit needs `CAP_SYS_RESOURCE`.
//! * macOS: a sandbox that denies the lookup of a name nobody registers. A sandboxed process cannot
//!   leave its sandbox or apply another one; `sandbox_check` asks about any process.
//!
//! What no mark covers: a process started on the run's behalf by a service outside it (`systemd-run`,
//! `cron`, `launchctl`, `ssh`).

use std::process::Command;

use crate::os::UnixStream;

/// Linux: the hard `RLIMIT_LOCKS` of a marked process is this or less.
#[cfg(target_os = "linux")]
const MARK: u64 = 1 << 30;

/// Where the program at the other end of a Unix socket comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerOrigin {
    /// It carries the mark, or the caller's own test claimed it.
    Marked,
    /// Alive all along, and nothing says it belongs to an agent run.
    Unmarked,
    /// It cannot be asked: gone, exiting, not visible from here.
    Unknown,
}

/// Makes the process `command` starts carry the mark (Linux; on macOS see [`mark_wrapper`]).
pub fn mark_command(command: &mut Command) {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: the hook only calls `getrlimit` and `setrlimit`, both async-signal-safe.
        unsafe {
            command.pre_exec(|| {
                let mut limit = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                if libc::getrlimit(libc::RLIMIT_LOCKS, &mut limit) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let mark = limit.rlim_max.min(MARK as libc::rlim_t);
                limit.rlim_cur = mark;
                limit.rlim_max = mark;
                if libc::setrlimit(libc::RLIMIT_LOCKS, &limit) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = command;
}

/// The sandbox profile rule that marks a command on macOS.
pub const MARK_RULE: &str = "(deny mach-lookup (global-name \"dev.jig.agent-mark\"))\n";

/// What to put before a command that has no sandbox of its own so that it carries the mark: `None`
/// outside macOS, and when this process is already sandboxed (sandboxes do not nest).
pub fn mark_wrapper() -> Option<[String; 3]> {
    #[cfg(target_os = "macos")]
    {
        const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";
        (!macos::sandboxed(std::process::id()) && std::path::Path::new(SANDBOX_EXEC).exists()).then(
            || {
                [
                    SANDBOX_EXEC.into(),
                    "-p".into(),
                    format!("(version 1)\n(allow default)\n{MARK_RULE}"),
                ]
            },
        )
    }
    #[cfg(not(target_os = "macos"))]
    None
}

/// Asks about the peer of `stream`. `claims` is the caller's own test on its pid. The answer counts
/// only if the process was alive before the questions and still was after them: a process that exited
/// (a zombie still has a pid) answers like one without a mark.
pub fn peer_origin(stream: &UnixStream, claims: impl Fn(u32) -> bool) -> PeerOrigin {
    #[cfg(target_os = "macos")]
    {
        macos::peer_origin(stream, claims)
    }
    #[cfg(target_os = "linux")]
    {
        linux::peer_origin(stream, claims)
    }
    #[cfg(windows)]
    {
        // No mark here: what tells a resolver's process apart is who it descends from.
        match crate::peer_pid(stream) {
            Some(pid) if claims(pid) => PeerOrigin::Marked,
            Some(_) => PeerOrigin::Unmarked,
            None => PeerOrigin::Unknown,
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = (stream, claims);
        PeerOrigin::Unknown
    }
}

/// Whether this very process carries the mark (or, on Linux, has `RLIMIT_LOCKS` limited as a marked
/// one has): a server in that state could not tell an agent's processes from the rest.
pub fn self_marked() -> bool {
    #[cfg(target_os = "macos")]
    {
        macos::self_marked()
    }
    #[cfg(target_os = "linux")]
    {
        linux::hard_locks("self").is_none_or(|hard| hard <= MARK)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        false
    }
}

/// Whether `path` belongs to the user this process runs as. On Windows, where this is not asked,
/// every path is.
pub fn is_mine(path: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: `geteuid` has no preconditions.
        let me = unsafe { libc::geteuid() };
        std::fs::metadata(path).is_ok_and(|m| m.uid() == me)
    }
    #[cfg(windows)]
    {
        let _ = path;
        true
    }
}

/// Whether this process runs with the privileges of root.
pub fn is_root() -> bool {
    #[cfg(unix)]
    // SAFETY: `geteuid` has no preconditions.
    unsafe {
        libc::geteuid() == 0
    }
    #[cfg(windows)]
    false
}

#[cfg(target_os = "linux")]
mod linux {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::net::UnixStream;

    use super::{MARK, PeerOrigin};

    const SO_PEERPIDFD: libc::c_int = 77;

    pub(super) fn hard_locks(who: &str) -> Option<u64> {
        let limits = std::fs::read_to_string(format!("/proc/{who}/limits")).ok()?;
        let line = limits
            .lines()
            .find_map(|l| l.strip_prefix("Max file locks"))?;
        match line.split_whitespace().nth(1)? {
            "unlimited" => Some(u64::MAX),
            value => value.parse().ok(),
        }
    }

    /// A handle on the process that connected: `Ok(None)` on a kernel without `SO_PEERPIDFD`.
    fn peer_pidfd(stream: &UnixStream) -> std::io::Result<Option<OwnedFd>> {
        let mut fd: libc::c_int = -1;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: `fd` and `len` are valid for the sizes passed; the call only writes the descriptor.
        let rc = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                SO_PEERPIDFD,
                (&mut fd as *mut libc::c_int).cast(),
                &mut len,
            )
        };
        if rc == 0 && fd >= 0 {
            // SAFETY: the kernel just handed this descriptor to us; nothing else owns it.
            return Ok(Some(unsafe { OwnedFd::from_raw_fd(fd) }));
        }
        let error = std::io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::ENOPROTOOPT) => Ok(None),
            _ => Err(error),
        }
    }

    /// A pidfd becomes readable when its process exits.
    fn exited(pidfd: &OwnedFd) -> bool {
        let mut poll = libc::pollfd {
            fd: pidfd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid `pollfd`, and the count says so.
        unsafe { libc::poll(&mut poll, 1, 0) != 0 }
    }

    /// The start time of `pid` while it is alive (not a zombie).
    fn alive(pid: u32, pidfd: Option<&OwnedFd>) -> Option<u64> {
        if pidfd.is_some_and(exited) {
            return None;
        }
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let state = stat[stat.rfind(')')? + 1..].split_whitespace().next()?;
        if matches!(state, "Z" | "X" | "x") {
            return None;
        }
        crate::linux::parse_stat(&stat).map(|s| s.start_ticks)
    }

    pub(super) fn peer_origin(stream: &UnixStream, claims: impl Fn(u32) -> bool) -> PeerOrigin {
        let Some(pid) = crate::peer_pid(stream) else {
            return PeerOrigin::Unknown;
        };
        let Ok(pidfd) = peer_pidfd(stream) else {
            return PeerOrigin::Unknown;
        };
        let Some(start) = alive(pid, pidfd.as_ref()) else {
            return PeerOrigin::Unknown;
        };
        let Some(hard) = hard_locks(&pid.to_string()) else {
            return PeerOrigin::Unknown;
        };
        let marked = hard <= MARK || claims(pid);
        match alive(pid, pidfd.as_ref()) {
            _ if marked => PeerOrigin::Marked,
            Some(after) if after == start => PeerOrigin::Unmarked,
            _ => PeerOrigin::Unknown,
        }
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::{CStr, c_char, c_int};
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;

    use super::PeerOrigin;

    /// The kernel's `audit_token_t`: word 5 is the pid, word 7 its version (it changes on `exec`).
    #[repr(C)]
    #[derive(Clone, Copy, PartialEq, Eq)]
    struct AuditToken {
        val: [u32; 8],
    }

    unsafe extern "C" {
        // libsandbox, part of libSystem: 0 allowed, 1 denied (or nothing to ask).
        fn sandbox_check(pid: libc::pid_t, operation: *const c_char, kind: c_int, ...) -> c_int;
        fn sandbox_check_by_audit_token(
            token: AuditToken,
            operation: *const c_char,
            kind: c_int,
            ...
        ) -> c_int;
    }

    const FILTER_GLOBAL_NAME: c_int = 2;
    const LOCAL_PEERTOKEN: c_int = 0x006;
    const SZOMB: u32 = 5;
    const PROC_FLAG_INEXIT: u32 = 4;
    const MARK_NAME: &CStr = c"dev.jig.agent-mark";
    /// Tells the mark apart from a sandbox that denies every lookup.
    const CONTROL_NAME: &CStr = c"dev.jig.agent-control";

    pub(super) fn sandboxed(pid: u32) -> bool {
        // SAFETY: a null operation asks only whether the process has a sandbox.
        unsafe { sandbox_check(pid as libc::pid_t, std::ptr::null(), 0) != 0 }
    }

    pub(super) fn self_marked() -> bool {
        let denied = |name: &CStr| {
            // SAFETY: both strings are NUL terminated and the filter takes one string.
            unsafe {
                sandbox_check(
                    std::process::id() as libc::pid_t,
                    c"mach-lookup".as_ptr(),
                    FILTER_GLOBAL_NAME,
                    name.as_ptr(),
                ) != 0
            }
        };
        denied(MARK_NAME) && !denied(CONTROL_NAME)
    }

    fn token(stream: &UnixStream) -> Option<AuditToken> {
        let mut token = AuditToken { val: [0; 8] };
        let mut len = std::mem::size_of::<AuditToken>() as libc::socklen_t;
        // SAFETY: `token` and `len` are valid for the sizes passed; the call only writes the token.
        let rc = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_LOCAL,
                LOCAL_PEERTOKEN,
                (&mut token as *mut AuditToken).cast(),
                &mut len,
            )
        };
        (rc == 0 && len as usize == std::mem::size_of::<AuditToken>()).then_some(token)
    }

    /// The start time of `pid` while it is alive: not a zombie, not on its way out.
    fn alive(pid: u32) -> Option<(u64, u64)> {
        // SAFETY: `info` is plain data that `proc_pidinfo` fills; the size passed is its size.
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
        let n = unsafe {
            libc::proc_pidinfo(
                pid as i32,
                libc::PROC_PIDTBSDINFO,
                0,
                (&mut info as *mut libc::proc_bsdinfo).cast(),
                size,
            )
        };
        (n == size && info.pbi_status != SZOMB && info.pbi_flags & PROC_FLAG_INEXIT == 0)
            .then_some((info.pbi_start_tvsec, info.pbi_start_tvusec))
    }

    fn denied(token: AuditToken, name: &CStr) -> Option<bool> {
        // SAFETY: both strings are NUL terminated and the filter takes one string.
        let rc = unsafe {
            sandbox_check_by_audit_token(
                token,
                c"mach-lookup".as_ptr(),
                FILTER_GLOBAL_NAME,
                name.as_ptr(),
            )
        };
        match rc {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    }

    pub(super) fn peer_origin(stream: &UnixStream, claims: impl Fn(u32) -> bool) -> PeerOrigin {
        let asked = || {
            let peer = token(stream)?;
            let pid = peer.val[5];
            let start = alive(pid)?;
            let marked = denied(peer, MARK_NAME)? && !denied(peer, CONTROL_NAME)?;
            let marked = marked || claims(pid);
            // The same program still, and still alive: otherwise the answers were about nothing.
            let same = token(stream) == Some(peer) && alive(pid) == Some(start);
            match (marked, same) {
                (true, _) => Some(PeerOrigin::Marked),
                (false, true) => Some(PeerOrigin::Unmarked),
                (false, false) => None,
            }
        };
        asked().unwrap_or(PeerOrigin::Unknown)
    }
}

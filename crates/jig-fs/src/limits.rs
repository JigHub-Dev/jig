//! The limit on open files (`RLIMIT_NOFILE`) and how many a process holds now.
//!
//! launchd starts a service with a soft limit of 256 descriptors; a server that serves many agents at once
//! needs more. [`raise_nofile_limit`] lifts the soft limit as far as the system allows, and [`open_files`]
//! counts the descriptors the process holds, for `health`.

/// Closes what whoever started this process left open besides the standard three. A server outlives
/// its caller: holding the write end of one of the caller's pipes keeps its reader waiting for as
/// long as the server lives. Only descriptors without close-on-exec can have come through `exec`.
///
/// Call it first thing in `main`, before any thread and before the process opens anything.
pub fn close_inherited() {
    let Ok(list) = std::fs::read_dir("/dev/fd") else {
        return;
    };
    // Collected first: the listing holds a descriptor of its own.
    let fds: Vec<libc::c_int> = list
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
        .filter(|fd| *fd > 2)
        .collect();
    for fd in fds {
        // SAFETY: nothing in this process owns a descriptor that came through `exec` (the caller
        // has opened nothing yet); on a closed one both calls only fail.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            if flags >= 0 && flags & libc::FD_CLOEXEC == 0 {
                libc::close(fd);
            }
        }
    }
}

/// What the open-file limit was and what it is now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NofileLimit {
    /// The soft limit before the call.
    pub before: u64,
    /// The soft limit after the call (the same when nothing could be raised).
    pub soft: u64,
    /// The hard limit (`u64::MAX` when the system says unlimited).
    pub hard: u64,
}

/// The most a macOS process may ask for whatever the hard limit says (`OPEN_MAX`); asking for more with
/// `setrlimit` fails with `EINVAL` even when the hard limit is "unlimited".
#[cfg(target_os = "macos")]
const MACOS_OPEN_MAX: u64 = 10_240;

// `rlim_t` is `u64` on 64-bit targets only; the cast keeps 32-bit ones building.
#[allow(clippy::unnecessary_cast)]
fn to_u64(v: libc::rlim_t) -> u64 {
    if v == libc::RLIM_INFINITY {
        u64::MAX
    } else {
        v as u64
    }
}

fn read_limit() -> Option<(u64, u64)> {
    let mut rl = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `rl` is a valid `rlimit` the call only writes to.
    let rc = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) };
    (rc == 0).then(|| (to_u64(rl.rlim_cur), to_u64(rl.rlim_max)))
}

fn write_limit(soft: u64, hard: u64) -> bool {
    let rl = libc::rlimit {
        rlim_cur: soft as libc::rlim_t,
        rlim_max: hard as libc::rlim_t,
    };
    // SAFETY: `rl` is a valid `rlimit` the call only reads.
    unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &rl) == 0 }
}

/// The soft limit of open files, `None` when the system does not say.
pub fn nofile_soft() -> Option<u64> {
    read_limit().map(|(soft, _)| soft)
}

/// Raises the soft limit of open files up to the hard limit (and, on macOS, up to `OPEN_MAX`), never
/// lowering it. `None` when the limits cannot be read. A failure to raise is not an error: the answer
/// says what the limit is.
pub fn raise_nofile_limit() -> Option<NofileLimit> {
    let (before, hard) = read_limit()?;
    #[cfg(target_os = "macos")]
    let ceiling = hard.min(MACOS_OPEN_MAX);
    #[cfg(not(target_os = "macos"))]
    let ceiling = hard;
    if ceiling > before {
        // The hard limit stays as it was: only the soft one moves.
        #[allow(clippy::unnecessary_cast)]
        let hard_value = if hard == u64::MAX {
            libc::RLIM_INFINITY as u64
        } else {
            hard
        };
        if !write_limit(ceiling, hard_value) {
            // Some systems refuse the exact ceiling; try a few round numbers below it.
            for step in [65_536u64, 16_384, 10_240, 4_096, 1_024] {
                if step > before && step < ceiling && write_limit(step, hard_value) {
                    break;
                }
            }
        }
    }
    let (soft, hard) = read_limit()?;
    Some(NofileLimit { before, soft, hard })
}

/// How many descriptors this process holds now (the entries of `/dev/fd`, less the one the listing
/// itself opens); `None` where `/dev/fd` cannot be listed.
pub fn open_files() -> Option<u64> {
    let n = std::fs::read_dir("/dev/fd").ok()?.count() as u64;
    Some(n.saturating_sub(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raising_never_lowers_the_soft_limit_and_stays_within_the_hard_one() {
        let before = nofile_soft().expect("the limit can be read");
        let now = raise_nofile_limit().expect("the limit can be read");
        assert_eq!(now.before, before);
        assert!(now.soft >= before, "{now:?}");
        assert!(now.soft <= now.hard, "{now:?}");
        assert_eq!(nofile_soft(), Some(now.soft));
        // A second call changes nothing.
        assert_eq!(raise_nofile_limit().unwrap().soft, now.soft);
    }

    #[test]
    fn the_process_counts_the_descriptors_it_holds() {
        assert!(open_files().expect("/dev/fd can be listed") >= 3);
        // Other tests of this process open and close files meanwhile: the count only has to cover ours.
        let held: Vec<std::fs::File> = (0..5)
            .map(|_| std::fs::File::open("/dev/null").unwrap())
            .collect();
        assert!(open_files().unwrap() >= 5);
        drop(held);
    }
}

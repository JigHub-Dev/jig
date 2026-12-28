//! Windows has no limit on open files of the kind of `RLIMIT_NOFILE` (see `../limits.rs`).

use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NofileLimit {
    pub before: u64,
    pub soft: u64,
    pub hard: u64,
}

pub fn nofile_soft() -> Option<u64> {
    None
}

pub fn raise_nofile_limit() -> Option<NofileLimit> {
    None
}

/// The handles this process holds, of any kind.
pub fn open_files() -> Option<u64> {
    let mut count = 0;
    // SAFETY: the pseudo handle of this process and a value the call writes.
    let ok = unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count) };
    (ok != 0).then_some(u64::from(count))
}

/// Nothing is done here: handles are inherited by another route, not by number.
pub fn close_inherited() {}

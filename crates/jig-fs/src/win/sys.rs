//! Flushing, locks and processes on Windows (see `../sys.rs`).

use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, ERROR_LOCK_VIOLATION, FILETIME, STILL_ACTIVE};
use windows_sys::Win32::Storage::FileSystem::{
    LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx,
};
use windows_sys::Win32::System::IO::OVERLAPPED;
use windows_sys::Win32::System::Threading as th;

static FLUSHES: AtomicU64 = AtomicU64::new(0);
static SUBMITS: AtomicU64 = AtomicU64::new(0);

/// `FlushFileBuffers`, which also asks the device to empty its cache. `file` is open for writing.
pub fn full_fsync(file: &File) -> io::Result<()> {
    SUBMITS.fetch_add(1, Ordering::SeqCst);
    FLUSHES.fetch_add(1, Ordering::SeqCst);
    file.sync_all()
}

pub fn drive_flushes() -> u64 {
    FLUSHES.load(Ordering::SeqCst)
}

pub fn submitted_syncs() -> u64 {
    SUBMITS.load(Ordering::SeqCst)
}

/// There is no cheaper flush that can be told apart from the full one.
pub fn fsync_submit(file: &File) -> io::Result<()> {
    SUBMITS.fetch_add(1, Ordering::SeqCst);
    file.sync_all()
}

/// Nor a write barrier: the data is flushed, so the rename cannot overtake it.
pub fn barrier_fsync(file: &File) -> io::Result<()> {
    fsync_submit(file)
}

/// Opened for writing, which a flush needs. A folder has nothing to flush from here: NTFS journals
/// its entries.
pub fn full_fsync_path(path: &Path) -> io::Result<()> {
    if std::fs::metadata(path)?.is_dir() {
        return Ok(());
    }
    full_fsync(&OpenOptions::new().write(true).open(path)?)
}

/// Flushes each of `files`; the folders need nothing (see [`full_fsync_path`]).
pub fn flush_batch(_root: &Path, files: &[PathBuf], _dirs: &[PathBuf]) -> io::Result<()> {
    /// `FILE_FLAG_OPEN_REPARSE_POINT`: a path that became a link is not followed.
    const NOFOLLOW: u32 = 0x0020_0000;
    for path in files {
        let opened = OpenOptions::new()
            .write(true)
            .custom_flags(NOFOLLOW)
            .open(path);
        match opened {
            Ok(file) if file.metadata()?.is_file() => fsync_submit(&file)?,
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

pub fn unreadable(e: &io::Error) -> bool {
    // ERROR_CRC, ERROR_SECTOR_NOT_FOUND, ERROR_FILE_CORRUPT
    e.kind() == io::ErrorKind::PermissionDenied
        || e.kind() == io::ErrorKind::IsADirectory
        || matches!(e.raw_os_error(), Some(23 | 27 | 1392))
}

pub fn sync_dir(dir: &Path) -> io::Result<()> {
    full_fsync_path(dir)
}

pub fn swap(_a: &Path, _b: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "atomic swap requires macOS or Linux",
    ))
}

/// Where the lock is taken: one byte far past any content, because a lock here forbids others to
/// read or write what it covers, and lock files carry text.
const LOCK_AT: u32 = 0x4000_0000;

pub fn try_lock_exclusive(file: &File) -> io::Result<bool> {
    // SAFETY: plain data, all zeros is a value.
    let mut at: OVERLAPPED = unsafe { std::mem::zeroed() };
    at.Anonymous.Anonymous.OffsetHigh = LOCK_AT;
    // SAFETY: the handle is valid while `file` lives, and `at` for the call, which does not wait.
    let ok = unsafe {
        LockFileEx(
            file.as_raw_handle(),
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &mut at,
        )
    };
    if ok != 0 {
        return Ok(true);
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32) {
        Ok(false)
    } else {
        Err(err)
    }
}

pub fn lock_exclusive_within(file: &File, wait: Duration) -> io::Result<bool> {
    let started = Instant::now();
    loop {
        if try_lock_exclusive(file)? {
            return Ok(true);
        }
        if started.elapsed() >= wait {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

pub(crate) fn ticks(t: FILETIME) -> u64 {
    (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime)
}

pub fn thread_cpu_time() -> Duration {
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut made, mut ended, mut kernel, mut user) = (zero, zero, zero, zero);
    // SAFETY: the pseudo handle of this thread and four values the call writes.
    let ok = unsafe {
        th::GetThreadTimes(
            th::GetCurrentThread(),
            &mut made,
            &mut ended,
            &mut kernel,
            &mut user,
        )
    };
    if ok == 0 {
        return Duration::ZERO;
    }
    Duration::from_nanos((ticks(kernel) + ticks(user)).saturating_mul(100))
}

/// Ends the process `pid`. There is no request to stop: it dies as in a crash, which jig recovers
/// from.
pub fn terminate(pid: u32) -> bool {
    if pid <= 4 {
        return false;
    }
    // SAFETY: plain values; a null handle is checked and the handle is closed.
    unsafe {
        let process = th::OpenProcess(th::PROCESS_TERMINATE, 0, pid);
        if process.is_null() {
            return false;
        }
        let ended = th::TerminateProcess(process, 1) != 0;
        CloseHandle(process);
        ended
    }
}

pub fn process_alive(pid: u32) -> bool {
    if pid <= 4 {
        return false;
    }
    // SAFETY: plain values; a null handle is checked and the handle is closed.
    unsafe {
        let process = th::OpenProcess(th::PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return false;
        }
        let mut code = 0;
        let alive = th::GetExitCodeProcess(process, &mut code) != 0 && code == STILL_ACTIVE as u32;
        CloseHandle(process);
        alive
    }
}

/// Ends `pid` and what descends from it.
pub fn kill_process_group(pid: u32) {
    let table = crate::peer::process_table();
    let mut family = vec![pid];
    let mut at = 0;
    while at < family.len() && family.len() < 4096 {
        let parent = family[at];
        for &(child, of) in &table {
            if of == parent && !family.contains(&child) {
                family.push(child);
            }
        }
        at += 1;
    }
    for pid in family {
        terminate(pid);
    }
}

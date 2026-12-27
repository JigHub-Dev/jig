use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};

/// Converts a path to a C string, failing on interior NUL bytes.
pub(crate) fn cstr(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains a NUL byte"))
}

/// Flushes `file` all the way to stable storage (`F_FULLFSYNC` on macOS, `fsync` elsewhere).
///
/// On Linux `fsync` already asks the device to flush its cache (barriers are on by default), so the
/// [`fsync_submit`] each call starts with is the whole flush: a second `fsync` of the same file would
/// add nothing but a wait behind other callers' flushes.
///
/// On macOS the file's data is first submitted with a plain `fsync`; then the drive's cache is
/// flushed. The flush is shared: threads that ask while a flush is running wait for the next one and all of them
/// are served by it (see [`drive_flushes`]), so fifty concurrent commits cost two flushes, not fifty.
/// A flush that started after a caller submitted its data covers that data, whatever file asked for it.
pub fn full_fsync(file: &File) -> io::Result<()> {
    fsync_submit(file)?;
    #[cfg(not(target_os = "macos"))]
    {
        FLUSHES.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    #[cfg(target_os = "macos")]
    shared_flush(flusher(), || {
        let result = drive_flush(file);
        FLUSHES.fetch_add(1, Ordering::SeqCst);
        result
    })
}

/// How many drive flushes [`full_fsync`] has actually issued in this process (callers served by a
/// flush another thread issued are not counted).
pub fn drive_flushes() -> u64 {
    FLUSHES.load(Ordering::SeqCst)
}

static FLUSHES: AtomicU64 = AtomicU64::new(0);

/// How many [`fsync_submit`] calls this process has made: for tests of write ordering.
pub fn submitted_syncs() -> u64 {
    SUBMITS.load(Ordering::SeqCst)
}

static SUBMITS: AtomicU64 = AtomicU64::new(0);

/// Progress of the shared drive flush: `started` flushes have begun, `finished` have completed.
#[derive(Default)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
struct FlushState {
    started: u64,
    finished: u64,
    flushing: bool,
    failed: Option<(u64, String)>,
    /// Callers that have picked the flush they need, so a test can tell they are all waiting.
    #[cfg(test)]
    arrived: u64,
}

#[derive(Default)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
struct Flusher {
    state: Mutex<FlushState>,
    done: Condvar,
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn flusher() -> &'static Flusher {
    static FLUSHER: OnceLock<Flusher> = OnceLock::new();
    FLUSHER.get_or_init(Flusher::default)
}

/// Waits for a drive flush that begins after this call and completes, leading one if none is running.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn shared_flush(flusher: &Flusher, drive: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    let mut state = flusher.state.lock().unwrap_or_else(|e| e.into_inner());
    // The first flush that starts from now on: one already running began before the data was submitted.
    let target = state.started + 1;
    #[cfg(test)]
    {
        state.arrived += 1;
    }
    loop {
        if state.finished >= target {
            return match &state.failed {
                Some((epoch, message)) if *epoch >= target => {
                    Err(io::Error::other(message.clone()))
                }
                _ => Ok(()),
            };
        }
        if !state.flushing {
            state.flushing = true;
            state.started += 1;
            let epoch = state.started;
            drop(state);
            let result = drive();
            state = flusher.state.lock().unwrap_or_else(|e| e.into_inner());
            state.flushing = false;
            state.finished = epoch;
            if let Err(e) = &result {
                state.failed = Some((epoch, e.to_string()));
            }
            flusher.done.notify_all();
            // No flush was running when this one began, so its number is at least `target`.
            return result;
        }
        state = flusher.done.wait(state).unwrap_or_else(|e| e.into_inner());
    }
}

/// Asks the drive to flush its cache: `F_FULLFSYNC` on macOS (`fsync` where the filesystem lacks it).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn drive_flush(file: &File) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: the descriptor is valid for the lifetime of `file`; F_FULLFSYNC takes no argument.
        let rc = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_FULLFSYNC) };
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::ENOTSUP) | Some(libc::EINVAL) | Some(libc::ENOTTY) => file.sync_all(),
            _ => Err(err),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        file.sync_all()
    }
}

/// Flushes `file` to the device with a plain `fsync`, without asking the drive to empty its cache.
///
/// Cheaper than [`full_fsync`]. A batch of files is made durable by calling this on each and then
/// [`full_fsync`] once: the final drive flush covers everything already submitted to the device.
pub fn fsync_submit(file: &File) -> io::Result<()> {
    SUBMITS.fetch_add(1, Ordering::SeqCst);
    // SAFETY: the descriptor is valid for the lifetime of `file`; fsync takes no other argument.
    let rc = unsafe { libc::fsync(file.as_raw_fd()) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Flushes `file` and keeps the drive from writing what comes later ahead of it.
///
/// For data that must not be overtaken by the write that follows it (the rename over a file). On
/// macOS a plain `fsync` leaves the drive free to reorder its cache; `F_BARRIERFSYNC` does not, and
/// is far cheaper than [`full_fsync`]. It does not by itself make anything survive a power cut.
/// Where the volume does not take it, and elsewhere (Linux `fsync` already flushes the cache), this
/// is [`fsync_submit`].
pub fn barrier_fsync(file: &File) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: the descriptor is valid for the lifetime of `file`; F_BARRIERFSYNC takes no argument.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_BARRIERFSYNC) } != -1 {
            SUBMITS.fetch_add(1, Ordering::SeqCst);
            return Ok(());
        }
    }
    fsync_submit(file)
}

/// Opens `path` (file or directory) read-only and flushes it with [`full_fsync`].
pub fn full_fsync_path(path: &Path) -> io::Result<()> {
    full_fsync(&File::open(path)?)
}

/// Makes a batch of writes under `root` durable with one drive flush: each of `files` and `dirs` is
/// submitted with a plain `fsync`, then `root` is flushed with [`full_fsync`]. A path that is gone,
/// became a link or cannot be opened is passed over: there is nothing of ours to flush in it.
///
/// The submits run on up to [`FLUSH_THREADS`] threads: the file system commits its journal once for
/// the `fsync`s that wait together, where one after another pays a commit each. The guarantee is that
/// of a serial loop: every path has had its own `fsync` return, with its own error, before `root` is
/// flushed and this returns, and nothing relies on the order among them.
///
/// On Linux every file's writeback is started first (`sync_file_range`, which waits for nothing), so
/// that the `fsync`s find their data on its way instead of writing it one file at a time. It promises
/// nothing and nothing counts on it: the `fsync`s follow all the same, and report a failed write.
pub fn flush_batch(root: &Path, files: &[PathBuf], dirs: &[PathBuf]) -> io::Result<()> {
    let paths: Vec<&PathBuf> = files.iter().chain(dirs).collect();
    #[cfg(target_os = "linux")]
    on_each(&paths[..files.len()], |file| {
        // SAFETY: the descriptor is valid for the lifetime of `file`; the other arguments are plain
        // integers (offset 0 and length 0 are the whole file).
        unsafe { libc::sync_file_range(file.as_raw_fd(), 0, 0, libc::SYNC_FILE_RANGE_WRITE) };
        Ok(())
    })?;
    on_each(&paths, fsync_submit)?;
    full_fsync_path(root)
}

/// Runs `op` on each of `paths`, opened read-only, on up to [`FLUSH_THREADS`] threads; the first
/// error stops the rest. What [`flush_batch`] passes over is passed over here.
fn on_each(paths: &[&PathBuf], op: impl Fn(&File) -> io::Result<()> + Sync) -> io::Result<()> {
    // Handed out one at a time, so a thread held by a large file does not hold back the others.
    let next = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let one = |path: &PathBuf| -> io::Result<()> {
        let opened = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path);
        match opened {
            Ok(file) => op(&file),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => Ok(()),
            Err(e) if e.raw_os_error() == Some(libc::ELOOP) => Ok(()),
            Err(e) => Err(e),
        }
    };
    let work = || -> io::Result<()> {
        while !failed.load(Ordering::Relaxed)
            && let Some(path) = paths.get(next.fetch_add(1, Ordering::Relaxed))
        {
            one(path).inspect_err(|_| failed.store(true, Ordering::Relaxed))?;
        }
        Ok(())
    };
    std::thread::scope(|s| {
        // One of them is this thread; a thread that cannot be made is work the others do.
        let others: Vec<_> = (1..FLUSH_THREADS.min(paths.len()))
            .filter_map(|_| std::thread::Builder::new().spawn_scoped(s, work).ok())
            .collect();
        let mine = work();
        others
            .into_iter()
            .map(|t| t.join().unwrap_or_else(|p| std::panic::resume_unwind(p)))
            .fold(mine, io::Result::and)
    })
}

const FLUSH_THREADS: usize = 8;

/// Whether reading failed because of the file itself (a bad sector, its permissions, not a file), so
/// that trying again gets the same: running out of descriptors or memory is not.
pub fn unreadable(e: &io::Error) -> bool {
    #[cfg(target_os = "linux")]
    if e.raw_os_error() == Some(libc::EUCLEAN) {
        return true;
    }
    e.kind() == io::ErrorKind::PermissionDenied
        || e.kind() == io::ErrorKind::IsADirectory
        || matches!(e.raw_os_error(), Some(libc::EIO | libc::EBADMSG))
}

/// Makes the entries of directory `dir` (creations, renames, unlinks) durable.
pub fn sync_dir(dir: &Path) -> io::Result<()> {
    full_fsync_path(dir)
}

/// Atomically exchanges two paths (`renamex_np` with `RENAME_SWAP`). Both must exist.
///
/// macOS `renamex_np` with `RENAME_SWAP`, Linux `renameat2` with `RENAME_EXCHANGE`; other platforms
/// return `ErrorKind::Unsupported`.
pub fn swap(a: &Path, b: &Path) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        let ca = cstr(a)?;
        let cb = cstr(b)?;
        // SAFETY: both pointers refer to NUL-terminated strings that outlive the call.
        let rc = unsafe { libc::renamex_np(ca.as_ptr(), cb.as_ptr(), libc::RENAME_SWAP) };
        if rc == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
    #[cfg(target_os = "linux")]
    {
        let ca = cstr(a)?;
        let cb = cstr(b)?;
        // SAFETY: both pointers refer to NUL-terminated strings that outlive the call. `renameat2` is
        // called through `syscall` so that it works with any libc.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                ca.as_ptr(),
                libc::AT_FDCWD,
                cb.as_ptr(),
                libc::RENAME_EXCHANGE,
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (a, b);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "atomic swap requires macOS or Linux",
        ))
    }
}

/// Takes a non-blocking exclusive advisory lock (`flock`) held until `file` is closed.
///
/// Returns `Ok(false)` when another descriptor already holds the lock.
pub fn try_lock_exclusive(file: &File) -> io::Result<bool> {
    // SAFETY: the descriptor is valid for the lifetime of `file`.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        return Ok(true);
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
        Ok(false)
    } else {
        Err(err)
    }
}

/// Like [`try_lock_exclusive`], but keeps trying for up to `wait`.
///
/// A server killed while it was starting a command leaves a forked child that still holds a copy of
/// every descriptor until its `exec` closes them (they are all close-on-exec), so a lock that its
/// dead owner held can stay taken for a few milliseconds. A lock held by a live process stays taken:
/// after `wait` the answer is `Ok(false)`.
pub fn lock_exclusive_within(file: &File, wait: std::time::Duration) -> io::Result<bool> {
    let started = std::time::Instant::now();
    loop {
        if try_lock_exclusive(file)? {
            return Ok(true);
        }
        if started.elapsed() >= wait {
            return Ok(false);
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// CPU time used by the calling thread so far: unlike the wall clock it does not grow while the
/// thread waits for a busy machine. Zero where the system cannot tell.
pub fn thread_cpu_time() -> std::time::Duration {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid `timespec` the call only writes to.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
    if rc != 0 {
        return std::time::Duration::ZERO;
    }
    std::time::Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
}

/// Sends SIGTERM to the process `pid`; `false` when it could not be sent.
pub fn terminate(pid: u32) -> bool {
    // SAFETY: `kill` has no memory-safety preconditions; `pid` is checked to name one process.
    pid > 1
        && pid < i32::MAX as u32
        && unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) } == 0
}

/// Whether a process `pid` exists that this user may signal.
pub fn process_alive(pid: u32) -> bool {
    // SAFETY: signal 0 sends nothing.
    pid > 1 && pid < i32::MAX as u32 && unsafe { libc::kill(pid as libc::pid_t, 0) } == 0
}

/// Sends SIGKILL to every process of the group led by `pid` (a child started with `process_group(0)`).
pub fn kill_process_group(pid: u32) {
    // SAFETY: `kill` has no memory-safety preconditions; a negative pid addresses a process group.
    // The result is ignored: the group may already be gone.
    unsafe {
        libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn concurrent_full_fsyncs_share_drive_flushes_and_all_return() {
        let d = tempfile::tempdir().unwrap();
        let before = drive_flushes();
        let threads = 24;
        let rounds = 10;
        std::thread::scope(|s| {
            for t in 0..threads {
                let dir = d.path();
                s.spawn(move || {
                    for r in 0..rounds {
                        let p = dir.join(format!("f-{t}-{r}"));
                        let mut f = File::create(&p).unwrap();
                        f.write_all(b"x").unwrap();
                        full_fsync(&f).unwrap();
                    }
                });
            }
        });
        let issued = drive_flushes() - before;
        assert!(issued >= 1);
        // Callers only share a flush they find running. F_FULLFSYNC takes long enough for that; a
        // plain `fsync` can be instant (tmpfs), so elsewhere sharing is checked with a held flush.
        #[cfg(target_os = "macos")]
        assert!(
            issued < (threads * rounds) as u64,
            "{issued} flushes for {} callers: nothing was shared",
            threads * rounds
        );
    }

    #[test]
    fn callers_arriving_during_a_flush_share_the_next_one() {
        let flusher = Flusher::default();
        let drives = AtomicU64::new(0);
        let callers = 24;
        std::thread::scope(|s| {
            for _ in 0..callers {
                s.spawn(|| {
                    shared_flush(&flusher, || {
                        // The first flush stays in flight until every other caller is behind it.
                        if drives.fetch_add(1, Ordering::SeqCst) == 0 {
                            while flusher.state.lock().unwrap().arrived < callers {
                                std::thread::yield_now();
                            }
                        }
                        Ok(())
                    })
                    .unwrap();
                });
            }
        });
        assert_eq!(drives.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn fsync_file_and_dir() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("f");
        let mut f = File::create(&p).unwrap();
        f.write_all(b"x").unwrap();
        full_fsync(&f).unwrap();
        full_fsync_path(&p).unwrap();
        sync_dir(d.path()).unwrap();
        assert!(full_fsync_path(&d.path().join("missing")).is_err());
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn swap_exchanges_files_and_directories() {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (d.path().join("a"), d.path().join("b"));
        std::fs::write(&a, "A").unwrap();
        std::fs::write(&b, "B").unwrap();
        swap(&a, &b).unwrap();
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "B");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "A");

        let (da, db) = (d.path().join("da"), d.path().join("db"));
        std::fs::create_dir(&da).unwrap();
        std::fs::create_dir(&db).unwrap();
        std::fs::write(da.join("x"), "1").unwrap();
        std::fs::write(db.join("y"), "2").unwrap();
        swap(&da, &db).unwrap();
        assert!(da.join("y").exists() && db.join("x").exists());
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn swap_missing_path_fails() {
        let d = tempfile::tempdir().unwrap();
        let a = d.path().join("a");
        std::fs::write(&a, "A").unwrap();
        let e = swap(&a, &d.path().join("none")).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn a_lock_released_while_waiting_is_taken_and_one_never_released_is_not() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("lock");
        let a = File::create(&p).unwrap();
        let b = File::open(&p).unwrap();
        assert!(try_lock_exclusive(&a).unwrap());
        let started = std::time::Instant::now();
        assert!(!lock_exclusive_within(&b, std::time::Duration::from_millis(60)).unwrap());
        assert!(started.elapsed() >= std::time::Duration::from_millis(60));
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(std::time::Duration::from_millis(40));
                drop(a);
            });
            assert!(lock_exclusive_within(&b, std::time::Duration::from_secs(5)).unwrap());
        });
    }
}

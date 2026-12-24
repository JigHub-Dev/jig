//! Giving memory back: glibc keeps what was freed in the arena of each thread, and macOS keeps
//! freed large and small regions in its caches, so a server that parsed a big tree once stays as
//! big. Elsewhere these do nothing.

/// Returns the free pages of every arena to the system.
pub fn trim_heap() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: `malloc_trim` takes no pointer and may be called from any thread.
    unsafe {
        libc::malloc_trim(0);
    }
}

/// The setting of the macOS allocator that returns freed memory at once. It is read when the
/// process starts, and `malloc_zone_pressure_relief` does not do the same.
#[cfg(target_os = "macos")]
const RETURN_AT_ONCE: &str = "MallocLargeCache";
/// Says that this process was started again with [`RETURN_AT_ONCE`] by us.
#[cfg(target_os = "macos")]
const STARTED_AGAIN: &str = "JIG_MALLOC_SET";

/// On macOS, starts the program again (same process id, same arguments) with the allocator set to
/// give freed memory back; the variable is then removed, so what the server runs does not get it.
/// A value the caller set stays as it is. Call it first thing in `main`, before any thread.
pub fn return_freed_memory() {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::process::CommandExt;
        if std::env::var_os(STARTED_AGAIN).is_some() {
            // SAFETY: the names are NUL-terminated and no other thread exists yet.
            unsafe {
                libc::unsetenv(c"MallocLargeCache".as_ptr());
                libc::unsetenv(c"JIG_MALLOC_SET".as_ptr());
            }
            return;
        }
        if std::env::var_os(RETURN_AT_ONCE).is_some() {
            return;
        }
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        let mut args = std::env::args_os();
        let mut again = std::process::Command::new(exe);
        if let Some(name) = args.next() {
            again.arg0(name);
        }
        // `exec` only returns when it failed: the server then runs as it was started.
        let error = again
            .args(args)
            .env(RETURN_AT_ONCE, "0")
            .env(STARTED_AGAIN, "1")
            .exec();
        eprintln!("jigd: no se pudo ajustar el uso de memoria: {error}");
    }
}

/// Keeps glibc to two arenas, which bounds what threads leave behind, unless `MALLOC_ARENA_MAX`
/// already says how many. Call it before starting threads.
pub fn limit_heap_arenas() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    if std::env::var_os("MALLOC_ARENA_MAX").is_none() {
        // SAFETY: `mallopt` only changes a number of the allocator.
        unsafe {
            libc::mallopt(libc::M_ARENA_MAX, 2);
        }
    }
}

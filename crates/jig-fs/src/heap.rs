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

/// The settings of the macOS allocator that give freed memory back: large blocks at once, and the
/// pages of small ones as they empty. They are read when the process starts, and
/// `malloc_zone_pressure_relief` does not do the same.
#[cfg(target_os = "macos")]
const RETURN_AT_ONCE: [(&str, &str); 2] =
    [("MallocLargeCache", "0"), ("MallocSpaceEfficient", "1")];
/// The names among [`RETURN_AT_ONCE`] this process was started again with by us.
#[cfg(target_os = "macos")]
const STARTED_AGAIN: &str = "JIG_MALLOC_SET";

/// On macOS, starts the program again (same process id, same arguments) with the allocator set to
/// give freed memory back; the variables are then removed, so what the server runs does not get
/// them. A value the caller set stays as it is. Call it first thing in `main`, before any thread.
pub fn return_freed_memory() {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::process::CommandExt;
        if let Some(ours) = std::env::var_os(STARTED_AGAIN) {
            let ours = ours.to_string_lossy().into_owned();
            for (name, _) in RETURN_AT_ONCE {
                if ours.split(',').any(|n| n == name) {
                    // SAFETY: no other thread exists yet.
                    unsafe {
                        std::env::remove_var(name);
                    }
                }
            }
            // SAFETY: no other thread exists yet.
            unsafe {
                std::env::remove_var(STARTED_AGAIN);
            }
            return;
        }
        let missing: Vec<_> = RETURN_AT_ONCE
            .into_iter()
            .filter(|(name, _)| std::env::var_os(name).is_none())
            .collect();
        if missing.is_empty() {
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
        let names: Vec<_> = missing.iter().map(|(name, _)| *name).collect();
        // `exec` only returns when it failed: the server then runs as it was started.
        let error = again
            .args(args)
            .envs(missing)
            .env(STARTED_AGAIN, names.join(","))
            .exec();
        eprintln!("jigd: no se pudo ajustar el uso de memoria: {error}");
    }
}

/// Keeps glibc to two arenas, which bounds what threads leave behind, and fixes the sizes from
/// which it maps a block of its own (1 MiB) and gives the top of an arena back (4 MiB): left alone
/// they grow with what is freed, and more stays in the process. A value the caller set in the
/// environment (`MALLOC_ARENA_MAX`, `MALLOC_MMAP_THRESHOLD_`, `MALLOC_TRIM_THRESHOLD_`) stays.
/// Nothing of this is inherited by what the server runs. Call it before starting threads.
pub fn limit_heap_arenas() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    for (name, option, value) in [
        ("MALLOC_ARENA_MAX", libc::M_ARENA_MAX, 2),
        ("MALLOC_MMAP_THRESHOLD_", libc::M_MMAP_THRESHOLD, 1 << 20),
        ("MALLOC_TRIM_THRESHOLD_", libc::M_TRIM_THRESHOLD, 4 << 20),
    ] {
        if std::env::var_os(name).is_none() {
            // SAFETY: `mallopt` only changes a number of the allocator.
            unsafe {
                libc::mallopt(option, value);
            }
        }
    }
}

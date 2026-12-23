//! Giving memory back: glibc keeps what was freed in the arena of each thread, so a server that
//! parsed a big tree once stays as big. Elsewhere these do nothing.

/// Returns the free pages of every arena to the system.
pub fn trim_heap() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: `malloc_trim` takes no pointer and may be called from any thread.
    unsafe {
        libc::malloc_trim(0);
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

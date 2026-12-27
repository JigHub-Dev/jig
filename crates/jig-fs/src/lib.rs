//! Safe wrappers over the macOS filesystem calls jig relies on.
//!
//! This is the only crate in the workspace that contains `unsafe`. Each block has a SAFETY comment.
//! On other platforms the same API compiles with portable fallbacks (copy, `fsync`).

mod atomic;
#[cfg_attr(windows, path = "win/childcaps.rs")]
mod childcaps;
mod clone;
#[cfg(target_os = "linux")]
mod confine;
mod heap;
#[cfg_attr(windows, path = "win/limits.rs")]
mod limits;
#[cfg(target_os = "linux")]
mod linux;
#[cfg_attr(windows, path = "win/load.rs")]
mod load;
#[cfg_attr(windows, path = "win/meta.rs")]
mod meta;
mod names;
mod origin;
pub mod os;
mod paths;
#[cfg_attr(windows, path = "win/peer.rs")]
mod peer;
mod procs;
#[cfg_attr(windows, path = "win/socket.rs")]
mod socket;
#[cfg_attr(windows, path = "win/sys.rs")]
mod sys;
mod volume;
#[cfg(windows)]
mod win;
mod winmount;

pub use atomic::{WriteOptions, write_atomic};
pub use childcaps::{ChildCaps, ChildScope};
pub use clone::{
    CloneStats, clone_dir, clone_entry, clone_file, clone_or_copy_file, clone_totals, count_copied,
};
#[cfg(target_os = "linux")]
pub use confine::{Confine, confine_command, landlock_abi};
pub use heap::{limit_heap_arenas, return_freed_memory, trim_heap};
pub use limits::{NofileLimit, nofile_soft, open_files, raise_nofile_limit};
pub use load::{load_average, load_averages, lower_thread_priority};
pub use meta::{FileKind, Stat, lstat, set_mtime_ns};
pub use names::{Names, folds_names, merged_by_disk, verify_names};
pub use origin::{
    MARK_RULE, PeerOrigin, is_root, mark_command, mark_wrapper, peer_origin, self_marked,
};
pub use paths::{canonicalize, ensure_home, windows_plain};
pub use peer::{has_ancestor, parent_pid, peer_pid, peer_user};
pub use procs::{Sweeper, pid_record, pid_record_matches, process_identity};
pub use socket::{
    BIND_DIR, SOCKET_PATH_MAX, catch_termination, check_socket_len, connect_socket,
    create_short_socket_dir, hung_up, is_short_socket, keep_little_unsent, prepare_short_dir,
    remove_on_termination, short_socket_dir, socket_path, trusted_socket, wait_for_termination,
    write_paced,
};
pub use sys::{
    barrier_fsync, drive_flushes, flush_batch, fsync_submit, full_fsync, full_fsync_path,
    kill_process_group, lock_exclusive_within, process_alive, submitted_syncs, swap, sync_dir,
    terminate, thread_cpu_time, try_lock_exclusive, unreadable,
};
pub use volume::{VOLUME_MARKER, Volume, beside, check_volume, record_path};
pub use winmount::{WSL_GUIDE, check_home_mount, windows_mount, windows_mount_refusal};

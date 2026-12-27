//! The system's extensions of `std` under one name for both families. On Unix they are exactly the
//! ones of `std`; on Windows, stand-ins with the same names, so that callers only change a `use`.

#[cfg(unix)]
pub use self::unix::*;
#[cfg(windows)]
pub use crate::win::os::*;

#[cfg(unix)]
mod unix {
    pub use std::os::fd::{AsFd, AsRawFd, RawFd};
    pub use std::os::unix::ffi::{OsStrExt, OsStringExt};
    pub use std::os::unix::fs::{
        DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt, PermissionsExt, symlink,
    };
    pub use std::os::unix::net::{UnixListener, UnixStream};
    pub use std::os::unix::process::{CommandExt, ExitStatusExt, parent_id};

    /// The `open` flags callers pass to `custom_flags`.
    pub mod flags {
        pub use libc::{O_DIRECTORY, O_NOFOLLOW, O_NONBLOCK};
    }

    /// A link a person follows to the folder `target`.
    pub fn link_folder(target: &std::path::Path, link: &std::path::Path) -> std::io::Result<()> {
        symlink(target, link)
    }

    /// Takes away a link made by [`link_folder`].
    pub fn unlink_folder(link: &std::path::Path) -> std::io::Result<()> {
        std::fs::remove_file(link)
    }

    /// The target of the link at `path`, as it is kept in a tree.
    pub fn read_link(path: &std::path::Path) -> std::io::Result<std::path::PathBuf> {
        std::fs::read_link(path)
    }

    /// Sets the permission bits of `path`.
    pub fn set_mode(path: &std::path::Path, mode: u32) -> std::io::Result<()> {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
    }

    /// Whether `meta` has exactly the permission bits `mode`.
    pub fn has_mode(meta: &std::fs::Metadata, mode: u32) -> bool {
        meta.permissions().mode() & 0o7777 == mode
    }

    /// The permission bits of `meta`.
    pub fn mode_of(meta: &std::fs::Metadata) -> u32 {
        meta.permissions().mode()
    }
}

//! `lstat` on Windows (see `../meta.rs`).

use std::fs::{File, FileTimes, OpenOptions};
use std::io;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

/// The kind of a filesystem object, as seen without following symlinks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    File,
    Dir,
    Symlink,
    Other,
}

/// What a listing says of a file, without opening it.
///
/// Windows gives no inode (`ino` and `dev` are zero) and no change time: `ctime_ns` holds the time
/// of creation, so a file rewritten in place with its modification time put back is not noticed.
/// There is no executable bit: `executable` is false for a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stat {
    pub kind: FileKind,
    pub size: u64,
    pub mode: u32,
    pub executable: bool,
    pub mtime_ns: i64,
    pub ctime_ns: i64,
    pub ino: u64,
    pub dev: u64,
}

pub fn lstat(path: &Path) -> io::Result<Stat> {
    let m = std::fs::symlink_metadata(path)?;
    let ft = m.file_type();
    let kind = if ft.is_symlink() {
        FileKind::Symlink
    } else if ft.is_dir() {
        FileKind::Dir
    } else if ft.is_file() {
        FileKind::File
    } else {
        FileKind::Other
    };
    // A link's size on Unix is the length of its target.
    let size = match kind {
        FileKind::Symlink => std::fs::read_link(path)?.as_os_str().len() as u64,
        FileKind::Dir => 0,
        _ => m.len(),
    };
    Ok(Stat {
        kind,
        size,
        mode: crate::os::mode_of(&m),
        executable: false,
        mtime_ns: crate::win::os::unix_ns(m.last_write_time()),
        ctime_ns: crate::win::os::unix_ns(m.creation_time()),
        ino: 0,
        dev: 0,
    })
}

/// Sets the modification and access time of `path`, of the link itself for a link.
pub fn set_mtime_ns(path: &Path, mtime_ns: i64) -> io::Result<()> {
    /// `FILE_WRITE_ATTRIBUTES`; `FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT`.
    const WRITE_ATTRIBUTES: u32 = 0x100;
    const FLAGS: u32 = 0x0200_0000 | 0x0020_0000;
    let span = Duration::from_nanos(mtime_ns.unsigned_abs());
    let when = if mtime_ns < 0 {
        UNIX_EPOCH - span
    } else {
        UNIX_EPOCH + span
    };
    let file: File = OpenOptions::new()
        .access_mode(WRITE_ATTRIBUTES)
        .custom_flags(FLAGS)
        .open(path)?;
    file.set_times(FileTimes::new().set_accessed(when).set_modified(when))
}

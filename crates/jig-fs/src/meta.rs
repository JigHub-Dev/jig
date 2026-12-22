use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;

/// The kind of a filesystem object, as seen without following symlinks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    /// A regular file.
    File,
    /// A directory.
    Dir,
    /// A symbolic link.
    Symlink,
    /// A socket, FIFO or device.
    Other,
}

/// Metadata from `lstat`: never follows a final symlink.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stat {
    /// Kind of object.
    pub kind: FileKind,
    /// Size in bytes (the target length for a symlink).
    pub size: u64,
    /// Permission bits (`st_mode & 0o7777`).
    pub mode: u32,
    /// Whether the owner-execute bit is set.
    pub executable: bool,
    /// Modification time in nanoseconds since the Unix epoch (negative before 1970).
    pub mtime_ns: i64,
    /// Status-change time in nanoseconds since the Unix epoch; unlike the modification time it
    /// cannot be set by a program, so it betrays a file replaced or rewritten with a restored mtime.
    pub ctime_ns: i64,
    /// Inode number.
    pub ino: u64,
    /// Device id.
    pub dev: u64,
}

/// `lstat` on `path`.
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
        debug_assert!(
            ft.is_socket() || ft.is_fifo() || ft.is_block_device() || ft.is_char_device()
        );
        FileKind::Other
    };
    let mode = m.mode();
    Ok(Stat {
        kind,
        size: m.len(),
        mode: mode & 0o7777,
        executable: mode & 0o100 != 0,
        mtime_ns: m
            .mtime()
            .saturating_mul(1_000_000_000)
            .saturating_add(m.mtime_nsec()),
        ctime_ns: m
            .ctime()
            .saturating_mul(1_000_000_000)
            .saturating_add(m.ctime_nsec()),
        ino: m.ino(),
        dev: m.dev(),
    })
}

/// Sets the modification time (and the access time) of `path` with nanosecond precision.
///
/// Does not follow a final symlink: for a symlink it changes the link itself.
pub fn set_mtime_ns(path: &Path, mtime_ns: i64) -> io::Result<()> {
    let c = crate::sys::cstr(path)?;
    let ts = libc::timespec {
        tv_sec: mtime_ns.div_euclid(1_000_000_000) as libc::time_t,
        tv_nsec: mtime_ns.rem_euclid(1_000_000_000) as _,
    };
    let times = [ts, ts];
    // SAFETY: `c` is a NUL-terminated string and `times` points to two valid timespec values;
    // both outlive the call.
    let rc = unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            c.as_ptr(),
            times.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn mtime_round_trips_with_nanoseconds() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("f");
        std::fs::write(&f, "x").unwrap();
        set_mtime_ns(&f, 1_700_000_000_987_654_321).unwrap();
        assert_eq!(lstat(&f).unwrap().mtime_ns, 1_700_000_000_987_654_321);
    }

    #[test]
    fn mtime_before_epoch() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("f");
        std::fs::write(&f, "x").unwrap();
        set_mtime_ns(&f, -1_500_000_000).unwrap();
        assert_eq!(lstat(&f).unwrap().mtime_ns, -1_500_000_000);
    }

    #[test]
    fn lstat_reports_kinds_without_following() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("f");
        std::fs::write(&f, "abc").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755)).unwrap();
        let s = lstat(&f).unwrap();
        assert_eq!(
            (s.kind, s.size, s.mode, s.executable),
            (FileKind::File, 3, 0o755, true)
        );
        let dir = d.path().join("dir");
        std::fs::create_dir(&dir).unwrap();
        assert_eq!(lstat(&dir).unwrap().kind, FileKind::Dir);
        let l = d.path().join("l");
        std::os::unix::fs::symlink(&dir, &l).unwrap();
        assert_eq!(lstat(&l).unwrap().kind, FileKind::Symlink);
        let dangling = d.path().join("dangling");
        std::os::unix::fs::symlink("nowhere", &dangling).unwrap();
        let s = lstat(&dangling).unwrap();
        assert_eq!((s.kind, s.size), (FileKind::Symlink, 7));
        assert_eq!(
            lstat(&d.path().join("none")).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!lstat(&f).unwrap().executable);
    }

    #[test]
    fn set_mtime_on_a_symlink_changes_the_link_only() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("f");
        std::fs::write(&f, "x").unwrap();
        set_mtime_ns(&f, 1_000_000_000_000_000_000).unwrap();
        let l = d.path().join("l");
        std::os::unix::fs::symlink(&f, &l).unwrap();
        set_mtime_ns(&l, 1_100_000_000_000_000_000).unwrap();
        assert_eq!(lstat(&f).unwrap().mtime_ns, 1_000_000_000_000_000_000);
        assert_eq!(lstat(&l).unwrap().mtime_ns, 1_100_000_000_000_000_000);
    }
}

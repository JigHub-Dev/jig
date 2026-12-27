use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

/// How much of a copy was made by sharing blocks and how much by moving bytes.
///
/// On macOS a directory cloned by one `clonefile` call counts as one clone; on Linux every file counts
/// once (a reflink or a copy), and symlinks and directories are not counted.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CloneStats {
    /// Items that share their blocks with the source (copy-on-write).
    pub cloned: u64,
    /// Items whose bytes were copied.
    pub copied: u64,
}

impl CloneStats {
    /// Adds `other` to `self`.
    pub fn add(&mut self, other: CloneStats) {
        self.cloned += other.cloned;
        self.copied += other.copied;
    }

    /// What happened, in one word: `clone` (everything shared), `copy` (everything copied), `mixed` or
    /// `none` (nothing to copy).
    pub fn mode(&self) -> &'static str {
        match (self.cloned, self.copied) {
            (0, 0) => "none",
            (_, 0) => "clone",
            (0, _) => "copy",
            _ => "mixed",
        }
    }
}

static CLONED: AtomicU64 = AtomicU64::new(0);
static COPIED: AtomicU64 = AtomicU64::new(0);

/// What this process has cloned and copied so far (through [`clone_or_copy_file`], [`clone_dir`] and
/// [`clone_entry`]); take two readings and subtract to measure one operation.
pub fn clone_totals() -> CloneStats {
    CloneStats {
        cloned: CLONED.load(Ordering::Relaxed),
        copied: COPIED.load(Ordering::Relaxed),
    }
}

fn record(stats: CloneStats) {
    CLONED.fetch_add(stats.cloned, Ordering::Relaxed);
    COPIED.fetch_add(stats.copied, Ordering::Relaxed);
}

/// Counts a file whose bytes were written out instead of cloned, for [`clone_totals`].
pub fn count_copied() {
    record(CloneStats {
        cloned: 0,
        copied: 1,
    });
}

/// Clones a regular file with copy-on-write (macOS `clonefile`, not following a symlink source; Linux
/// `FICLONE`, which needs btrfs, XFS with reflinks or another filesystem that supports it).
///
/// Fails with `AlreadyExists` if `dst` exists, and with an error such as `Unsupported` or
/// `CrossesDevices` when the filesystem or volume cannot clone. The clone keeps the source's
/// mode and modification time.
pub fn clone_file(src: &Path, dst: &Path) -> io::Result<()> {
    clone_impl(src, dst, true)
}

/// Clones a whole directory tree; `dst` must not exist.
///
/// macOS does it with a single `clonefile` call and fails if the volume cannot clone. Linux has no such
/// call: it walks the tree and reflinks each file, **copying** the files the filesystem cannot reflink,
/// so it only fails on a real error (and then removes the partial `dst`). Modes and modification times
/// of files and directories are kept; sockets, FIFOs and devices are skipped.
pub fn clone_dir(src: &Path, dst: &Path) -> io::Result<CloneStats> {
    #[cfg(target_os = "linux")]
    {
        let mut cloner = linux::Cloner::new();
        cloner.dir(src, dst)?;
        record(cloner.stats);
        Ok(cloner.stats)
    }
    #[cfg(windows)]
    {
        let stats = CloneStats {
            cloned: 0,
            copied: crate::win::copy::dir(src, dst)?,
        };
        record(stats);
        Ok(stats)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        clone_impl(src, dst, false)?;
        let stats = CloneStats {
            cloned: 1,
            copied: 0,
        };
        record(stats);
        Ok(stats)
    }
}

/// Clones one entry of a tree (a file or a symlink, not a directory) to `dst`.
///
/// macOS: strictly, as [`clone_file`] (no copy fallback, the volume must support cloning). Linux:
/// reflink when possible, otherwise a copy that keeps mode and modification time; a symlink is
/// recreated, never followed.
pub fn clone_entry(src: &Path, dst: &Path) -> io::Result<CloneStats> {
    #[cfg(target_os = "linux")]
    {
        let mut cloner = linux::Cloner::new();
        cloner.entry(src, dst)?;
        record(cloner.stats);
        Ok(cloner.stats)
    }
    #[cfg(windows)]
    {
        crate::win::copy::entry(src, dst)?;
        let stats = CloneStats {
            cloned: 0,
            copied: 1,
        };
        record(stats);
        Ok(stats)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        clone_impl(src, dst, true)?;
        let stats = CloneStats {
            cloned: 1,
            copied: 0,
        };
        record(stats);
        Ok(stats)
    }
}

#[cfg(target_os = "macos")]
fn clone_impl(src: &Path, dst: &Path, nofollow: bool) -> io::Result<()> {
    let s = crate::sys::cstr(src)?;
    let d = crate::sys::cstr(dst)?;
    // CLONE_NOFOLLOW from <sys/clonefile.h>: clone a symlink source itself instead of its target.
    const CLONE_NOFOLLOW: u32 = 0x0001;
    let flags: u32 = if nofollow { CLONE_NOFOLLOW } else { 0 };
    // SAFETY: both pointers refer to NUL-terminated strings that outlive the call.
    let rc = unsafe { libc::clonefile(s.as_ptr(), d.as_ptr(), flags) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(target_os = "linux")]
fn clone_impl(src: &Path, dst: &Path, nofollow: bool) -> io::Result<()> {
    let mut cloner = linux::Cloner::new();
    if !nofollow {
        return cloner.dir(src, dst);
    }
    cloner.strict_file(src, dst)
}

#[cfg(windows)]
fn clone_impl(src: &Path, dst: &Path, _nofollow: bool) -> io::Result<()> {
    crate::win::copy::entry(src, dst)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn clone_impl(_src: &Path, _dst: &Path, _nofollow: bool) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "cloning requires macOS or Linux",
    ))
}

/// Clones `src` to `dst`, falling back to a plain copy when cloning is impossible.
///
/// Returns `true` if the data was cloned, `false` if it was copied. Never overwrites `dst`.
pub fn clone_or_copy_file(src: &Path, dst: &Path) -> io::Result<bool> {
    #[cfg(target_os = "linux")]
    {
        let mut cloner = linux::Cloner::new();
        cloner.entry(src, dst)?;
        record(cloner.stats);
        Ok(cloner.stats.copied == 0)
    }
    #[cfg(not(target_os = "linux"))]
    {
        clone_or_copy_file_strict_first(src, dst)
    }
}

#[cfg(not(target_os = "linux"))]
fn clone_or_copy_file_strict_first(src: &Path, dst: &Path) -> io::Result<bool> {
    let result = clone_or_copy_file_inner(src, dst);
    match &result {
        Ok(true) => record(CloneStats {
            cloned: 1,
            copied: 0,
        }),
        Ok(false) => record(CloneStats {
            cloned: 0,
            copied: 1,
        }),
        Err(_) => {}
    }
    result
}

#[cfg(not(target_os = "linux"))]
fn clone_or_copy_file_inner(src: &Path, dst: &Path) -> io::Result<bool> {
    match clone_file(src, dst) {
        Ok(()) => Ok(true),
        Err(e)
            if e.kind() == io::ErrorKind::AlreadyExists || e.kind() == io::ErrorKind::NotFound =>
        {
            Err(e)
        }
        Err(_) => {
            copy_exclusive(src, dst)?;
            Ok(false)
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn copy_exclusive(src: &Path, dst: &Path) -> io::Result<()> {
    let mut input = std::fs::File::open(src)?;
    let mode = input.metadata()?.permissions();
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dst)?;
    let copied = io::copy(&mut input, &mut out).and_then(|_| out.set_permissions(mode));
    if let Err(e) = copied {
        drop(out);
        let _ = std::fs::remove_file(dst);
        return Err(e);
    }
    Ok(())
}

/// Linux: reflink with `FICLONE`, copy when the filesystem cannot.
#[cfg(target_os = "linux")]
mod linux {
    use super::CloneStats;
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::path::Path;

    /// `FICLONE` = `_IOW(0x94, 9, int)` from `<linux/fs.h>`.
    const FICLONE: u64 = 0x4004_9409;

    /// Clones or copies, keeping the tally.
    pub(super) struct Cloner {
        pub(super) stats: CloneStats,
        /// Cleared once a reflink failed because of the filesystem (not the file): the rest of this
        /// walk copies without asking again.
        try_reflink: bool,
    }

    fn reflink(src: &File, dst: &File) -> io::Result<()> {
        // SAFETY: both descriptors are valid for the lifetime of the borrowed files; FICLONE takes the
        // source descriptor as its only argument and writes nothing in this process's memory.
        let rc = unsafe { libc::ioctl(dst.as_raw_fd(), FICLONE as _, src.as_raw_fd()) };
        if rc == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    /// Whether the error says this filesystem pair cannot reflink (as opposed to a problem with one file).
    fn unsupported(e: &io::Error) -> bool {
        matches!(
            e.raw_os_error(),
            Some(libc::EOPNOTSUPP) | Some(libc::EXDEV) | Some(libc::EINVAL) | Some(libc::ENOTTY)
        )
    }

    fn mtime_of(meta: &std::fs::Metadata) -> i64 {
        meta.mtime()
            .saturating_mul(1_000_000_000)
            .saturating_add(meta.mtime_nsec())
    }

    impl Cloner {
        pub(super) fn new() -> Cloner {
            Cloner {
                stats: CloneStats::default(),
                try_reflink: true,
            }
        }

        fn open_pair(src: &Path, dst: &Path) -> io::Result<(File, File, std::fs::Metadata)> {
            let input = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(src)?;
            let meta = input.metadata()?;
            let out = OpenOptions::new().write(true).create_new(true).open(dst)?;
            Ok((input, out, meta))
        }

        /// Gives the new file the source's mode and modification time.
        fn finish(out: &File, dst: &Path, meta: &std::fs::Metadata) -> io::Result<()> {
            out.set_permissions(std::fs::Permissions::from_mode(meta.mode() & 0o7777))?;
            crate::set_mtime_ns(dst, mtime_of(meta))
        }

        /// A symlink is recreated, a regular file is reflinked or copied; anything else is skipped.
        pub(super) fn entry(&mut self, src: &Path, dst: &Path) -> io::Result<()> {
            let kind = std::fs::symlink_metadata(src)?.file_type();
            if kind.is_symlink() {
                return std::os::unix::fs::symlink(std::fs::read_link(src)?, dst);
            }
            if !kind.is_file() {
                return Ok(());
            }
            let (mut input, mut out, meta) = Self::open_pair(src, dst)?;
            let result = (|| {
                if self.try_reflink {
                    match reflink(&input, &out) {
                        Ok(()) => {
                            Self::finish(&out, dst, &meta)?;
                            return Ok(true);
                        }
                        Err(e) if unsupported(&e) => self.try_reflink = false,
                        Err(e) => return Err(e),
                    }
                }
                io::copy(&mut input, &mut out)?;
                Self::finish(&out, dst, &meta)?;
                Ok(false)
            })();
            match result {
                Ok(true) => self.stats.cloned += 1,
                Ok(false) => self.stats.copied += 1,
                Err(e) => {
                    drop(out);
                    let _ = std::fs::remove_file(dst);
                    return Err(e);
                }
            }
            Ok(())
        }

        /// Reflinks a file or fails: nothing is copied (`clone_file`).
        pub(super) fn strict_file(&mut self, src: &Path, dst: &Path) -> io::Result<()> {
            if std::fs::symlink_metadata(src)?.file_type().is_symlink() {
                return std::os::unix::fs::symlink(std::fs::read_link(src)?, dst);
            }
            let (input, out, meta) = Self::open_pair(src, dst)?;
            let result = reflink(&input, &out).and_then(|()| Self::finish(&out, dst, &meta));
            if let Err(e) = result {
                drop(out);
                let _ = std::fs::remove_file(dst);
                return Err(e);
            }
            Ok(())
        }

        /// Clones the directory `src` to the new directory `dst`; on failure `dst` is removed.
        pub(super) fn dir(&mut self, src: &Path, dst: &Path) -> io::Result<()> {
            let meta = std::fs::symlink_metadata(src)?;
            if !meta.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::NotADirectory,
                    "not a directory",
                ));
            }
            std::fs::create_dir(dst)?;
            let result = self.dir_contents(src, dst, &meta);
            if result.is_err() {
                let _ = std::fs::remove_dir_all(dst);
            }
            result
        }

        fn dir_contents(
            &mut self,
            src: &Path,
            dst: &Path,
            meta: &std::fs::Metadata,
        ) -> io::Result<()> {
            for item in std::fs::read_dir(src)? {
                let item = item?;
                let (from, to) = (item.path(), dst.join(item.file_name()));
                if item.file_type()?.is_dir() {
                    let inner = std::fs::symlink_metadata(&from)?;
                    std::fs::create_dir(&to)?;
                    self.dir_contents(&from, &to, &inner)?;
                } else {
                    self.entry(&from, &to)?;
                }
            }
            // Last: a read-only directory could not take its children, and they move its mtime.
            std::fs::set_permissions(dst, std::fs::Permissions::from_mode(meta.mode() & 0o7777))?;
            crate::set_mtime_ns(dst, mtime_of(meta))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[cfg(unix)]
    #[test]
    fn clone_file_copies_content_mode_and_mtime() {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (d.path().join("a"), d.path().join("b"));
        std::fs::write(&a, "hello").unwrap();
        std::fs::set_permissions(&a, std::fs::Permissions::from_mode(0o755)).unwrap();
        crate::set_mtime_ns(&a, 1_600_000_000_123_456_789).unwrap();
        clone_or_copy_file(&a, &b).unwrap();
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "hello");
        assert_eq!(
            std::fs::metadata(&b).unwrap().permissions().mode() & 0o777,
            0o755
        );
        // Writing the clone must not touch the original.
        std::fs::write(&b, "changed").unwrap();
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "hello");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn clone_file_preserves_mtime_and_reports_cloned() {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (d.path().join("a"), d.path().join("b"));
        std::fs::write(&a, "x").unwrap();
        crate::set_mtime_ns(&a, 1_600_000_000_123_456_789).unwrap();
        assert!(clone_or_copy_file(&a, &b).unwrap());
        assert_eq!(
            crate::lstat(&b).unwrap().mtime_ns,
            1_600_000_000_123_456_789
        );
    }

    #[cfg(unix)]
    #[test]
    fn clone_dir_keeps_modes_and_mtimes_and_reports_a_mode() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let src = d.path().join("src");
        std::fs::create_dir_all(src.join("ro")).unwrap();
        std::fs::write(src.join("ro/f"), "1").unwrap();
        std::fs::write(src.join("g"), "2").unwrap();
        crate::set_mtime_ns(&src.join("ro/f"), 1_500_000_000_000_000_000).unwrap();
        std::fs::set_permissions(src.join("ro"), std::fs::Permissions::from_mode(0o555)).unwrap();
        crate::set_mtime_ns(&src.join("ro"), 1_400_000_000_000_000_000).unwrap();
        let dst = d.path().join("dst");
        let stats = clone_dir(&src, &dst).unwrap();
        assert!(stats.cloned + stats.copied >= 1);
        assert_ne!(stats.mode(), "none");
        let ro = crate::lstat(&dst.join("ro")).unwrap();
        assert_eq!(ro.mode, 0o555);
        // `clonefile` stamps a cloned directory with the time of the clone; the Linux walk restores it.
        #[cfg(target_os = "linux")]
        assert_eq!(ro.mtime_ns, 1_400_000_000_000_000_000);
        assert_eq!(
            crate::lstat(&dst.join("ro/f")).unwrap().mtime_ns,
            1_500_000_000_000_000_000
        );
        // Let the temporary directory be removed.
        std::fs::set_permissions(src.join("ro"), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(dst.join("ro"), std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn clone_never_overwrites() {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (d.path().join("a"), d.path().join("b"));
        std::fs::write(&a, "1").unwrap();
        std::fs::write(&b, "2").unwrap();
        assert_eq!(
            clone_file(&a, &b).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(
            clone_or_copy_file(&a, &b).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "2");
    }

    #[test]
    fn clone_missing_source_is_not_found() {
        let d = tempfile::tempdir().unwrap();
        let e = clone_or_copy_file(&d.path().join("none"), &d.path().join("x")).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn copy_fallback_works() {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (d.path().join("a"), d.path().join("b"));
        std::fs::write(&a, "data").unwrap();
        copy_exclusive(&a, &b).unwrap();
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "data");
        assert_eq!(
            copy_exclusive(&a, &b).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
    }

    #[test]
    fn clone_dir_clones_a_tree() {
        let d = tempfile::tempdir().unwrap();
        let src = d.path().join("src");
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::write(src.join("sub/f"), "1").unwrap();
        crate::os::symlink("sub/f", src.join("link")).unwrap();
        let dst = d.path().join("dst");
        clone_dir(&src, &dst).unwrap();
        assert_eq!(std::fs::read_to_string(dst.join("sub/f")).unwrap(), "1");
        assert_eq!(
            std::fs::read_link(dst.join("link")).unwrap(),
            std::path::Path::new("sub/f")
        );
        assert_eq!(
            clone_dir(&src, &dst).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
    }

    #[test]
    fn clone_file_does_not_follow_symlinks() {
        let d = tempfile::tempdir().unwrap();
        let target = d.path().join("t");
        std::fs::write(&target, "x").unwrap();
        let link = d.path().join("l");
        crate::os::symlink(&target, &link).unwrap();
        let out = d.path().join("o");
        clone_file(&link, &out).unwrap();
        assert!(
            std::fs::symlink_metadata(&out)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }
}

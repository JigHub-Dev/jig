//! `lstat` of many entries of one directory, without resolving the directory's path for each.

use std::io;
use std::path::PathBuf;

use crate::{Stat, lstat};

/// A directory held open to `lstat` its entries by name (`fstatat`).
///
/// Its path is resolved once, following what `lstat` of an entry would follow. When the directory
/// cannot be opened (gone, not a directory, no permission to list it, no descriptors left), and on
/// Windows, every question is answered by `lstat` of the whole path.
#[derive(Debug)]
pub struct DirStat {
    dir: PathBuf,
    #[cfg(unix)]
    handle: Option<std::fs::File>,
}

impl DirStat {
    /// Holds `dir`; never fails.
    pub fn open(dir: PathBuf) -> DirStat {
        DirStat {
            #[cfg(unix)]
            handle: open_dir(&dir).ok(),
            dir,
        }
    }

    /// `lstat` of the entry `name` of the directory (one name, no `/`).
    pub fn lstat(&self, name: &str) -> io::Result<Stat> {
        #[cfg(unix)]
        if let Some(handle) = &self.handle {
            return stat_at(handle, name);
        }
        lstat(&self.dir.join(name))
    }
}

#[cfg(unix)]
fn open_dir(dir: &std::path::Path) -> io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    // `O_PATH` needs no permission to read the directory, like `lstat` of an entry.
    #[cfg(target_os = "linux")]
    let flags = libc::O_DIRECTORY | libc::O_PATH;
    #[cfg(not(target_os = "linux"))]
    let flags = libc::O_DIRECTORY;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(dir)
}

// The field types differ between systems.
#[cfg(unix)]
#[allow(clippy::unnecessary_cast, clippy::useless_conversion)]
fn stat_at(dir: &std::fs::File, name: &str) -> io::Result<Stat> {
    use std::os::fd::AsRawFd;

    use crate::FileKind;

    let name = crate::sys::cstr(std::path::Path::new(name))?;
    let mut raw = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `dir` keeps the descriptor open, `name` is a NUL-terminated string and `raw` is
    // room for one `stat`; all outlive the call.
    let rc = unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            raw.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call succeeded, so it filled the whole structure.
    let st = unsafe { raw.assume_init() };
    let kind = match st.st_mode & libc::S_IFMT {
        libc::S_IFLNK => FileKind::Symlink,
        libc::S_IFDIR => FileKind::Dir,
        libc::S_IFREG => FileKind::File,
        _ => FileKind::Other,
    };
    let mode = st.st_mode as u32;
    let ns = |secs: i64, nanos: i64| secs.saturating_mul(1_000_000_000).saturating_add(nanos);
    Ok(Stat {
        kind,
        size: st.st_size as u64,
        mode: mode & 0o7777,
        executable: mode & 0o100 != 0,
        mtime_ns: ns(st.st_mtime as i64, st.st_mtime_nsec as i64),
        ctime_ns: ns(st.st_ctime as i64, st.st_ctime_nsec as i64),
        ino: st.st_ino as u64,
        dev: st.st_dev as u64,
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn same(dir: &std::path::Path, names: &[&str]) {
        let held = DirStat::open(dir.to_path_buf());
        for name in names {
            match (held.lstat(name), lstat(&dir.join(name))) {
                (Ok(a), Ok(b)) => assert_eq!(a, b, "{name}"),
                (Err(a), Err(b)) => assert_eq!(a.kind(), b.kind(), "{name}"),
                (a, b) => panic!("{name}: {a:?} and {b:?}"),
            }
        }
    }

    #[test]
    fn entries_of_a_held_directory_look_as_lstat_of_their_paths() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        let sub = root.join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("plain"), "abc").unwrap();
        std::fs::write(sub.join("run"), "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(sub.join("run"), std::fs::Permissions::from_mode(0o4755)).unwrap();
        std::fs::create_dir(sub.join("inner")).unwrap();
        symlink("plain", sub.join("link")).unwrap();
        symlink("nowhere", sub.join("dangling")).unwrap();
        crate::set_mtime_ns(&sub.join("plain"), -1_500_000_000).unwrap();
        let names = ["plain", "run", "inner", "link", "dangling", "missing"];
        same(&sub, &names);
        // Through a link in the path, to a directory that is gone and to a file: as `lstat` does.
        symlink("sub", root.join("alias")).unwrap();
        same(&root.join("alias"), &names);
        same(&root.join("gone"), &names);
        same(&sub.join("plain"), &names);
        // Listed by nobody, but its entries can still be looked at.
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o100)).unwrap();
        same(&sub, &names);
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

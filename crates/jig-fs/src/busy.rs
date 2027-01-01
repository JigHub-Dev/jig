//! Renaming and removing where another program may hold the file. On Windows an editor, an indexer
//! or an antivirus that has a file open can make both fail; most let go within moments, so they are
//! tried again for a little over a second. Elsewhere these are the calls of `std`.

use std::io;
use std::path::Path;

/// Why a file cannot be replaced or removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Blocked {
    /// Another program has it open and does not share it.
    Held,
    /// It carries the read-only attribute.
    ReadOnly,
}

#[cfg(windows)]
fn patiently<T>(mut call: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let mut wait = std::time::Duration::from_millis(10);
    loop {
        match call() {
            // ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION
            Err(e)
                if matches!(e.raw_os_error(), Some(5 | 32 | 33))
                    && wait < std::time::Duration::from_secs(1) =>
            {
                std::thread::sleep(wait);
                wait *= 2;
            }
            done => return done,
        }
    }
}

#[cfg(not(windows))]
fn patiently<T>(mut call: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    call()
}

/// `std::fs::rename`.
pub fn rename(from: impl AsRef<Path>, to: impl AsRef<Path>) -> io::Result<()> {
    patiently(|| std::fs::rename(&from, &to))
}

/// `std::fs::remove_file`.
pub fn remove_file(path: impl AsRef<Path>) -> io::Result<()> {
    patiently(|| std::fs::remove_file(&path))
}

/// Whether the file at `path` could be replaced or removed now, asked before a set of files is
/// written so that none is when one cannot. `None` where nothing is in the way, when there is no
/// file there, and always outside Windows.
#[cfg(windows)]
pub fn blocked(path: &Path) -> io::Result<Option<Blocked>> {
    use std::os::windows::fs::OpenOptionsExt;
    const DELETE: u32 = 0x0001_0000;
    const SHARE_ALL: u32 = 0x1 | 0x2 | 0x4;
    /// `FILE_FLAG_OPEN_REPARSE_POINT`: a link is asked about itself.
    const NOFOLLOW: u32 = 0x0020_0000;
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() && meta.permissions().readonly() => {
            return Ok(Some(Blocked::ReadOnly));
        }
        Ok(meta) if meta.is_dir() => return Ok(None),
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    }
    let opened = patiently(|| {
        std::fs::OpenOptions::new()
            .access_mode(DELETE)
            .share_mode(SHARE_ALL)
            .custom_flags(NOFOLLOW)
            .open(path)
    });
    match opened {
        Ok(_) => Ok(None),
        Err(e) if matches!(e.raw_os_error(), Some(5 | 32 | 33)) => Ok(Some(Blocked::Held)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(not(windows))]
pub fn blocked(_path: &Path) -> io::Result<Option<Blocked>> {
    Ok(None)
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::os::windows::fs::OpenOptionsExt;

    #[test]
    fn a_held_file_is_told_and_one_let_go_in_time_is_replaced() {
        let d = tempfile::tempdir().unwrap();
        let (from, to) = (d.path().join("new"), d.path().join("old"));
        std::fs::write(&from, "new").unwrap();
        std::fs::write(&to, "old").unwrap();
        // Shared for reading only, as many programs open what they show.
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0x1)
            .open(&to)
            .unwrap();
        assert_eq!(blocked(&to).unwrap(), Some(Blocked::Held));
        let letting_go = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(100));
            drop(held);
        });
        rename(&from, &to).unwrap();
        letting_go.join().unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), b"new");
        assert_eq!(blocked(&to).unwrap(), None);
    }
}

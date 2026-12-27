//! Copies on Windows. `CopyFileExW` keeps the times and, on a ReFS volume of a recent Windows,
//! shares the blocks by itself; elsewhere (NTFS) it copies.

use std::io;
use std::path::Path;

use windows_sys::Win32::Storage::FileSystem::{
    COPY_FILE_COPY_SYMLINK, COPY_FILE_FAIL_IF_EXISTS, CopyFileExW,
};

/// Copies one file or link to `dst`, which must not exist.
pub(crate) fn entry(src: &Path, dst: &Path) -> io::Result<()> {
    let (from, to) = (super::wide(src), super::wide(dst));
    // SAFETY: two NUL-terminated strings that live through the call, and no callback.
    let ok = unsafe {
        CopyFileExW(
            from.as_ptr(),
            to.as_ptr(),
            None,
            std::ptr::null(),
            std::ptr::null_mut(),
            COPY_FILE_FAIL_IF_EXISTS | COPY_FILE_COPY_SYMLINK,
        )
    };
    if ok != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Copies the folder `src` to the new folder `dst`, returning how many files; on failure `dst` is
/// removed.
pub(crate) fn dir(src: &Path, dst: &Path) -> io::Result<u64> {
    std::fs::create_dir(dst)?;
    let copied = contents(src, dst);
    if copied.is_err() {
        let _ = std::fs::remove_dir_all(dst);
    }
    copied
}

fn contents(src: &Path, dst: &Path) -> io::Result<u64> {
    let mut files = 0;
    for item in std::fs::read_dir(src)? {
        let item = item?;
        let (from, to) = (item.path(), dst.join(item.file_name()));
        if item.file_type()?.is_dir() {
            std::fs::create_dir(&to)?;
            files += contents(&from, &to)?;
        } else {
            entry(&from, &to)?;
            files += 1;
        }
    }
    Ok(files)
}

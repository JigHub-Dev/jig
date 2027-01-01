//! Windows versions of the modules of this crate that are written for Unix, with the same API.

pub(crate) mod copy;
pub(crate) mod os;
pub(crate) mod roots;

/// A path as NUL-terminated UTF-16.
pub(crate) fn wide(path: &std::path::Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain([0]).collect()
}

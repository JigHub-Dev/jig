//! What differs in paths between Unix and Windows.

use std::io;
use std::path::{Path, PathBuf};

/// `std::fs::canonicalize`, without the `\\?\` prefix Windows gives its answer: under it `/` does
/// not separate, and no other program says a path that way.
pub fn canonicalize(path: impl AsRef<Path>) -> io::Result<PathBuf> {
    let real = std::fs::canonicalize(path)?;
    if cfg!(windows)
        && let Some(plain) = real.to_str().and_then(windows_plain)
    {
        return Ok(plain.into());
    }
    Ok(real)
}

/// The everyday form of a verbatim path, `None` when it has none (or needs none).
pub fn windows_plain(path: &str) -> Option<String> {
    let rest = path.strip_prefix(r"\\?\")?;
    // Past `MAX_PATH` only the verbatim form opens without the long path setting.
    if rest.len() >= 260 {
        return None;
    }
    if let Some(share) = rest.strip_prefix(r"UNC\") {
        return Some(format!(r"\\{share}"));
    }
    let mut chars = rest.chars();
    let drive = chars.next()?.is_ascii_alphabetic() && chars.next() == Some(':');
    drive.then(|| rest.to_string())
}

/// Windows sets `USERPROFILE`, not `HOME`, which is what jig reads. Call it first thing in `main`,
/// before any thread. Elsewhere it does nothing.
pub fn ensure_home() {
    #[cfg(windows)]
    if std::env::var_os("HOME").is_none_or(|h| h.is_empty())
        && let Some(profile) = std::env::var_os("USERPROFILE")
    {
        // SAFETY: no other thread exists yet.
        unsafe { std::env::set_var("HOME", profile) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_verbatim_prefix_goes_only_where_there_is_an_everyday_form() {
        assert_eq!(
            windows_plain(r"\\?\C:\Users\a b\x").as_deref(),
            Some(r"C:\Users\a b\x")
        );
        assert_eq!(
            windows_plain(r"\\?\UNC\srv\share\x").as_deref(),
            Some(r"\\srv\share\x")
        );
        assert_eq!(windows_plain(r"\\?\Volume{1234}\x"), None);
        assert_eq!(windows_plain(r"C:\x"), None);
        assert_eq!(windows_plain("/home/a"), None);
        let long = format!(r"\\?\C:\{}", "a".repeat(300));
        assert_eq!(windows_plain(&long), None);
    }
}

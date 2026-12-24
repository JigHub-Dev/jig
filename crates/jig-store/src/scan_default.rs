//! The brakes of a project whose `jig.toml` has no `[scan]` rules (jig 309). It lives in a file of its
//! own, `scan_default.json` in the project's directory. A project without it, or with one that cannot
//! be read, keeps the brakes every project had before `[scan]` existed.

use std::path::Path;

use jig_types::ScanDefault;
use serde_json::{Value, json};

use crate::Result;

/// The file of a project that holds the value.
pub const SCAN_DEFAULT_FILE: &str = "scan_default.json";

/// What the file of the project says; [`ScanDefault::Today`] when it does not say `none`.
pub fn read_scan_default(project_dir: &Path) -> ScanDefault {
    let said = std::fs::read(project_dir.join(SCAN_DEFAULT_FILE))
        .ok()
        .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok());
    match said {
        Some(v) if v["default"] == ScanDefault::None.as_str() => ScanDefault::None,
        _ => ScanDefault::Today,
    }
}

/// Writes the value, atomically and durably.
pub fn write_scan_default(project_dir: &Path, default: ScanDefault) -> Result<()> {
    jig_fs::write_atomic(
        &project_dir.join(SCAN_DEFAULT_FILE),
        &serde_json::to_vec_pretty(&json!({"default": default.as_str()}))?,
        jig_fs::WriteOptions {
            mode: 0o600,
            durable: true,
        },
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_readable_none_takes_the_brakes_off() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_scan_default(dir.path()), ScanDefault::Today);
        for default in [ScanDefault::None, ScanDefault::Today] {
            write_scan_default(dir.path(), default).unwrap();
            assert_eq!(read_scan_default(dir.path()), default);
        }
        for text in ["", "{", "\"none\"", r#"{"default":"NONE"}"#] {
            std::fs::write(dir.path().join(SCAN_DEFAULT_FILE), text).unwrap();
            assert_eq!(read_scan_default(dir.path()), ScanDefault::Today, "{text}");
        }
    }
}

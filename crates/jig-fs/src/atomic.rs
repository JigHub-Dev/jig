use std::fs::OpenOptions;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// Options for [`write_atomic`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteOptions {
    /// Permission bits of the new file.
    pub mode: u32,
    /// Flush the file and its directory to stable storage before returning.
    pub durable: bool,
}

impl Default for WriteOptions {
    fn default() -> Self {
        WriteOptions {
            mode: 0o644,
            durable: false,
        }
    }
}

/// Writes `data` to `path` atomically: a temporary file in the same directory, then `rename`.
///
/// Readers see either the old file or the new one, never a partial write. The temporary file is
/// removed if anything fails. With `durable`, the data and the rename survive a power cut (one
/// `fsync` of the file, then one `F_FULLFSYNC` of the directory: a single drive flush).
pub fn write_atomic(path: &Path, data: &[u8], opts: WriteOptions) -> io::Result<()> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no file name"))?;
    let mut tmp_name = std::ffi::OsString::from(".");
    tmp_name.push(name);
    tmp_name.push(format!(
        ".tmp.{}.{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let tmp = dir.join(tmp_name);

    let result = (|| {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(opts.mode)
            .open(&tmp)?;
        f.write_all(data)?;
        if opts.durable {
            // Submitted now; the single drive flush below covers it together with the rename.
            crate::fsync_submit(&f)?;
        }
        std::fs::rename(&tmp, path)?;
        if opts.durable {
            crate::sync_dir(dir)?;
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn creates_and_replaces() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("f.json");
        write_atomic(&p, b"one", WriteOptions::default()).unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"one");
        write_atomic(
            &p,
            b"two",
            WriteOptions {
                durable: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"two");
    }

    #[test]
    fn leaves_no_temporary_files() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("f");
        for i in 0..20 {
            write_atomic(&p, format!("{i}").as_bytes(), WriteOptions::default()).unwrap();
        }
        let names: Vec<_> = std::fs::read_dir(d.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, [std::ffi::OsString::from("f")]);
    }

    #[test]
    fn applies_the_mode() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("secret");
        write_atomic(
            &p,
            b"x",
            WriteOptions {
                mode: 0o600,
                durable: false,
            },
        )
        .unwrap();
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn failure_cleans_up() {
        let d = tempfile::tempdir().unwrap();
        // The target is a non-empty directory, so the final rename fails.
        let p = d.path().join("dir");
        std::fs::create_dir(&p).unwrap();
        std::fs::write(p.join("x"), "1").unwrap();
        assert!(write_atomic(&p, b"x", WriteOptions::default()).is_err());
        let names: Vec<_> = std::fs::read_dir(d.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, [std::ffi::OsString::from("dir")]);
    }

    #[test]
    fn missing_directory_is_an_error() {
        let d = tempfile::tempdir().unwrap();
        assert!(write_atomic(&d.path().join("no/f"), b"x", WriteOptions::default()).is_err());
    }

    #[test]
    fn concurrent_writers_never_expose_partial_data() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("f");
        write_atomic(&p, &[b'a'; 4096], WriteOptions::default()).unwrap();
        std::thread::scope(|s| {
            for c in *b"bc" {
                let p = &p;
                s.spawn(move || {
                    for _ in 0..50 {
                        write_atomic(p, &[c; 4096], WriteOptions::default()).unwrap();
                    }
                });
            }
            s.spawn(|| {
                for _ in 0..200 {
                    let v = std::fs::read(&p).unwrap();
                    assert_eq!(v.len(), 4096);
                    assert!(v.iter().all(|&b| b == v[0]));
                }
            });
        });
    }
}

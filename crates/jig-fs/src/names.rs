//! Whether what was asked for on disk is what the disk holds: a filesystem that folds names opens or
//! overwrites an entry stored under another one without saying so.

// lang:file

use jig_types::tr;
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use unicode_normalization::UnicodeNormalization;

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

/// The directory listings looked at, so that each is read once unless a name turns up later.
#[derive(Default)]
pub struct Names {
    listed: HashMap<PathBuf, HashSet<String>>,
    /// Directories already found under their own name, when this value remembers them.
    dirs: Option<HashSet<PathBuf>>,
}

impl Names {
    /// For one pass that neither removes nor replaces a directory it has looked at (writing files):
    /// each directory is looked at once, and a name already listed is not asked of the disk again.
    pub fn once_per_dir() -> Names {
        Names {
            dirs: Some(HashSet::new()),
            ..Names::default()
        }
    }

    /// The first prefix of the `/`-separated `rel` under `root` that resolves to an entry listed
    /// under another name (NFC and NFD of one name count as the same). Missing entries are fine.
    pub fn aliased(&mut self, root: &Path, rel: &str) -> io::Result<Option<String>> {
        let mut dir = root.to_path_buf();
        let mut end = 0;
        for part in rel.split('/') {
            end += part.len() + usize::from(end > 0);
            let at = dir.join(part);
            let last = end == rel.len();
            if let Some(dirs) = &self.dirs {
                if !last && dirs.contains(&at) {
                    dir = at;
                    continue;
                }
                let wanted: String = part.nfc().collect();
                if last && self.listed.get(&dir).is_some_and(|l| l.contains(&wanted)) {
                    return Ok(None);
                }
            }
            let meta = match std::fs::symlink_metadata(&at) {
                Ok(meta) => meta,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) =>
                {
                    return Ok(None);
                }
                Err(e) => return Err(e),
            };
            if !self.lists(&dir, part)? {
                return Ok(Some(rel[..end].to_string()));
            }
            // Nothing is looked for through a link or a file (a link to itself would loop).
            if !meta.is_dir() {
                return Ok(None);
            }
            if let Some(dirs) = &mut self.dirs {
                dirs.insert(at.clone());
            }
            dir = at;
        }
        Ok(None)
    }

    /// Fails with `AlreadyExists` when [`Names::aliased`] finds something.
    pub fn check(&mut self, root: &Path, rel: &str) -> io::Result<()> {
        match self.aliased(root, rel)? {
            None => Ok(()),
            Some(prefix) => Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                tr!(es: "{prefix:?}: el disco lo toma por {}, ya guardada con otro nombre", en: "{prefix:?}: the disk takes it for {}, already stored under another name",
                    stored_as(&root.join(&prefix))
                ),
            )),
        }
    }

    fn lists(&mut self, dir: &Path, name: &str) -> io::Result<bool> {
        let wanted: String = name.nfc().collect();
        if self.listed.get(dir).is_some_and(|l| l.contains(&wanted)) {
            return Ok(true);
        }
        let mut list = HashSet::new();
        for entry in std::fs::read_dir(dir)? {
            if let Some(n) = entry?.file_name().to_str() {
                list.insert(n.nfc().collect::<String>());
            }
        }
        let found = list.contains(&wanted);
        self.listed.insert(dir.to_path_buf(), list);
        Ok(found)
    }
}

/// The name, as listed, of the entry `at` resolves to: the one that differs in letter case only,
/// as this disk folds nothing else.
#[cfg(windows)]
fn stored_as(at: &Path) -> String {
    let wanted = at.file_name().map(|n| n.to_string_lossy().to_lowercase());
    let found = at
        .parent()
        .and_then(|dir| std::fs::read_dir(dir).ok())
        .and_then(|entries| {
            entries
                .flatten()
                .find(|e| Some(e.file_name().to_string_lossy().to_lowercase()) == wanted)
        });
    found.map_or_else(
        || tr!(es: "otra entrada", en: "another entry"),
        |e| format!("{:?}", e.file_name()),
    )
}

/// The name, as listed, of the entry `at` resolves to.
#[cfg(unix)]
fn stored_as(at: &Path) -> String {
    let found = std::fs::symlink_metadata(at).ok().and_then(|wanted| {
        let entries = std::fs::read_dir(at.parent()?).ok()?;
        entries.flatten().find(|e| {
            e.metadata()
                .is_ok_and(|m| m.ino() == wanted.ino() && m.dev() == wanted.dev())
        })
    });
    found.map_or_else(
        || tr!(es: "otra entrada", en: "another entry"),
        |e| format!("{:?}", e.file_name()),
    )
}

/// The first of `pairs` of relative paths that the disk holding `dir` takes for one, tried in a
/// scratch directory inside `dir`. Asked before writing a tree that holds such a pair.
pub fn merged_by_disk<'a>(
    dir: &Path,
    pairs: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> io::Result<Option<(&'a str, &'a str)>> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    for (a, b) in pairs {
        // The name of a temporary file, so that a scan never takes a leftover for a file.
        let probe = dir.join(format!(
            ".names.jig-tmp.{}.{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let merged =
            std::fs::create_dir_all(probe.join(a)).map(|()| probe.join(b).symlink_metadata());
        let _ = std::fs::remove_dir_all(&probe);
        if merged?.is_ok() {
            return Ok(Some((a, b)));
        }
    }
    Ok(None)
}

/// Whether the disk holding `dir` takes two letter cases of a name for one, tried with a file of
/// its own: it depends on the volume or the directory, not on the system. NFC and NFD are not tried:
/// the names in a tree are all NFC, so two of its spellings never differ only in that.
pub fn folds_names(dir: &Path) -> io::Result<bool> {
    let id = std::process::id();
    // The name of a temporary file of `apply`: a leftover is never taken for a file.
    let probe = dir.join(format!(".a.jig-tmp.{id}.0"));
    std::fs::write(&probe, "")?;
    let folds = dir
        .join(format!(".A.jig-tmp.{id}.0"))
        .symlink_metadata()
        .is_ok();
    std::fs::remove_file(&probe)?;
    Ok(folds)
}

/// The check after writing: every path of `written` is listed under its own name, so none went into
/// an entry that was there, another of `written` included.
pub fn verify_names<'a>(root: &Path, written: impl IntoIterator<Item = &'a str>) -> io::Result<()> {
    let mut names = Names::once_per_dir();
    for rel in written {
        names.check(root, rel)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_names_are_fine_and_other_spellings_are_not_taken_for_them() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir(root.join("Dir")).unwrap();
        std::fs::write(root.join("Dir/e\u{301}"), "x").unwrap();
        let mut names = Names::default();
        for ok in ["Dir", "Dir/e\u{301}", "Dir/new", "gone/x", "Dir/e\u{301}/x"] {
            assert_eq!(names.aliased(root, ok).unwrap(), None, "{ok:?}");
        }
        // Only a filesystem that folds names resolves these; there they are refused.
        for (other, at) in [
            ("dir", "dir"),
            ("dir/new", "dir"),
            ("Dir/E\u{301}", "Dir/E\u{301}"),
        ] {
            let folds = root.join(other.split("/new").next().unwrap()).exists();
            let want = folds.then(|| at.to_string());
            assert_eq!(names.aliased(root, other).unwrap(), want, "{other:?}");
        }
        verify_names(root, ["Dir", "Dir/e\u{301}"]).unwrap();
        crate::os::symlink("loop", root.join("loop")).unwrap();
        assert_eq!(names.aliased(root, "loop/a/b").unwrap(), None);
    }
}

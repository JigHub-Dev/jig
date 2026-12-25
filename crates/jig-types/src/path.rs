use std::fmt;
use std::path::{Path, PathBuf};

use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize, Serializer};
use unicode_normalization::UnicodeNormalization;

use crate::error::JigError;
use crate::name::zone_key;

/// Name of the directory jig reserves inside every tree.
const RESERVED_DIR: &str = ".jig";

/// The names one component can stand for on some filesystem: split at `\`, folded by [`zone_key`],
/// cut at an NTFS stream `:` and without trailing dots and spaces.
fn folded_names(component: &str) -> impl Iterator<Item = String> + '_ {
    component.split('\\').map(|part| {
        let folded = zone_key(part);
        let name = folded.split(':').next().unwrap_or_default();
        name.trim_end_matches(['.', ' ']).to_string()
    })
}

/// Whether `name` is the NTFS short name `<stem>~<digits>`.
fn is_short_name(name: &str, stem: &str) -> bool {
    name.strip_prefix(stem)
        .and_then(|rest| rest.strip_prefix('~'))
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Whether one path component names jig's own directory on some filesystem, with the same spellings
/// as [`is_git_dir_name`] (`.JIG`, `.jig.`, `jig~1`...).
pub fn is_jig_dir_name(component: &str) -> bool {
    folded_names(component).any(|name| name == RESERVED_DIR || is_short_name(&name, "jig"))
}

/// Whether one path component names Git's directory on some filesystem: in any letter case, NFC or
/// NFD, with invisible code points, with trailing dots and spaces (Windows drops them), as the NTFS
/// short name `git~1` or stream `.git::$INDEX_ALLOCATION`, or before a `\`.
pub fn is_git_dir_name(component: &str) -> bool {
    folded_names(component).any(|name| name == ".git" || is_short_name(&name, "git"))
}

/// Whether `component` has the shape of the temporary names of a directory rename (`.jr-*`,
/// `.*.jig-rename-*`): no change may bring one in.
pub fn is_rename_temp_name(component: &str) -> bool {
    let key = crate::zone_key(component);
    key.starts_with(".jr-") || (key.starts_with('.') && key.contains(".jig-rename-"))
}

/// A validated project-relative path: `/` separators, NFC, no `.`/`..`, never under `.jig/`.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RelPath(String);

impl RelPath {
    /// Validates `raw` and normalizes it to NFC.
    ///
    /// Rejects empty paths, absolute paths, empty components (`a//b`, trailing `/`), `.` and `..`
    /// components, NUL bytes, and anything under `.jig/` (compared ASCII-case-insensitively).
    pub fn new(raw: &str) -> Result<RelPath, JigError> {
        if raw.is_empty() {
            return Err(JigError::invalid("path is empty"));
        }
        if raw.contains('\0') {
            return Err(JigError::invalid("path contains a NUL byte"));
        }
        if raw.starts_with('/') {
            return Err(JigError::invalid(format!("path is absolute: {raw:?}")));
        }
        // ASCII is already NFC, and nearly every path read from a tree is ASCII.
        let normalized: String = match raw.is_ascii() {
            true => raw.to_string(),
            false => raw.nfc().collect(),
        };
        for component in normalized.split('/') {
            match component {
                "" => {
                    return Err(JigError::invalid(format!(
                        "path has an empty component: {raw:?}"
                    )));
                }
                "." | ".." => {
                    return Err(JigError::invalid(format!(
                        "path has a {component:?} component: {raw:?}"
                    )));
                }
                _ => {}
            }
        }
        let first = normalized.split('/').next().unwrap_or_default();
        if first.eq_ignore_ascii_case(RESERVED_DIR) {
            return Err(JigError::invalid(format!(
                "path is under the reserved {RESERVED_DIR}/ directory: {raw:?}"
            )));
        }
        Ok(RelPath(normalized))
    }

    /// Converts a filesystem path relative to `root` into a `RelPath` (UTF-8 only).
    pub fn from_path(rel: &Path) -> Result<RelPath, JigError> {
        let s = rel
            .to_str()
            .ok_or_else(|| JigError::invalid(format!("path is not valid UTF-8: {rel:?}")))?;
        RelPath::new(s)
    }

    /// The path as a `/`-separated string.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The path components, in order.
    pub fn components(&self) -> impl Iterator<Item = &str> {
        self.0.split('/')
    }

    /// Whether any component names Git's directory (see [`is_git_dir_name`]): such a path never comes
    /// in from a repository or from files sent over, because written to disk it brings its own
    /// configuration and hooks.
    pub fn reaches_git(&self) -> bool {
        self.components().any(is_git_dir_name)
    }

    /// Whether any component is a name jig keeps for a directory it is renaming.
    pub fn reaches_rename_temp(&self) -> bool {
        self.components().any(is_rename_temp_name)
    }

    /// Whether any component, at any depth, names Git's or jig's directory: what files sent over and
    /// repositories may not write. [`RelPath::new`] only refuses a leading `.jig`, because trees
    /// already stored must stay readable.
    pub fn reaches_reserved(&self) -> bool {
        self.components()
            .any(|c| is_git_dir_name(c) || is_jig_dir_name(c) || is_rename_temp_name(c))
    }

    /// The last component.
    pub fn file_name(&self) -> &str {
        self.0.rsplit('/').next().unwrap_or(&self.0)
    }

    /// The parent directory as a `RelPath`, or `None` for a top-level entry.
    pub fn parent(&self) -> Option<RelPath> {
        self.0.rfind('/').map(|i| RelPath(self.0[..i].to_string()))
    }

    /// Whether `self` equals `dir` or lies inside it.
    pub fn starts_with(&self, dir: &RelPath) -> bool {
        self.0 == dir.0 || (self.0.starts_with(&dir.0) && self.0.as_bytes()[dir.0.len()] == b'/')
    }

    /// Joins this path under a filesystem `root`.
    pub fn to_fs_path(&self, root: &Path) -> PathBuf {
        let mut p = root.to_path_buf();
        for c in self.components() {
            p.push(c);
        }
        p
    }
}

impl fmt::Display for RelPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for RelPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RelPath({:?})", self.0)
    }
}

impl AsRef<str> for RelPath {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl std::str::FromStr for RelPath {
    type Err = JigError;
    fn from_str(s: &str) -> Result<RelPath, JigError> {
        RelPath::new(s)
    }
}

impl Serialize for RelPath {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for RelPath {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<RelPath, D::Error> {
        let s = String::deserialize(d)?;
        RelPath::new(&s).map_err(|e| de::Error::custom(e.message))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_ordinary_paths() {
        for ok in [
            "a",
            "a/b/c.txt",
            "dir/.hidden",
            ".env",
            "sp ace/ü.rs",
            "a\\b",
            "..a",
            "a..",
            ".jigx/f",
        ] {
            assert_eq!(
                RelPath::new(ok).unwrap().as_str(),
                ok.nfc().collect::<String>()
            );
        }
    }

    #[test]
    fn rejects_bad_paths() {
        for bad in [
            "", "/", "/abs", "a//b", "a/", "a/./b", "./a", "a/..", "../a", "a/../b", "a\0b",
            ".jig", ".jig/env", ".JIG/x", ".Jig", ".jig/",
        ] {
            let e = RelPath::new(bad).unwrap_err();
            assert_eq!(e.code, crate::ErrorCode::InvalidArgument, "{bad:?}");
        }
    }

    #[test]
    fn every_spelling_of_the_git_directory_is_seen() {
        for name in [
            ".git",
            ".GIT",
            ".Git ",
            ".git.",
            ".git . .",
            ".git\u{200c}",
            "\u{feff}.g\u{200d}it",
            ".gi\u{ad}t",
            "git~1",
            "GIT~12",
            ".git::$INDEX_ALLOCATION",
            ".git\\config",
        ] {
            assert!(is_git_dir_name(name), "{name:?}");
            let path = RelPath::new(&format!("a/{name}/config")).unwrap();
            assert!(path.reaches_git(), "{name:?}");
        }
        for name in [
            ".github",
            ".gitignore",
            "git",
            "a.git",
            "git~",
            "git~x",
            " .git",
        ] {
            assert!(!is_git_dir_name(name), "{name:?}");
        }
    }

    #[test]
    fn normalizes_to_nfc() {
        let decomposed = "e\u{301}.txt";
        let p = RelPath::new(decomposed).unwrap();
        assert_eq!(p.as_str(), "\u{e9}.txt");
        assert_eq!(p, RelPath::new("\u{e9}.txt").unwrap());
    }

    #[test]
    fn every_spelling_of_the_jig_directory_is_seen_at_any_depth() {
        for name in [
            ".jig",
            ".JIG",
            ".Jig.",
            ".jig ",
            ".j\u{200c}ig",
            "jig~1",
            "JIG~12",
            ".jig::$INDEX_ALLOCATION",
            "x\\.jig",
        ] {
            assert!(is_jig_dir_name(name), "{name:?}");
            let path = RelPath::new(&format!("a/{name}/x")).unwrap();
            assert!(path.reaches_reserved(), "{name:?}");
        }
        for name in [
            ".jigignore",
            ".jigx",
            "jig",
            ".jig-tmp.1.2",
            "jig~",
            "jig~a",
        ] {
            assert!(!is_jig_dir_name(name), "{name:?}");
        }
    }

    #[test]
    fn jig_deeper_in_the_tree_is_allowed() {
        assert!(RelPath::new("sub/.jig/x").is_ok());
    }

    #[test]
    fn structure_helpers() {
        let p = RelPath::new("a/b/c.txt").unwrap();
        assert_eq!(p.file_name(), "c.txt");
        assert_eq!(p.parent().unwrap().as_str(), "a/b");
        assert_eq!(RelPath::new("a").unwrap().parent(), None);
        assert_eq!(p.components().collect::<Vec<_>>(), ["a", "b", "c.txt"]);
        assert!(p.starts_with(&RelPath::new("a").unwrap()));
        assert!(p.starts_with(&RelPath::new("a/b").unwrap()));
        assert!(p.starts_with(&p));
        assert!(!p.starts_with(&RelPath::new("a/bc").unwrap()));
        assert!(
            !RelPath::new("ab/c")
                .unwrap()
                .starts_with(&RelPath::new("a").unwrap())
        );
        assert_eq!(p.to_fs_path(Path::new("/r")), PathBuf::from("/r/a/b/c.txt"));
    }

    #[test]
    fn ordering_is_bytewise() {
        let mut v = [
            RelPath::new("b").unwrap(),
            RelPath::new("a/z").unwrap(),
            RelPath::new("a").unwrap(),
        ];
        v.sort();
        let s: Vec<_> = v.iter().map(RelPath::as_str).collect();
        assert_eq!(s, ["a", "a/z", "b"]);
    }

    #[test]
    fn serde_validates_on_input() {
        let p = RelPath::new("x/y").unwrap();
        let s = serde_json::to_string(&p).unwrap();
        assert_eq!(s, "\"x/y\"");
        assert_eq!(serde_json::from_str::<RelPath>(&s).unwrap(), p);
        assert!(serde_json::from_str::<RelPath>("\"../x\"").is_err());
    }

    #[test]
    fn from_path_works() {
        assert_eq!(
            RelPath::from_path(Path::new("a/b")).unwrap().as_str(),
            "a/b"
        );
        assert!(RelPath::from_path(Path::new("/a")).is_err());
    }
}

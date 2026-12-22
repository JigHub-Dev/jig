//! The batch folder between runs (review RA2 and RA8).
//!
//! `apply` only touches what the scan sees, so a file the folder's rules ignore (a build output, a
//! generated file, a stray `.env`) survives from one run to the next: a candidate could leave
//! something that makes the next candidate's `check` pass or fail. Before every run the folder is
//! therefore cleaned of everything the target tree does not hold, except the *environment*: the
//! untracked directories and files the folder had when it was first used (what the template brought:
//! `node_modules`, toolchain caches), the template's excluded paths (`target`) and the paths of
//! `[batch] keep`. Those are the legitimate build caches, kept warm on purpose; the price is that a
//! candidate can still poison them (cargo and the package managers key their caches by content and
//! fingerprints, so a poisoned entry is rebuilt, not trusted, in the usual case).

use std::io;
use std::path::{Path, PathBuf};

use jig_types::{EntryKind, Manifest, RelPath};

/// An untracked entry of the folder: a file, or a directory with nothing tracked under it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Stray {
    /// Path relative to the folder root.
    pub path: String,
    /// A whole directory (nothing of `tree` lies under it).
    pub dir: bool,
}

/// File that remembers the environment entries of the batch folder.
fn keep_file(root: &Path) -> PathBuf {
    root.join(".jig").join("batch-keep")
}

/// Whether some path of `tree` lies under the directory `dir` (relative, no trailing slash).
fn has_tracked(tree: &Manifest, dir: &str) -> bool {
    let Ok(start) = RelPath::new(dir) else {
        return false;
    };
    // Keys under `dir/` sort right after `dir` and before `dir0` ('0' follows '/').
    let upper = format!("{dir}0");
    tree.entries
        .range(start..)
        .take_while(|(k, _)| k.as_str() < upper.as_str())
        .any(|(k, _)| {
            k.as_str()
                .strip_prefix(dir)
                .is_some_and(|r| r.starts_with('/'))
        })
}

/// Whether `tree` holds `path` as a directory of its own (an empty one).
fn is_dir_entry(tree: &Manifest, path: &str) -> bool {
    RelPath::new(path)
        .ok()
        .and_then(|p| tree.get(&p))
        .is_some_and(|e| matches!(e.kind, EntryKind::Dir))
}

fn walk(dir: &Path, rel: &str, tree: &Manifest, out: &mut Vec<Stray>) -> io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if rel.is_empty() && name == ".jig" {
            continue;
        }
        let path = if rel.is_empty() {
            name
        } else {
            format!("{rel}/{name}")
        };
        if entry.file_type()?.is_dir() {
            // An empty directory of the tree has its own entry and nothing under it: it is tracked.
            if has_tracked(tree, &path) || is_dir_entry(tree, &path) {
                walk(&entry.path(), &path, tree, out)?;
            } else {
                out.push(Stray { path, dir: true });
            }
        } else {
            let tracked = RelPath::new(&path)
                .ok()
                .is_some_and(|p| tree.get(&p).is_some());
            if !tracked {
                out.push(Stray { path, dir: false });
            }
        }
    }
    Ok(())
}

/// What the folder at `root` holds that `tree` does not.
pub(crate) fn strays(root: &Path, tree: &Manifest) -> io::Result<Vec<Stray>> {
    let mut out = Vec::new();
    walk(root, "", tree, &mut out)?;
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

/// The entries of the batch folder that outlive a run: the environment recorded at first use plus
/// the configured paths.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Keep(Vec<String>);

impl Keep {
    /// Loads the record of the folder at `root`; when there is none (first use) the untracked
    /// entries present now, against `tree`, are recorded as the environment. `extra` are the
    /// configured paths (`template_exclude` and `[batch] keep`).
    pub(crate) fn open(root: &Path, tree: &Manifest, extra: &[RelPath]) -> io::Result<Keep> {
        let mut keep: Vec<String> = extra.iter().map(|p| p.as_str().to_string()).collect();
        let record = keep_file(root);
        match std::fs::read_to_string(&record) {
            Ok(text) => keep.extend(text.lines().filter(|l| !l.is_empty()).map(String::from)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let found = strays(root, tree)?;
                let mut text = String::new();
                for s in &found {
                    text.push_str(&s.path);
                    text.push('\n');
                }
                if let Some(dir) = record.parent() {
                    std::fs::create_dir_all(dir)?;
                }
                std::fs::write(&record, text)?;
                keep.extend(found.into_iter().map(|s| s.path));
            }
            Err(e) => return Err(e),
        }
        Ok(Keep(keep))
    }

    /// Whether `path` is one of the kept entries or lies under one.
    pub(crate) fn covers(&self, path: &str) -> bool {
        self.0.iter().any(|k| {
            path == k
                || path
                    .strip_prefix(k.as_str())
                    .is_some_and(|r| r.starts_with('/'))
        })
    }

    /// Whether a kept entry lies at or under `path` (a directory that must not be deleted).
    fn holds_kept(&self, path: &str) -> bool {
        self.0
            .iter()
            .any(|k| k == path || k.strip_prefix(path).is_some_and(|r| r.starts_with('/')))
    }
}

/// Deletes the untracked entries of the folder that are not part of its environment; returns the
/// paths removed.
pub(crate) fn purge(root: &Path, tree: &Manifest, keep: &Keep) -> io::Result<Vec<String>> {
    let mut removed = Vec::new();
    for s in strays(root, tree)? {
        if keep.covers(&s.path) || keep.holds_kept(&s.path) {
            continue;
        }
        let target = root.join(&s.path);
        let done = if s.dir {
            std::fs::remove_dir_all(&target)
        } else {
            std::fs::remove_file(&target)
        };
        match done {
            Ok(()) => removed.push(s.path),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use jig_types::{Entry, Hash};

    fn tree(paths: &[&str]) -> Manifest {
        let mut m = Manifest::new();
        for p in paths {
            m.entries.insert(
                RelPath::new(p).unwrap(),
                Entry {
                    mode: None,
                    kind: EntryKind::File { executable: false },
                    hash: Hash([1; 32]),
                    size: 1,
                },
            );
        }
        m
    }

    fn touch(root: &Path, rel: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, "x").unwrap();
    }

    #[test]
    fn strays_are_untracked_files_and_untracked_directories() {
        let d = tempfile::tempdir().unwrap();
        for f in [
            "src/a.rs",
            "src/gen.rs",
            "target/debug/x",
            "web/node_modules/m/i.js",
            "web/b.ts",
            ".env",
            ".jig/env",
        ] {
            touch(d.path(), f);
        }
        let found = strays(d.path(), &tree(&["src/a.rs", "web/b.ts"])).unwrap();
        let list: Vec<(&str, bool)> = found.iter().map(|s| (s.path.as_str(), s.dir)).collect();
        assert_eq!(
            list,
            [
                (".env", false),
                ("src/gen.rs", false),
                ("target", true),
                ("web/node_modules", true)
            ]
        );
    }

    #[test]
    fn the_first_use_records_the_environment_then_a_purge_removes_what_a_run_left() {
        let d = tempfile::tempdir().unwrap();
        let t = tree(&["src/a.rs"]);
        for f in ["src/a.rs", "node_modules/m/i.js", ".ignore"] {
            touch(d.path(), f);
        }
        let extra = [RelPath::new("target").unwrap()];
        // First use: the entries present are the environment.
        let keep = Keep::open(d.path(), &t, &extra).unwrap();
        assert!(
            keep.covers("node_modules/m/i.js") && keep.covers(".ignore") && keep.covers("target/x")
        );
        assert!(purge(d.path(), &t, &keep).unwrap().is_empty());
        // A candidate leaves an ignored output and fills the cache.
        for f in [
            "src/gen.rs",
            "dist/out.js",
            "target/debug/lib",
            "node_modules/m/new.js",
        ] {
            touch(d.path(), f);
        }
        // The record survives: opened again it is the same and what the run left goes.
        let keep = Keep::open(d.path(), &t, &extra).unwrap();
        assert_eq!(purge(d.path(), &t, &keep).unwrap(), ["dist", "src/gen.rs"]);
        assert!(d.path().join("target/debug/lib").exists());
        assert!(d.path().join("node_modules/m/new.js").exists());
        assert!(d.path().join(".ignore").exists());
        assert!(!d.path().join("src/gen.rs").exists());
        assert!(d.path().join("src/a.rs").exists());
    }

    #[test]
    fn an_empty_directory_of_the_tree_survives_the_purge_but_not_what_is_left_in_it() {
        let d = tempfile::tempdir().unwrap();
        let mut t = tree(&["a"]);
        t.entries.insert(
            RelPath::new("deploy/helm").unwrap(),
            Entry {
                mode: None,
                kind: EntryKind::Dir,
                hash: Hash([0; 32]),
                size: 0,
            },
        );
        touch(d.path(), "a");
        std::fs::create_dir_all(d.path().join("deploy/helm")).unwrap();
        let keep = Keep::open(d.path(), &t, &[]).unwrap();
        assert!(purge(d.path(), &t, &keep).unwrap().is_empty());
        assert!(d.path().join("deploy/helm").is_dir());
        touch(d.path(), "deploy/helm/left.txt");
        assert_eq!(
            purge(d.path(), &t, &keep).unwrap(),
            ["deploy/helm/left.txt"]
        );
        assert!(d.path().join("deploy/helm").is_dir());
    }

    #[test]
    fn a_kept_path_inside_an_untracked_directory_keeps_the_directory() {
        let d = tempfile::tempdir().unwrap();
        let t = tree(&["a"]);
        touch(d.path(), "a");
        Keep::open(d.path(), &t, &[]).unwrap();
        touch(d.path(), "build/cache/x");
        let keep = Keep::open(d.path(), &t, &[RelPath::new("build/cache").unwrap()]).unwrap();
        assert!(purge(d.path(), &t, &keep).unwrap().is_empty());
    }
}

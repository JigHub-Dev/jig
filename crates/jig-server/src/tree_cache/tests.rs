use std::collections::BTreeMap;
use std::path::Path;

use jig_scan::{ApplyOptions, StatCache, apply_with, scan};
use jig_types::{Entry, EntryKind, Manifest, RelPath};

use super::*;

struct Setup {
    home: tempfile::TempDir,
    store: Store,
    trees: TreeCache,
}

fn setup() -> Setup {
    let home = tempfile::tempdir().unwrap();
    let store = Store::create(home.path(), "p").unwrap();
    Setup {
        home,
        store,
        trees: TreeCache::default(),
    }
}

impl Setup {
    fn entry(&self, kind: EntryKind, content: &str) -> Entry {
        Entry {
            mode: None,
            kind,
            hash: self.store.put_bytes(content.as_bytes()).unwrap(),
            size: content.len() as u64,
        }
    }

    fn tree(&self, files: &[(&str, &str)]) -> Manifest {
        let mut tree = Manifest::new();
        for (path, content) in files {
            let entry = self.entry(EntryKind::File { executable: false }, content);
            tree.entries.insert(RelPath::new(path).unwrap(), entry);
        }
        tree
    }

    fn check_out(&self, tree: &Manifest, path: &Path) -> Result<Option<Vec<Stamp>>> {
        let of = self.store.put_manifest(tree).unwrap();
        let cache = self.home.path().join("trees");
        let from = Source {
            store: &self.store,
            rules: &crate::folder_ops::FOLDER_RULES,
            tree,
            of,
            preserve_mtime: false,
        };
        self.trees.check_out(&from, &cache, path)
    }
}

/// Path, mode and content (or target) of everything below `root`.
fn listing(root: &Path) -> BTreeMap<String, String> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
        for item in std::fs::read_dir(dir).unwrap() {
            let at = item.unwrap().path();
            let shown = lstat(&at).unwrap();
            let name = at
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let what = match shown.kind {
                jig_fs::FileKind::Dir => {
                    walk(root, &at, out);
                    format!("dir {:o}", shown.mode)
                }
                jig_fs::FileKind::Symlink => {
                    format!("link {}", std::fs::read_link(&at).unwrap().display())
                }
                _ => format!("{:o} {}", shown.mode, std::fs::read_to_string(&at).unwrap()),
            };
            out.insert(name, what);
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

fn mixed(s: &Setup) -> Manifest {
    let mut tree = s.tree(&[("a.txt", "one"), ("d/e/f.txt", "two"), ("d/g.txt", "")]);
    let run = s.entry(EntryKind::File { executable: true }, "#!/bin/sh\n");
    let link = s.entry(EntryKind::Symlink, "../a.txt");
    let empty = s.entry(EntryKind::Dir, "");
    for (path, entry) in [("run.sh", run), ("d/link", link), ("void/in", empty)] {
        tree.entries.insert(RelPath::new(path).unwrap(), entry);
    }
    tree
}

#[test]
fn a_checked_out_folder_is_what_an_apply_from_nothing_leaves() {
    let s = setup();
    let tree = mixed(&s);
    let work = tempfile::tempdir().unwrap();
    let applied = work.path().join("applied");
    std::fs::create_dir(&applied).unwrap();
    let options = ApplyOptions {
        preserve_mtime: false,
        versioned: true,
        clear_empty_dirs: false,
    };
    apply_with(&applied, &Manifest::new(), &tree, &s.store, options).unwrap();
    let before = now_ns();
    for name in ["first", "second"] {
        let at = work.path().join(name);
        let stamps = s.check_out(&tree, &at).unwrap().unwrap();
        assert_eq!(listing(&at), listing(&applied), "{name}");
        // A file is as new as the folder, not as the tree it was cloned from.
        let shown = lstat(&at.join("a.txt")).unwrap();
        assert!(shown.mtime_ns >= before - 20_000_000, "{name}");
        assert_eq!(stamps.len(), 4, "{name}");

        let mut cache = StatCache::new();
        cache.seed_stamps(&stamps);
        let out = scan(&at, &s.store, &mut cache).unwrap();
        assert_eq!(out.stats.reread, 0, "{name}");
        assert_eq!(out.manifest, tree, "{name}");
    }
}

#[test]
fn writing_into_a_folder_changes_neither_the_prepared_tree_nor_the_next_folder() {
    let s = setup();
    let tree = s.tree(&[("a.txt", "one"), ("d/b.txt", "two")]);
    let work = tempfile::tempdir().unwrap();
    let first = work.path().join("first");
    s.check_out(&tree, &first).unwrap().unwrap();
    std::fs::write(first.join("a.txt"), "mine").unwrap();
    std::fs::write(first.join("d/new.txt"), "mine").unwrap();
    std::fs::remove_file(first.join("d/b.txt")).unwrap();
    let second = work.path().join("second");
    s.check_out(&tree, &second).unwrap().unwrap();
    let want = BTreeMap::from([
        ("a.txt".to_string(), "644 one".to_string()),
        ("d/b.txt".to_string(), "644 two".to_string()),
    ]);
    let mut got = listing(&second);
    got.retain(|_, what| !what.starts_with("dir"));
    assert_eq!(got, want);
}

#[cfg(target_os = "macos")]
#[test]
fn a_prepared_tree_that_was_written_into_is_made_again() {
    let s = setup();
    let tree = s.tree(&[("a.txt", "one"), ("d/b.txt", "two")]);
    let work = tempfile::tempdir().unwrap();
    s.check_out(&tree, &work.path().join("first"))
        .unwrap()
        .unwrap();
    let of = s.store.put_manifest(&tree).unwrap();
    let prepared = s.home.path().join("trees").join(of.to_hex());
    let want = listing(&work.path().join("first"));
    for (i, spoil) in [
        &(|| std::fs::write(prepared.join("a.txt"), "two").unwrap()) as &dyn Fn(),
        &|| std::fs::write(prepared.join("d/extra"), "x").unwrap(),
        &|| std::fs::remove_file(prepared.join("d/b.txt")).unwrap(),
    ]
    .into_iter()
    .enumerate()
    {
        std::thread::sleep(SETTLE);
        spoil();
        let at = work.path().join(format!("after-{i}"));
        s.check_out(&tree, &at).unwrap().unwrap();
        assert_eq!(listing(&at), want, "{i}");
    }
}

#[test]
fn a_new_tip_is_not_taken_from_the_tree_of_the_one_before() {
    let s = setup();
    let work = tempfile::tempdir().unwrap();
    let old = s.tree(&[("a.txt", "one"), ("gone.txt", "x")]);
    s.check_out(&old, &work.path().join("old"))
        .unwrap()
        .unwrap();
    let new = s.tree(&[("a.txt", "two")]);
    let at = work.path().join("new");
    s.check_out(&new, &at).unwrap().unwrap();
    assert_eq!(
        listing(&at),
        BTreeMap::from([("a.txt".to_string(), "644 two".to_string())])
    );
}

#[test]
fn names_that_differ_only_in_case_are_both_written_or_refused() {
    let s = setup();
    let tree = s.tree(&[("Name", "upper"), ("name", "lower")]);
    let work = tempfile::tempdir().unwrap();
    let at = work.path().join("folder");
    let folds = jig_fs::folds_names(work.path()).unwrap();
    match s.check_out(&tree, &at) {
        Ok(Some(_)) => {
            assert!(!folds);
            assert_eq!(std::fs::read_to_string(at.join("Name")).unwrap(), "upper");
            assert_eq!(std::fs::read_to_string(at.join("name")).unwrap(), "lower");
        }
        Ok(None) => panic!("not left to the apply"),
        Err(e) => assert!(folds, "{e:?}"),
    }
}

#[test]
fn a_tree_with_a_name_the_folder_leaves_out_is_left_to_the_apply() {
    let s = setup();
    let tree = s.tree(&[("a.txt", "one"), ("d/.DS_Store", "x")]);
    let work = tempfile::tempdir().unwrap();
    let at = work.path().join("folder");
    assert!(s.check_out(&tree, &at).unwrap().is_none());
    assert!(!at.exists());
}

#[test]
fn only_the_files_of_a_template_folder_that_hold_what_the_tip_holds_skip_the_scan() {
    let s = setup();
    let tree = s.tree(&[
        ("same", "one"),
        ("d/changed", "two"),
        ("longer", "x"),
        ("gone", "y"),
    ]);
    let work = tempfile::tempdir().unwrap();
    let folder = work.path();
    std::fs::create_dir(folder.join("d")).unwrap();
    for (name, content) in [("same", "one"), ("d/changed", "owt"), ("longer", "xx")] {
        std::fs::write(folder.join(name), content).unwrap();
    }
    std::fs::write(folder.join("extra"), "one").unwrap();
    // Written just now: a few such files are the scan's to read, not waited for.
    assert!(stamp_held(&tree, folder).unwrap().is_empty());
    std::thread::sleep(SETTLE);
    let stamps = stamp_held(&tree, folder).unwrap();
    let held: Vec<&str> = stamps.iter().map(|(p, _, _)| p.as_str()).collect();
    assert_eq!(held, ["same"]);
    let mut cache = StatCache::new();
    cache.seed_stamps(&stamps);
    let out = scan(folder, &s.store, &mut cache).unwrap();
    assert_eq!((out.stats.cached, out.stats.reread), (1, 3));
}

#[test]
fn what_a_cut_left_of_a_prepared_tree_is_never_cloned() {
    let s = setup();
    let tree = s.tree(&[("a.txt", "one"), ("d/b.txt", "two")]);
    let of = s.store.put_manifest(&tree).unwrap();
    // As a server cut while making it would leave it: a short file, one missing, one of nobody.
    let half = s.home.path().join("trees").join(of.to_hex());
    std::fs::create_dir_all(half.join("d")).unwrap();
    std::fs::write(half.join("a.txt"), "").unwrap();
    std::fs::write(half.join("stray"), "x").unwrap();
    let work = tempfile::tempdir().unwrap();
    let at = work.path().join("folder");
    s.check_out(&tree, &at).unwrap().unwrap();
    let mut got = listing(&at);
    got.retain(|_, what| !what.starts_with("dir"));
    let want = BTreeMap::from([
        ("a.txt".to_string(), "644 one".to_string()),
        ("d/b.txt".to_string(), "644 two".to_string()),
    ]);
    assert_eq!(got, want);
}

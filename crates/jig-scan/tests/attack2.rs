//! D78 round 3: the directory rename of a folding folder never takes what is not the base's, and a
//! cut one can always be finished.

use std::collections::HashSet;
use std::path::Path;

use jig_scan::{Respelling, StatCache, finish_renames, respell, scan};
use jig_store::Store;
use jig_types::{ErrorCode, Hash, Manifest, RelPath};

fn put(root: &Path, rel: &str, content: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

fn set(items: &[&str]) -> HashSet<String> {
    items.iter().map(|s| s.to_string()).collect()
}

/// The base holds `Dir/one`; the trunk has `dir/`.
fn dir_to_lower() -> Respelling {
    Respelling {
        held_dirs: set(&["Dir"]),
        held_files: set(&["Dir/one"]),
        wanted: set(&["dir"]),
        ..Respelling::default()
    }
}

/// Ends the cut rename `Dir` to `dir` that this machine wrote down in `record`.
fn finish(root: &Path, record: &Path) -> jig_types::Result<()> {
    std::fs::write(record, r#"["","Dir","dir"]"#).unwrap();
    let mut base = Manifest::new();
    let entry = jig_types::Entry {
        mode: None,
        kind: jig_types::EntryKind::File { executable: false },
        hash: Hash::of(b"old"),
        size: 3,
    };
    base.insert(RelPath::new("Dir/one").unwrap(), entry);
    finish_renames(root, record, &base, false)
}

fn temporary(name: &str) -> String {
    format!(".jr-{}", &Hash::of(name.as_bytes()).to_hex()[..16])
}

#[test]
fn a_cut_rename_is_finished_even_if_the_old_directory_came_back() {
    for junk in [false, true] {
        let w = tempfile::tempdir().unwrap();
        put(w.path(), &format!("{}/one", temporary("dir")), "1");
        std::fs::create_dir(w.path().join("Dir")).unwrap();
        if junk {
            put(w.path(), "Dir/.DS_Store", "x");
        }
        let out = tempfile::tempdir().unwrap();
        finish(w.path(), &out.path().join("record")).unwrap();
        respell(w.path(), dir_to_lower(), false).unwrap();
        assert_eq!(
            std::fs::read_to_string(w.path().join("dir/one")).unwrap(),
            "1"
        );
        assert!(!w.path().join(temporary("dir")).exists());
    }
}

#[test]
fn two_versions_of_a_file_after_a_cut_rename_are_both_kept() {
    let w = tempfile::tempdir().unwrap();
    let tmp = temporary("dir");
    put(w.path(), &format!("{tmp}/one"), "old");
    put(w.path(), "Dir/one", "new");
    let out = tempfile::tempdir().unwrap();
    let e = finish(w.path(), &out.path().join("record")).unwrap_err();
    assert_eq!(e.code, ErrorCode::Conflict);
    for (path, content) in [(format!("{tmp}/one"), "old"), ("Dir/one".into(), "new")] {
        assert_eq!(
            std::fs::read_to_string(w.path().join(path)).unwrap(),
            content
        );
    }
}

#[test]
fn what_is_not_the_bases_stops_the_rename_and_stays() {
    let w = tempfile::tempdir().unwrap();
    put(w.path(), "Dir/one", "1");
    put(w.path(), "Dir/dataset.bin", "local");
    for dry in [true, false] {
        let e = respell(w.path(), dir_to_lower(), dry).unwrap_err();
        assert_eq!(e.code, ErrorCode::Conflict);
        assert!(e.message.contains("Dir/dataset.bin"), "{}", e.message);
    }
    assert_eq!(
        std::fs::read_to_string(w.path().join("Dir/dataset.bin")).unwrap(),
        "local"
    );
}

#[test]
fn a_leftover_does_not_hide_what_is_in_the_way() {
    let w = tempfile::tempdir().unwrap();
    put(w.path(), "Dir/dataset.bin", "local");
    put(w.path(), &format!("{}/one", temporary("dir")), "1");
    let e = respell(w.path(), dir_to_lower(), true).unwrap_err();
    assert_eq!(e.code, ErrorCode::Conflict);
}

#[test]
fn only_what_was_written_down_is_finished_and_only_inside() {
    for record in [
        None,
        Some(r#"["..","Dir","dir"]"#),
        Some(r#"["","Dir",".git"]"#),
    ] {
        let w = tempfile::tempdir().unwrap();
        let folder = w.path().join("f");
        let tmp = temporary("dir");
        put(&folder, &format!("{tmp}/one"), "1");
        put(&folder, ".Dir.jig-rename-1-0/two", "2");
        let note = w.path().join("record");
        if let Some(text) = record {
            std::fs::write(&note, text).unwrap();
        }
        let mut base = Manifest::new();
        let entry = jig_types::Entry {
            mode: None,
            kind: jig_types::EntryKind::File { executable: false },
            hash: Hash::of(b"1"),
            size: 1,
        };
        base.insert(RelPath::new("Dir/one").unwrap(), entry);
        finish_renames(&folder, &note, &base, true).unwrap();
        assert!(folder.join(&tmp).join("one").exists(), "{record:?}");
        assert!(
            folder.join(".Dir.jig-rename-1-0/two").exists(),
            "{record:?}"
        );
        assert!(!folder.join("Dir").exists(), "{record:?}");
        assert!(!note.exists(), "{record:?}");
    }
}

#[test]
fn a_half_done_rename_is_not_photographed() {
    let w = tempfile::tempdir().unwrap();
    let store = Store::create(&w.path().join("home"), "p").unwrap();
    let folder = w.path().join("f");
    put(&folder, &format!("{}/one", temporary("dir")), "1");
    let tree = scan(&folder, &store, &mut StatCache::new())
        .unwrap()
        .manifest;
    assert!(tree.is_empty(), "{tree:?}");
    assert!(folder.join(temporary("dir")).join("one").exists());
}

/// Where a cut can leave `Dir`/`Dir/Sub` on their way to `dir`/`dir/sub`, the parent already done.
#[derive(Debug, Clone, Copy)]
enum Cut {
    BeforeTheChild,
    AfterWritingItDown,
    BetweenItsTwoSteps,
}

fn names_in(at: &Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(at)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    out.sort();
    out
}

fn manifest_of(files: &[&str]) -> Manifest {
    let mut m = Manifest::new();
    for file in files {
        let entry = jig_types::Entry {
            mode: None,
            kind: jig_types::EntryKind::File { executable: false },
            hash: Hash::of(b"1"),
            size: 1,
        };
        m.insert(RelPath::new(file).unwrap(), entry);
    }
    m
}

#[test]
fn a_nested_rename_resumes_from_every_step() {
    let base = manifest_of(&["Dir/Sub/f", "Dir/g"]);
    let to = manifest_of(&["dir/sub/f", "dir/g"]);
    for cut in [
        Cut::BeforeTheChild,
        Cut::AfterWritingItDown,
        Cut::BetweenItsTwoSteps,
    ] {
        for discard in [false, true] {
            let w = tempfile::tempdir().unwrap();
            let folder = w.path().join("f");
            let record = w.path().join("record");
            let child = match cut {
                Cut::BetweenItsTwoSteps => temporary("sub"),
                _ => "Sub".to_string(),
            };
            put(&folder, &format!("dir/{child}/f"), "1");
            put(&folder, "dir/g", "1");
            if !matches!(cut, Cut::BeforeTheChild) {
                std::fs::write(&record, r#"["dir","Sub","sub"]"#).unwrap();
                finish_renames(&folder, &record, &base, discard).unwrap();
                // Everything reads as the base spells it: nothing looks deleted.
                assert_eq!(names_in(&folder), ["Dir"], "{cut:?} {discard}");
                assert_eq!(names_in(&folder.join("Dir")), ["Sub", "g"], "{cut:?}");
                assert_eq!(names_in(&folder.join("Dir/Sub")), ["f"], "{cut:?}");
            }
            respell(&folder, Respelling::between(&base, &to), false).unwrap();
            assert_eq!(names_in(&folder), ["dir"], "{cut:?} {discard}");
            assert_eq!(names_in(&folder.join("dir")), ["g", "sub"], "{cut:?}");
            assert_eq!(names_in(&folder.join("dir/sub")), ["f"], "{cut:?}");
        }
    }
}

#[test]
fn a_record_with_names_that_fold_differently_moves_nothing() {
    let w = tempfile::tempdir().unwrap();
    let folder = w.path().join("f");
    let record = w.path().join("record");
    let tmp = temporary("other");
    put(&folder, &format!("{tmp}/one"), "1");
    std::fs::write(&record, r#"["","Dir","other"]"#).unwrap();
    finish_renames(
        &folder,
        &record,
        &manifest_of(&["Dir/one", "other/one"]),
        true,
    )
    .unwrap();
    assert!(folder.join(&tmp).join("one").exists());
    assert_eq!(names_in(&folder), [tmp]);
    assert!(!record.exists());
}

#[test]
fn a_record_through_a_linked_parent_moves_nothing() {
    let w = tempfile::tempdir().unwrap();
    let folder = w.path().join("f");
    let outside = w.path().join("outside");
    let record = w.path().join("record");
    let tmp = temporary("sub");
    put(&outside, &format!("{tmp}/one"), "1");
    std::fs::create_dir(&folder).unwrap();
    std::os::unix::fs::symlink(&outside, folder.join("link")).unwrap();
    std::fs::write(&record, r#"["link","Sub","sub"]"#).unwrap();
    finish_renames(&folder, &record, &manifest_of(&["link/Sub/one"]), true).unwrap();
    assert_eq!(names_in(&outside), [tmp]);
    assert!(!record.exists());
}

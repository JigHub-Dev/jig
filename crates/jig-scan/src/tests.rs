#[cfg(unix)]
use jig_fs::os::PermissionsExt;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use jig_fs::{lstat, set_mtime_ns};
use jig_store::Store;
use jig_types::{Entry, EntryKind, ErrorCode, Hash, Manifest, RelPath};

use crate::warm::Only;
use crate::{ApplyOptions, StatCache, apply, apply_with, clone_tree, ignored_among, scan};

struct Fx {
    _home: tempfile::TempDir,
    work: tempfile::TempDir,
    store: Store,
}

fn fx() -> Fx {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let store = Store::create(home.path(), "p").unwrap();
    Fx {
        _home: home,
        work,
        store,
    }
}

impl Fx {
    fn dir(&self, name: &str) -> PathBuf {
        let d = self.work.path().join(name);
        std::fs::create_dir_all(&d).unwrap();
        d
    }
    fn scan(&self, dir: &Path) -> Manifest {
        scan(dir, &self.store, &mut StatCache::new())
            .unwrap()
            .manifest
    }
}

fn put(root: &Path, rel: &str, content: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, content).unwrap();
}

/// Lets everything written so far become older than the racy window (see `warm`), so that a scan
/// can trust it.
fn settle() {
    std::thread::sleep(std::time::Duration::from_millis(80));
}

fn paths(m: &Manifest) -> Vec<&str> {
    m.entries.keys().map(RelPath::as_str).collect()
}

fn rel(s: &str) -> RelPath {
    RelPath::new(s).unwrap()
}

#[test]
fn builtin_rules_ignore_jig_and_ds_store() {
    let fx = fx();
    let d = fx.dir("a");
    put(&d, "src/main.rs", "fn main() {}");
    put(&d, ".jig/env", "X=1");
    put(&d, ".DS_Store", "junk");
    put(&d, "src/.DS_Store", "junk");
    assert_eq!(paths(&fx.scan(&d)), ["src/main.rs"]);
}

#[test]
fn temporary_files_left_by_an_interrupted_apply_are_never_photographed() {
    let fx = fx();
    let d = fx.dir("a");
    put(&d, "src/main.rs", "fn main() {}");
    put(&d, "src/.main.rs.jig-tmp.68321.102", "half written");
    put(&d, ".jig-tmp.1.2", "an ordinary file with an odd name");
    put(&d, "notes.jig-tmp.1.2", "an ordinary file with an odd name");
    assert_eq!(
        paths(&fx.scan(&d)),
        [".jig-tmp.1.2", "notes.jig-tmp.1.2", "src/main.rs"]
    );
    assert!(
        !d.join("src/.main.rs.jig-tmp.68321.102").exists(),
        "the leftover is removed so the folder equals the trunk again"
    );
}

#[test]
fn rule_files_with_negations_and_unanchored_patterns() {
    let fx = fx();
    let d = fx.dir("a");
    put(&d, ".gitignore", "dist/\n*.log\n!keep.log\n/rootonly.txt\n");
    put(&d, ".ignore", "from_ignore.txt\n");
    put(&d, ".jigignore", "from_jigignore.txt\n");
    put(&d, "dist/out.js", "x");
    put(&d, "web/dist/out.js", "x");
    put(&d, "web/deep/dist/out.js", "x");
    put(&d, "a.log", "x");
    put(&d, "keep.log", "x");
    put(&d, "rootonly.txt", "x");
    put(&d, "sub/rootonly.txt", "x");
    put(&d, "from_ignore.txt", "x");
    put(&d, "sub/from_jigignore.txt", "x");
    put(&d, "sub/.gitignore", "local.txt\n!a.log\n");
    put(&d, "sub/local.txt", "x");
    put(&d, "sub/a.log", "x");
    put(&d, "src/lib.rs", "x");
    assert_eq!(
        paths(&fx.scan(&d)),
        [
            ".gitignore",
            ".ignore",
            ".jigignore",
            "keep.log",
            "src/lib.rs",
            "sub/.gitignore",
            "sub/a.log",
            "sub/rootonly.txt"
        ]
    );
}

#[test]
fn rules_files_work_without_any_git_directory() {
    let fx = fx();
    let d = fx.dir("a");
    put(&d, ".gitignore", "target/\n");
    put(&d, "target/x", "1");
    put(&d, "keep", "1");
    let m = fx.scan(&d);
    assert_eq!(paths(&m), [".gitignore", "keep"]);
}

#[test]
fn env_example_is_kept_and_other_env_files_are_ignored_by_rules() {
    let fx = fx();
    let d = fx.dir("a");
    put(&d, ".gitignore", ".env*\n!.env.example\n*.pem\n");
    put(&d, ".env", "SECRET=1");
    put(&d, ".env.local", "SECRET=2");
    put(&d, ".env.example", "SECRET=");
    put(&d, "keys/server.pem", "pem");
    assert_eq!(paths(&fx.scan(&d)), [".env.example", ".gitignore"]);
}

#[test]
fn blocked_paths_that_are_not_ignored_fail_the_scan() {
    let fx = fx();
    for blocked in [".env", ".env.production", "cfg/tls.pem", "id.key", "x/.ENV"] {
        let d = fx.dir("b");
        put(&d, "ok.txt", "1");
        put(&d, ".env.example", "fine");
        put(&d, blocked, "secret");
        let err = scan(&d, &fx.store, &mut StatCache::new()).unwrap_err();
        assert_eq!(err.code, ErrorCode::BlockedPath, "{blocked}");
        assert!(err.message.contains(blocked), "{}", err.message);
        std::fs::remove_dir_all(&d).unwrap();
    }
}

#[test]
fn blocked_file_inside_an_ignored_directory_is_skipped() {
    let fx = fx();
    let d = fx.dir("a");
    put(&d, ".ignore", "secrets/\n");
    put(&d, "secrets/.env", "x");
    put(&d, "a.txt", "1");
    assert_eq!(paths(&fx.scan(&d)), [".ignore", "a.txt"]);
}

#[test]
fn incremental_scan_rereads_only_what_changed() {
    let fx = fx();
    // The racy rule needs the first scan to run within the racy window of the writes; on a loaded
    // machine it may not, so the setup is tried again (fresh files) until it was quick enough.
    let (d, mut cache, first) = (0..50)
        .find_map(|attempt| {
            let d = fx.dir(&format!("a{attempt}"));
            let started = std::time::Instant::now();
            for i in 0..10 {
                put(
                    &d,
                    &format!("d/f{i}.txt"),
                    &format!("content {i} try {attempt}"),
                );
            }
            let mut cache = StatCache::new();
            let first = scan(&d, &fx.store, &mut cache).unwrap();
            (started.elapsed() < std::time::Duration::from_millis(25)).then_some((d, cache, first))
        })
        .expect("a quick enough first scan");
    assert_eq!((first.stats.reread, first.stats.cached), (10, 0));
    assert_eq!(first.new_blobs.len(), 10);

    settle();
    // Files written moments before the scan were racy: they are read once more, and no more.
    let racy = scan(&d, &fx.store, &mut cache).unwrap();
    assert_eq!((racy.stats.reread, racy.stats.cached), (10, 0));
    assert!(racy.new_blobs.is_empty());
    let second = scan(&d, &fx.store, &mut cache).unwrap();
    assert_eq!((second.stats.reread, second.stats.cached), (0, 10));
    assert!(second.new_blobs.is_empty());
    assert_eq!(second.manifest, first.manifest);

    std::fs::write(d.join("d/f3.txt"), "changed!!").unwrap();
    let third = scan(&d, &fx.store, &mut cache).unwrap();
    assert_eq!((third.stats.reread, third.stats.cached), (1, 9));
    assert_ne!(third.manifest, first.manifest);
    assert_eq!(
        third.manifest.get(&rel("d/f3.txt")).unwrap().hash,
        Hash::of(b"changed!!")
    );

    settle();
    scan(&d, &fx.store, &mut cache).unwrap(); // the racy f3 is read once more
    // Same size, only the mtime moves: still detected.
    std::fs::write(d.join("d/f4.txt"), "content X").unwrap();
    set_mtime_ns(&d.join("d/f4.txt"), 1_500_000_000_000_000_000).unwrap();
    let fourth = scan(&d, &fx.store, &mut cache).unwrap();
    assert_eq!(fourth.stats.reread, 1);
    assert_eq!(
        fourth.manifest.get(&rel("d/f4.txt")).unwrap().hash,
        Hash::of(b"content X")
    );
}

#[test]
fn new_blobs_counts_only_contents_new_to_the_store() {
    let fx = fx();
    let a = fx.dir("a");
    let b = fx.dir("b");
    put(&a, "one.txt", "shared content");
    put(&a, "two.txt", "only in a");
    put(&b, "copy.txt", "shared content");
    put(&b, "three.txt", "only in b");
    jig_fs::os::symlink("one.txt", a.join("link")).unwrap();
    jig_fs::os::symlink("one.txt", b.join("link")).unwrap();
    let first = scan(&a, &fx.store, &mut StatCache::new()).unwrap();
    assert_eq!(first.new_blobs.len(), 3, "two files and the link target");
    let second = scan(&b, &fx.store, &mut StatCache::new()).unwrap();
    assert_eq!(second.new_blobs, vec![Hash::of(b"only in b")]);
    let again = scan(&b, &fx.store, &mut StatCache::new()).unwrap();
    assert!(again.new_blobs.is_empty());
}

#[test]
fn cache_persists_between_processes_and_survives_garbage() {
    let fx = fx();
    let d = fx.dir("a");
    put(&d, "a.txt", "1");
    put(&d, "b.txt", "2");
    let cache_file = fx.work.path().join("cache/a.json");
    let mut cache = StatCache::load(&cache_file).unwrap();
    assert!(cache.is_empty());
    scan(&d, &fx.store, &mut cache).unwrap();
    settle();
    scan(&d, &fx.store, &mut cache).unwrap();
    cache.save(&cache_file).unwrap();

    let mut loaded = StatCache::load(&cache_file).unwrap();
    assert_eq!(loaded, cache);
    assert_eq!(loaded.len(), 2);
    let again = scan(&d, &fx.store, &mut loaded).unwrap();
    assert_eq!(again.stats.reread, 0);

    std::fs::write(&cache_file, "not json").unwrap();
    assert!(StatCache::load(&cache_file).unwrap().is_empty());
}

#[test]
fn an_unchanged_scan_does_not_rewrite_the_cache_file_and_a_changed_one_does() {
    let fx = fx();
    let d = fx.dir("a");
    put(&d, "a.txt", "1");
    let cache_file = fx.work.path().join("cache/a.json");
    let mut cache = StatCache::load(&cache_file).unwrap();
    scan(&d, &fx.store, &mut cache).unwrap();
    settle();
    scan(&d, &fx.store, &mut cache).unwrap();
    cache.save_if_changed(&cache_file).unwrap();
    assert!(!StatCache::load(&cache_file).unwrap().is_empty());
    // A marker in the file shows whether it is written again.
    std::fs::write(&cache_file, "marker").unwrap();
    let again = scan(&d, &fx.store, &mut cache).unwrap();
    assert_eq!(again.stats.reread, 0);
    cache.save_if_changed(&cache_file).unwrap();
    assert_eq!(std::fs::read_to_string(&cache_file).unwrap(), "marker");
    put(&d, "b.txt", "2");
    scan(&d, &fx.store, &mut cache).unwrap();
    cache.save_if_changed(&cache_file).unwrap();
    assert_eq!(StatCache::load(&cache_file).unwrap().len(), 2);
}

#[test]
fn cache_hit_with_a_missing_blob_is_read_again() {
    let fx = fx();
    let d = fx.dir("a");
    put(&d, "a.txt", "1");
    let mut cache = StatCache::new();
    scan(&d, &fx.store, &mut cache).unwrap();
    let other = Store::create(fx._home.path(), "q").unwrap();
    let out = scan(&d, &other, &mut cache).unwrap();
    assert_eq!(out.stats.reread, 1);
    assert!(other.contains(&Hash::of(b"1")));
}

#[test]
fn deleted_files_leave_the_manifest_and_the_cache() {
    let fx = fx();
    let d = fx.dir("a");
    put(&d, "a.txt", "1");
    put(&d, "b.txt", "2");
    let mut cache = StatCache::new();
    scan(&d, &fx.store, &mut cache).unwrap();
    std::fs::remove_file(d.join("b.txt")).unwrap();
    let out = scan(&d, &fx.store, &mut cache).unwrap();
    assert_eq!(paths(&out.manifest), ["a.txt"]);
    assert_eq!(cache.len(), 1);
}

#[test]
fn symlinks_are_recorded_not_followed() {
    let fx = fx();
    let outside = fx.dir("outside");
    put(&outside, "secret.txt", "do not read");
    let d = fx.dir("a");
    put(&d, "real.txt", "1");
    jig_fs::os::symlink(&outside, d.join("dirlink")).unwrap();
    jig_fs::os::symlink("real.txt", d.join("link")).unwrap();
    jig_fs::os::symlink("nowhere/at/all", d.join("dangling")).unwrap();
    let out = scan(&d, &fx.store, &mut StatCache::new()).unwrap();
    assert_eq!(
        paths(&out.manifest),
        ["dangling", "dirlink", "link", "real.txt"]
    );
    let e = out.manifest.get(&rel("link")).unwrap();
    assert_eq!(e.kind, EntryKind::Symlink);
    assert_eq!(e.hash, Hash::of(b"real.txt"));
    assert_eq!(e.size, 8);
    assert_eq!(fx.store.read(&e.hash).unwrap(), b"real.txt");
    assert_eq!(out.stats.symlinks, 3);
    assert_eq!(out.stats.files, 1);
}

#[cfg(unix)]
#[test]
fn executable_bit_is_recorded() {
    let fx = fx();
    let d = fx.dir("a");
    put(&d, "run.sh", "#!/bin/sh");
    put(&d, "plain.txt", "x");
    std::fs::set_permissions(d.join("run.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let m = fx.scan(&d);
    assert_eq!(
        m.get(&rel("run.sh")).unwrap().kind,
        EntryKind::File { executable: true }
    );
    assert_eq!(
        m.get(&rel("plain.txt")).unwrap().kind,
        EntryKind::File { executable: false }
    );
}

#[test]
fn special_files_are_skipped() {
    let fx = fx();
    let d = fx.dir("a");
    put(&d, "a.txt", "1");
    let _listener = jig_fs::os::UnixListener::bind(d.join("sock")).unwrap();
    let out = scan(&d, &fx.store, &mut StatCache::new()).unwrap();
    assert_eq!(paths(&out.manifest), ["a.txt"]);
    assert_eq!(out.stats.skipped_special, 1);
}

#[test]
fn extended_attributes_do_not_change_the_photo() {
    let fx = fx();
    let d = fx.dir("a");
    put(&d, "a.txt", "1");
    let before = fx.scan(&d);
    // macOS: `xattr`; Linux: `setfattr` (package `attr`), in the `user.` namespace.
    let mut set = if cfg!(target_os = "macos") {
        let mut c = std::process::Command::new("xattr");
        c.args(["-w", "com.example.test", "v"]);
        c
    } else {
        let mut c = std::process::Command::new("setfattr");
        c.args(["-n", "user.com.example.test", "-v", "v"]);
        c
    };
    let status = set.arg(d.join("a.txt")).status().unwrap();
    assert!(status.success());
    assert_eq!(fx.scan(&d), before);
}

#[test]
fn case_collisions_are_detected() {
    let mut entries = BTreeMap::new();
    let e = Entry {
        mode: None,
        kind: EntryKind::File { executable: false },
        hash: Hash([1; 32]),
        size: 1,
    };
    entries.insert(rel("Readme.md"), e);
    entries.insert(rel("README.md"), e);
    let built = crate::scan::build_manifest(entries).unwrap();
    let err = built.check_new_names(&Manifest::new()).unwrap_err();
    assert_eq!(err.code, ErrorCode::CaseCollision);

    // A scan records what is there (on APFS the second file is the first); the `land` refuses it.
    let fx = fx();
    let d = fx.dir("a");
    put(&d, "Readme.md", "1");
    put(&d, "README.md", "2");
    let names = std::fs::read_dir(&d).unwrap().count();
    let result = scan(&d, &fx.store, &mut StatCache::new());
    assert_eq!(result.unwrap().manifest.len(), names);
}

#[test]
fn a_failed_scan_leaves_the_cache_untouched() {
    let fx = fx();
    let d = fx.dir("a");
    put(&d, "a.txt", "1");
    let mut cache = StatCache::new();
    scan(&d, &fx.store, &mut cache).unwrap();
    put(&d, ".env", "x");
    assert!(scan(&d, &fx.store, &mut cache).is_err());
    assert_eq!(cache.len(), 1);
}

fn build_a(d: &Path) {
    put(d, "keep.txt", "keep");
    put(d, "mod.txt", "old");
    put(d, "gone.txt", "bye");
    put(d, "old/name.txt", "renamed file");
    put(d, "deep/er/still/x.txt", "x");
    put(d, "type/swap", "file now");
    put(d, "tool.sh", "#!/bin/sh");
    jig_fs::os::symlink("keep.txt", d.join("link")).unwrap();
}

fn build_b(d: &Path) {
    put(d, "keep.txt", "keep");
    put(d, "mod.txt", "new content");
    put(d, "added/n/e/w.txt", "new");
    put(d, "renamed/name.txt", "renamed file");
    put(d, "type/swap/inside.txt", "dir now");
    put(d, "tool.sh", "#!/bin/sh");
    jig_fs::os::set_mode(&d.join("tool.sh"), 0o755).unwrap();
    jig_fs::os::symlink("mod.txt", d.join("link")).unwrap();
    jig_fs::os::symlink("added", d.join("newlink")).unwrap();
}

#[test]
fn apply_round_trip_adds_modifies_deletes_renames_and_flips() {
    let fx = fx();
    let (a, b, c) = (fx.dir("a"), fx.dir("b"), fx.dir("c"));
    build_a(&a);
    build_b(&b);
    let ma = fx.scan(&a);
    let mb = fx.scan(&b);
    // c starts as a copy of a (clone), then goes a -> b -> a.
    std::fs::remove_dir(&c).unwrap();
    clone_tree(&a, &c, &[]).unwrap();
    assert_eq!(fx.scan(&c), ma);

    let out = apply(&c, &ma, &mb, &fx.store).unwrap();
    assert!(out.skipped_dirty.is_empty(), "{out:?}");
    assert_eq!(fx.scan(&c), mb);
    assert!(out.deleted.contains(&rel("gone.txt")));
    assert!(out.deleted.contains(&rel("old/name.txt")));
    assert!(out.removed_dirs.contains(&rel("old")));
    assert!(out.removed_dirs.contains(&rel("deep/er/still")));
    assert!(out.removed_dirs.contains(&rel("deep")));
    assert!(!c.join("old").exists());
    assert!(!c.join("deep").exists());
    assert_eq!(
        std::fs::read_link(c.join("link")).unwrap(),
        Path::new("mod.txt")
    );
    assert_eq!(
        std::fs::read_link(c.join("newlink")).unwrap(),
        Path::new("added")
    );
    #[cfg(unix)]
    assert!(lstat(&c.join("tool.sh")).unwrap().executable);

    let back = apply(&c, &mb, &ma, &fx.store).unwrap();
    assert!(back.skipped_dirty.is_empty(), "{back:?}");
    assert_eq!(fx.scan(&c), ma);
    assert!(!lstat(&c.join("tool.sh")).unwrap().executable);
    assert!(!c.join("added").exists());
    assert!(!c.join("renamed").exists());
}

#[test]
fn apply_onto_an_empty_folder_and_back_to_nothing() {
    let fx = fx();
    let (a, e) = (fx.dir("a"), fx.dir("e"));
    build_a(&a);
    let ma = fx.scan(&a);
    let out = apply(&e, &Manifest::new(), &ma, &fx.store).unwrap();
    assert_eq!(out.written.len(), ma.len());
    assert_eq!(fx.scan(&e), ma);
    apply(&e, &ma, &Manifest::new(), &fx.store).unwrap();
    assert_eq!(std::fs::read_dir(&e).unwrap().count(), 0);
}

#[test]
fn apply_touches_only_the_difference_and_leaves_no_temporaries() {
    let fx = fx();
    let (a, b) = (fx.dir("a"), fx.dir("b"));
    build_a(&a);
    build_b(&b);
    let (ma, mb) = (fx.scan(&a), fx.scan(&b));
    let keep_before = lstat(&a.join("keep.txt")).unwrap();
    apply(&a, &ma, &mb, &fx.store).unwrap();
    let keep_after = lstat(&a.join("keep.txt")).unwrap();
    assert_eq!(
        (keep_before.ino, keep_before.mtime_ns),
        (keep_after.ino, keep_after.mtime_ns)
    );
    let mut stack = vec![a.clone()];
    while let Some(dir) = stack.pop() {
        for item in std::fs::read_dir(dir).unwrap() {
            let item = item.unwrap();
            assert!(!item.file_name().to_string_lossy().contains("jig-tmp"));
            if item.file_type().unwrap().is_dir() {
                stack.push(item.path());
            }
        }
    }
}

#[test]
fn apply_keeps_the_blob_mtime_so_tool_caches_stay_valid() {
    let fx = fx();
    let (a, e) = (fx.dir("a"), fx.dir("e"));
    put(&a, "f.txt", "hello");
    set_mtime_ns(&a.join("f.txt"), 1_600_000_000_123_456_789).unwrap();
    let ma = fx.scan(&a);
    apply_with(
        &e,
        &Manifest::new(),
        &ma,
        &fx.store,
        ApplyOptions {
            preserve_mtime: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        lstat(&e.join("f.txt")).unwrap().mtime_ns,
        1_600_000_000_123_456_789
    );
}

#[test]
fn apply_gives_written_files_the_time_of_the_write_by_default() {
    let fx = fx();
    let (a, e) = (fx.dir("a"), fx.dir("e"));
    put(&a, "f.txt", "hello");
    set_mtime_ns(&a.join("f.txt"), 1_600_000_000_123_456_789).unwrap();
    let ma = fx.scan(&a);
    let before = std::time::SystemTime::now();
    apply(&e, &Manifest::new(), &ma, &fx.store).unwrap();
    let written = std::fs::metadata(e.join("f.txt"))
        .unwrap()
        .modified()
        .unwrap();
    assert!(
        written >= before - std::time::Duration::from_secs(2),
        "{written:?}"
    );
}

#[test]
fn git_directories_are_ignored_at_any_depth_and_never_cloned() {
    let fx = fx();
    let d = fx.dir("a");
    put(&d, "src/a.rs", "1");
    put(
        &d,
        ".git/config",
        "[remote] url = https://token@example.com/x",
    );
    put(&d, ".git/HEAD", "ref");
    put(&d, "vendor/lib/.git/config", "nested");
    put(&d, "vendor/lib/lib.rs", "2");
    put(&d, ".gitignore", "target/\n");
    assert_eq!(
        paths(&fx.scan(&d)),
        [".gitignore", "src/a.rs", "vendor/lib/lib.rs"]
    );
    assert_eq!(
        ignored_among(
            &d,
            [
                &rel(".git/config"),
                &rel("vendor/lib/.git/HEAD"),
                &rel("src/a.rs")
            ]
        )
        .unwrap(),
        [rel(".git/config"), rel("vendor/lib/.git/HEAD")]
    );
    let dest = fx.work.path().join("clone");
    clone_tree(&d, &dest, &[]).unwrap();
    assert!(!dest.join(".git").exists());
    assert!(!dest.join("vendor/lib/.git").exists());
    assert!(dest.join("vendor/lib/lib.rs").exists());
    assert!(dest.join(".gitignore").exists());
    assert!(d.join("vendor/lib/.git/config").exists());
}

#[test]
fn more_secrets_are_blocked_unless_ignored() {
    let fx = fx();
    for blocked in [
        "id_rsa",
        "home/.ssh/id_ed25519",
        "id_ecdsa",
        "cert.p12",
        "cert.PFX",
        "app/release.keystore",
        ".npmrc",
        "web/.npmrc",
        ".netrc",
        ".pgpass",
        ".aws/credentials",
        "deploy/.aws/credentials",
    ] {
        let d = fx.dir("b");
        put(&d, "ok.txt", "1");
        put(&d, blocked, "secret");
        let err = scan(&d, &fx.store, &mut StatCache::new()).unwrap_err();
        assert_eq!(err.code, ErrorCode::BlockedPath, "{blocked}");
        put(&d, ".ignore", &format!("{blocked}\n"));
        assert!(
            scan(&d, &fx.store, &mut StatCache::new()).is_ok(),
            "{blocked} ignored"
        );
        std::fs::remove_dir_all(&d).unwrap();
    }
    let d = fx.dir("c");
    put(&d, "credentials", "not under .aws");
    put(&d, ".aws/config", "only credentials is blocked");
    put(&d, "id_rsa.pub", "public");
    assert_eq!(
        paths(&fx.scan(&d)),
        [".aws/config", "credentials", "id_rsa.pub"]
    );
}

#[test]
fn a_replaced_file_with_the_same_size_and_restored_mtime_is_not_taken_from_the_cache() {
    let fx = fx();
    let d = fx.dir("a");
    let stamp = 1_600_000_000_000_000_000;
    put(&d, "f.txt", "aaaa");
    set_mtime_ns(&d.join("f.txt"), stamp).unwrap();
    let mut cache = StatCache::new();
    let first = scan(&d, &fx.store, &mut cache).unwrap().manifest;
    // Rewritten in place, then the old modification time restored.
    std::fs::write(d.join("f.txt"), "bbbb").unwrap();
    set_mtime_ns(&d.join("f.txt"), stamp).unwrap();
    let second = scan(&d, &fx.store, &mut cache).unwrap();
    assert_ne!(first, second.manifest);
    assert_eq!(second.stats.reread, 1);
    // Replaced by another file (new inode), modification time restored.
    let replacement = d.join("g.tmp");
    std::fs::write(&replacement, "cccc").unwrap();
    set_mtime_ns(&replacement, stamp).unwrap();
    std::fs::rename(&replacement, d.join("f.txt")).unwrap();
    let third = scan(&d, &fx.store, &mut cache).unwrap();
    assert_eq!(third.stats.reread, 1);
    assert_eq!(
        third.manifest.get(&rel("f.txt")).unwrap().hash,
        Hash::of(b"cccc")
    );
}

#[test]
fn a_path_that_changes_right_before_the_rename_is_skipped_as_dirty() {
    let fx = fx();
    let (a, b) = (fx.dir("a"), fx.dir("b"));
    put(&a, "f.txt", "from the trunk");
    put(&b, "f.txt", "old");
    let (ma, mb) = (fx.scan(&a), fx.scan(&b));
    // The apply inspected the file (`seen`), then the agent wrote it before the rename.
    let seen = crate::apply::inspect(&b.join("f.txt")).unwrap();
    put(&b, "f.txt", "the agent was faster");
    let entry = *ma.get(&rel("f.txt")).unwrap();
    let wrote = crate::apply::write_entry(
        &b.join("f.txt"),
        &entry,
        &fx.store,
        &seen,
        ApplyOptions::default(),
    )
    .unwrap();
    assert!(wrote.is_none());
    assert_eq!(
        std::fs::read_to_string(b.join("f.txt")).unwrap(),
        "the agent was faster"
    );
    assert_eq!(paths(&fx.scan(&b)), ["f.txt"]);
    assert_eq!(mb.len(), 1);
}

#[test]
fn dirty_paths_are_reported_and_never_destroyed() {
    let fx = fx();
    let (a, b) = (fx.dir("a"), fx.dir("b"));
    put(&a, "mod.txt", "old");
    put(&a, "gone.txt", "bye");
    put(&a, "same.txt", "same");
    put(&b, "mod.txt", "new");
    put(&b, "same.txt", "same");
    put(&b, "fresh.txt", "from b");
    let (ma, mb) = (fx.scan(&a), fx.scan(&b));

    put(&a, "mod.txt", "someone edited this");
    put(&a, "gone.txt", "and this one");
    put(&a, "fresh.txt", "untracked file with the new name");
    let out = apply(&a, &ma, &mb, &fx.store).unwrap();

    assert!(out.written.is_empty() && out.deleted.is_empty(), "{out:?}");
    let mut dirty = out.skipped_dirty.clone();
    dirty.sort();
    assert_eq!(dirty, [rel("fresh.txt"), rel("gone.txt"), rel("mod.txt")]);
    assert_eq!(
        std::fs::read_to_string(a.join("mod.txt")).unwrap(),
        "someone edited this"
    );
    assert_eq!(
        std::fs::read_to_string(a.join("gone.txt")).unwrap(),
        "and this one"
    );
    assert_eq!(
        std::fs::read_to_string(a.join("fresh.txt")).unwrap(),
        "untracked file with the new name"
    );
}

#[test]
fn already_applied_paths_are_not_dirty() {
    let fx = fx();
    let (a, b) = (fx.dir("a"), fx.dir("b"));
    put(&a, "mod.txt", "old");
    put(&b, "mod.txt", "new");
    put(&b, "add.txt", "added");
    let (ma, mb) = (fx.scan(&a), fx.scan(&b));
    put(&a, "mod.txt", "new");
    put(&a, "add.txt", "added");
    let out = apply(&a, &ma, &mb, &fx.store).unwrap();
    assert_eq!(out, Default::default());
}

#[test]
fn a_directory_in_the_way_or_a_file_replaced_by_a_link_is_dirty() {
    let fx = fx();
    let (a, b) = (fx.dir("a"), fx.dir("b"));
    put(&b, "dir/inner.txt", "x");
    put(&b, "plain.txt", "p");
    let mb = fx.scan(&b);
    put(&a, "dir", "i am a file");
    std::fs::create_dir(a.join("plain.txt")).unwrap();
    let out = apply(&a, &Manifest::new(), &mb, &fx.store).unwrap();
    assert_eq!(out.skipped_dirty, [rel("dir/inner.txt"), rel("plain.txt")]);
    assert_eq!(
        std::fs::read_to_string(a.join("dir")).unwrap(),
        "i am a file"
    );
    assert!(a.join("plain.txt").is_dir());
}

#[test]
fn apply_never_writes_through_a_symlinked_directory() {
    let fx = fx();
    let (a, b, outside) = (fx.dir("a"), fx.dir("b"), fx.dir("outside"));
    put(&b, "d/x.txt", "x");
    let mb = fx.scan(&b);
    jig_fs::os::symlink(&outside, a.join("d")).unwrap();
    let out = apply(&a, &Manifest::new(), &mb, &fx.store).unwrap();
    assert_eq!(out.skipped_dirty, [rel("d/x.txt")]);
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
}

#[test]
fn ignored_paths_are_never_touched() {
    let fx = fx();
    let (a, b) = (fx.dir("a"), fx.dir("b"));
    put(&b, "out/gen.txt", "generated");
    put(&b, "src/lib.rs", "x");
    let mb = fx.scan(&b);
    put(&a, ".gitignore", "out/\nbuild/\n");
    put(&a, "out/mine.txt", "local");
    put(&a, "build/cache.bin", "local");
    put(&a, "src/old.rs", "old");
    let ma = fx.scan(&a);
    let mut to = mb.clone();
    to.insert(rel(".gitignore"), *ma.get(&rel(".gitignore")).unwrap());
    let out = apply(&a, &ma, &to, &fx.store).unwrap();
    assert_eq!(out.skipped_ignored, [rel("out/gen.txt")]);
    assert_eq!(
        std::fs::read_to_string(a.join("out/mine.txt")).unwrap(),
        "local"
    );
    assert!(!a.join("out/gen.txt").exists());
    assert!(a.join("build/cache.bin").exists());
    assert!(out.deleted.contains(&rel("src/old.rs")));
}

#[test]
fn empty_directory_cleanup_stops_at_ignored_files_and_non_empty_dirs() {
    let fx = fx();
    let a = fx.dir("a");
    put(&a, "x/y/f.txt", "1");
    put(&a, "x/keep.txt", "2");
    put(&a, "z/g.txt", "3");
    let ma = fx.scan(&a);
    put(&a, "z/.DS_Store", "junk");
    let mut to = ma.clone();
    to.entries.remove(&rel("x/y/f.txt"));
    to.entries.remove(&rel("z/g.txt"));
    let out = apply(&a, &ma, &to, &fx.store).unwrap();
    assert_eq!(out.removed_dirs, [rel("x/y")]);
    assert!(a.join("x/keep.txt").exists());
    assert!(a.join("z/.DS_Store").exists());
}

#[test]
fn missing_blob_fails_before_changing_anything() {
    let fx = fx();
    let a = fx.dir("a");
    put(&a, "f.txt", "1");
    let ma = fx.scan(&a);
    let mut to = ma.clone();
    to.insert(
        rel("new.txt"),
        Entry {
            mode: None,
            kind: EntryKind::File { executable: false },
            hash: Hash([9; 32]),
            size: 3,
        },
    );
    to.entries.remove(&rel("f.txt"));
    let err = apply(&a, &ma, &to, &fx.store).unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);
    assert!(a.join("f.txt").exists());
}

#[test]
fn clone_tree_clones_everything_except_excluded_paths() {
    let fx = fx();
    let t = fx.dir("template");
    put(&t, "a.txt", "1");
    put(&t, "web/.next/cache.bin", "big");
    put(&t, "web/src/page.tsx", "p");
    put(&t, "node_modules/.pnpm/x/index.js", "m");
    put(&t, "node_modules/.vitest-cache/y", "c");
    put(&t, ".jig/env", "must not be cloned");
    jig_fs::os::symlink("a.txt", t.join("link")).unwrap();
    jig_fs::os::set_mode(&t.join("a.txt"), 0o755).unwrap();
    let dest = fx.work.path().join("deep/new/dest");
    clone_tree(
        &t,
        &dest,
        &[
            rel("web/.next"),
            rel("node_modules/.vitest-cache"),
            rel("missing/x"),
        ],
    )
    .unwrap();
    let m = fx.scan(&dest);
    assert_eq!(
        paths(&m),
        [
            "a.txt",
            "link",
            "node_modules/.pnpm/x/index.js",
            "web/src/page.tsx"
        ]
    );
    assert_eq!(
        std::fs::read_link(dest.join("link")).unwrap(),
        Path::new("a.txt")
    );
    assert!(!dest.join(".jig").exists());
    #[cfg(unix)]
    assert!(lstat(&dest.join("a.txt")).unwrap().executable);
    // The clone is independent of the template.
    std::fs::write(dest.join("a.txt"), "changed").unwrap();
    assert_eq!(std::fs::read_to_string(t.join("a.txt")).unwrap(), "1");
    assert!(t.join("web/.next/cache.bin").exists());
}

#[test]
fn clone_tree_excluding_a_top_level_entry_and_failing_if_dest_exists() {
    let fx = fx();
    let t = fx.dir("template");
    put(&t, "keep/a", "1");
    put(&t, "drop/b", "2");
    let dest = fx.work.path().join("dest");
    clone_tree(&t, &dest, &[rel("drop")]).unwrap();
    assert!(dest.join("keep/a").exists() && !dest.join("drop").exists());
    let err = clone_tree(&t, &dest, &[]).unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict);
    assert!(dest.join("keep/a").exists());
    let existing = fx.dir("existing");
    assert_eq!(
        clone_tree(&t, &existing, &[]).unwrap_err().code,
        ErrorCode::Conflict
    );
    assert_eq!(
        clone_tree(&t.join("keep/a"), &fx.work.path().join("n"), &[])
            .unwrap_err()
            .code,
        ErrorCode::InvalidArgument
    );
}

#[test]
#[ignore = "performance smoke test over the lab copy of example"]
fn perf_scan_lab_example() {
    let folder = std::path::PathBuf::from(std::env::var("JIG_LAB_PROJECT").unwrap_or_default());
    let folder = folder.as_path();
    if !folder.is_dir() {
        eprintln!("skipped: {} does not exist", folder.display());
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let store = Store::create(home.path(), "perf").unwrap();
    let cache_file = home.path().join("cache.json");
    let mut cache = StatCache::new();
    let t = std::time::Instant::now();
    let first = scan(folder, &store, &mut cache).unwrap();
    let first_time = t.elapsed();
    cache.save(&cache_file).unwrap();
    let mut loaded = StatCache::load(&cache_file).unwrap();
    let t = std::time::Instant::now();
    let second = scan(folder, &store, &mut loaded).unwrap();
    let second_time = t.elapsed();
    println!(
        "files in manifest: {} (symlinks {}), bytes read first scan: {}",
        first.manifest.len(),
        first.stats.symlinks,
        first.stats.bytes_read
    );
    println!("first scan: {first_time:?} (reread {})", first.stats.reread);
    println!(
        "second scan: {second_time:?} (reread {}, cached {})",
        second.stats.reread, second.stats.cached
    );
    assert_eq!(first.manifest, second.manifest);
    assert_eq!(second.stats.reread, 0);
}

#[cfg(unix)]
fn chmod(root: &Path, rel: &str, mode: u32) {
    std::fs::set_permissions(root.join(rel), std::fs::Permissions::from_mode(mode)).unwrap();
}

#[cfg(unix)]
fn mode_of(root: &Path, rel: &str) -> u32 {
    std::fs::symlink_metadata(root.join(rel))
        .unwrap()
        .permissions()
        .mode()
        & 0o7777
}

#[cfg(unix)]
#[test]
fn empty_directories_and_exact_modes_survive_scan_and_apply() {
    let fx = fx();
    let a = fx.dir("a");
    put(&a, "src/main.rs", "fn main() {}");
    std::fs::create_dir_all(a.join("src/vacio")).unwrap();
    std::fs::create_dir_all(a.join("hueco/mas/hondo")).unwrap();
    for (name, mode) in [
        ("plain", 0o644),
        ("tool", 0o755),
        ("secreto", 0o600),
        ("run.sh", 0o750),
        ("solo-lectura", 0o444),
        ("group", 0o664),
    ] {
        put(&a, name, name);
        chmod(&a, name, mode);
    }
    let m = fx.scan(&a);
    assert_eq!(
        paths(&m),
        [
            "group",
            "hueco/mas/hondo",
            "plain",
            "run.sh",
            "secreto",
            "solo-lectura",
            "src/main.rs",
            "src/vacio",
            "tool"
        ]
    );
    assert_eq!(m.get(&rel("src/vacio")).unwrap().kind, EntryKind::Dir);
    // Ordinary modes add nothing to the entry; the others are kept exactly.
    let modes: Vec<(&str, Option<u16>)> = [
        "plain",
        "tool",
        "secreto",
        "run.sh",
        "solo-lectura",
        "group",
    ]
    .into_iter()
    .map(|n| (n, m.get(&rel(n)).unwrap().mode))
    .collect();
    assert_eq!(
        modes,
        [
            ("plain", None),
            ("tool", None),
            ("secreto", Some(0o600)),
            ("run.sh", Some(0o750)),
            ("solo-lectura", Some(0o444)),
            ("group", Some(0o664)),
        ]
    );
    assert_eq!(
        m.get(&rel("run.sh")).unwrap().kind,
        EntryKind::File { executable: true }
    );

    let b = fx.dir("b");
    let out = apply(&b, &Manifest::new(), &m, &fx.store).unwrap();
    assert!(out.skipped_dirty.is_empty(), "{out:?}");
    assert!(b.join("src/vacio").is_dir() && b.join("hueco/mas/hondo").is_dir());
    for (name, mode) in [
        ("plain", 0o644),
        ("tool", 0o755),
        ("secreto", 0o600),
        ("run.sh", 0o750),
        ("solo-lectura", 0o444),
        ("group", 0o664),
    ] {
        assert_eq!(mode_of(&b, name), mode, "{name}");
    }
    let again = fx.scan(&b);
    assert_eq!(again, m);
    assert_eq!(again.hash(), m.hash());
    // A second apply finds everything as wanted: nothing to do, nothing dirty.
    let out = apply(&b, &m, &m, &fx.store).unwrap();
    assert!(
        out.written.is_empty() && out.skipped_dirty.is_empty(),
        "{out:?}"
    );

    // Only the mode changes: it is a change like any other.
    chmod(&b, "secreto", 0o640);
    let changed = fx.scan(&b);
    assert_ne!(changed, m);
    assert_eq!(changed.get(&rel("secreto")).unwrap().mode, Some(0o640));
}

#[test]
fn a_kept_empty_directory_is_not_removed_with_its_last_file() {
    let fx = fx();
    let (a, b) = (fx.dir("a"), fx.dir("b"));
    put(&a, "keep/x.txt", "x");
    put(&a, "drop/y.txt", "y");
    put(&b, "keep/.placeholder-removed", "");
    std::fs::remove_file(b.join("keep/.placeholder-removed")).unwrap();
    std::fs::create_dir_all(b.join("drop")).unwrap();
    std::fs::remove_dir(b.join("drop")).unwrap();
    let ma = fx.scan(&a);
    let mb = fx.scan(&b);
    assert_eq!(
        paths(&mb),
        ["keep"],
        "an emptied directory is an empty directory"
    );
    let out = apply(&a, &ma, &mb, &fx.store).unwrap();
    assert!(out.skipped_dirty.is_empty(), "{out:?}");
    assert!(a.join("keep").is_dir(), "wanted empty, so it stays");
    assert!(
        !a.join("drop").exists(),
        "not wanted, so it goes with its last file"
    );
    assert_eq!(fx.scan(&a), mb);
}

// --- the scanned folder (warm state) and racy timestamps ---

/// A scan that must agree with a scan from nothing.
fn assert_matches_cold(fx: &Fx, d: &Path, cache: &mut StatCache, what: &str) -> crate::ScanOutcome {
    let warm = scan(d, &fx.store, cache).unwrap();
    let cold = scan(d, &fx.store, &mut StatCache::new()).unwrap();
    assert_eq!(warm.manifest, cold.manifest, "{what}");
    warm
}

fn warmed(fx: &Fx, d: &Path) -> StatCache {
    let mut cache = StatCache::new();
    scan(d, &fx.store, &mut cache).unwrap();
    settle();
    scan(d, &fx.store, &mut cache).unwrap();
    settle();
    let again = scan(d, &fx.store, &mut cache).unwrap();
    assert_eq!(again.stats.reread, 0);
    assert!(cache.warm_len() > 0, "the folder should be remembered");
    cache
}

#[cfg(unix)]
#[test]
fn a_remembered_folder_shows_every_kind_of_change() {
    let fx = fx();
    let d = fx.dir("a");
    for i in 0..20 {
        put(
            &d,
            &format!("src/m{}/f{i}.txt", i % 4),
            &format!("content {i}"),
        );
    }
    put(&d, "run.sh", "#!/bin/sh\n");
    jig_fs::os::symlink("run.sh", d.join("link")).unwrap();
    put(&d, ".gitignore", "*.log\n");
    let mut cache = warmed(&fx, &d);

    // Edited, different size.
    put(&d, "src/m1/f1.txt", "a much longer replacement");
    let out = assert_matches_cold(&fx, &d, &mut cache, "edit");
    assert_eq!(out.stats.reread, 1);
    assert_eq!(
        out.manifest.get(&rel("src/m1/f1.txt")).unwrap().hash,
        Hash::of(b"a much longer replacement")
    );
    settle();

    // Edited with the same size and the old modification time restored: the change time tells.
    let old = lstat(&d.join("src/m2/f2.txt")).unwrap().mtime_ns;
    put(&d, "src/m2/f2.txt", "content X");
    set_mtime_ns(&d.join("src/m2/f2.txt"), old).unwrap();
    let out = assert_matches_cold(&fx, &d, &mut cache, "same size, restored mtime");
    assert_eq!(
        out.manifest.get(&rel("src/m2/f2.txt")).unwrap().hash,
        Hash::of(b"content X")
    );
    settle();
    assert_matches_cold(&fx, &d, &mut cache, "settled");
    settle();

    // Mode bit.
    std::fs::set_permissions(
        d.join("src/m0/f0.txt"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    assert_matches_cold(&fx, &d, &mut cache, "chmod");
    settle();
    assert_matches_cold(&fx, &d, &mut cache, "settled");
    settle();

    // Created, removed, renamed; a new directory; a removed directory.
    put(&d, "src/m3/new.txt", "new");
    assert_matches_cold(&fx, &d, &mut cache, "created");
    settle();
    assert_matches_cold(&fx, &d, &mut cache, "settled");
    settle();
    std::fs::remove_file(d.join("src/m3/new.txt")).unwrap();
    assert_matches_cold(&fx, &d, &mut cache, "removed");
    settle();
    assert_matches_cold(&fx, &d, &mut cache, "settled");
    settle();
    std::fs::rename(d.join("src/m0/f0.txt"), d.join("src/m0/renamed.txt")).unwrap();
    let out = assert_matches_cold(&fx, &d, &mut cache, "renamed");
    assert!(out.manifest.get(&rel("src/m0/renamed.txt")).is_some());
    assert!(out.manifest.get(&rel("src/m0/f0.txt")).is_none());
    settle();
    assert_matches_cold(&fx, &d, &mut cache, "settled");
    settle();
    put(&d, "deep/er/still/x.txt", "x");
    assert_matches_cold(&fx, &d, &mut cache, "new directories");
    settle();
    assert_matches_cold(&fx, &d, &mut cache, "settled");
    settle();
    std::fs::remove_dir_all(d.join("deep")).unwrap();
    assert_matches_cold(&fx, &d, &mut cache, "removed directory");
    settle();
    assert_matches_cold(&fx, &d, &mut cache, "settled");
    settle();

    // A symlink pointed elsewhere.
    std::fs::remove_file(d.join("link")).unwrap();
    jig_fs::os::symlink("src", d.join("link")).unwrap();
    assert_matches_cold(&fx, &d, &mut cache, "symlink");
    settle();
    assert_matches_cold(&fx, &d, &mut cache, "settled");
    settle();

    // A rule file edited in place: files it now ignores leave the photo, with no directory touched.
    put(&d, "src/m1/debug.log", "log");
    settle();
    let with_log = assert_matches_cold(&fx, &d, &mut cache, "ignored by the rule");
    assert!(with_log.manifest.get(&rel("src/m1/debug.log")).is_none());
    settle();
    assert_matches_cold(&fx, &d, &mut cache, "settled");
    settle();
    put(&d, ".gitignore", "*.txt\n");
    let out = assert_matches_cold(&fx, &d, &mut cache, "rule file edited");
    assert!(out.manifest.get(&rel("src/m1/f1.txt")).is_none());
    assert!(out.manifest.get(&rel("src/m1/debug.log")).is_some());
}

#[test]
fn a_scan_right_after_a_write_cannot_prove_the_file_unchanged() {
    let fx = fx();
    let d = fx.dir("a");
    put(&d, "a.txt", "aaaa");
    let mut cache = StatCache::new();
    scan(&d, &fx.store, &mut cache).unwrap();
    // Rewritten at once with the same size and the same modification time: the file looks identical
    // to a stat that only compares times, and the scan must still catch it.
    let stamp = lstat(&d.join("a.txt")).unwrap().mtime_ns;
    put(&d, "a.txt", "bbbb");
    set_mtime_ns(&d.join("a.txt"), stamp).unwrap();
    let out = scan(&d, &fx.store, &mut cache).unwrap();
    assert_eq!(
        out.stats.reread, 1,
        "a racy file is read again, not trusted"
    );
    assert_eq!(
        out.manifest.get(&rel("a.txt")).unwrap().hash,
        Hash::of(b"bbbb")
    );
    // Read again while still recent: still not trusted. Once it is old enough it is read one more time
    // and from then on taken from the cache.
    assert_eq!(scan(&d, &fx.store, &mut cache).unwrap().stats.reread, 1);
    settle();
    assert_eq!(scan(&d, &fx.store, &mut cache).unwrap().stats.reread, 1);
    assert_eq!(scan(&d, &fx.store, &mut cache).unwrap().stats.reread, 0);
}

#[test]
fn a_remembered_folder_is_checked_against_the_store_it_is_scanned_into() {
    let fx = fx();
    let d = fx.dir("a");
    put(&d, "a.txt", "1");
    put(&d, "b/b.txt", "2");
    let mut cache = warmed(&fx, &d);
    let other = Store::create(fx._home.path(), "q").unwrap();
    let out = scan(&d, &other, &mut cache).unwrap();
    assert_eq!(out.stats.reread, 2);
    assert!(other.contains(&Hash::of(b"1")) && other.contains(&Hash::of(b"2")));
}

#[test]
fn bumping_the_epoch_makes_a_remembered_folder_check_that_its_contents_are_still_stored() {
    let fx = fx();
    let d = fx.dir("a");
    put(&d, "a.txt", "1");
    let mut cache = warmed(&fx, &d);
    std::fs::remove_file(fx.store.get_path(&Hash::of(b"1"))).unwrap();
    crate::bump_epoch();
    let out = scan(&d, &fx.store, &mut cache).unwrap();
    assert_eq!(out.stats.reread, 1);
    assert!(fx.store.contains(&Hash::of(b"1")));
}

#[test]
fn an_unchanged_remembered_folder_hands_back_the_manifest_hash_the_caller_noted() {
    let fx = fx();
    let d = fx.dir("a");
    put(&d, "a.txt", "1");
    let mut cache = warmed(&fx, &d);
    let first = scan(&d, &fx.store, &mut cache).unwrap();
    assert_eq!(first.manifest_hash, None);
    let hash = fx.store.put_manifest(&first.manifest).unwrap();
    cache.note_manifest_hash(hash);
    assert_eq!(
        scan(&d, &fx.store, &mut cache).unwrap().manifest_hash,
        Some(hash)
    );
    settle();
    put(&d, "a.txt", "22");
    assert_eq!(scan(&d, &fx.store, &mut cache).unwrap().manifest_hash, None);
}

#[test]
fn dropping_the_remembered_folder_frees_it_and_the_next_scan_rebuilds_it() {
    let fx = fx();
    let d = fx.dir("a");
    put(&d, "a.txt", "1");
    let mut cache = warmed(&fx, &d);
    cache.drop_warm();
    assert_eq!(cache.warm_len(), 0);
    let out = scan(&d, &fx.store, &mut cache).unwrap();
    assert_eq!(out.stats.reread, 0);
    assert_eq!(cache.warm_len(), 1);
}

#[cfg(unix)]
#[test]
fn the_warm_scan_keeps_empty_directories_and_sees_a_chmod() {
    let fx = fx();
    let d = fx.dir("a");
    put(&d, "a.txt", "1");
    std::fs::create_dir_all(d.join("vacio")).unwrap();
    let mut cache = warmed(&fx, &d);
    let out = assert_matches_cold(&fx, &d, &mut cache, "unchanged");
    assert_eq!(
        out.manifest.get(&rel("vacio")).unwrap().kind,
        EntryKind::Dir
    );
    chmod(&d, "a.txt", 0o600);
    settle();
    let out = assert_matches_cold(&fx, &d, &mut cache, "chmod");
    assert_eq!(out.manifest.get(&rel("a.txt")).unwrap().mode, Some(0o600));
    assert!(
        out.manifest.get(&rel("vacio")).is_some(),
        "still there after a content-only rescan"
    );
    settle();
    put(&d, "vacio/x.txt", "now it holds something");
    let out = assert_matches_cold(&fx, &d, &mut cache, "filled");
    assert_eq!(paths(&out.manifest), ["a.txt", "vacio/x.txt"]);
}

/// Scans `cache` and checks it against a scan from nothing; returns `(outcome, full walks it did)`.
fn check_partial(
    fx: &Fx,
    d: &Path,
    cache: &mut StatCache,
    what: &str,
) -> (crate::ScanOutcome, u64) {
    let before = cache.walk_counts().0;
    let out = assert_matches_cold(fx, d, cache, what);
    (out, cache.walk_counts().0 - before)
}

/// A change that must be found by listing only the changed directories, never by walking it all.
fn expect_partial(fx: &Fx, d: &Path, cache: &mut StatCache, what: &str) -> crate::ScanOutcome {
    let before = cache.walk_counts();
    let (out, full) = check_partial(fx, d, cache, what);
    assert_eq!(full, 0, "{what}: should not walk the whole folder");
    assert!(
        cache.walk_counts().1 > before.1,
        "{what}: should list the changed directories"
    );
    settle();
    let (_, full) = check_partial(fx, d, cache, what);
    assert_eq!(full, 0, "{what} (settled)");
    settle();
    out
}

fn tree_fixture(d: &Path) {
    for i in 0..24 {
        put(
            d,
            &format!("src/m{}/f{i}.txt", i % 4),
            &format!("content {i}"),
        );
        put(
            d,
            &format!("lib/x{}/y/z{i}.txt", i % 3),
            &format!("lib {i}"),
        );
    }
    put(d, ".gitignore", "*.log\nbuild/\n");
}

#[test]
fn creating_removing_and_renaming_files_lists_only_the_changed_directories() {
    let fx = fx();
    let d = fx.dir("a");
    tree_fixture(&d);
    let mut cache = warmed(&fx, &d);

    put(&d, "src/m1/new.txt", "new");
    let out = expect_partial(&fx, &d, &mut cache, "created");
    assert!(out.manifest.get(&rel("src/m1/new.txt")).is_some());
    std::fs::remove_file(d.join("src/m2/f2.txt")).unwrap();
    let out = expect_partial(&fx, &d, &mut cache, "removed");
    assert!(out.manifest.get(&rel("src/m2/f2.txt")).is_none());
    std::fs::rename(d.join("src/m0/f0.txt"), d.join("src/m0/renamed.txt")).unwrap();
    expect_partial(&fx, &d, &mut cache, "renamed inside a directory");
    std::fs::rename(d.join("src/m3/f3.txt"), d.join("lib/x1/moved.txt")).unwrap();
    let out = expect_partial(&fx, &d, &mut cache, "renamed between directories");
    assert!(out.manifest.get(&rel("lib/x1/moved.txt")).is_some());
    // The same name written again with other content after a delete.
    std::fs::remove_file(d.join("src/m1/new.txt")).unwrap();
    put(&d, "src/m1/new.txt", "again, longer");
    expect_partial(&fx, &d, &mut cache, "replaced");
    put(&d, "top.txt", "at the root");
    expect_partial(&fx, &d, &mut cache, "created at the root");
}

#[test]
fn deep_subtrees_directories_moved_whole_and_removed_whole() {
    let fx = fx();
    let d = fx.dir("a");
    tree_fixture(&d);
    let mut cache = warmed(&fx, &d);

    for i in 0..5 {
        put(&d, &format!("new/a/b/c/d/f{i}.txt"), &format!("deep {i}"));
    }
    let out = expect_partial(&fx, &d, &mut cache, "deep subtree created");
    assert!(out.manifest.get(&rel("new/a/b/c/d/f4.txt")).is_some());
    std::fs::rename(d.join("new/a"), d.join("lib/moved_a")).unwrap();
    let out = expect_partial(&fx, &d, &mut cache, "directory moved whole");
    assert!(out.manifest.get(&rel("lib/moved_a/b/c/d/f4.txt")).is_some());
    assert!(out.manifest.get(&rel("new/a/b/c/d/f4.txt")).is_none());
    std::fs::rename(d.join("lib/x0"), d.join("src/x0_moved")).unwrap();
    expect_partial(&fx, &d, &mut cache, "an existing directory moved");
    std::fs::remove_dir_all(d.join("lib/moved_a")).unwrap();
    let out = expect_partial(&fx, &d, &mut cache, "subtree removed");
    assert!(out.manifest.get(&rel("lib/moved_a/b/c/d/f0.txt")).is_none());
    // A directory replaced by a file of the same name, and the other way round.
    std::fs::remove_dir_all(d.join("src/m1")).unwrap();
    put(&d, "src/m1", "now a file");
    expect_partial(&fx, &d, &mut cache, "directory became a file");
    std::fs::remove_file(d.join("src/m1")).unwrap();
    put(&d, "src/m1/back.txt", "dir again");
    expect_partial(&fx, &d, &mut cache, "file became a directory");
}

#[test]
fn files_excluded_by_the_rules_stay_out_and_a_changed_rule_walks_everything() {
    let fx = fx();
    let d = fx.dir("a");
    tree_fixture(&d);
    let mut cache = warmed(&fx, &d);

    put(&d, "src/m1/trace.log", "ignored");
    put(&d, "build/out/x.txt", "ignored dir");
    let out = expect_partial(&fx, &d, &mut cache, "excluded files created");
    assert!(out.manifest.get(&rel("src/m1/trace.log")).is_none());
    assert!(out.manifest.get(&rel("build/out/x.txt")).is_none());
    // A rule file created inside a directory changes what is below it: full walk, still right.
    put(&d, "src/m2/.gitignore", "f2.txt\n");
    let (out, full) = check_partial(&fx, &d, &mut cache, "rule file created");
    assert_eq!(full, 1);
    assert!(out.manifest.get(&rel("src/m2/f2.txt")).is_none());
    settle();
    check_partial(&fx, &d, &mut cache, "settled");
    settle();
    put(&d, ".gitignore", "*.txt\n");
    let (_, full) = check_partial(&fx, &d, &mut cache, "root rule edited");
    assert_eq!(full, 1);
}

#[test]
fn a_directory_changed_a_moment_ago_is_listed_again_until_it_settles() {
    let fx = fx();
    let d = fx.dir("a");
    tree_fixture(&d);
    let mut cache = warmed(&fx, &d);

    // Two changes to the same directory with nothing in between that could tell them apart by time.
    put(&d, "src/m1/one.txt", "1");
    let (out, _) = check_partial(&fx, &d, &mut cache, "first");
    assert!(out.manifest.get(&rel("src/m1/one.txt")).is_some());
    put(&d, "src/m1/two.txt", "2");
    let (out, _) = check_partial(&fx, &d, &mut cache, "second, right after");
    assert!(out.manifest.get(&rel("src/m1/two.txt")).is_some());
    std::fs::remove_file(d.join("src/m1/one.txt")).unwrap();
    let (out, _) = check_partial(&fx, &d, &mut cache, "third, right after");
    assert!(out.manifest.get(&rel("src/m1/one.txt")).is_none());
}

#[test]
fn many_new_files_in_a_new_directory() {
    let fx = fx();
    let d = fx.dir("a");
    tree_fixture(&d);
    let mut cache = warmed(&fx, &d);
    for i in 0..300 {
        put(&d, &format!("gen/n{i}.txt"), &format!("n {i}"));
    }
    let out = expect_partial(&fx, &d, &mut cache, "300 new files");
    assert_eq!(out.stats.reread, 300);
}

#[test]
fn empty_directories_follow_the_listing_of_the_changed_directories() {
    let fx = fx();
    let d = fx.dir("a");
    tree_fixture(&d);
    std::fs::create_dir_all(d.join("empty/one")).unwrap();
    let mut cache = warmed(&fx, &d);
    let is_dir = |m: &Manifest, p: &str| m.get(&rel(p)).is_some_and(|e| e.kind == EntryKind::Dir);

    std::fs::create_dir_all(d.join("src/m1/fresh_empty")).unwrap();
    let out = expect_partial(&fx, &d, &mut cache, "new empty directory");
    assert!(is_dir(&out.manifest, "src/m1/fresh_empty"));
    put(&d, "empty/one/now_full.txt", "x");
    let out = expect_partial(&fx, &d, &mut cache, "an empty directory got a file");
    assert!(!is_dir(&out.manifest, "empty/one"));
    std::fs::remove_file(d.join("empty/one/now_full.txt")).unwrap();
    let out = expect_partial(&fx, &d, &mut cache, "a directory lost its last file");
    assert!(is_dir(&out.manifest, "empty/one"));
    std::fs::remove_dir(d.join("src/m1/fresh_empty")).unwrap();
    let out = expect_partial(&fx, &d, &mut cache, "an empty directory removed");
    assert!(!is_dir(&out.manifest, "src/m1/fresh_empty"));
    // Removing the only child leaves its parent empty.
    std::fs::remove_dir(d.join("empty/one")).unwrap();
    let out = expect_partial(&fx, &d, &mut cache, "the parent became empty");
    assert!(is_dir(&out.manifest, "empty"));
}

#[test]
fn many_new_files_are_read_together_and_give_the_same_state_as_one_by_one() {
    let fx = fx();
    let d = fx.dir("a");
    let body = |i: usize| format!("file {} of the crowd", i % 150);
    for i in 0..300 {
        put(&d, &format!("d{}/f{i:03}.txt", i % 7), &body(i));
    }
    jig_fs::os::symlink("d0/f000.txt", d.join("link")).unwrap();
    let mut cache = StatCache::new();
    let first = scan(&d, &fx.store, &mut cache).unwrap();
    assert_eq!(first.stats.reread, 300);
    for i in 0..300 {
        let e = &first.manifest.entries[&rel(&format!("d{}/f{i:03}.txt", i % 7))];
        assert_eq!(e.hash, Hash::of(body(i).as_bytes()));
        assert!(fx.store.has_content(&e.hash, body(i).len() as u64));
    }
    // 150 distinct contents and the link target, each reported once.
    let mut unique = first.new_blobs.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), first.new_blobs.len());
    assert_eq!(first.new_blobs.len(), 151);

    // A warm scan with many new files in a new directory and many edited ones.
    settle();
    scan(&d, &fx.store, &mut cache).unwrap();
    settle();
    for i in 0..200 {
        put(&d, &format!("fresh/n{i:03}.txt"), &format!("fresh {i}"));
    }
    for i in 0..100 {
        put(
            &d,
            &format!("d{}/f{i:03}.txt", i % 7),
            &format!("edited {i}"),
        );
    }
    let out = assert_matches_cold(&fx, &d, &mut cache, "many changes at once");
    assert_eq!(out.stats.reread, 300);
    assert_eq!(
        out.manifest.entries[&rel("fresh/n199.txt")].hash,
        Hash::of(b"fresh 199")
    );
    assert_eq!(
        out.manifest.entries[&rel("d3/f003.txt")].hash,
        Hash::of(b"edited 3")
    );
}

#[test]
fn a_rule_file_that_is_a_link_or_huge_is_not_read() {
    let fx = fx();
    let d = fx.dir("a");
    put(&d, "rules.txt", "keep.txt\n");
    put(&d, "keep.txt", "x");
    jig_fs::os::symlink("rules.txt", d.join(".jigignore")).unwrap();
    // Endless: reading it would take all the memory.
    jig_fs::os::symlink("/dev/zero", d.join(".gitignore")).unwrap();
    put(&d, "sub/keep.txt", "x");
    assert_eq!(
        paths(&fx.scan(&d)),
        [
            ".gitignore",
            ".jigignore",
            "keep.txt",
            "rules.txt",
            "sub/keep.txt"
        ]
    );
    // A huge one is not skipped: applying the rest without it would let in what it keeps out.
    let huge = "keep.txt\n".repeat(200_000);
    put(&d, "sub/.ignore", &huge);
    let mut cache = StatCache::new();
    let e = scan(&d, &fx.store, &mut cache).unwrap_err();
    assert_over_budget(e, "rule_file_bytes", "sub/.ignore");
}

#[test]
fn nothing_is_written_or_removed_through_another_spelling_of_an_entry() {
    let fx = fx();
    let d = fx.dir("a");
    put(&d, "gross/ledger.txt", "original\n");
    // Only a disk that folds names resolves the other spelling; on the rest the two are apart.
    if !d.join("gro\u{1e9e}").exists() {
        return;
    }
    let other = rel("gro\u{1e9e}/ledger.txt");
    let entry = Entry {
        mode: None,
        kind: EntryKind::File { executable: false },
        hash: fx.store.put_bytes(b"original\n").unwrap(),
        size: 9,
    };
    let evil = Entry {
        hash: fx.store.put_bytes(b"evil\n").unwrap(),
        size: 5,
        ..entry
    };
    let mut held = Manifest::new();
    held.insert(other.clone(), entry);
    let mut wanted = Manifest::new();
    wanted.insert(other.clone(), evil);
    for to in [&wanted, &Manifest::new()] {
        let out = apply(&d, &held, to, &fx.store).unwrap();
        assert_eq!(out.skipped_dirty, std::slice::from_ref(&other));
        assert!(out.written.is_empty() && out.deleted.is_empty());
        assert_eq!(
            std::fs::read_to_string(d.join("gross/ledger.txt")).unwrap(),
            "original\n"
        );
    }
}

fn assert_over_budget(e: jig_types::JigError, limit: &str, path: &str) {
    assert_eq!(e.code, ErrorCode::InvalidArgument, "{e:?}");
    assert_eq!(e.details["reason"], "ignore_rules_over_budget", "{e:?}");
    assert_eq!(e.details["limit"], limit, "{e:?}");
    assert_eq!(e.details["path"], path, "{e:?}");
}

/// A rule file of `bytes` bytes that ignores `secret`.
fn padded_rules(bytes: u64) -> String {
    let mut text = String::from("secret\n#");
    text.push_str(&"x".repeat(bytes as usize - text.len()));
    text
}

#[test]
fn a_rule_file_over_its_budget_is_an_error_never_a_silent_drop() {
    let fx = fx();
    let d = fx.dir("a");
    put(&d, "secret", "do not publish");
    put(&d, ".jigignore", &padded_rules(crate::MAX_RULE_BYTES + 1));
    let e = scan(&d, &fx.store, &mut StatCache::new()).unwrap_err();
    assert_over_budget(e, "rule_file_bytes", ".jigignore");
    let e = ignored_among(&d, [&rel("secret")]).unwrap_err();
    assert_over_budget(e, "rule_file_bytes", ".jigignore");
    let bytes = padded_rules(crate::MAX_RULE_BYTES + 1).into_bytes();
    let e = crate::TreeRules::new([(rel(".jigignore"), bytes)])
        .err()
        .unwrap();
    assert_over_budget(e, "rule_file_bytes", ".jigignore");
    // At the limit the rules apply.
    put(&d, ".jigignore", &padded_rules(crate::MAX_RULE_BYTES));
    assert_eq!(paths(&fx.scan(&d)), [".jigignore"]);
}

#[test]
fn the_rule_files_of_a_tree_share_a_byte_budget() {
    let fx = fx();
    let d = fx.dir("a");
    for i in 0..5 {
        let rules = padded_rules(crate::MAX_RULE_BYTES);
        put(&d, &format!("d{i}/.gitignore"), &rules);
    }
    let e = scan(&d, &fx.store, &mut StatCache::new()).unwrap_err();
    assert_eq!(e.details["limit"], "tree_rule_bytes", "{e:?}");
}

#[test]
fn the_rule_files_of_a_tree_share_a_pattern_budget() {
    let fx = fx();
    let d = fx.dir("a");
    let half = "p\n".repeat(crate::MAX_TREE_RULE_PATTERNS / 2 + 1);
    put(&d, ".gitignore", &half);
    put(&d, "sub/.jigignore", &half);
    let e = scan(&d, &fx.store, &mut StatCache::new()).unwrap_err();
    assert_over_budget(e, "tree_rule_patterns", "sub/.jigignore");
}

#[test]
fn a_new_directory_over_the_rule_budget_fails_a_warm_scan() {
    let fx = fx();
    let d = fx.dir("a");
    put(&d, "src/a.rs", "1");
    let mut cache = StatCache::new();
    settle();
    scan(&d, &fx.store, &mut cache).unwrap();
    put(
        &d,
        "new/.jigignore",
        &padded_rules(crate::MAX_RULE_BYTES + 1),
    );
    let e = scan(&d, &fx.store, &mut cache).unwrap_err();
    assert_over_budget(e, "rule_file_bytes", "new/.jigignore");
}

#[test]
fn a_rule_file_added_to_a_warm_tree_is_charged_with_the_whole_tree() {
    let fx = fx();
    let d = fx.dir("a");
    for i in 0..4 {
        let rules = padded_rules(crate::MAX_RULE_BYTES);
        put(&d, &format!("d{i}/.gitignore"), &rules);
    }
    put(&d, "other/a.rs", "1");
    let mut cache = StatCache::new();
    settle();
    scan(&d, &fx.store, &mut cache).unwrap();
    // Only `other/` changes; the four that fill the budget are not listed again.
    put(&d, "other/.gitignore", "x\n");
    let e = scan(&d, &fx.store, &mut cache).unwrap_err();
    assert_eq!(e.details["limit"], "tree_rule_bytes", "{e:?}");
}

#[test]
fn an_apply_over_the_rule_budget_writes_and_removes_nothing() {
    let fx = fx();
    let src = fx.dir("src");
    put(&src, "a.txt", "new");
    put(&src, "z/new.txt", "new");
    let to = fx.scan(&src);
    let d = fx.dir("folder");
    put(&d, "gone.txt", "old");
    let from = fx.scan(&d);
    put(&d, "z/.gitignore", &padded_rules(crate::MAX_RULE_BYTES + 1));
    let e = apply(&d, &from, &to, &fx.store).unwrap_err();
    assert_over_budget(e, "rule_file_bytes", "z/.gitignore");
    assert!(!d.join("a.txt").exists());
    assert!(d.join("gone.txt").exists());
}

#[test]
fn what_an_apply_writes_and_removes_is_flushed_before_it_returns() {
    let fx = fx();
    let from = fx.dir("from");
    put(&from, "a.txt", "uno");
    put(&from, "d/e/b.txt", "dos");
    let to = fx.scan(&from);
    let dst = fx.dir("dst");
    crate::apply::FLUSHED.with_borrow_mut(Vec::clear);
    apply(&dst, &Manifest::default(), &to, &fx.store).unwrap();
    apply(&dst, &to, &Manifest::default(), &fx.store).unwrap();
    apply(&dst, &Manifest::default(), &Manifest::default(), &fx.store).unwrap();
    let dirs: Vec<String> = ["", "d", "d/e"].map(String::from).to_vec();
    let written: Vec<String> = ["a.txt", "d/e/b.txt"].map(String::from).to_vec();
    assert_eq!(
        crate::apply::FLUSHED.with_borrow(Vec::clone),
        [(written, dirs.clone()), (Vec::new(), dirs)],
        "once per apply that changed something"
    );
}

/// The scan after `apply` must not open, clone and hash again what `apply` just wrote.
#[test]
fn what_apply_wrote_is_not_read_again_by_the_next_scan() {
    let fx = fx();
    let (a, b) = (fx.dir("a"), fx.dir("b"));
    for i in 0..40 {
        put(
            &a,
            &format!("d{}/e/f{i}.txt", i % 4),
            &format!("content {i}"),
        );
    }
    let tree = fx.scan(&a);
    let done = apply(&b, &Manifest::new(), &tree, &fx.store).unwrap();
    settle();
    let mut cache = StatCache::new();
    cache.seed(&done);
    let out = scan(&b, &fx.store, &mut cache).unwrap();
    assert_eq!((out.stats.reread, out.stats.cached), (0, 40));
    assert_eq!(out.manifest, tree);
    // A warm folder brought up to date does not read them again either.
    for i in 0..10 {
        put(&a, &format!("d0/e/n{i}.txt"), &format!("new {i}"));
        put(
            &a,
            &format!("d{}/e/f{i}.txt", i % 4),
            &format!("changed {i}"),
        );
    }
    let next = fx.scan(&a);
    let done = apply(&b, &tree, &next, &fx.store).unwrap();
    settle();
    cache.seed(&done);
    let out = scan(&b, &fx.store, &mut cache).unwrap();
    assert_eq!(out.stats.reread, 0);
    assert_eq!(out.manifest, next);
}

#[test]
fn a_write_too_recent_or_written_over_is_read_again() {
    let fx = fx();
    let (a, b) = (fx.dir("a"), fx.dir("b"));
    put(&a, "f.txt", "from the trunk");
    let tree = fx.scan(&a);
    let done = apply(&b, &Manifest::new(), &tree, &fx.store).unwrap();
    // Seeded in the same instant as the write: nothing proves it unchanged.
    let mut cache = StatCache::new();
    cache.seed(&done);
    assert!(cache.is_empty());
    settle();
    cache.seed(&done);
    put(&b, "f.txt", "from the agent");
    let out = scan(&b, &fx.store, &mut cache).unwrap();
    assert_eq!(out.stats.reread, 1);
    assert_eq!(
        out.manifest.get(&rel("f.txt")).unwrap().hash,
        Hash::of(b"from the agent")
    );
}

#[cfg(unix)]
#[test]
fn a_big_remembered_folder_is_checked_in_blocks_and_sees_what_a_cold_scan_sees() {
    let fx = fx();
    let d = fx.dir("a");
    // Runs of files longer than a block, runs of one, and subdirectories in between.
    for i in 0..700 {
        put(&d, &format!("wide/f{i:03}"), "w");
    }
    for i in 0..60 {
        for name in ["a", "a1", "a2", "a3"] {
            put(&d, &format!("tree/m{i:02}/{name}"), name);
        }
        put(&d, &format!("tree/m{i:02}/sub/b"), "b");
        put(&d, &format!("tree/m{i:02}/z"), "z");
    }
    let mut cache = warmed(&fx, &d);
    let out = assert_matches_cold(&fx, &d, &mut cache, "nothing");
    assert_eq!(out.stats.cached, 1060);

    put(&d, "wide/f000", "first");
    put(&d, "wide/f699", "last");
    put(&d, "tree/m31/sub/b", "deep");
    std::fs::set_permissions(d.join("tree/m59/z"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let out = assert_matches_cold(&fx, &d, &mut cache, "edits");
    assert_eq!(out.stats.reread, 4);
    settle();
    assert_matches_cold(&fx, &d, &mut cache, "settled");
    settle();

    // A directory moved away and a link to it left in its place: its files are the same files.
    std::fs::rename(d.join("tree/m07"), d.join("moved")).unwrap();
    jig_fs::os::symlink("../moved", d.join("tree/m07")).unwrap();
    let out = assert_matches_cold(&fx, &d, &mut cache, "directory replaced by a link");
    assert!(out.manifest.get(&rel("tree/m07/a")).is_none());
    assert!(out.manifest.get(&rel("moved/a")).is_some());
}

#[test]
fn a_walk_of_more_files_than_a_batch_takes_every_one_of_them() {
    let fx = fx();
    let d = fx.dir("a");
    const FILES: usize = 4300;
    for i in 0..FILES {
        put(&d, &format!("d{}/f{i}", i % 7), ["x", "yy", "zzz"][i % 3]);
    }
    let mut cache = StatCache::new();
    let first = scan(&d, &fx.store, &mut cache).unwrap();
    assert_eq!(first.stats.files, FILES);
    for i in 0..FILES {
        let entry = first.manifest.get(&rel(&format!("d{}/f{i}", i % 7)));
        let content = ["x", "yy", "zzz"][i % 3];
        assert_eq!(
            entry.map(|e| e.hash),
            Some(Hash::of(content.as_bytes())),
            "{i}"
        );
    }
    // As after a restart: the cache on disk names every content, and nothing is read again.
    settle();
    scan(&d, &fx.store, &mut cache).unwrap();
    let saved = fx.work.path().join("cache.json");
    cache.save(&saved).unwrap();
    let again = scan(&d, &fx.store, &mut StatCache::load(&saved).unwrap()).unwrap();
    assert_eq!((again.stats.cached, again.stats.reread), (FILES, 0));
    assert_eq!(again.manifest, first.manifest);
}

#[test]
fn the_shared_scan_answers_what_the_copying_one_does() {
    let fx = fx();
    let d = fx.dir("a");
    put(&d, "a.txt", "a");
    put(&d, "kept.log", "versioned");
    put(&d, "b/c.txt", "c");
    let base = fx.scan(&d);
    put(&d, ".gitignore", "*.log\n");

    let mut cache = warmed(&fx, &d);
    let mut plain = scan(&d, &fx.store, &mut cache).unwrap();
    let mut shared = cache.scan_shared(&d, &fx.store).unwrap();
    assert_eq!(*shared.manifest, plain.manifest);
    assert_eq!(shared.manifest_hash, plain.manifest_hash);

    let remembered = shared.manifest.clone();
    let added = crate::add_versioned(&d, &fx.store, &cache, &base, &mut plain.manifest).unwrap();
    let added_shared = cache
        .add_versioned_shared(&d, &fx.store, &base, &mut shared.manifest)
        .unwrap();
    assert!(added && added_shared);
    assert_eq!(*shared.manifest, plain.manifest);
    assert!(shared.manifest.get(&rel("kept.log")).is_some());
    // What the cache remembers is the disk, not what was added to it.
    assert!(remembered.get(&rel("kept.log")).is_none());
    assert_eq!(
        cache.scan_shared(&d, &fx.store).unwrap().manifest,
        remembered
    );

    // An edit does not reach a manifest already handed out.
    put(&d, "a.txt", "edited");
    let after = cache.scan_shared(&d, &fx.store).unwrap();
    assert_eq!(remembered.get(&rel("a.txt")).unwrap().hash, Hash::of(b"a"));
    assert_eq!(
        after.manifest.get(&rel("a.txt")).unwrap().hash,
        Hash::of(b"edited")
    );
}

// --- partial scans ---

fn only(paths: &[&str]) -> Vec<RelPath> {
    paths.iter().map(|p| rel(p)).collect()
}

#[test]
fn a_partial_scan_leaves_the_rest_for_the_next_whole_one_to_see() {
    let fx = fx();
    let d = fx.dir("a");
    for name in ["w/x", "edited/f", "removed/f", "removed/g", "added/f"] {
        put(&d, name, "before");
    }
    let mut cache = warmed(&fx, &d);
    let before = cache.scan_shared(&d, &fx.store).unwrap().manifest;

    put(&d, "w/x", "written");
    put(&d, "edited/f", "edited by the agent");
    std::fs::remove_file(d.join("removed/f")).unwrap();
    put(&d, "added/new", "new");
    let part = cache.scan_only(&d, &fx.store, &only(&["w/x"])).unwrap();
    let mut expected = (*before).clone();
    let written = scan(&d, &fx.store, &mut StatCache::new()).unwrap().manifest;
    expected.insert(rel("w/x"), *written.get(&rel("w/x")).unwrap());
    assert_eq!(*part.manifest, expected, "only what was listed is new");

    let whole = assert_matches_cold(&fx, &d, &mut cache, "after a partial scan");
    assert_eq!(whole.manifest, written);
}

#[test]
fn a_file_too_recent_to_trust_is_read_by_every_partial_scan() {
    let fx = fx();
    let d = fx.dir("a");
    put(&d, "r/doubt", "aaaa");
    // A time ahead of the clock is never old enough.
    let ahead = lstat(&d.join("r/doubt")).unwrap().mtime_ns + 3_600_000_000_000;
    set_mtime_ns(&d.join("r/doubt"), ahead).unwrap();
    settle();
    let mut cache = StatCache::new();
    scan(&d, &fx.store, &mut cache).unwrap();
    for content in ["bbbb", "cccc"] {
        put(&d, "r/doubt", content);
        set_mtime_ns(&d.join("r/doubt"), ahead).unwrap();
        let part = cache.scan_only(&d, &fx.store, &[]).unwrap();
        assert_eq!(part.stats.reread, 1, "{content}");
        let entry = part.manifest.get(&rel("r/doubt")).unwrap();
        assert_eq!(entry.hash, Hash::of(content.as_bytes()));
    }
}

#[test]
fn a_partial_scan_of_what_a_write_did_gives_what_a_whole_scan_gives() {
    let fx = fx();
    let d = fx.dir("a");
    for name in ["keep/f", "last/only/f", "two/gone", "two/stays", "swap"] {
        put(&d, name, name);
    }
    let from = fx.scan(&d);
    let mut to = from.clone();
    for gone in ["last/only/f", "two/gone", "swap"] {
        to.entries.remove(&rel(gone));
    }
    let new = *from.get(&rel("keep/f")).unwrap();
    for made in ["n1/n2/n3/f", "swap/inside", "keep/more"] {
        to.insert(rel(made), new);
    }
    let mut cache = warmed(&fx, &d);
    let done = apply(&d, &from, &to, &fx.store).unwrap();
    cache.seed(&done);
    let paths: Vec<RelPath> = (done.written.iter())
        .chain(&done.deleted)
        .chain(&done.removed_dirs)
        .cloned()
        .collect();
    let part = cache.scan_only(&d, &fx.store, &paths).unwrap();
    assert_eq!(*part.manifest, fx.scan(&d));
    assert_eq!(*part.manifest, to);
}

#[test]
fn a_listed_directory_is_taken_whole() {
    let fx = fx();
    let d = fx.dir("a");
    put(&d, "there/deep/f", "before");
    put(&d, "other", "o");
    let mut cache = warmed(&fx, &d);
    put(&d, "there/deep/f", "changed in place");
    put(&d, "fresh/a/b", "new");
    let part = cache
        .scan_only(&d, &fx.store, &only(&["there", "fresh"]))
        .unwrap();
    assert_eq!(*part.manifest, fx.scan(&d));
}

#[test]
fn a_partial_check_looks_at_the_paths_and_the_directories_above_them() {
    let fx = fx();
    let d = fx.dir("a");
    for dir in 0..20 {
        for file in 0..10 {
            put(&d, &format!("d{dir}/f{file}"), "x");
        }
    }
    let cache = warmed(&fx, &d);
    let warm = cache.warm.0.as_ref().unwrap();
    let looked = |only: Option<&Only<'_>>| warm.check(&d, fx.store.dir(), only).unwrap().looked;
    assert_eq!(looked(None), 1 + 20 + 200);
    let paths = only(&["d3/f4"]);
    // The folder, `d3` and the file.
    assert_eq!(looked(Some(&Only::new(&paths))), 3);
}

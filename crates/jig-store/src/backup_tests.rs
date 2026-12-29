use std::io::Write;
use std::path::{Path, PathBuf};

use jig_types::{
    Author, Change, ChangeOp, Entry, EntryKind, Hash, Manifest, RelPath, TxId, TxKind,
};

use super::*;

fn rel(s: &str) -> RelPath {
    RelPath::new(s).unwrap()
}

/// Appends record `id` to `store`: a manifest with three files, one of them new in every record, all
/// stored with their real hash and size.
fn add_record(store: &Store, id: u64) {
    let mut manifest = Manifest::new();
    let mut changes = Vec::new();
    for (path, body) in [
        ("README.md".to_string(), format!("readme {}", id / 2)),
        (
            format!("src/f{id}.rs"),
            format!("fn f{id}() {{}} // {}", "x".repeat(id as usize * 40)),
        ),
        ("data/big.bin".to_string(), "b".repeat(5000 + id as usize)),
    ] {
        let hash = store.put_bytes(body.as_bytes()).unwrap();
        let entry = Entry {
            kind: EntryKind::File { executable: false },
            hash,
            size: body.len() as u64,
            mode: None,
        };
        manifest.insert(rel(&path), entry);
        changes.push(Change {
            path: rel(&path),
            op: ChangeOp::Add(entry),
        });
    }
    let hash = store.put_manifest(&manifest).unwrap();
    store.sync_blobs().unwrap();
    store
        .append(&TxRecord {
            by_verifier: false,
            id: TxId(id),
            parent: TxId(id - 1),
            manifest: hash,
            changes,
            kind: TxKind::Land,
            motive: format!("motive {id}"),
            task: "task".into(),
            author: Author {
                agent: "a".into(),
                model: None,
                human: None,
                responsible: None,
            },
            folder: None,
            time_unix_ms: 1_700_000_000_000 + id,
            dossier: Default::default(),
        })
        .unwrap();
}

fn make_home(records: u64) -> (tempfile::TempDir, Store) {
    let home = tempfile::tempdir().unwrap();
    let store = Store::create(home.path(), "demo").unwrap();
    for id in 1..=records {
        add_record(&store, id);
    }
    let dir = project_dir(home.path(), "demo");
    fs::write(dir.join("server.json"), br#"{"template":"/x"}"#).unwrap();
    fs::create_dir_all(dir.join("receipts/abc")).unwrap();
    fs::write(dir.join("receipts/abc/run.json"), b"{}").unwrap();
    fs::create_dir_all(dir.join("verify")).unwrap();
    fs::write(dir.join("verify/state.json"), b"{\"green\":null}").unwrap();
    fs::write(dir.join("folders/demo-01.json"), b"{\"id\":\"demo-01\"}").unwrap();
    fs::write(dir.join("verify/.state.json.tmp.1"), b"half").unwrap();
    (home, store)
}

fn all_manifests(store: &Store) -> Vec<Manifest> {
    (1..=store.tip().0)
        .map(|i| store.manifest(TxId(i)).unwrap())
        .collect()
}

fn blob_files(project: &Path) -> Vec<(String, u64)> {
    let mut out = Vec::new();
    let blobs = project.join("blobs");
    let dirs = |root: PathBuf| fs::read_dir(root).into_iter().flatten().flatten();
    for dir in dirs(blobs.clone()).chain(dirs(blobs.join("manifests"))) {
        if dir.file_name().to_string_lossy().len() != 2 {
            continue;
        }
        for f in fs::read_dir(dir.path()).unwrap().flatten() {
            out.push((
                format!(
                    "{}{}",
                    dir.file_name().to_string_lossy(),
                    f.file_name().to_string_lossy()
                ),
                f.metadata().unwrap().len(),
            ));
        }
    }
    out.sort();
    out
}

fn first_blob_of(backup: &Path) -> PathBuf {
    let blobs = backup.join("projects/demo/blobs");
    for dir in fs::read_dir(&blobs).unwrap().flatten() {
        if dir.file_name().to_string_lossy().len() == 2
            && let Some(f) = fs::read_dir(dir.path()).unwrap().flatten().next()
        {
            return f.path();
        }
    }
    panic!("no blobs");
}

fn flip_byte(path: &Path, offset: u64) {
    jig_fs::os::set_mode(path, 0o644).unwrap();
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    let mut b = [0u8; 1];
    f.read_exact_at(&mut b, offset).unwrap();
    b[0] ^= 0x55;
    f.write_all_at(&b, offset).unwrap();
}

#[test]
fn utc_stamp_formats_known_instants() {
    assert_eq!(utc_stamp(0), "19700101T000000Z");
    assert_eq!(utc_stamp(1_797_700_000_000), "20261219T170640Z");
    assert_eq!(utc_stamp(951_782_400_000), "20000229T000000Z");
}

#[test]
fn backup_then_restore_gives_the_same_trunk() {
    let (home, store) = make_home(12);
    let dest = tempfile::tempdir().unwrap();
    let report = backup(home.path(), dest.path(), &BackupOptions::default()).unwrap();
    assert_eq!(report.manifest.projects[0].tip, 12);
    assert!(report.dir.join(MANIFEST_NAME).is_file());
    assert!(report.hashed > 0);
    // The dot-prefixed temporary of the state directory stayed out.
    assert!(
        !report
            .dir
            .join("projects/demo/verify/.state.json.tmp.1")
            .exists()
    );
    assert!(report.dir.join("projects/demo/verify/state.json").is_file());

    let target = tempfile::tempdir().unwrap();
    let new_home = target.path().join("home");
    let restored = restore(&report.dir, &new_home, &RestoreOptions::default()).unwrap();
    assert_eq!(restored.projects[0].tip, 12);

    let again = Store::open(&new_home, "demo").unwrap();
    assert_eq!(again.tip(), store.tip());
    assert_eq!(all_manifests(&again), all_manifests(&store));
    for id in 1..=12 {
        assert_eq!(
            again.record(TxId(id)).unwrap(),
            store.record(TxId(id)).unwrap()
        );
    }
    // Every blob of the original is there, byte for byte (same names, same sizes).
    assert_eq!(
        blob_files(&project_dir(&new_home, "demo")),
        blob_files(&project_dir(home.path(), "demo"))
    );
    let new_dir = project_dir(&new_home, "demo");
    assert!(new_dir.join("receipts/abc/run.json").is_file());
    assert!(new_dir.join("server.json").is_file());
    assert!(new_dir.join("folders/demo-01.json").is_file());
}

#[test]
fn restore_without_folders_leaves_the_cards_out() {
    let (home, _store) = make_home(2);
    let dest = tempfile::tempdir().unwrap();
    let report = backup(home.path(), dest.path(), &BackupOptions::default()).unwrap();
    let target = tempfile::tempdir().unwrap();
    let new_home = target.path().join("h");
    let options = RestoreOptions {
        folders: false,
        ..RestoreOptions::default()
    };
    restore(&report.dir, &new_home, &options).unwrap();
    let dir = project_dir(&new_home, "demo");
    assert!(dir.join("folders").is_dir());
    assert!(!dir.join("folders/demo-01.json").exists());
    assert_eq!(Store::open(&new_home, "demo").unwrap().tip(), TxId(2));
}

#[test]
fn a_backup_taken_while_the_server_appends_is_consistent() {
    let (home, store) = make_home(3);
    let store = std::sync::Arc::new(store);
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writer = {
        let (store, stop) = (store.clone(), stop.clone());
        std::thread::spawn(move || {
            let mut id = 4;
            while !stop.load(Ordering::SeqCst) && id < 400 {
                add_record(&store, id);
                id += 1;
            }
        })
    };
    let dest = tempfile::tempdir().unwrap();
    let mut tips = Vec::new();
    for _ in 0..4 {
        let report = backup(home.path(), dest.path(), &BackupOptions::default()).unwrap();
        tips.push(report.manifest.projects[0].tip);
        assert!(verify_backup(&report.dir, false, &[]).unwrap().ok());
    }
    stop.store(true, Ordering::SeqCst);
    writer.join().unwrap();
    let final_tip = store.tip().0;
    assert!(
        tips.iter().all(|&t| (3..=final_tip).contains(&t)),
        "{tips:?} {final_tip}"
    );
    // The last backup restores to a store whose manifests equal the live ones up to its tip.
    let (name, manifest) = list_backups(dest.path()).unwrap().pop().unwrap();
    let target = tempfile::tempdir().unwrap();
    let new_home = target.path().join("h");
    restore(
        &dest.path().join(name),
        &new_home,
        &RestoreOptions::default(),
    )
    .unwrap();
    let again = Store::open(&new_home, "demo").unwrap();
    assert_eq!(again.tip().0, manifest.projects[0].tip);
    for id in 1..=again.tip().0 {
        assert_eq!(
            again.manifest(TxId(id)).unwrap(),
            store.manifest(TxId(id)).unwrap()
        );
    }
}

#[test]
fn a_torn_tail_of_the_live_log_is_left_out_of_the_backup() {
    let (home, store) = make_home(4);
    let log_path = project_dir(home.path(), "demo").join("log/trunk.log");
    let before = fs::metadata(&log_path).unwrap().len();
    let mut f = OpenOptions::new().append(true).open(&log_path).unwrap();
    f.write_all(&[200, 0, 0, 0, 1, 2, 3, 4, b'{', b'"'])
        .unwrap();
    let dest = tempfile::tempdir().unwrap();
    let report = backup(home.path(), dest.path(), &BackupOptions::default()).unwrap();
    assert_eq!(report.manifest.projects[0].tip, 4);
    assert_eq!(report.manifest.projects[0].log_len, before);
    drop(store);
}

#[test]
fn a_flipped_byte_in_a_blob_is_detected_and_restores_nothing() {
    let (home, _store) = make_home(6);
    let dest = tempfile::tempdir().unwrap();
    let report = backup(home.path(), dest.path(), &BackupOptions::default()).unwrap();
    flip_byte(&first_blob_of(&report.dir), 0);

    let verified = verify_backup(&report.dir, false, &[]).unwrap();
    assert!(!verified.ok());
    assert!(
        verified.problems.iter().any(|p| p.contains("no coincide")),
        "{:?}",
        verified.problems
    );

    let target = tempfile::tempdir().unwrap();
    let new_home = target.path().join("h");
    let err = restore(&report.dir, &new_home, &RestoreOptions::default()).unwrap_err();
    assert_eq!(err.code, ErrorCode::Corrupt, "{err}");
    assert!(!new_home.exists());
    assert_eq!(
        fs::read_dir(target.path()).unwrap().count(),
        0,
        "no staging left"
    );
}

#[test]
fn a_damaged_log_a_cut_log_and_a_missing_blob_are_detected() {
    let (home, _store) = make_home(6);
    let dest = tempfile::tempdir().unwrap();
    let report = backup(home.path(), dest.path(), &BackupOptions::default()).unwrap();
    let log_path = report.dir.join("projects/demo/log/trunk.log");
    let original = fs::read(&log_path).unwrap();

    // A bit flipped inside the third record: its CRC fails and later records are still valid.
    flip_byte(&log_path, 12 + 2 * 400);
    let v = verify_backup(&report.dir, true, &[]).unwrap();
    assert!(!v.ok(), "damage in the middle");
    fs::write(&log_path, &original).unwrap();
    assert!(verify_backup(&report.dir, true, &[]).unwrap().ok());

    // Cut in the middle of the last record.
    fs::write(&log_path, &original[..original.len() - 30]).unwrap();
    let v = verify_backup(&report.dir, true, &[]).unwrap();
    assert!(!v.ok(), "cut log");
    assert!(
        v.problems
            .iter()
            .any(|p| p.contains("sobrantes") || p.contains("anotó")),
        "{:?}",
        v.problems
    );
    fs::write(&log_path, &original).unwrap();

    // A blob the trunk needs is gone.
    let blob = first_blob_of(&report.dir);
    fs::remove_file(&blob).unwrap();
    let v = verify_backup(&report.dir, true, &[]).unwrap();
    assert!(!v.ok(), "missing blob");
}

#[test]
fn a_backup_without_its_manifest_is_not_a_backup() {
    let (home, _store) = make_home(2);
    let dest = tempfile::tempdir().unwrap();
    let report = backup(home.path(), dest.path(), &BackupOptions::default()).unwrap();
    fs::remove_file(report.dir.join(MANIFEST_NAME)).unwrap();
    let target = tempfile::tempdir().unwrap();
    let err = restore(
        &report.dir,
        &target.path().join("h"),
        &RestoreOptions::default(),
    )
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);
    assert!(list_backups(dest.path()).unwrap().is_empty());
}

#[test]
fn restore_never_writes_over_an_existing_home() {
    let (home, _store) = make_home(2);
    let dest = tempfile::tempdir().unwrap();
    let report = backup(home.path(), dest.path(), &BackupOptions::default()).unwrap();
    // The home it came from, and any folder with something in it.
    let err = restore(&report.dir, home.path(), &RestoreOptions::default()).unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict);
    let busy = tempfile::tempdir().unwrap();
    fs::write(busy.path().join("keep.txt"), b"mine").unwrap();
    let err = restore(&report.dir, busy.path(), &RestoreOptions::default()).unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict);
    assert_eq!(fs::read(busy.path().join("keep.txt")).unwrap(), b"mine");
    // An empty directory is fine.
    let empty = tempfile::tempdir().unwrap();
    restore(&report.dir, empty.path(), &RestoreOptions::default()).unwrap();
    assert_eq!(Store::open(empty.path(), "demo").unwrap().tip(), TxId(2));
}

#[test]
fn retention_keeps_the_newest_backups_only() {
    let (home, _store) = make_home(2);
    let dest = tempfile::tempdir().unwrap();
    let mut names = Vec::new();
    for _ in 0..4 {
        let options = BackupOptions {
            keep: Some(2),
            ..BackupOptions::default()
        };
        let r = backup(home.path(), dest.path(), &options).unwrap();
        names.push(r.dir.file_name().unwrap().to_string_lossy().into_owned());
        std::thread::sleep(Duration::from_millis(5));
    }
    let left: Vec<String> = list_backups(dest.path())
        .unwrap()
        .into_iter()
        .map(|b| b.0)
        .collect();
    assert_eq!(left, names[2..].to_vec());
}

#[test]
fn a_project_subset_and_an_unknown_name() {
    let (home, _store) = make_home(2);
    Store::create(home.path(), "other").unwrap();
    let dest = tempfile::tempdir().unwrap();
    let options = BackupOptions {
        projects: vec!["other".into()],
        ..BackupOptions::default()
    };
    let r = backup(home.path(), dest.path(), &options).unwrap();
    assert_eq!(r.manifest.projects.len(), 1);
    assert_eq!(r.manifest.projects[0].tip, 0);
    let options = BackupOptions {
        projects: vec!["nope".into()],
        ..BackupOptions::default()
    };
    assert_eq!(
        backup(home.path(), dest.path(), &options).unwrap_err().code,
        ErrorCode::NotFound
    );
    // An empty project restores as an empty project.
    let target = tempfile::tempdir().unwrap();
    restore(&r.dir, &target.path().join("h"), &RestoreOptions::default()).unwrap();
    assert_eq!(
        Store::open(&target.path().join("h"), "other")
            .unwrap()
            .tip(),
        TxId(0)
    );
}

/// Moves every loose blob of project `demo` into a pack, the way `jig gc --repack` does.
fn repack(store: &Store) {
    store.mark_packs_allowed().unwrap();
    let hints = std::collections::HashMap::new();
    let live = |_: &Hash| true;
    let report = store
        .blobs()
        .repack(&crate::RepackOptions {
            grace: Duration::ZERO,
            max_depth: 50,
            is_live: &live,
            hints: &hints,
            dry_run: false,
            max_loose_bytes: None,
            keep_loose: &|_| false,
            keep_old_packs: false,
            cache_bytes: usize::MAX,
            pause: &|| {},
        })
        .unwrap();
    assert!(report.loose_packed > 0, "{report:?}");
}

#[test]
fn packs_are_copied_verified_and_restored() {
    let (home, store) = make_home(8);
    repack(&store);
    let loose = blob_files(&project_dir(home.path(), "demo"));
    assert!(loose.is_empty(), "everything is in a pack now: {loose:?}");
    let dest = tempfile::tempdir().unwrap();
    let report = backup(home.path(), dest.path(), &BackupOptions::default()).unwrap();
    assert!(report.manifest.projects[0].blobs > 0);
    let packs = report.dir.join("projects/demo/blobs/packs");
    let names: Vec<String> = fs::read_dir(&packs)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        names.iter().any(|n| n.ends_with(".pack")) && names.iter().any(|n| n.ends_with(".idx")),
        "{names:?}"
    );

    let v = verify_backup(&report.dir, false, &[]).unwrap();
    assert!(v.ok(), "{:?}", v.problems);
    assert!(
        v.hashed >= 20,
        "the objects of the pack were rebuilt and checked: {}",
        v.hashed
    );

    let target = tempfile::tempdir().unwrap();
    let new_home = target.path().join("h");
    restore(&report.dir, &new_home, &RestoreOptions::default()).unwrap();
    let again = Store::open(&new_home, "demo").unwrap();
    assert_eq!(again.info().format_version, crate::FORMAT_VERSION_ZSTD);
    for id in 1..=8 {
        assert_eq!(
            again.manifest(TxId(id)).unwrap(),
            store.manifest(TxId(id)).unwrap()
        );
    }

    // A flipped byte inside the pack is found by the deep check, and nothing is restored.
    let pack = fs::read_dir(&packs)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|e| e == "pack"))
        .unwrap();
    flip_byte(&pack, 40);
    let v = verify_backup(&report.dir, false, &[]).unwrap();
    assert!(!v.ok(), "damage in a pack");
    let other = target.path().join("h2");
    assert!(restore(&report.dir, &other, &RestoreOptions::default()).is_err());
    assert!(!other.exists());
}

#[test]
fn a_backup_taken_while_a_repack_moves_blobs_is_complete() {
    let (home, store) = make_home(10);
    let store = std::sync::Arc::new(store);
    let repacker = {
        let store = store.clone();
        std::thread::spawn(move || repack(&store))
    };
    let dest = tempfile::tempdir().unwrap();
    for _ in 0..3 {
        let report = backup(home.path(), dest.path(), &BackupOptions::default()).unwrap();
        assert!(verify_backup(&report.dir, false, &[]).unwrap().ok());
    }
    repacker.join().unwrap();
    let report = backup(home.path(), dest.path(), &BackupOptions::default()).unwrap();
    let target = tempfile::tempdir().unwrap();
    restore(
        &report.dir,
        &target.path().join("h"),
        &RestoreOptions::default(),
    )
    .unwrap();
}

#[test]
fn a_backup_that_names_a_path_is_not_restored() {
    let (home, _store) = make_home(2);
    let dest = tempfile::tempdir().unwrap();
    let report = backup(home.path(), dest.path(), &BackupOptions::default()).unwrap();
    let file = report.dir.join(MANIFEST_NAME);
    let original: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    let target = tempfile::tempdir().unwrap();
    for (pointer, value) in [
        ("/home_dirs", serde_json::json!(["../../fuera"])),
        ("/home_dirs", serde_json::json!(["/tmp"])),
        ("/projects/0/name", serde_json::json!("../../fuera")),
    ] {
        let mut bad = original.clone();
        *bad.pointer_mut(pointer).unwrap() = value;
        fs::write(&file, serde_json::to_vec(&bad).unwrap()).unwrap();
        let new_home = target.path().join("home");
        assert!(restore(&report.dir, &new_home, &RestoreOptions::default()).is_err());
        assert!(!new_home.exists());
    }
}

#[test]
fn a_backup_counts_what_it_copies_and_checks() {
    let (home, _store) = make_home(3);
    let blobs = blob_files(&home.path().join("projects/demo"));
    let files = blobs.len() as u64;
    let bytes: u64 = blobs.iter().map(|(_, len)| len).sum();
    assert!(files > 0 && bytes > 0);
    let progress = std::sync::Arc::new(BackupProgress::default());
    let dest = tempfile::tempdir().unwrap();
    let report = backup_with_progress(
        home.path(),
        dest.path(),
        &BackupOptions::default(),
        Some(progress.clone()),
    )
    .unwrap();
    let load = |a: &std::sync::atomic::AtomicU64| a.load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(load(&progress.files), files);
    assert!(load(&progress.manifests) > 0);
    assert_eq!(load(&progress.manifests_checked), load(&progress.manifests));
    assert!(
        verify_backup(&report.dir, false, &[])
            .unwrap()
            .problems
            .is_empty()
    );
}

/// What a power cut can leave behind: the right length, all zeros.
fn zero(blob: &Path) {
    let len = fs::metadata(blob).unwrap().len() as usize;
    jig_fs::os::set_mode(blob, 0o644).unwrap();
    fs::write(blob, vec![0u8; len]).unwrap();
}

#[test]
fn a_zeroed_blob_of_the_right_size_is_corruption_and_not_content() {
    let (home, store) = make_home(2);
    let body = "b".repeat(5002);
    let hash = Hash::of(body.as_bytes());
    let dest = tempfile::tempdir().unwrap();
    let good = backup(home.path(), dest.path(), &BackupOptions::default()).unwrap();
    zero(&store.get_path(&hash));

    let corrupt = |what: &str, e: jig_types::JigError| {
        assert_eq!(e.code, jig_types::ErrorCode::Corrupt, "{what}: {e:?}");
        assert!(e.message.contains(&hash.to_hex()), "{what}: {}", e.message);
    };
    corrupt("read", store.read(&hash).unwrap_err());
    let out = dest.path().join("out");
    corrupt("copy", store.copy_blob_to(&hash, &out).unwrap_err());
    assert!(!out.exists());
    corrupt("path", store.readable_path(&hash).unwrap_err());

    let e = backup(home.path(), dest.path(), &BackupOptions::default()).unwrap_err();
    assert_eq!(e.code, jig_types::ErrorCode::Corrupt, "{e:?}");
    assert!(e.message.contains("data/big.bin"), "{}", e.message);

    // Storing the same content again repairs it.
    assert_eq!(store.put_bytes(body.as_bytes()).unwrap(), hash);
    assert_eq!(store.read(&hash).unwrap(), body.as_bytes());

    // `restore --check` of a backup damaged later names the blob and the path.
    let hex = hash.to_hex();
    let copy = good.dir.join("projects/demo/blobs").join(&hex[..2]);
    zero(&copy.join(&hex[2..]));
    let report = verify_backup(&good.dir, false, &[]).unwrap();
    assert!(
        report
            .problems
            .iter()
            .any(|p| p.contains(&hex) && p.contains("data/big.bin")),
        "{:?}",
        report.problems
    );
}

#[test]
fn a_manifest_rebuilt_while_copying_is_not_rebuilt_to_verify_the_new_backup() {
    let (home, store) = make_home(2);
    // Trees kept as records, each against the one before.
    let mut previous = store.manifest(TxId(2)).unwrap();
    for id in 3..=8 {
        let before = store.put_manifest(&previous).unwrap();
        let hash = store.put_bytes(format!("{id}").as_bytes()).unwrap();
        let entry = Entry {
            kind: EntryKind::File { executable: false },
            hash,
            size: 1,
            mode: None,
        };
        previous.insert(rel(&format!("n{id}")), entry);
        let manifest = store.put_manifest_after(&before, &previous).unwrap();
        store.sync_blobs().unwrap();
        let mut record = store.record(TxId(2)).unwrap();
        (record.id, record.parent, record.manifest) = (TxId(id), TxId(id - 1), manifest);
        record.changes = vec![Change {
            path: rel(&format!("n{id}")),
            op: ChangeOp::Add(entry),
        }];
        store.append(&record).unwrap();
    }
    let kept =
        manifests::list_records_in(&project_dir(home.path(), "demo").join("blobs"), &|| {}).len();
    assert!(kept >= 5, "{kept} records");
    let dest = tempfile::tempdir().unwrap();
    REBUILT.with(|n| n.set(0));
    let report = backup(home.path(), dest.path(), &BackupOptions::default()).unwrap();
    assert_eq!(REBUILT.with(|n| n.get()), kept as u64);
    // A check of its own reads all of it again, and counts the same.
    let again = verify_backup(&report.dir, false, &[]).unwrap();
    assert!(again.ok());
    assert_eq!(again.hashed, report.hashed);
}

#[cfg(target_os = "macos")]
#[test]
fn the_folders_of_blobs_are_cloned_whole_without_what_a_copy_leaves_out() {
    let (home, _store) = make_home(3);
    let src = project_dir(home.path(), "demo").join("blobs");
    let files = blob_files(&project_dir(home.path(), "demo"));
    let shard = src.join(&files[0].0[..2]);
    fs::write(shard.join(".tmp.half"), b"half").unwrap();
    let dest = tempfile::tempdir().unwrap();
    let mut counts = Counts::default();
    copy_blobs(&src, &dest.path().join("blobs"), false, &mut counts).unwrap();
    assert_eq!(blob_files(dest.path()), files);
    assert!(
        !dest
            .path()
            .join("blobs")
            .join(&files[0].0[..2])
            .join(".tmp.half")
            .exists()
    );
    // One call for each folder of blobs, and one for each folder of records.
    let inside = |dir: &Path| {
        (fs::read_dir(dir).into_iter().flatten().flatten())
            .filter(|e| e.path().is_dir())
            .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
    };
    let top = inside(&src);
    let folders = top
        .iter()
        .filter(|n| *n != "packs" && *n != manifests::DIR)
        .count()
        + inside(&src.join(manifests::DIR)).len();
    assert_eq!(counts.whole_dirs, folders as u64);
    assert_eq!(counts.cloned, files.len() as u64);
}

/// A home of `records` whose files have been still long enough to be noted.
fn settled_home(records: u64) -> (tempfile::TempDir, Store) {
    let made = make_home(records);
    std::thread::sleep(Duration::from_millis(250));
    made
}

fn take(home: &Path, dest: &Path) -> BackupReport {
    backup(home, dest, &BackupOptions::default()).unwrap()
}

fn take_full(home: &Path, dest: &Path) -> Result<BackupReport> {
    let options = BackupOptions {
        full: true,
        ..BackupOptions::default()
    };
    backup(home, dest, &options)
}

/// A first backup, and whether this volume clones: where it copies, every byte is read every time.
fn first_backup(home: &Path, dest: &Path) -> Option<BackupReport> {
    let first = take(home, dest);
    assert_eq!(first.reused, 0);
    assert!(first.dir.join(checked::NOTE_NAME).is_file());
    (first.copied == 0).then_some(first)
}

fn live_blobs(home: &Path) -> PathBuf {
    project_dir(home, "demo").join("blobs")
}

/// The loose blob of the live store that holds `body`.
fn live_blob(home: &Path, body: &str) -> PathBuf {
    let hex = Hash::of(body.as_bytes()).to_hex();
    live_blobs(home).join(&hex[..2]).join(&hex[2..])
}

#[test]
fn a_repeated_backup_reads_only_what_is_new() {
    let (home, store) = settled_home(40);
    let dest = tempfile::tempdir().unwrap();
    let Some(first) = first_backup(home.path(), dest.path()) else {
        return;
    };
    REBUILT.with(|n| n.set(0));
    let second = take(home.path(), dest.path());
    assert_eq!((second.hashed, second.reused), (0, first.hashed));
    assert_eq!(REBUILT.with(std::cell::Cell::get), 0, "no old manifest");

    add_record(&store, 41);
    let third = take(home.path(), dest.path());
    assert_eq!(third.reused, first.hashed);
    assert!(third.hashed > 0 && third.hashed <= 5, "{}", third.hashed);
    assert!(REBUILT.with(std::cell::Cell::get) < 10);
    assert!(verify_backup(&third.dir, false, &[]).unwrap().ok());

    let full = take_full(home.path(), dest.path()).unwrap();
    assert_eq!((full.reused, full.hashed), (0, first.hashed + third.hashed));
}

#[test]
fn a_blob_damaged_in_the_home_is_read_again_and_found() {
    let (home, _store) = settled_home(6);
    let dest = tempfile::tempdir().unwrap();
    if first_backup(home.path(), dest.path()).is_none() {
        return;
    }
    flip_byte(&live_blob(home.path(), "readme 0"), 0);
    let e = backup(home.path(), dest.path(), &BackupOptions::default()).unwrap_err();
    assert_eq!(e.code, ErrorCode::Corrupt, "{}", e.message);
}

#[test]
fn what_was_verified_is_not_read_again_for_its_age_or_the_backups_since() {
    let (home, _store) = settled_home(6);
    let dest = tempfile::tempdir().unwrap();
    let Some(first) = first_backup(home.path(), dest.path()) else {
        return;
    };
    let mut last = first.dir.clone();
    for _ in 0..30 {
        let next = take(home.path(), dest.path());
        assert_eq!((next.hashed, next.reused), (0, first.hashed));
        last = next.dir;
    }
    // The last one as if it had been taken in 1970.
    let mut manifest: BackupManifest =
        serde_json::from_slice(&fs::read(last.join(MANIFEST_NAME)).unwrap()).unwrap();
    manifest.created_unix_ms = 1;
    fs::write(
        last.join(MANIFEST_NAME),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
    checked::forge(&last, &live_blobs(home.path()), |_| {});
    for (name, _) in list_backups(dest.path()).unwrap() {
        if last.file_name() != Some(name.as_ref()) {
            fs::remove_dir_all(dest.path().join(name)).unwrap();
        }
    }
    let old = take(home.path(), dest.path());
    assert_eq!((old.hashed, old.reused), (0, first.hashed));
}

#[test]
fn damage_that_leaves_no_trace_is_found_by_full_and_by_a_restore() {
    let (home, _store) = settled_home(6);
    let dest = tempfile::tempdir().unwrap();
    let Some(first) = first_backup(home.path(), dest.path()) else {
        return;
    };
    flip_byte(&live_blob(home.path(), "readme 0"), 0);
    checked::forge(&first.dir, &live_blobs(home.path()), |_| {});
    let partial = take(home.path(), dest.path());
    assert!(partial.reused > 0);
    assert!(!verify_backup(&partial.dir, false, &[]).unwrap().ok());
    let full = take_full(home.path(), dest.path()).unwrap_err();
    assert_eq!(full.code, ErrorCode::Corrupt);
}

#[test]
fn a_note_that_is_missing_damaged_or_of_another_backup_means_reading_all() {
    let (home, _store) = settled_home(4);
    let dest = tempfile::tempdir().unwrap();
    let Some(mut last) = first_backup(home.path(), dest.path()) else {
        return;
    };
    let all = last.hashed;
    let note = |r: &BackupReport| r.dir.join(checked::NOTE_NAME);
    let damage: [&dyn Fn(&BackupReport); 4] = [
        &|r| fs::remove_file(note(r)).unwrap(),
        &|r| flip_byte(&note(r), 200),
        &|r| {
            let mut m = fs::read(r.dir.join(MANIFEST_NAME)).unwrap();
            m.push(b'\n');
            fs::write(r.dir.join(MANIFEST_NAME), m).unwrap();
        },
        &|r| fs::write(note(r), b"not a note").unwrap(),
    ];
    for hurt in damage {
        hurt(&last);
        last = take(home.path(), dest.path());
        assert_eq!((last.hashed, last.reused), (all, 0));
    }
    // `--quick` notes nothing, so the backup after it reads all.
    let quick = BackupOptions {
        quick: true,
        ..BackupOptions::default()
    };
    let quick = backup(home.path(), dest.path(), &quick).unwrap();
    assert!(!note(&quick).exists());
    assert_eq!(take(home.path(), dest.path()).reused, 0);

    // Another home that backs up to the same place starts from nothing.
    let (other, _store) = settled_home(4);
    assert_eq!(take(other.path(), dest.path()).reused, 0);
    assert!(take(home.path(), dest.path()).reused > 0);
}

#[test]
fn a_log_that_does_not_start_as_noted_means_reading_all() {
    let (home, _store) = settled_home(4);
    let dest = tempfile::tempdir().unwrap();
    let Some(first) = first_backup(home.path(), dest.path()) else {
        return;
    };
    checked::forge(&first.dir, &live_blobs(home.path()), |p| p.logs[0].3 ^= 1);
    assert_eq!(take(home.path(), dest.path()).reused, 0);
}

#[test]
fn after_a_repack_only_the_new_pack_is_read() {
    let (home, store) = settled_home(8);
    let dest = tempfile::tempdir().unwrap();
    if first_backup(home.path(), dest.path()).is_none() {
        return;
    }
    repack(&store);
    std::thread::sleep(Duration::from_millis(250));
    let moved = take(home.path(), dest.path());
    assert!(moved.hashed > 0, "the new pack");
    let after = take(home.path(), dest.path());
    assert_eq!((after.hashed, after.reused), (0, moved.hashed));

    let pack = fs::read_dir(live_blobs(home.path()).join("packs"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|e| e == "pack"))
        .unwrap();
    flip_byte(&pack, 40);
    assert!(backup(home.path(), dest.path(), &BackupOptions::default()).is_err());
}

#[test]
fn a_noted_blob_that_went_away_is_missed() {
    let (home, _store) = settled_home(6);
    let dest = tempfile::tempdir().unwrap();
    if first_backup(home.path(), dest.path()).is_none() {
        return;
    }
    fs::remove_file(live_blob(home.path(), "readme 0")).unwrap();
    assert!(backup(home.path(), dest.path(), &BackupOptions::default()).is_err());
}

/// A pack with chains of deltas long enough to be read by several threads: three files of 8 KB,
/// each changed thirty times.
fn chains_home() -> (tempfile::TempDir, Store) {
    let (home, store) = make_home(1);
    let mut hints = std::collections::HashMap::new();
    for file in 0..3 {
        let mut body: String = (0..200)
            .map(|line| format!("file {file} line {line} {}\n", Hash::of(&[file, line])))
            .collect();
        let mut before = store.put_bytes(body.as_bytes()).unwrap();
        for version in 0..30 {
            body.push_str(&format!("version {version}\n"));
            let hash = store.put_bytes(body.as_bytes()).unwrap();
            hints.insert(hash, before);
            before = hash;
        }
    }
    store.sync_blobs().unwrap();
    store.mark_packs_allowed().unwrap();
    store
        .blobs()
        .repack(&crate::RepackOptions {
            grace: Duration::ZERO,
            max_depth: 50,
            is_live: &|_| true,
            hints: &hints,
            dry_run: false,
            max_loose_bytes: None,
            keep_loose: &|_| false,
            keep_old_packs: false,
            cache_bytes: usize::MAX,
            pause: &|| {},
        })
        .unwrap();
    (home, store)
}

/// What the deep check of the packs says, reading ahead on threads or one object after another.
fn pack_report(blobs: &Path, one_by_one: bool) -> (Vec<String>, u64, u64) {
    crate::copy::LONG_WAY.set(one_by_one);
    let view = BlobView::open(blobs);
    let mut report = VerifyReport::default();
    let trusted = checked::Trusted::default();
    verify_packs(&view, true, &mut report, "demo", &Proven::new(), &trusted);
    crate::copy::LONG_WAY.set(false);
    (report.problems, report.hashed, report.hashed_bytes)
}

#[test]
fn a_damaged_delta_and_a_damaged_base_are_found_reading_chains_on_threads() {
    let (_home, store) = chains_home();
    let blobs = store.dir().join("blobs");
    let view = BlobView::open(&blobs);
    let objects = view.packs.in_file_order(0).unwrap();
    assert!(objects.len() >= 64, "{}", objects.len());
    let whole = pack_report(&blobs, false);
    assert!(whole.0.is_empty(), "{:?}", whole.0);
    assert_eq!(whole, pack_report(&blobs, true));

    // A base with deltas on it, and a delta in the middle of a chain.
    let rests_on = |h: &Hash| objects.iter().any(|(_, e)| e.depth > 0 && e.base == *h);
    let base = objects.iter().find(|(h, e)| e.depth == 0 && rests_on(h));
    let middle = objects.iter().find(|(h, e)| e.depth > 1 && rests_on(h));
    let (base, middle) = (base.unwrap(), middle.unwrap());
    let pack = view.packs.packs[0].path.clone();
    for (hash, entry) in [base, middle] {
        let last = entry.offset + entry.rec_len() - 1;
        flip_byte(&pack, last);
        let found = pack_report(&blobs, false);
        assert_eq!(found, pack_report(&blobs, true));
        let hex = hash.to_hex();
        assert!(found.0.iter().any(|p| p.contains(&hex)), "{:?}", found.0);
        assert!(found.1 < whole.1);
        flip_byte(&pack, last);
    }
    assert_eq!(whole, pack_report(&blobs, false));
}

/// The closure check, the long way and walking the changes: problems, contents and what it proved.
fn both_closures(store: &Store, root: &Path) -> Vec<String> {
    let records = store.records(1..).unwrap();
    let view = BlobView::open(&root.join("blobs"));
    crate::copy::LONG_WAY.set(true);
    let mut long = Proven::new();
    let old = check_closure(&view, &records, None, &mut long);
    crate::copy::LONG_WAY.set(false);
    let view = BlobView::open(&root.join("blobs"));
    let mut walked = Proven::new();
    let new = check_closure(&view, &records, None, &mut walked);
    assert_eq!(old, new);
    for (hash, len) in &long {
        assert_eq!(walked.get(hash), Some(len), "not proven: {hash}");
    }
    old.0
}

#[test]
fn the_closure_check_finds_the_same_walking_the_changes() {
    let (_home, store) = make_home(12);
    let root = store.dir().to_path_buf();
    assert!(both_closures(&store, &root).is_empty());
    let entry = |path: &str, n: u64| {
        let m = store.manifest(TxId(n)).unwrap();
        m.entries[&rel(path)]
    };
    // A content gone, one cut short, and the damaged record of a manifest.
    let gone = entry("src/f5.rs", 5).hash;
    fs::remove_file(store.get_path(&gone)).unwrap();
    let short = store.get_path(&entry("src/f9.rs", 9).hash);
    fs::remove_file(&short).unwrap();
    fs::write(&short, b"x").unwrap();
    let found = both_closures(&store, &root);
    assert_eq!(found.len(), 2, "{found:?}");
    let record = manifests::record_path(
        &root.join("blobs"),
        &store.record(TxId(7)).unwrap().manifest,
    );
    let len = fs::metadata(&record).unwrap().len();
    flip_byte(&record, len - 1);
    assert!(both_closures(&store, &root).len() > 2);
    fs::remove_file(&record).unwrap();
    assert!(both_closures(&store, &root).len() > 2);
}

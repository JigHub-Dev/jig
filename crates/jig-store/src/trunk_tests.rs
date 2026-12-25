use jig_types::{TxId, TxKind};

use super::tests_support::*;
use super::*;

fn meta(name: &str, from: u64) -> TrunkMeta {
    TrunkMeta {
        name: name.into(),
        purpose: "mantenimiento".into(),
        origin_trunk: "principal".into(),
        origin_tx: from,
        created_by: Some("agent-x".into()),
        created_unix_ms: 1,
        keep: false,
        closed_unix_ms: None,
        closed_reason: None,
        grafted_to: None,
        warned_unix_ms: None,
    }
}

/// The first record of a trunk born from `from` of `store`: that change's manifest, no new contents.
fn origin_of(store: &Store, from: u64) -> jig_types::TxRecord {
    let source = store.record(TxId(from)).unwrap();
    let mut r = source.clone();
    r.id = TxId(1);
    r.parent = TxId(0);
    r.kind = TxKind::Origin;
    r.motive = "mantenimiento".into();
    r.dossier = Default::default();
    r
}

#[test]
fn only_project_json_is_saved_before_the_first_trunk() {
    let (home, store) = setup();
    append_n(&store, 1);
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("first");
    assert!(store.save_info_before_trunks(&first).unwrap());
    assert_eq!(
        std::fs::read(first.join("project.json")).unwrap(),
        std::fs::read(home.path().join("projects/demo/project.json")).unwrap()
    );
    assert_eq!(std::fs::read_dir(&first).unwrap().count(), 1);

    // The first manifest already raised the format past the one of trunks: what tells is that
    // there is one.
    store
        .create_trunk(&meta("v1", 1), &origin_of(&store, 1))
        .unwrap();
    let second = dir.path().join("second");
    assert!(!store.save_info_before_trunks(&second).unwrap());
    assert!(!second.exists());
}

#[test]
fn a_trunk_starts_from_a_change_shares_the_blobs_and_has_a_log_of_its_own() {
    let (home, store) = setup();
    append_n(&store, 4);
    assert_eq!(
        store.format_version_on_disk().unwrap(),
        crate::FORMAT_VERSION_ZSTD
    );
    let before = std::fs::read(log_path(home.path())).unwrap();
    let blobs_before = count_blobs(&store);

    let v1 = store
        .create_trunk(&meta("v1", 3), &origin_of(&store, 3))
        .unwrap();
    assert_eq!(
        store.format_version_on_disk().unwrap(),
        crate::FORMAT_VERSION_ZSTD
    );
    assert_eq!(v1.trunk(), "v1");
    assert_eq!(v1.tip(), TxId(1));
    assert!(!v1.is_principal() && store.is_principal());
    // The tree of v1@1 is the tree of principal@3, byte for byte, and no content was copied.
    assert_eq!(
        v1.record(TxId(1)).unwrap().manifest,
        store.record(TxId(3)).unwrap().manifest
    );
    assert_eq!(
        v1.manifest(TxId(1)).unwrap(),
        store.manifest(TxId(3)).unwrap()
    );
    assert_eq!(count_blobs(&store), blobs_before);
    // The first trunk's log is untouched.
    assert_eq!(std::fs::read(log_path(home.path())).unwrap(), before);

    // Each trunk grows on its own, contiguous from 1.
    append_n(&store, 2);
    for id in 2..=3 {
        let mut r = record_for(&v1, id);
        r.motive = format!("v1 {id}");
        v1.append(&r).unwrap();
    }
    assert_eq!((store.tip(), v1.tip()), (TxId(6), TxId(3)));
    assert_eq!(v1.record(TxId(3)).unwrap().motive, "v1 3");
    assert_eq!(store.record(TxId(3)).unwrap().motive, "motive 3");
    assert!(v1.record(TxId(4)).is_err());
}

#[test]
fn trunks_survive_a_reopen_and_are_listed_with_what_they_are_for() {
    let (home, store) = setup();
    append_n(&store, 3);
    store
        .create_trunk(&meta("v1", 2), &origin_of(&store, 2))
        .unwrap();
    store
        .create_trunk(&meta("propuesta/ana-12", 3), &origin_of(&store, 3))
        .unwrap();
    drop(store);
    let store = Store::open(home.path(), "demo").unwrap();
    let names: Vec<String> = store
        .trunk_metas()
        .unwrap()
        .into_iter()
        .map(|m| m.name)
        .collect();
    assert_eq!(names, vec!["propuesta/ana-12", "v1"]);
    let nested = store.open_trunk("propuesta/ana-12").unwrap();
    assert_eq!(nested.tip(), TxId(1));
    assert!(nested.dir().ends_with("trunks/propuesta+ana-12"));
    assert_eq!(store.trunk_meta("v1").unwrap().purpose, "mantenimiento");
    assert_eq!(
        store.trunk_meta("nope").unwrap_err().code,
        ErrorCode::NotFound
    );
    // Closing is a rewrite of the metadata, durable.
    let mut m = store.trunk_meta("v1").unwrap();
    m.closed_unix_ms = Some(9);
    m.closed_reason = Some("done".into());
    store.write_trunk_meta(&m).unwrap();
    assert!(!store.trunk_meta("v1").unwrap().is_open());
    // Every record of every extra trunk is reachable for collection and backup.
    let all = store.extra_trunk_records().unwrap();
    assert_eq!(all.len(), 2);
    assert!(
        all.iter()
            .all(|(_, r)| r.len() == 1 && r[0].kind == TxKind::Origin)
    );
}

#[test]
fn a_trunk_name_is_taken_once_and_principal_is_not_a_new_trunk() {
    let (_home, store) = setup();
    append_n(&store, 2);
    store
        .create_trunk(&meta("v1", 1), &origin_of(&store, 1))
        .unwrap();
    let again = store
        .create_trunk(&meta("v1", 2), &origin_of(&store, 2))
        .unwrap_err();
    assert_eq!(again.code, ErrorCode::Conflict);
    assert!(
        store
            .create_trunk(&meta("principal", 1), &origin_of(&store, 1))
            .is_err()
    );
    assert!(
        store
            .create_trunk(&meta("V1", 1), &origin_of(&store, 1))
            .is_err()
    );
    let mut bad = origin_of(&store, 1);
    bad.id = TxId(2);
    assert!(store.create_trunk(&meta("v2", 1), &bad).is_err());
}

#[test]
fn a_staged_trunk_that_never_finished_is_cleaned_and_never_listed() {
    let (home, store) = setup();
    append_n(&store, 2);
    let stage = project_dir(home.path(), "demo")
        .join("trunks")
        .join(".v9.1-1.stage");
    std::fs::create_dir_all(stage.join("log")).unwrap();
    assert!(store.trunk_metas().unwrap().is_empty());
    assert_eq!(clean_staging(home.path()).unwrap(), 1);
    assert!(!stage.exists());
}

fn count_blobs(store: &Store) -> usize {
    let mut n = 0;
    for shard in std::fs::read_dir(store.root_dir().join("blobs"))
        .unwrap()
        .flatten()
    {
        if shard.path().is_dir() {
            n += std::fs::read_dir(shard.path()).unwrap().count();
        }
    }
    n
}

#[test]
fn a_backup_keeps_every_trunk_and_a_restore_gives_them_back() {
    let (home, store) = setup();
    append_n(&store, 3);
    let v1 = store
        .create_trunk(&meta("v1", 2), &origin_of(&store, 2))
        .unwrap();
    // A content only trunk `v1` refers to: the backup must carry it.
    let mut only = record_for(&v1, 2);
    only.parent = TxId(1);
    only.motive = "solo en v1".into();
    let private = v1.put_bytes(b"solo v1\n").unwrap();
    let mut m = v1.manifest(TxId(1)).unwrap();
    m.insert(
        jig_types::RelPath::new("solo.txt").unwrap(),
        jig_types::Entry {
            mode: None,
            kind: jig_types::EntryKind::File { executable: false },
            hash: private,
            size: 8,
        },
    );
    only.manifest = v1.put_manifest(&m).unwrap();
    v1.sync_blobs().unwrap();
    v1.append(&only).unwrap();
    drop(v1);
    drop(store);

    let dest = tempfile::tempdir().unwrap();
    let report = crate::backup(home.path(), dest.path(), &crate::BackupOptions::default()).unwrap();
    assert_eq!(report.manifest.projects[0].trunks.len(), 1);
    assert_eq!(report.manifest.projects[0].trunks[0].tip, 2);
    assert!(
        crate::verify_backup(&report.dir, false, &[])
            .unwrap()
            .problems
            .is_empty()
    );

    let new_home = tempfile::tempdir().unwrap().path().join("home2");
    crate::restore(&report.dir, &new_home, &crate::RestoreOptions::default()).unwrap();
    let again = Store::open(&new_home, "demo").unwrap();
    assert_eq!(again.tip(), TxId(3));
    let v1 = again.open_trunk("v1").unwrap();
    assert_eq!(v1.tip(), TxId(2));
    assert_eq!(v1.read(&private).unwrap(), b"solo v1\n");
    assert_eq!(
        again.format_version_on_disk().unwrap(),
        crate::FORMAT_VERSION_ZSTD
    );
}

/// A server holds every trunk it serves: what each one keeps of the tree it was born with must not
/// be the tree.
#[test]
fn an_open_trunk_does_not_hold_the_tree_it_was_born_with() {
    let (_home, store) = setup();
    append_n(&store, 4);
    store
        .create_trunk(&meta("v1", 3), &origin_of(&store, 3))
        .unwrap();
    let v1 = store.open_trunk("v1").unwrap();
    let tree = v1.manifest_at(TxId(1)).unwrap();
    // This one and, at most, the shared cache.
    assert!(std::sync::Arc::strong_count(&tree) <= 2);
}

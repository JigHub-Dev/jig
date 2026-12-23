//! `copy_history_into` and `origin.json` (P6): what a copy holds, how independent it stays, what a cut or
//! missing notes keep out.

use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::Duration;

use jig_types::{
    Author, Change, ChangeOp, Entry, EntryKind, ErrorCode, Hash, Manifest, RelPath, TxId, TxKind,
    TxRecord,
};

use crate::{
    CopyOptions, OriginInfo, RepackOptions, ShareMode, Store, TxMap, derivatives, read_origin,
    shares_store_with, write_origin,
};

fn rel(s: &str) -> RelPath {
    RelPath::new(s).unwrap()
}

fn content(n: u64) -> Vec<u8> {
    format!("contenido número {n}\n")
        .repeat(40 + n as usize)
        .into_bytes()
}

/// A project with `n` records; record `i` adds `f<i>.txt` and every record has notes except the first.
/// Returns the project and the notes hash of each record (index `i - 1`).
fn project(home: &Path, name: &str, n: u64) -> (Store, Vec<Option<Hash>>) {
    let store = Store::create(home, name).unwrap();
    let mut manifest = Manifest::new();
    let mut notes = Vec::new();
    for id in 1..=n {
        let bytes = content(id);
        let hash = store.put_bytes(&bytes).unwrap();
        let entry = Entry {
            mode: None,
            kind: EntryKind::File { executable: false },
            hash,
            size: bytes.len() as u64,
        };
        manifest.insert(rel(&format!("f{id}.txt")), entry);
        let manifest_hash = store.put_manifest(&manifest).unwrap();
        let mut record = TxRecord {
            by_verifier: false,
            id: TxId(id),
            parent: TxId(id - 1),
            manifest: manifest_hash,
            changes: vec![Change {
                path: rel(&format!("f{id}.txt")),
                op: ChangeOp::Add(entry),
            }],
            kind: TxKind::Land,
            motive: format!("motivo {id}"),
            task: "tarea".into(),
            author: Author {
                agent: "a".into(),
                model: None,
                human: None,
                responsible: None,
            },
            folder: None,
            time_unix_ms: 1_700_000_000_000 + id,
            dossier: Default::default(),
        };
        if id > 1 {
            let text = format!("notas largas del cambio {id}, con un secreto\n");
            let h = store.put_bytes(text.as_bytes()).unwrap();
            record.dossier.notes = Some(h);
            record.dossier.notes_bytes = text.len() as u64;
            notes.push(Some(h));
        } else {
            notes.push(None);
        }
        store.sync_blobs().unwrap();
        store.append(&record).unwrap();
    }
    (store, notes)
}

fn copy(home: &Path, src: &Store, name: &str, o: &CopyOptions) -> (Store, crate::CopyReport) {
    let staged = Store::stage(home, name).unwrap();
    let report = src.copy_history_into(&staged, o).unwrap();
    (staged.publish().unwrap(), report)
}

fn opts(share: ShareMode) -> CopyOptions {
    CopyOptions {
        until: None,
        notes: true,
        share,
    }
}

fn all_blobs_read(store: &Store) {
    for r in store.records(1..).unwrap() {
        let m = store.read_manifest(&r.manifest).unwrap();
        for e in m.entries.values() {
            assert_eq!(store.read(&e.hash).unwrap().len() as u64, e.size);
        }
    }
}

fn pack_all(store: &Store) {
    let hints = HashMap::new();
    let live = |_: &Hash| true;
    store
        .blobs()
        .repack(&RepackOptions {
            grace: Duration::ZERO,
            max_depth: 50,
            is_live: &live,
            hints: &hints,
            dry_run: false,
            max_loose_bytes: None,
            keep_loose: &|_| false,
            keep_old_packs: false,
            cache_bytes: usize::MAX,
        })
        .unwrap();
    store.mark_packs_allowed().unwrap();
}

#[test]
fn every_mode_gives_the_same_records_and_log_bytes() {
    for share in [ShareMode::Clone, ShareMode::Link, ShareMode::None] {
        let home = tempfile::tempdir().unwrap();
        let (src, notes) = project(home.path(), "origen", 5);
        let (dst, report) = copy(home.path(), &src, "derivado", &opts(share));
        assert_eq!(report.tip, 5);
        assert_eq!(report.records, 5);
        assert_eq!(src.records(1..).unwrap(), dst.records(1..).unwrap());
        assert_eq!(
            std::fs::read(src.dir().join("log/trunk.log")).unwrap(),
            std::fs::read(dst.dir().join("log/trunk.log")).unwrap(),
            "{share:?}: el registro es idéntico byte a byte"
        );
        all_blobs_read(&dst);
        let n = notes[2].unwrap();
        assert_eq!(src.read(&n).unwrap(), dst.read(&n).unwrap());
        if share == ShareMode::Link {
            let (a, b) = (src.get_path(&n), dst.get_path(&n));
            assert_eq!(
                std::fs::metadata(a).unwrap().ino(),
                std::fs::metadata(b).unwrap().ino(),
                "link: el mismo archivo"
            );
            assert_eq!(report.bytes_copied, 0);
        }
        if share == ShareMode::None {
            let (a, b) = (src.get_path(&n), dst.get_path(&n));
            assert_ne!(
                std::fs::metadata(a).unwrap().ino(),
                std::fs::metadata(b).unwrap().ino()
            );
            assert!(report.bytes_copied > 0 && report.blobs_shared == 0);
        }
    }
}

#[test]
fn what_one_project_collects_never_reaches_the_other() {
    let home = tempfile::tempdir().unwrap();
    let (src, _) = project(home.path(), "origen", 4);
    let (dst, _) = copy(home.path(), &src, "derivado", &opts(ShareMode::Link));
    // The origin loses every loose blob (what a collector does with what nothing refers to) and then
    // repacks; the copy must read as before.
    pack_all(&src);
    all_blobs_read(&src);
    all_blobs_read(&dst);
    drop(src);
    let reopened = Store::open(home.path(), "origen").unwrap();
    all_blobs_read(&reopened);
    // And the other way: the copy unlinks one of its blobs; the origin keeps it.
    let h = reopened.records(1..).unwrap()[0].manifest;
    let record = |store: &Store| crate::manifests::record_path(&store.root_dir().join("blobs"), &h);
    let packed = !record(&reopened).exists();
    if !packed {
        std::fs::remove_file(record(&dst)).unwrap();
    }
    assert!(reopened.read(&h).is_ok());
}

#[test]
fn a_cut_keeps_later_changes_out_and_the_next_one_continues() {
    let home = tempfile::tempdir().unwrap();
    let (src, _) = project(home.path(), "origen", 5);
    pack_all(&src);
    let o = CopyOptions {
        until: Some(3),
        ..opts(ShareMode::Clone)
    };
    let (dst, report) = copy(home.path(), &src, "derivado", &o);
    assert_eq!((report.tip, dst.tip()), (3, TxId(3)));
    assert_eq!(
        report.packs_shared, 0,
        "con un corte no se comparte un paquete entero"
    );
    assert!(report.packed_rebuilt > 0);
    assert!(!dst.blobs().packs_dir().exists());
    let later = Hash::of(&content(5));
    assert!(!dst.contains(&later), "el contenido de @5 no viaja");
    assert!(!dst.contains(&src.record(TxId(5)).unwrap().dossier.notes.unwrap()));
    all_blobs_read(&dst);
    assert_eq!(
        src.records(1..=3).unwrap(),
        dst.records(1..).unwrap(),
        "@1..@3 son los mismos"
    );
    // @4 of the copy is its own change.
    let mut next = src.record(TxId(3)).unwrap();
    next.id = TxId(4);
    next.parent = TxId(3);
    next.motive = "propio".into();
    dst.append(&next).unwrap();
    assert_eq!(dst.tip(), TxId(4));
    assert_eq!(src.tip(), TxId(5));
    let past = CopyOptions {
        until: Some(9),
        ..opts(ShareMode::Clone)
    };
    let staged = Store::stage(home.path(), "otro").unwrap();
    assert_eq!(
        src.copy_history_into(&staged, &past).unwrap_err().code,
        ErrorCode::NotFound
    );
}

#[test]
fn a_whole_copy_shares_the_packs_and_reads_from_them() {
    let home = tempfile::tempdir().unwrap();
    let (src, _) = project(home.path(), "origen", 6);
    pack_all(&src);
    let (dst, report) = copy(home.path(), &src, "derivado", &opts(ShareMode::Link));
    assert!(report.packs_shared >= 1, "{report:?}");
    assert_eq!(report.packed_rebuilt, 0);
    all_blobs_read(&dst);
    assert_eq!(dst.info().format_version, crate::FORMAT_VERSION_ZSTD);
    drop(dst);
    let reopened = Store::open(home.path(), "derivado").unwrap();
    all_blobs_read(&reopened);
}

#[test]
fn without_notes_each_record_keeps_their_hash_and_nothing_else() {
    let home = tempfile::tempdir().unwrap();
    let (src, notes) = project(home.path(), "origen", 4);
    pack_all(&src);
    let o = CopyOptions {
        notes: false,
        ..opts(ShareMode::Clone)
    };
    let (dst, report) = copy(home.path(), &src, "derivado", &o);
    assert_eq!(report.notes_withheld, 3);
    assert_eq!(report.packs_shared, 0);
    for (i, r) in dst.records(1..).unwrap().iter().enumerate() {
        let Some(h) = notes[i] else {
            assert!(r.dossier.notes_redacted.is_none());
            continue;
        };
        assert!(r.dossier.notes.is_none() && r.dossier.notes_bytes == 0);
        let red = r.dossier.notes_redacted.as_ref().unwrap();
        assert_eq!((red.reason.as_str(), red.hash), ("not_copied", h));
        assert!(red.bytes > 0);
        assert!(!dst.contains(&h), "las notas no están en el derivado");
    }
    all_blobs_read(&dst);
}

#[test]
fn the_origin_file_and_the_relation_between_copies() {
    let home = tempfile::tempdir().unwrap();
    let (a, _) = project(home.path(), "a", 2);
    let info = |from: &str, cut| OriginInfo {
        format: 1,
        project: from.into(),
        trunk: crate::DEFAULT_TRUNK.into(),
        cut_tx: cut,
        cut_manifest: "00".into(),
        copied_ms: 1,
        copied_by: "t".into(),
        share_store: ShareMode::Link,
        notes_copied: true,
        map: TxMap {
            identity_through: cut,
        },
        ancestors: Vec::new(),
    };
    drop(a);
    for (name, from) in [("b", "a"), ("c", "b"), ("d", "a")] {
        let src = Store::open(home.path(), from).unwrap();
        let staged = Store::stage(home.path(), name).unwrap();
        src.copy_history_into(&staged, &opts(ShareMode::Clone))
            .unwrap();
        write_origin(staged.dir(), &info(from, 2)).unwrap();
        drop(staged.publish().unwrap());
    }
    let share = |n: &str| shares_store_with(home.path(), n).unwrap();
    assert_eq!(share("a"), ["b", "c", "d"]);
    assert_eq!(share("c"), ["a", "b", "d"]);
    assert_eq!(share("d"), ["a", "b", "c"]);
    let from_a: Vec<String> = derivatives(home.path(), "a")
        .unwrap()
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    assert_eq!(from_a, ["b", "d"]);
    assert!(
        read_origin(&crate::project_dir(home.path(), "a"))
            .unwrap()
            .is_none()
    );
    let b = read_origin(&crate::project_dir(home.path(), "b"))
        .unwrap()
        .unwrap();
    assert_eq!((b.project.as_str(), b.map.identity_through), ("a", 2));
    let loner = Store::create(home.path(), "solo").unwrap();
    drop(loner);
    assert!(share("solo").is_empty());
}

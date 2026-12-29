//! `copy_history_into` and `origin.json` (P6): what a copy holds, how independent it stays, what a cut or
//! missing notes keep out.

use jig_fs::os::MetadataExt;
use std::collections::{BTreeSet, HashMap};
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
    pack_with(store, &HashMap::new());
}

fn pack_with(store: &Store, hints: &HashMap<Hash, Hash>) {
    let live = |_: &Hash| true;
    store
        .blobs()
        .repack(&RepackOptions {
            grace: Duration::ZERO,
            max_depth: 50,
            is_live: &live,
            hints,
            dry_run: false,
            max_loose_bytes: None,
            keep_loose: &|_| false,
            keep_old_packs: false,
            cache_bytes: usize::MAX,
            pause: &|| {},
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
    assert_eq!(report.packs_written, 1);
    assert_eq!(files_under(&dst.blobs().packs_dir()).len(), 2);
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

// ------------------------------------------------------------------------------------------------
// Walking the changes gives what opening every tree gives.

/// Builds a history one tree at a time; each record names a manifest written as the test says.
struct History {
    store: Store,
    tree: Manifest,
    last: Option<Hash>,
    id: u64,
}

#[derive(Clone, Copy)]
enum Kept {
    /// A record against the manifest of the change before.
    Follows,
    /// Two records, the first against the manifest before and named by no change.
    ThroughOne,
    /// A record against the manifest of an earlier change.
    Hangs(usize),
    /// Its whole JSON, as before records.
    Whole,
}

impl History {
    fn new(home: &Path) -> History {
        History {
            store: Store::create(home, "origen").unwrap(),
            tree: Manifest::new(),
            last: None,
            id: 0,
        }
    }

    fn file(&mut self, path: &str, body: &str) {
        let hash = self.store.put_bytes(body.as_bytes()).unwrap();
        self.tree.insert(
            rel(path),
            Entry {
                mode: None,
                kind: EntryKind::File { executable: false },
                hash,
                size: body.len() as u64,
            },
        );
    }

    fn empty_dir(&mut self, path: &str) {
        self.tree.insert(
            rel(path),
            Entry {
                mode: None,
                kind: EntryKind::Dir,
                hash: Hash::of(b""),
                size: 0,
            },
        );
    }

    fn land(&mut self, kept: Kept) -> Hash {
        self.tree.prune_dirs();
        let put = |store: &Store, base: Option<&Hash>, tree: &Manifest| match base {
            Some(base) => store.put_manifest_after(base, tree).unwrap(),
            None => store.put_manifest(tree).unwrap(),
        };
        let manifest = match kept {
            Kept::Follows => put(&self.store, self.last.as_ref(), &self.tree),
            Kept::ThroughOne => {
                let mut between = self.tree.clone();
                let body = format!("only between {}", self.id);
                let hash = self.store.put_bytes(body.as_bytes()).unwrap();
                between.insert(
                    rel("between.txt"),
                    Entry {
                        mode: None,
                        kind: EntryKind::File { executable: false },
                        hash,
                        size: body.len() as u64,
                    },
                );
                let between = put(&self.store, self.last.as_ref(), &between);
                put(&self.store, Some(&between), &self.tree)
            }
            Kept::Hangs(n) => {
                let earlier = self.store.records(1..).unwrap()[n].manifest;
                put(&self.store, Some(&earlier), &self.tree)
            }
            Kept::Whole => self.store.put_bytes(&self.tree.canonical_bytes()).unwrap(),
        };
        self.id += 1;
        let mut record = TxRecord {
            by_verifier: false,
            id: TxId(self.id),
            parent: TxId(self.id - 1),
            manifest,
            changes: Vec::new(),
            kind: TxKind::Land,
            motive: "m".into(),
            task: "t".into(),
            author: Author {
                agent: "a".into(),
                model: None,
                human: None,
                responsible: None,
            },
            folder: None,
            time_unix_ms: 1_700_000_000_000 + self.id,
            dossier: Default::default(),
        };
        record.dossier.notes_bytes = 0;
        self.store.sync_blobs().unwrap();
        self.store.append(&record).unwrap();
        self.last = Some(manifest);
        manifest
    }
}

/// Imports, reverts, a branch off an earlier change, manifests no change names, a whole JSON one,
/// empty files and empty folders.
fn mixed(home: &Path) -> Store {
    let mut h = History::new(home);
    for i in 0..30 {
        h.file(&format!("src/f{i}.rs"), &format!("fn f{i}() {{}}"));
    }
    h.file("empty", "");
    h.empty_dir("hollow");
    h.land(Kept::Follows);
    h.file("src/f0.rs", "two");
    h.land(Kept::Follows);
    let back = h.tree.clone();
    h.tree.entries.remove(&rel("empty"));
    h.empty_dir("hollow2");
    h.land(Kept::ThroughOne);
    h.file("hollow/now.txt", "filled");
    h.land(Kept::ThroughOne);
    // Back to an earlier tree, the same manifest again.
    h.tree = back;
    h.land(Kept::Follows);
    h.file("src/f1.rs", "from the second");
    h.land(Kept::Hangs(1));
    h.tree.entries.remove(&rel("src/f2.rs"));
    h.land(Kept::Whole);
    h.file("src/f3.rs", "after the whole one");
    h.land(Kept::Follows);
    for i in 0..6 {
        h.file(&format!("src/f{i}.rs"), &format!("again {i}"));
        h.land(if i % 2 == 0 {
            Kept::ThroughOne
        } else {
            Kept::Hangs(i)
        });
    }
    h.store
}

fn union_of_trees(store: &Store) -> std::collections::BTreeSet<Hash> {
    let mut out = std::collections::BTreeSet::new();
    for r in store.records(1..).unwrap() {
        let m = store.read_manifest(&r.manifest).unwrap();
        out.extend(
            m.entries
                .values()
                .filter(|e| e.kind != EntryKind::Dir)
                .map(|e| e.hash),
        );
    }
    out
}

#[test]
fn the_walk_hands_over_the_union_of_the_trees_and_nothing_else() {
    for packed in [false, true] {
        let home = tempfile::tempdir().unwrap();
        let store = mixed(home.path());
        if packed {
            pack_all(&store);
        }
        for verify in [false, true] {
            let mut trees = crate::copy::Trees::new(
                |h: &Hash| store.blobs().manifest_record(h),
                |h: &Hash| store.blobs().read(h),
                verify,
            );
            let mut got = std::collections::BTreeSet::new();
            for r in store.records(1..).unwrap() {
                trees
                    .visit(&r.manifest, &mut |_, _| {}, &mut |_, e| {
                        got.insert(e.hash);
                    })
                    .unwrap();
            }
            assert_eq!(got, union_of_trees(&store), "{packed} {verify}");
        }
    }
}

fn files_under(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut next = vec![dir.to_path_buf()];
    while let Some(d) = next.pop() {
        for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
            if e.file_type().unwrap().is_dir() {
                next.push(e.path());
            } else {
                let p = e.path();
                out.push(p.strip_prefix(dir).unwrap().display().to_string());
            }
        }
    }
    out.sort();
    out
}

#[test]
fn a_copy_holds_what_opening_every_tree_would_have_copied() {
    for (packed, until, notes) in [
        (false, None, true),
        (true, None, true),
        (true, Some(9), true),
        (true, None, false),
        (false, Some(4), true),
    ] {
        let home = tempfile::tempdir().unwrap();
        let src = mixed(home.path());
        if packed {
            pack_all(&src);
        }
        let o = CopyOptions {
            until,
            notes,
            share: ShareMode::Clone,
        };
        crate::copy::LONG_WAY.set(true);
        let (old, before) = copy(home.path(), &src, "viejo", &o);
        crate::copy::LONG_WAY.set(false);
        let (new, after) = copy(home.path(), &src, "nuevo", &o);
        assert_eq!(
            files_under(&old.dir().join("blobs")),
            files_under(&new.dir().join("blobs")),
            "{packed} {until:?} {notes}"
        );
        assert_eq!(
            (before.blobs, before.packs_written, before.packed_rebuilt),
            (after.blobs, after.packs_written, after.packed_rebuilt)
        );
        for r in new.records(1..).unwrap() {
            let m = new.read_manifest(&r.manifest).unwrap();
            assert_eq!(m, src.read_manifest(&r.manifest).unwrap());
            for e in m.entries.values().filter(|e| e.kind != EntryKind::Dir) {
                assert_eq!(new.read(&e.hash).unwrap().len() as u64, e.size);
            }
        }
    }
}

/// Every hash and every path a store says anywhere on disk below `blobs/`: the names of its files,
/// the index and the headers of its packs, and what each manifest record names.
fn said(store: &Store) -> (BTreeSet<Hash>, BTreeSet<String>) {
    let blobs = store.dir().join("blobs");
    let mut hashes = BTreeSet::new();
    let mut paths = BTreeSet::new();
    let mut manifests = BTreeSet::new();
    for file in files_under(&blobs) {
        let name: String = file.rsplit('/').take(2).collect::<Vec<_>>()[..]
            .iter()
            .rev()
            .copied()
            .collect();
        if let Ok(hash) = Hash::from_hex(&name) {
            hashes.insert(hash);
            manifests.insert(hash);
        } else {
            assert!(file.starts_with("packs/"), "{file} is no content");
        }
    }
    let set = store.blobs().packs_snapshot();
    assert!(set.problems.is_empty(), "{:?}", set.problems);
    for (pi, pack) in set.packs.iter().enumerate() {
        let held = set.in_file_order(pi).unwrap();
        let known: u64 = held.iter().map(|(_, e)| e.rec_len()).sum();
        assert_eq!(known + 8, pack.pack_len, "the index says all there is");
        for (hash, e) in held {
            hashes.insert(hash);
            manifests.insert(hash);
            if e.depth > 0 {
                hashes.insert(e.base);
            }
        }
    }
    for hash in manifests {
        if let Some(record) = store.blobs().manifest_record(&hash).unwrap() {
            hashes.extend(crate::mlist::header(&record).unwrap().base);
            for (path, entry) in crate::mlist::changes(&record).unwrap() {
                paths.insert(path.as_str().to_string());
                hashes.extend(entry.filter(|e| e.kind != EntryKind::Dir).map(|e| e.hash));
            }
        }
    }
    (hashes, paths)
}

/// Long versions of one file, alike enough to be kept as deltas.
fn version(n: usize) -> String {
    (0..400usize)
        .map(|i| format!("line {i} of {}\n", if i % 40 == n { n } else { 0 }))
        .collect()
}

#[test]
fn a_cut_or_no_notes_leaves_no_trace_of_what_stays() {
    for packs in [1, 2] {
        let home = tempfile::tempdir().unwrap();
        let mut h = History::new(home.path());
        let mut hints = HashMap::new();
        for n in 0..8usize {
            h.file("a.txt", &version(n));
            h.file(&format!("only-{n}.txt"), &format!("body {n}"));
            // A change after the cut may have been kept against by one before it.
            hints.insert(
                Hash::of(version(n).as_bytes()),
                Hash::of(version(n + 1).as_bytes()),
            );
            h.land(if n == 2 || n == 5 {
                Kept::ThroughOne
            } else {
                Kept::Follows
            });
            if packs == 2 && n == 3 {
                pack_with(&h.store, &hints);
            }
        }
        // The last version has nothing newer to rest on.
        hints.remove(&Hash::of(version(7).as_bytes()));
        pack_with(&h.store, &hints);
        let src = h.store;
        let cut = 5u64;
        let o = CopyOptions {
            until: Some(cut),
            ..opts(ShareMode::Clone)
        };
        let (dst, report) = copy(home.path(), &src, "derivado", &o);
        assert!(report.packed_rebuilt > 0, "{report:?}");
        assert!(report.packs_written > 0, "{report:?}");

        let mut may: BTreeSet<Hash> = union_of_trees(&dst);
        may.extend(dst.records(1..).unwrap().iter().map(|r| r.manifest));
        let mut places: BTreeSet<String> = (0..cut).map(|n| format!("only-{n}.txt")).collect();
        places.insert("a.txt".into());
        let (hashes, paths) = said(&dst);
        assert_eq!(hashes, may, "packs: {packs}");
        assert_eq!(paths, places, "packs: {packs}");
        // The same question of the source finds what stays, so it can tell.
        let (all, everywhere) = said(&src);
        assert!(all.contains(&Hash::of(version(7).as_bytes())));
        assert!(everywhere.contains("between.txt") && everywhere.contains("only-7.txt"));

        for n in 0..cut as usize {
            let body = version(n);
            assert_eq!(
                dst.read(&Hash::of(body.as_bytes())).unwrap(),
                body.as_bytes()
            );
        }
        let checked = dst.blobs().verify_all();
        assert!(checked.problems.is_empty(), "{:?}", checked.problems);
        all_blobs_read(&dst);
    }

    let home = tempfile::tempdir().unwrap();
    let (src, notes) = project(home.path(), "origen", 6);
    pack_all(&src);
    let o = CopyOptions {
        notes: false,
        ..opts(ShareMode::Clone)
    };
    let (dst, _) = copy(home.path(), &src, "sin-notas", &o);
    let (hashes, _) = said(&dst);
    assert!(notes.iter().flatten().all(|n| !hashes.contains(n)));
    assert!(notes.iter().flatten().all(|n| said(&src).0.contains(n)));
}

#[test]
fn a_cut_refuses_a_pack_damaged_in_what_it_does_not_take() {
    let home = tempfile::tempdir().unwrap();
    let mut h = History::new(home.path());
    h.file("a.txt", "one");
    h.land(Kept::Follows);
    let late = Hash::of(b"a body of after the cut");
    h.file("b.txt", "a body of after the cut");
    h.land(Kept::Follows);
    pack_all(&h.store);
    let set = h.store.blobs().packs_snapshot();
    let (pi, e) = set.find(&late).unwrap().unwrap();
    let file = set.packs[pi].path.clone();
    let mut bytes = std::fs::read(&file).unwrap();
    bytes[(e.offset + e.rec_len() - 1) as usize] ^= 1;
    std::fs::remove_file(&file).unwrap();
    std::fs::write(&file, bytes).unwrap();
    drop((set, h));
    let src = Store::open(home.path(), "origen").unwrap();
    let o = CopyOptions {
        until: Some(1),
        ..opts(ShareMode::Clone)
    };
    let staged = Store::stage(home.path(), "derivado").unwrap();
    let e = src.copy_history_into(&staged, &o).unwrap_err();
    assert_eq!(e.code, ErrorCode::Corrupt);
    assert!(e.message.contains("does not take"), "{}", e.message);
}

#[test]
fn a_cut_that_takes_all_of_a_pack_shares_it_whole() {
    let home = tempfile::tempdir().unwrap();
    let mut h = History::new(home.path());
    for n in 0..3 {
        h.file("a.txt", &version(n));
        h.land(Kept::Follows);
    }
    pack_all(&h.store);
    h.file("a.txt", &version(3));
    h.land(Kept::Follows);
    let o = CopyOptions {
        until: Some(3),
        ..opts(ShareMode::Clone)
    };
    let (dst, report) = copy(home.path(), &h.store, "derivado", &o);
    assert_eq!((report.packs_shared, report.packs_written), (1, 0));
    assert!(!dst.contains(&Hash::of(version(3).as_bytes())));
    all_blobs_read(&dst);
}

/// A record whose CRC is sound and whose tree is not the one its name says.
#[derive(Debug, Clone, Copy)]
enum Damage {
    /// The record of another tree in its place.
    OtherTree,
    /// The length of the JSON in its header.
    Size,
}

/// @2 is damaged. The tip rests on @1 and not on it, so opening the project does not read it.
fn damaged(home: &Path, damage: Damage, packed: bool) {
    let built = home.join("built");
    let mut h = History::new(&built);
    h.file("a.txt", "a");
    h.file("b.txt", "one");
    h.land(Kept::Follows);
    h.file("b.txt", "two");
    let victim = h.land(Kept::Follows);
    h.file("b.txt", "six");
    let other = h.land(Kept::Hangs(0));
    for body in ["four", "five"] {
        h.file("a.txt", body);
        h.land(Kept::Follows);
    }
    if packed {
        pack_all(&h.store);
    }
    let kept = h.store.blobs().manifest_record(&victim).unwrap().unwrap();
    let wrong = match damage {
        Damage::OtherTree => h.store.blobs().manifest_record(&other).unwrap().unwrap(),
        Damage::Size => {
            // Magic, flags, depth, size, base, body length, CRC and the body, not compressed.
            let mut record = kept.clone();
            assert_eq!(record[4], 1, "a base and no zstd");
            record[6] += 1;
            let mut crc = crc32fast::Hasher::new();
            crc.update(&record[..50]);
            crc.update(&record[54..]);
            record[50..54].copy_from_slice(&crc.finalize().to_le_bytes());
            record
        }
    };
    assert_eq!(kept.len(), wrong.len());
    assert_ne!(kept, wrong);
    let blobs = h.store.root_dir().join("blobs");
    let file = if packed {
        let packs = h.store.blobs().packs_dir();
        files_under(&packs)
            .into_iter()
            .map(|name| packs.join(name))
            .find(|p| p.extension().is_some_and(|e| e == "pack"))
            .unwrap()
    } else {
        crate::manifests::record_path(&blobs, &victim)
    };
    let mut bytes = std::fs::read(&file).unwrap();
    let at = bytes.windows(kept.len()).position(|w| w == kept).unwrap();
    bytes[at..at + kept.len()].copy_from_slice(&wrong);
    std::fs::remove_file(&file).unwrap();
    std::fs::write(&file, bytes).unwrap();
    drop(h);
    // Under another folder nothing built while writing is in the caches of trees.
    std::fs::rename(&built, home.join("damaged")).unwrap();
}

#[test]
fn a_copy_refuses_a_record_that_holds_another_tree() {
    let mut wrong = Vec::new();
    for damage in [Damage::OtherTree, Damage::Size] {
        for packed in [false, true] {
            let home = tempfile::tempdir().unwrap();
            damaged(home.path(), damage, packed);
            let home = home.path().join("damaged");
            let src = Store::open(&home, "origen").unwrap();
            for (name, until) in [("entero", None), ("corte", Some(4))] {
                let o = CopyOptions {
                    until,
                    ..opts(ShareMode::Clone)
                };
                let staged = Store::stage(&home, name).unwrap();
                let got = src.copy_history_into(&staged, &o).map_err(|e| e.code);
                if !matches!(got, Err(ErrorCode::Corrupt)) {
                    wrong.push(format!("{damage:?} packed={packed} until={until:?}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "copied without complaint: {wrong:#?}");
}

/// Which content is damaged and how.
#[derive(Debug, Clone, Copy)]
enum Rot {
    Bit,
    Cut,
}

#[test]
fn a_copy_refuses_a_damaged_content() {
    let mut wrong = Vec::new();
    for rot in [Rot::Bit, Rot::Cut] {
        for packed in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let mut h = History::new(home.path());
            // Long and without repetition, so that a pack keeps it as it is or compressed, and it
            // is what the pack mostly holds.
            let old: String = (0..4000u32)
                .map(|i| Hash::of(&i.to_le_bytes()).to_hex())
                .collect();
            h.file("a.txt", &old);
            h.land(Kept::Follows);
            h.file("a.txt", "new");
            h.land(Kept::Follows);
            h.file("b.txt", "more");
            h.land(Kept::Follows);
            let src = h.store;
            let file = if packed {
                pack_all(&src);
                let packs = src.blobs().packs_dir();
                files_under(&packs)
                    .into_iter()
                    .map(|name| packs.join(name))
                    .find(|p| p.extension().is_some_and(|e| e == "pack"))
                    .unwrap()
            } else {
                src.get_path(&Hash::of(old.as_bytes()))
            };
            let mut bytes = std::fs::read(&file).unwrap();
            let half = bytes.len() / 2;
            match rot {
                Rot::Bit => bytes[half] ^= 1,
                Rot::Cut => bytes.truncate(half),
            }
            std::fs::remove_file(&file).unwrap();
            std::fs::write(&file, bytes).unwrap();
            drop(src);
            // A pack cut short may take the tip's tree with it: then opening already says so.
            let src = match Store::open(home.path(), "origen") {
                Ok(src) => src,
                Err(e) if e.code == ErrorCode::Corrupt && packed => continue,
                Err(e) => panic!("{rot:?} packed={packed}: {e:?}"),
            };
            for (name, until) in [("entero", None), ("corte", Some(2))] {
                let o = CopyOptions {
                    until,
                    ..opts(ShareMode::Clone)
                };
                let staged = Store::stage(home.path(), name).unwrap();
                let got = src.copy_history_into(&staged, &o);
                if !matches!(got.map_err(|e| e.code), Err(ErrorCode::Corrupt)) {
                    wrong.push(format!("{rot:?} packed={packed} until={until:?}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "copied without complaint: {wrong:#?}");
}

#[test]
fn a_tree_kept_in_memory_does_not_hide_a_damaged_record() {
    let home = tempfile::tempdir().unwrap();
    let mut h = History::new(home.path());
    h.file("b.txt", "one");
    h.land(Kept::Follows);
    h.file("b.txt", "two");
    let victim = h.land(Kept::Follows);
    h.file("b.txt", "six");
    let other = h.land(Kept::Hangs(0));
    let src = h.store;
    src.manifest_shared(&victim).unwrap();
    let file = crate::manifests::record_path(&src.root_dir().join("blobs"), &victim);
    let wrong = src.blobs().manifest_record(&other).unwrap().unwrap();
    std::fs::remove_file(&file).unwrap();
    std::fs::write(&file, wrong).unwrap();
    let staged = Store::stage(home.path(), "copia").unwrap();
    let got = src.copy_history_into(&staged, &opts(ShareMode::Clone));
    assert_eq!(got.unwrap_err().code, ErrorCode::Corrupt);
}

/// Trees of many blocks, changed in place, grown and shrunk: the walk hashes what changed only.
#[test]
fn the_walk_proves_large_trees_that_grow_and_shrink() {
    let home = tempfile::tempdir().unwrap();
    let mut h = History::new(home.path());
    for i in 0..600 {
        h.file(&format!("d{}/file{i:04}.rs", i % 7), &format!("{i}"));
    }
    h.land(Kept::Follows);
    for step in 0..40usize {
        let i = step * 37 % 600;
        match step % 4 {
            0 => h.file(&format!("d{}/file{i:04}.rs", i % 7), &"x".repeat(3 + step)),
            1 => h.file(&format!("d{}/new{step}.rs", step % 7), "n"),
            2 => {
                h.tree.entries.pop_first();
            }
            _ => {
                let keep = h.tree.entries.len() * 2 / 3;
                while h.tree.entries.len() > keep {
                    h.tree.entries.pop_last();
                }
            }
        }
        h.land(Kept::Follows);
    }
    let records = h.store.records(1..).unwrap();
    let mut trees = crate::copy::Trees::new(
        |x: &Hash| h.store.blobs().manifest_record(x),
        |x: &Hash| h.store.blobs().read(x),
        true,
    );
    // Forwards and then backwards, which takes links back.
    for r in records.iter().chain(records.iter().rev()) {
        trees
            .visit(&r.manifest, &mut |_, _| {}, &mut |_, _| {})
            .unwrap();
    }
}

fn median(mut times: Vec<f64>) -> f64 {
    times.sort_by(f64::total_cmp);
    times[times.len() / 2]
}

/// `files` files and `changes` changes of three files each; every fourth one rests on a manifest
/// no change names.
fn big(home: &Path, files: usize, changes: u64, whole: bool) -> Store {
    let mut h = History::new(home);
    for i in 0..files {
        h.file(
            &format!("d{:02}/s{}/file{i}.rs", i % 97, i % 13),
            &format!("fn f{i}() {{}}"),
        );
    }
    let mut manifest = None;
    for id in 1..=changes {
        for k in 0..3 {
            let i = (id as usize * 7 + k * 1009) % files;
            h.file(
                &format!("d{:02}/s{}/file{i}.rs", i % 97, i % 13),
                &format!("{id} {k}"),
            );
        }
        let previous: Option<Hash> = manifest;
        let put = |base: Option<Hash>, tree: &Manifest| match base {
            Some(base) => h.store.put_manifest_after(&base, tree).unwrap(),
            None => h.store.put_manifest(tree).unwrap(),
        };
        let next = if whole {
            h.store.put_bytes(&h.tree.canonical_bytes()).unwrap()
        } else if id % 4 == 0 {
            let mut between = h.tree.clone();
            between.entries.pop_first();
            put(Some(put(previous, &between)), &h.tree)
        } else {
            put(previous, &h.tree)
        };
        manifest = Some(next);
        let record = TxRecord {
            by_verifier: false,
            id: TxId(id),
            parent: TxId(id - 1),
            manifest: next,
            changes: Vec::new(),
            kind: TxKind::Land,
            motive: "m".into(),
            task: "t".into(),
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
        h.store.append_unsynced(&record).unwrap();
    }
    h.store.sync_blobs().unwrap();
    h.store.sync_log().unwrap();
    h.store
}

/// `cargo test --release -p jig-store --lib bench_walk -- --ignored --nocapture`
#[test]
#[ignore = "a benchmark"]
fn bench_walk() {
    let passes = 3;
    for (label, files, changes, whole, packed) in [
        ("records, loose", 10_000, 5_000, false, false),
        ("records, packed", 10_000, 5_000, false, true),
        ("whole JSON, loose", 10_000, 1_000, true, false),
        ("whole JSON, packed", 10_000, 1_000, true, true),
    ] {
        let home = tempfile::tempdir().unwrap();
        let started = std::time::Instant::now();
        let src = big(home.path(), files, changes, whole);
        if packed {
            pack_all(&src);
        }
        println!(
            "== {label}: built in {:.1} s",
            started.elapsed().as_secs_f64()
        );
        let mut times: std::collections::BTreeMap<&str, [Vec<f64>; 2]> = Default::default();
        let mut run = 0;
        for _ in 0..passes {
            for (way, long) in [(0, true), (1, false)] {
                crate::copy::LONG_WAY.set(long);
                let mut time = |name: &'static str, f: &mut dyn FnMut()| {
                    let t = std::time::Instant::now();
                    f();
                    times.entry(name).or_default()[way].push(t.elapsed().as_secs_f64());
                };
                for (name, until) in [("copy", None), ("copy to tip-1", Some(changes - 1))] {
                    run += 1;
                    let o = CopyOptions {
                        until,
                        ..opts(ShareMode::Clone)
                    };
                    time(name, &mut || {
                        let staged = Store::stage(home.path(), &format!("c{run}")).unwrap();
                        src.copy_history_into(&staged, &o).unwrap();
                        drop(staged.publish().unwrap());
                    });
                    std::fs::remove_dir_all(crate::project_dir(home.path(), &format!("c{run}")))
                        .unwrap();
                }
                let dest = tempfile::tempdir().unwrap();
                let options = crate::BackupOptions {
                    projects: vec!["origen".into()],
                    ..Default::default()
                };
                let mut dir = None;
                for name in ["backup, first", "backup, again"] {
                    time(name, &mut || {
                        let r = crate::backup(home.path(), dest.path(), &options).unwrap();
                        println!(
                            "   {name} (long={long}): copy {} ms, check {} ms",
                            r.copy_ms, r.verify_ms
                        );
                        dir = Some(r.dir);
                    });
                }
                time("verify", &mut || {
                    assert!(
                        crate::verify_backup(dir.as_ref().unwrap(), false, &[])
                            .unwrap()
                            .ok()
                    );
                });
            }
        }
        crate::copy::LONG_WAY.set(false);
        for (name, [old, new]) in times {
            let (old, new) = (median(old), median(new));
            println!(
                "{label} | {name}: {old:.2} s -> {new:.2} s ({:.1}x)",
                old / new
            );
        }
    }
}

/// A collection takes away the loose copies of what it packed while the project is copied.
#[test]
fn a_copy_of_a_project_whose_loose_copies_go_meanwhile_is_whole() {
    for share in [ShareMode::Clone, ShareMode::Link, ShareMode::None] {
        let home = tempfile::tempdir().unwrap();
        let (src, _) = project(home.path(), "src", 6);
        pack_all(&src);
        let going: Vec<_> = (1..=6)
            .map(|n| {
                let bytes = content(n);
                let hash = Hash::of(&bytes);
                src.blobs().cache_loose(&hash, &bytes, 0).unwrap();
                src.blobs().get_path(&hash)
            })
            .collect();
        crate::pack::GOING.lock().unwrap().extend(going.clone());
        let (dst, _) = copy(home.path(), &src, "dst", &opts(share));
        assert!(going.iter().all(|path| !path.exists()));
        all_blobs_read(&dst);
        assert!(dst.blobs().verify_all().problems.is_empty());
    }
}

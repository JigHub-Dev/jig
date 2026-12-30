use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use jig_types::{
    Author, Change, ChangeOp, Entry, EntryKind, ErrorCode, Hash, Manifest, RelPath, TxId, TxKind,
    TxRecord,
};

use super::*;

pub(crate) fn setup() -> (tempfile::TempDir, Store) {
    let home = tempfile::tempdir().unwrap();
    let store = Store::create(home.path(), "demo").unwrap();
    (home, store)
}

pub(crate) fn log_path(home: &Path) -> PathBuf {
    project_dir(home, "demo").join("log").join("trunk.log")
}

fn p(s: &str) -> RelPath {
    RelPath::new(s).unwrap()
}

fn entry(n: u8) -> Entry {
    Entry {
        mode: None,
        kind: EntryKind::File { executable: false },
        hash: Hash::of(&[n]),
        size: 1,
    }
}

fn manifest_with(n: usize) -> Manifest {
    let mut m = Manifest::new();
    for i in 0..n {
        m.insert(p(&format!("dir/file{i}.txt")), entry(i as u8));
    }
    m
}

/// A record with a distinct manifest per id.
pub(crate) fn record_for(store: &Store, id: u64) -> TxRecord {
    let m = manifest_with(id as usize % 7 + 1);
    let mut m = m;
    m.insert(
        p("id.txt"),
        Entry {
            mode: None,
            kind: EntryKind::File { executable: false },
            hash: Hash::of(&id.to_le_bytes()),
            size: 8,
        },
    );
    for i in 0..(id as usize % 7 + 1) {
        store.put_bytes(&[i as u8]).unwrap();
    }
    store.put_bytes(&id.to_le_bytes()).unwrap();
    let hash = store.put_manifest(&m).unwrap();
    TxRecord {
        by_verifier: false,
        id: TxId(id),
        parent: TxId(id - 1),
        manifest: hash,
        changes: vec![Change {
            path: p("id.txt"),
            op: ChangeOp::Add(entry(id as u8)),
        }],
        kind: TxKind::Land,
        motive: format!("motive {id}"),
        task: "task".into(),
        author: Author {
            agent: "a".into(),
            model: Some("m".into()),
            human: None,
            responsible: None,
        },
        folder: None,
        time_unix_ms: 1_700_000_000_000 + id,
        dossier: Default::default(),
    }
}

pub(crate) fn append_n(store: &Store, n: u64) {
    for id in store.tip().0 + 1..=store.tip().0 + n {
        store.append(&record_for(store, id)).unwrap();
    }
}

#[test]
fn round_trip_through_reopen() {
    let (home, store) = setup();
    assert_eq!(store.tip(), TxId(0));
    assert_eq!(store.manifest(TxId(0)).unwrap(), Manifest::new());
    append_n(&store, 5);
    let expected: Vec<TxRecord> = (1..=5).map(|i| store.record(TxId(i)).unwrap()).collect();
    drop(store);

    let store = Store::open(home.path(), "demo").unwrap();
    assert_eq!(store.tip(), TxId(5));
    assert_eq!(store.recovery(), Recovery::default());
    assert_eq!(store.info().name, "demo");
    for (i, r) in expected.iter().enumerate() {
        let got = store.record(TxId(i as u64 + 1)).unwrap();
        assert_eq!(&got, r);
        assert_eq!(got.motive, format!("motive {}", i + 1));
        let m = store.manifest(got.id).unwrap();
        assert_eq!(m.hash(), got.manifest);
        assert!(m.get(&p("id.txt")).is_some());
    }
    assert_eq!(store.records(..).unwrap(), expected);
    let (tip, m) = store.tip_manifest().unwrap();
    assert_eq!(tip, TxId(5));
    assert_eq!(m.hash(), expected[4].manifest);
}

#[test]
fn range_reads_are_clamped() {
    let (_h, store) = setup();
    append_n(&store, 6);
    let ids = |r: Vec<TxRecord>| r.into_iter().map(|r| r.id.0).collect::<Vec<_>>();
    assert_eq!(ids(store.records(2..=4).unwrap()), [2, 3, 4]);
    assert_eq!(ids(store.records(2..4).unwrap()), [2, 3]);
    assert_eq!(ids(store.records(5..).unwrap()), [5, 6]);
    assert_eq!(ids(store.records(..=2).unwrap()), [1, 2]);
    assert_eq!(ids(store.records(0..=100).unwrap()), [1, 2, 3, 4, 5, 6]);
    assert!(store.records(7..).unwrap().is_empty());
    assert_eq!(store.record(TxId(0)).unwrap_err().code, ErrorCode::NotFound);
    assert_eq!(store.record(TxId(7)).unwrap_err().code, ErrorCode::NotFound);
}

#[test]
fn tail_truncated_at_every_byte_of_the_last_record() {
    let (home, store) = setup();
    append_n(&store, 4);
    let path = log_path(home.path());
    let before_last = std::fs::metadata(&path).unwrap().len();
    append_n(&store, 1);
    drop(store);
    let full = std::fs::read(&path).unwrap();
    assert!(full.len() as u64 > before_last + 8);

    for cut in before_last as usize..=full.len() {
        std::fs::write(&path, &full[..cut]).unwrap();
        let store =
            Store::open(home.path(), "demo").unwrap_or_else(|e| panic!("cut at {cut}: {e}"));
        if cut == full.len() {
            assert_eq!(store.tip(), TxId(5), "cut at {cut}");
            assert_eq!(store.recovery().truncated_bytes, 0);
        } else {
            assert_eq!(store.tip(), TxId(4), "cut at {cut}");
            assert_eq!(
                store.recovery().truncated_bytes,
                cut as u64 - before_last,
                "cut at {cut}"
            );
            assert_eq!(
                std::fs::metadata(&path).unwrap().len(),
                before_last,
                "cut at {cut}"
            );
        }
        // The recovered log accepts the next record and keeps it across a reopen.
        let next = store.tip().0 + 1;
        store.append(&record_for(&store, next)).unwrap();
        drop(store);
        let store = Store::open(home.path(), "demo").unwrap();
        assert_eq!(store.tip(), TxId(next));
        assert_eq!(store.recovery(), Recovery::default());
    }
}

#[test]
fn log_cut_inside_the_header_is_rewritten() {
    let (home, store) = setup();
    drop(store);
    let path = log_path(home.path());
    let full = std::fs::read(&path).unwrap();
    assert_eq!(full.len(), 12);
    for cut in 0..12 {
        std::fs::write(&path, &full[..cut]).unwrap();
        let store = Store::open(home.path(), "demo").unwrap();
        assert_eq!(store.tip(), TxId(0));
        append_n(&store, 1);
        drop(store);
    }
}

#[test]
fn zero_filled_tail_is_truncated() {
    let (home, store) = setup();
    append_n(&store, 2);
    drop(store);
    let path = log_path(home.path());
    let mut bytes = std::fs::read(&path).unwrap();
    let good = bytes.len() as u64;
    bytes.extend_from_slice(&[0u8; 4096]);
    std::fs::write(&path, &bytes).unwrap();
    let store = Store::open(home.path(), "demo").unwrap();
    assert_eq!(store.tip(), TxId(2));
    assert_eq!(store.recovery().truncated_bytes, 4096);
    assert_eq!(std::fs::metadata(&path).unwrap().len(), good);
}

#[test]
fn bit_flip_in_the_last_record_is_a_torn_tail() {
    let (home, store) = setup();
    append_n(&store, 3);
    let path = log_path(home.path());
    let before_last = {
        drop(store);
        let s = Store::open(home.path(), "demo").unwrap();
        drop(s);
        std::fs::metadata(&path).unwrap().len()
    };
    let mut bytes = std::fs::read(&path).unwrap();
    let last = bytes.len() - 10;
    bytes[last] ^= 0x40;
    std::fs::write(&path, &bytes).unwrap();
    let store = Store::open(home.path(), "demo").unwrap();
    assert_eq!(store.tip(), TxId(2));
    assert!(store.recovery().truncated_bytes > 0 && store.recovery().truncated_bytes < before_last);
}

#[test]
fn interior_corruption_is_corrupt_wherever_it_hits() {
    let (home, store) = setup();
    append_n(&store, 4);
    let r2_start = {
        let r = store.records(..=1).unwrap();
        assert_eq!(r.len(), 1);
        12 + 8 + serde_json::to_vec(&r[0]).unwrap().len()
    };
    let r2_len = serde_json::to_vec(&store.record(TxId(2)).unwrap())
        .unwrap()
        .len();
    drop(store);
    let path = log_path(home.path());
    let original = std::fs::read(&path).unwrap();

    // Flip one bit in every byte of record 2: its length, its CRC and its payload.
    for off in r2_start..r2_start + 8 + r2_len {
        let mut bytes = original.clone();
        bytes[off] ^= 0x01;
        std::fs::write(&path, &bytes).unwrap();
        let err = Store::open(home.path(), "demo").unwrap_err();
        assert_eq!(err.code, ErrorCode::Corrupt, "flip at {off}");
        assert_eq!(
            std::fs::read(&path).unwrap(),
            bytes,
            "a corrupt log must not be modified (flip at {off})"
        );
    }
    std::fs::write(&path, &original).unwrap();
    assert_eq!(Store::open(home.path(), "demo").unwrap().tip(), TxId(4));
}

#[test]
fn garbage_overwriting_a_middle_record_is_corrupt() {
    let (home, store) = setup();
    append_n(&store, 3);
    drop(store);
    let path = log_path(home.path());
    let mut bytes = std::fs::read(&path).unwrap();
    let first_len = u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize;
    let second = 12 + 8 + first_len;
    for b in &mut bytes[second..second + 40] {
        *b = 0xEE;
    }
    std::fs::write(&path, &bytes).unwrap();
    assert_eq!(
        Store::open(home.path(), "demo").unwrap_err().code,
        ErrorCode::Corrupt
    );
}

#[test]
fn header_damage_is_corrupt() {
    let (home, store) = setup();
    append_n(&store, 1);
    drop(store);
    let path = log_path(home.path());
    let original = std::fs::read(&path).unwrap();
    let mut bad_magic = original.clone();
    bad_magic[0] = b'X';
    std::fs::write(&path, &bad_magic).unwrap();
    assert_eq!(
        Store::open(home.path(), "demo").unwrap_err().code,
        ErrorCode::Corrupt
    );
    let mut bad_version = original.clone();
    bad_version[8] = 9;
    std::fs::write(&path, &bad_version).unwrap();
    assert_eq!(
        Store::open(home.path(), "demo").unwrap_err().code,
        ErrorCode::Corrupt
    );
    std::fs::write(&path, b"nonsense").unwrap();
    assert_eq!(
        Store::open(home.path(), "demo").unwrap_err().code,
        ErrorCode::Corrupt
    );
}

fn write_raw_log(home: &Path, records: &[TxRecord]) {
    let path = log_path(home);
    let mut bytes = std::fs::read(&path).unwrap()[..12].to_vec();
    for r in records {
        bytes.extend(crate::log::frame(&serde_json::to_vec(r).unwrap()));
    }
    std::fs::write(&path, bytes).unwrap();
}

#[test]
fn id_gaps_and_wrong_parents_are_corrupt() {
    let (home, store) = setup();
    let r1 = record_for(&store, 1);
    let r2 = record_for(&store, 2);
    let r3 = record_for(&store, 3);
    drop(store);

    write_raw_log(home.path(), &[r1.clone(), r3.clone()]);
    assert_eq!(
        Store::open(home.path(), "demo").unwrap_err().code,
        ErrorCode::Corrupt
    );

    write_raw_log(home.path(), std::slice::from_ref(&r2));
    assert_eq!(
        Store::open(home.path(), "demo").unwrap_err().code,
        ErrorCode::Corrupt
    );

    let mut wrong_parent = r2.clone();
    wrong_parent.parent = TxId(0);
    write_raw_log(home.path(), &[r1.clone(), wrong_parent]);
    assert_eq!(
        Store::open(home.path(), "demo").unwrap_err().code,
        ErrorCode::Corrupt
    );

    write_raw_log(home.path(), &[r1.clone(), r1.clone()]);
    assert_eq!(
        Store::open(home.path(), "demo").unwrap_err().code,
        ErrorCode::Corrupt
    );

    write_raw_log(home.path(), &[r1, r2, r3]);
    assert_eq!(Store::open(home.path(), "demo").unwrap().tip(), TxId(3));
}

#[test]
fn valid_checksum_with_invalid_json_is_corrupt() {
    let (home, store) = setup();
    drop(store);
    let path = log_path(home.path());
    let mut bytes = std::fs::read(&path).unwrap();
    bytes.extend(crate::log::frame(b"{\"not\":\"a record\"}"));
    std::fs::write(&path, bytes).unwrap();
    assert_eq!(
        Store::open(home.path(), "demo").unwrap_err().code,
        ErrorCode::Corrupt
    );
}

#[test]
fn missing_manifest_blob_is_corrupt() {
    let (home, store) = setup();
    append_n(&store, 3);
    let hash = store.record(TxId(2)).unwrap().manifest;
    let blob = record_path(&store, &hash);
    drop(store);
    std::fs::remove_file(blob).unwrap();
    assert_eq!(
        Store::open(home.path(), "demo").unwrap_err().code,
        ErrorCode::Corrupt
    );
}

#[test]
fn corrupted_manifest_blob_is_detected_on_read() {
    let (_h, store) = setup();
    append_n(&store, 1);
    let hash = store.record(TxId(1)).unwrap().manifest;
    let blob = record_path(&store, &hash);
    jig_fs::os::set_mode(&blob, 0o644).unwrap();
    std::fs::write(&blob, b"{\"entries\":{}}").unwrap();
    assert_eq!(
        store.manifest(TxId(1)).unwrap_err().code,
        ErrorCode::Corrupt
    );
}

/// Where the record of a manifest is while it is loose.
fn record_path(store: &Store, hash: &Hash) -> PathBuf {
    crate::manifests::record_path(&store.root_dir().join("blobs"), hash)
}

fn blob_files(store: &Store) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for shard in std::fs::read_dir(store.dir().join("blobs")).unwrap() {
        let shard = shard.unwrap();
        if shard.file_name().to_str().unwrap().starts_with('.') {
            continue;
        }
        for f in std::fs::read_dir(shard.path()).unwrap() {
            out.push(f.unwrap().path());
        }
    }
    out
}

#[test]
fn identical_content_is_one_blob() {
    let (home, store) = setup();
    let a = home.path().join("a.txt");
    let b = home.path().join("b.txt");
    std::fs::write(&a, "same content").unwrap();
    std::fs::write(&b, "same content").unwrap();
    let h1 = store.put_file(&a).unwrap();
    let h2 = store.put_file(&b).unwrap();
    let h3 = store.put_bytes(b"same content").unwrap();
    let h4 = store.put_file(&a).unwrap();
    assert!(h1 == h2 && h2 == h3 && h3 == h4);
    assert_eq!(h1, Hash::of(b"same content"));
    assert_eq!(blob_files(&store).len(), 1);
    assert_eq!(store.read(&h1).unwrap(), b"same content");
    assert!(store.contains(&h1));
    let blob = store.get_path(&h1);
    assert!(jig_fs::os::has_mode(
        &std::fs::metadata(&blob).unwrap(),
        0o444
    ));
    assert!(blob.to_str().unwrap().ends_with(&format!(
        "{}/{}",
        &h1.to_hex()[..2],
        &h1.to_hex()[2..]
    )));
    let tmp_entries = std::fs::read_dir(store.dir().join("blobs").join(".tmp"))
        .unwrap()
        .count();
    assert_eq!(tmp_entries, 0);
}

#[test]
fn put_file_keeps_executable_sources_readonly_and_handles_big_files() {
    let (home, store) = setup();
    let big = home.path().join("big.bin");
    let data: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(&big, &data).unwrap();
    jig_fs::os::set_mode(&big, 0o755).unwrap();
    let h = store.put_file(&big).unwrap();
    assert_eq!(h, Hash::of(&data));
    assert!(jig_fs::os::has_mode(
        &std::fs::metadata(store.get_path(&h)).unwrap(),
        0o444
    ));
    // Changing the source afterwards leaves the stored blob alone.
    std::fs::write(&big, b"changed").unwrap();
    assert_eq!(store.read(&h).unwrap(), data);
    // Empty files are fine.
    let empty = home.path().join("empty");
    std::fs::write(&empty, b"").unwrap();
    assert_eq!(store.put_file(&empty).unwrap(), Hash::of(b""));
}

#[test]
fn put_file_rejects_non_regular_files() {
    let (home, store) = setup();
    assert_eq!(
        store.put_file(home.path()).unwrap_err().code,
        ErrorCode::InvalidArgument
    );
    let target = home.path().join("t");
    std::fs::write(&target, "x").unwrap();
    let link = home.path().join("l");
    jig_fs::os::symlink(&target, &link).unwrap();
    assert_eq!(
        store.put_file(&link).unwrap_err().code,
        ErrorCode::InvalidArgument
    );
    assert_eq!(
        store.put_file(&home.path().join("none")).unwrap_err().code,
        ErrorCode::NotFound
    );
    assert!(blob_files(&store).is_empty());
}

#[test]
fn read_missing_blob_is_not_found() {
    let (_h, store) = setup();
    let e = store.read(&Hash::of(b"nope")).unwrap_err();
    assert_eq!(e.code, ErrorCode::NotFound);
    assert!(!store.contains(&Hash::of(b"nope")));
}

#[test]
fn manifest_blob_hash_equals_manifest_hash() {
    let (_h, store) = setup();
    let m = manifest_with(10);
    let h = store.put_manifest(&m).unwrap();
    assert_eq!(h, m.hash());
    assert_eq!(store.read_manifest(&h).unwrap(), m);
    let mut clash = Manifest::new();
    clash.insert(p("A"), entry(1));
    clash.insert(p("a"), entry(2));
    // Stored (an old tree, a folder's photo); entering the trunk is what is refused.
    let h = store.put_manifest(&clash).unwrap();
    assert_eq!(store.read_manifest(&h).unwrap(), clash);
}

#[test]
fn append_checks_its_preconditions() {
    let (_h, store) = setup();
    let r1 = record_for(&store, 1);
    let mut skip = record_for(&store, 2);
    skip.parent = TxId(0);
    assert_eq!(store.append(&skip).unwrap_err().code, ErrorCode::Conflict);
    let mut bad_parent = r1.clone();
    bad_parent.parent = TxId(5);
    assert_eq!(
        store.append(&bad_parent).unwrap_err().code,
        ErrorCode::Conflict
    );
    let mut no_blob = r1.clone();
    no_blob.manifest = Hash::of(b"never stored");
    assert_eq!(
        store.append(&no_blob).unwrap_err().code,
        ErrorCode::NotFound
    );
    assert_eq!(store.tip(), TxId(0));
    store.append(&r1).unwrap();
    assert_eq!(store.append(&r1).unwrap_err().code, ErrorCode::Conflict);
    assert_eq!(store.tip(), TxId(1));
}

#[test]
fn concurrent_appends_for_the_same_id_admit_exactly_one() {
    let (_h, store) = setup();
    append_n(&store, 1);
    let candidates: Vec<TxRecord> = (0..8)
        .map(|i| {
            let mut r = record_for(&store, 2);
            r.motive = format!("writer {i}");
            r
        })
        .collect();
    let wins = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for r in &candidates {
            let (store, wins) = (&store, &wins);
            s.spawn(move || match store.append(r) {
                Ok(()) => {
                    wins.fetch_add(1, Ordering::SeqCst);
                }
                Err(e) => assert_eq!(e.code, ErrorCode::Conflict),
            });
        }
    });
    assert_eq!(wins.load(Ordering::SeqCst), 1);
    assert_eq!(store.tip(), TxId(2));
    assert!(candidates.contains(&store.record(TxId(2)).unwrap()));
}

#[test]
fn readers_run_while_appending() {
    let (_h, store) = setup();
    append_n(&store, 1);
    std::thread::scope(|s| {
        s.spawn(|| append_n(&store, 30));
        s.spawn(|| {
            for _ in 0..300 {
                let tip = store.tip();
                let r = store.record(tip).unwrap();
                assert_eq!(r.id, tip);
                store.manifest(tip).unwrap();
            }
        });
    });
    assert_eq!(store.tip(), TxId(31));
}

#[test]
fn second_open_of_a_live_project_is_busy() {
    let (home, store) = setup();
    assert_eq!(
        Store::open(home.path(), "demo").unwrap_err().code,
        ErrorCode::Busy
    );
    drop(store);
    Store::open(home.path(), "demo").unwrap();
}

#[test]
fn opens_thousands_of_records() {
    let (home, store) = setup();
    let template = record_for(&store, 1);
    drop(store);
    let n = 20_000u64;
    let records: Vec<TxRecord> = (1..=n)
        .map(|id| {
            let mut r = template.clone();
            r.id = TxId(id);
            r.parent = TxId(id - 1);
            r.motive = format!("record {id}");
            r
        })
        .collect();
    write_raw_log(home.path(), &records);
    // The work of opening, not the time it waited for a core: with the whole battery and other builds
    // running, the wall clock of this measured the machine (6.3 s for what takes about 1 s alone).
    let started = jig_fs::thread_cpu_time();
    let store = Store::open(home.path(), "demo").unwrap();
    let elapsed = jig_fs::thread_cpu_time() - started;
    assert_eq!(store.tip(), TxId(n));
    assert!(
        elapsed.as_secs() < 5,
        "opening {n} records took {elapsed:?}"
    );
    for id in [1, 2, 777, 10_000, n] {
        assert_eq!(
            store.record(TxId(id)).unwrap().motive,
            format!("record {id}")
        );
    }
    assert_eq!(store.records(100..=199).unwrap().len(), 100);
    // The log keeps growing normally after a big recovery.
    let mut next = template.clone();
    next.id = TxId(n + 1);
    next.parent = TxId(n);
    store.append(&next).unwrap();
    assert_eq!(store.tip(), TxId(n + 1));
}

#[test]
fn many_durable_appends_survive_reopen() {
    let (home, store) = setup();
    append_n(&store, 150);
    drop(store);
    let store = Store::open(home.path(), "demo").unwrap();
    assert_eq!(store.tip(), TxId(150));
    for (i, r) in store.records(..).unwrap().iter().enumerate() {
        assert_eq!(r.id, TxId(i as u64 + 1));
    }
}

#[test]
fn blob_sync_is_idempotent() {
    let (_h, store) = setup();
    let h = store.put_bytes(b"x").unwrap();
    store.sync_blobs().unwrap();
    store.sync_blobs().unwrap();
    assert!(store.contains(&h));
    assert_eq!(store.blobs().counters().flushed, 1);
}

#[test]
fn a_blob_that_vanishes_before_its_sync_is_an_error() {
    let (_h, store) = setup();
    let h = store.put_bytes(b"y").unwrap();
    std::fs::remove_file(store.get_path(&h)).unwrap();
    assert_eq!(store.sync_blobs().unwrap_err().code, ErrorCode::NotFound);
    // Reported once: the missing blob is not retried forever.
    store.sync_blobs().unwrap();
}

#[test]
fn a_queued_blob_removed_on_purpose_does_not_fail_the_next_sync() {
    let (_h, store) = setup();
    let h = store.put_bytes(b"refused").unwrap();
    store.blobs().remove_loose(&h).unwrap();
    assert!(!store.contains(&h));
    store.sync_blobs().unwrap();
    let h = store.put_bytes(b"refused").unwrap();
    store.sync_blobs().unwrap();
    assert!(store.contains(&h));
}

#[test]
fn a_queued_blob_that_went_into_a_pack_does_not_fail_the_next_sync() {
    let (_h, store) = setup();
    let contents: Vec<Vec<u8>> = (0..100)
        .map(|n| format!("queued {n}").into_bytes())
        .collect();
    for bytes in &contents {
        store.put_bytes(bytes).unwrap();
    }
    store.mark_packs_allowed().unwrap();
    let mut series = store.blobs().series().unwrap();
    for bytes in &contents {
        series.add(bytes.clone()).unwrap();
    }
    series.publish().unwrap();
    assert!(!store.get_path(&Hash::of(&contents[0])).exists());
    store.sync_blobs().unwrap();
    assert!(store.contains(&Hash::of(&contents[0])));
}

#[test]
fn publishing_and_syncing_concurrently_never_leaves_a_blob_unflushed() {
    let (_h, store) = setup();
    let done = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for t in 0..6u32 {
            let (store, done) = (&store, &done);
            s.spawn(move || {
                for i in 0..400u32 {
                    store.put_bytes(format!("blob {t} {i}").as_bytes()).unwrap();
                }
                done.fetch_add(1, Ordering::SeqCst);
            });
        }
        s.spawn(|| {
            while done.load(Ordering::SeqCst) < 6 {
                store.sync_blobs().unwrap();
            }
        });
    });
    store.sync_blobs().unwrap();
    let counters = store.blobs().counters();
    assert_eq!(counters.published, 2400);
    assert_eq!(counters.flushed, counters.published);
    assert_eq!(store.blobs().pending_count(), 0);
}

#[test]
fn append_does_not_flush_blobs_stored_by_others() {
    let (_h, store) = setup();
    let record = record_for(&store, 1);
    store.sync_blobs().unwrap();
    store.put_bytes(b"somebody else's photo").unwrap();
    assert_eq!(store.blobs().pending_count(), 1);
    store.append(&record).unwrap();
    assert_eq!(
        store.blobs().pending_count(),
        1,
        "the critical section must not pay for other threads' blobs"
    );
}

#[test]
fn a_truncated_blob_is_replaced_instead_of_shared() {
    let (_h, store) = setup();
    let h = store.put_bytes(b"precious content").unwrap();
    let path = store.get_path(&h);
    jig_fs::os::set_mode(&path, 0o644).unwrap();
    std::fs::write(&path, b"").unwrap();
    assert!(!store.has_content(&h, 16));
    assert_eq!(store.put_bytes(b"precious content").unwrap(), h);
    assert_eq!(store.read(&h).unwrap(), b"precious content");
    assert!(store.has_content(&h, 16));
}

#[test]
fn reopening_rejects_a_tip_whose_manifest_blob_is_wrong() {
    let (home, store) = setup();
    append_n(&store, 2);
    let tip_manifest = store.record(TxId(2)).unwrap().manifest;
    let path = record_path(&store, &tip_manifest);
    drop(store);
    jig_fs::os::set_mode(&path, 0o644).unwrap();
    std::fs::write(&path, b"").unwrap();
    assert_eq!(
        Store::open(home.path(), "demo").unwrap_err().code,
        ErrorCode::Corrupt
    );
}

#[test]
fn a_damaged_manifest_under_the_tip_is_corrupt_on_reopen() {
    let (home, store) = setup();
    append_n(&store, 2);
    let old = store.record(TxId(1)).unwrap().manifest;
    let path = record_path(&store, &old);
    drop(store);
    jig_fs::os::set_mode(&path, 0o644).unwrap();
    std::fs::write(&path, b"{}").unwrap();
    // The tip is kept as its changes over that one, so reopening reads it and says so at once.
    assert_eq!(
        Store::open(home.path(), "demo").unwrap_err().code,
        ErrorCode::Corrupt
    );
}

#[test]
fn project_lifecycle_and_names() {
    let home = tempfile::tempdir().unwrap();
    assert!(list_projects(home.path()).unwrap().is_empty());
    assert_eq!(
        Store::open(home.path(), "none").unwrap_err().code,
        ErrorCode::NotFound
    );
    for bad in ["", ".hidden", "a/b", "a b", "..", &"x".repeat(129)] {
        assert_eq!(
            Store::create(home.path(), bad).unwrap_err().code,
            ErrorCode::InvalidArgument,
            "{bad:?}"
        );
    }
    let s = Store::create(home.path(), "beta").unwrap();
    drop(s);
    Store::create(home.path(), "alpha-1.x_y").unwrap();
    assert_eq!(
        Store::create(home.path(), "beta").unwrap_err().code,
        ErrorCode::Conflict
    );
    assert_eq!(list_projects(home.path()).unwrap(), ["alpha-1.x_y", "beta"]);
    let dir = project_dir(home.path(), "beta");
    for sub in ["blobs", "log/trunk.log", "folders", "project.json"] {
        assert!(dir.join(sub).exists(), "{sub}");
    }
    let info: ProjectInfo =
        serde_json::from_slice(&std::fs::read(dir.join("project.json")).unwrap()).unwrap();
    assert_eq!(info.format_version, 1);
}

#[test]
fn a_staged_project_is_invisible_until_published_and_stagings_never_share_a_directory() {
    let home = tempfile::tempdir().unwrap();
    let a = Store::stage(home.path(), "demo").unwrap();
    let b = Store::stage(home.path(), "demo").unwrap();
    assert_ne!(a.dir(), b.dir());
    assert!(list_projects(home.path()).unwrap().is_empty());
    assert_eq!(
        Store::open(home.path(), "demo").unwrap_err().code,
        ErrorCode::NotFound
    );
    let first = a.publish().unwrap();
    assert_eq!(first.dir(), project_dir(home.path(), "demo"));
    assert_eq!(list_projects(home.path()).unwrap(), ["demo"]);
    let staging_of_b = b.dir().to_path_buf();
    assert_eq!(b.publish().unwrap_err().code, ErrorCode::Conflict);
    assert!(
        !staging_of_b.exists(),
        "a refused publish removes its staging"
    );
}

#[test]
fn clean_staging_removes_what_a_crash_left_and_nothing_else() {
    let home = tempfile::tempdir().unwrap();
    let kept = Store::create(home.path(), "kept").unwrap();
    let staged = Store::stage(home.path(), "half").unwrap();
    let leftover = staged.dir().to_path_buf();
    drop(staged);
    drop(kept);
    assert_eq!(clean_staging(home.path()).unwrap(), 1);
    assert!(!leftover.exists());
    assert_eq!(list_projects(home.path()).unwrap(), ["kept"]);
    assert!(Store::open(home.path(), "kept").is_ok());
}

#[test]
fn clean_staging_removes_only_stagings_and_moved_aside_projects() {
    let home = tempfile::tempdir().unwrap();
    drop(Store::create(home.path(), "kept").unwrap());
    let projects = home.path().join("projects");
    let gone = [
        ".half.41-0.stage",
        ".a.b.41-12.stage",
        ".deleted-kept-1700000000000",
        "kept/trunks/.v2.41-1.stage",
    ];
    let stay = [
        ".runners",
        ".other",
        ".half.stage",
        ".half.x-0.stage",
        ".deleted-kept",
        "kept/trunks/.other",
    ];
    for dir in gone.iter().chain(&stay) {
        std::fs::create_dir_all(projects.join(dir)).unwrap();
    }
    std::fs::write(projects.join(".runners/seen.json"), "{}").unwrap();
    std::fs::write(projects.join(".DS_Store"), "").unwrap();
    assert_eq!(clean_staging(home.path()).unwrap(), gone.len());
    for dir in gone {
        assert!(!projects.join(dir).exists(), "{dir}");
    }
    for dir in stay {
        assert!(projects.join(dir).is_dir(), "{dir}");
    }
    assert!(projects.join(".runners/seen.json").is_file());
    assert!(projects.join(".DS_Store").is_file());
}

#[test]
fn opening_waits_for_a_lock_that_a_dying_process_is_about_to_release() {
    let (home, store) = setup();
    append_n(&store, 2);
    let holder = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(150));
        drop(store);
    });
    let reopened = Store::open(home.path(), "demo").expect("the lock was released within the wait");
    assert_eq!(reopened.tip(), TxId(2));
    holder.join().unwrap();
}

#[test]
fn a_run_of_unsynced_appends_writes_what_one_at_a_time_does() {
    let (one, many) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = Store::stage(one.path(), "demo").unwrap();
    let b = Store::stage(many.path(), "demo").unwrap();
    for id in 1..=20u64 {
        a.append_unsynced(&record_for(&a, id)).unwrap();
    }
    let run: Vec<_> = (1..=20u64).map(|id| record_for(&b, id)).collect();
    b.append_run_unsynced(&run[..7]).unwrap();
    b.append_run_unsynced(&run[7..]).unwrap();
    let log = |s: &Store| std::fs::read(s.dir().join("log").join("trunk.log")).unwrap();
    assert_eq!(log(&a), log(&b));
    assert_eq!(b.tip(), TxId(20));
    assert!(!b.dir().join("log").join("trunk.log.group").exists());
    // A run that does not follow the tip writes nothing.
    assert_eq!(
        b.append_run_unsynced(&run[3..5]).unwrap_err().code,
        ErrorCode::Conflict
    );
    assert_eq!(log(&a), log(&b));
}

#[test]
fn unsynced_appends_are_ordinary_records_once_the_log_is_flushed() {
    let home = tempfile::tempdir().unwrap();
    let store = Store::stage(home.path(), "demo").unwrap();
    for id in 1..=5u64 {
        let record = record_for(&store, id);
        store.append_unsynced(&record).unwrap();
    }
    assert_eq!(store.tip(), TxId(5));
    // The same ordering rules as `append`.
    let out_of_order = record_for(&store, 9);
    assert_eq!(
        store.append_unsynced(&out_of_order).unwrap_err().code,
        ErrorCode::Conflict
    );
    store.sync_blobs().unwrap();
    store.sync_log().unwrap();
    let store = store.publish().unwrap();
    drop(store);
    let reopened = Store::open(home.path(), "demo").unwrap();
    assert_eq!(reopened.tip(), TxId(5));
    assert_eq!(reopened.record(TxId(3)).unwrap().id, TxId(3));
}

#[test]
fn a_manifest_read_twice_is_parsed_once() {
    let (home, store) = setup();
    append_n(&store, 2);
    let (tip, first) = store.tip_manifest_shared().unwrap();
    let again = store.manifest_at(tip).unwrap();
    assert!(std::sync::Arc::ptr_eq(&first, &again));
    assert_eq!(*again, store.manifest(tip).unwrap());
    // Opening leaves the tip's already parsed.
    drop(store);
    let store = Store::open(home.path(), "demo").unwrap();
    let a = store.manifest_at(tip).unwrap();
    let b = store.tip_manifest_shared().unwrap().1;
    assert!(std::sync::Arc::ptr_eq(&a, &b));
}

#[test]
fn a_whole_history_replaces_the_one_record_of_an_empty_project() {
    let (home, store) = setup();
    let empty = store.put_manifest(&Manifest::new()).unwrap();
    let mut first = record_for(&store, 1);
    first.manifest = empty;
    first.changes = Vec::new();
    store.append(&first).unwrap();

    let records: Vec<TxRecord> = (1..=3).map(|id| record_for(&store, id)).collect();
    assert!(
        store.replace_initial(&records[1..]).is_err(),
        "ids start at 1"
    );
    assert_eq!(store.record(TxId(1)).unwrap(), first);
    store.replace_initial(&records).unwrap();
    assert_eq!(store.tip(), TxId(3));
    assert_eq!(store.record(TxId(1)).unwrap(), records[0]);
    // Only an empty project takes it.
    assert!(store.replace_initial(&records).is_err());
    append_n(&store, 1);
    drop(store);
    let store = Store::open(home.path(), "demo").unwrap();
    assert_eq!(store.tip(), TxId(4));
    assert_eq!(store.record(TxId(2)).unwrap(), records[1]);
    assert_eq!(store.recovery(), Recovery::default());
}

#[test]
fn opening_the_log_looks_into_the_newest_manifests_only() {
    let (_home, store) = setup();
    append_n(&store, crate::log::CHECKED_TAIL as u64 + 6);
    let dir = store.dir().join("log").join("trunk.log");
    let old = store.record(TxId(1)).unwrap().manifest;
    drop(store);
    let looked = std::cell::Cell::new(0);
    let asked = std::cell::Cell::new(0);
    crate::log::TrunkLog::open(&dir, |_, look| {
        asked.set(asked.get() + 1);
        looked.set(looked.get() + usize::from(look));
        true
    })
    .unwrap();
    assert_eq!(
        (asked.get(), looked.get()),
        (crate::log::CHECKED_TAIL + 6, crate::log::CHECKED_TAIL)
    );
    let unopened = tempfile::tempdir().unwrap();
    let blobs = crate::BlobStore::open(unopened.path()).unwrap();
    let record = crate::manifests::record_path(unopened.path(), &old);
    std::fs::create_dir_all(record.parent().unwrap()).unwrap();
    std::fs::write(&record, b"not a record").unwrap();
    assert!(blobs.logged(&old, false) && !blobs.logged(&old, true));
    std::fs::remove_file(&record).unwrap();
    assert!(!blobs.logged(&old, false));
}

/// [`Store::put_manifest_named`] stores what [`Store::put_manifest`] would, and only under the name
/// given: another tree, valid or not, writes nothing.
#[test]
fn a_tree_is_stored_by_name_only_under_its_own() {
    let (_home, store) = setup();
    append_n(&store, 1);
    let next = manifest_with(3);
    let name = next.hash();
    let other = manifest_with(4).hash();
    assert!(!store.put_manifest_named(&next, &other).unwrap());
    assert!(!store.contains(&name));

    let mut clash = next.clone();
    clash.insert(p("dir/file1.txt/below"), entry(1));
    assert!(!store.put_manifest_named(&clash, &name).unwrap());
    assert!(store.put_manifest_named(&clash, &clash.hash()).is_err());
    assert!(!store.contains(&clash.hash()));

    assert!(store.put_manifest_named(&next, &name).unwrap());
    assert_eq!(store.read_manifest(&name).unwrap(), next);
    assert_eq!(store.put_manifest(&next).unwrap(), name);
}

#[test]
fn opening_lists_each_directory_once_instead_of_looking_for_each_manifest() {
    let dir = tempfile::tempdir().unwrap();
    let blobs = crate::BlobStore::open(dir.path()).unwrap();
    let hashes: Vec<_> = (0..600u32)
        .map(|i| {
            let hash = jig_types::Hash::of(&i.to_le_bytes());
            let path = blobs.get_path(&hash);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, b"x").unwrap();
            hash
        })
        .collect();
    let listed = crate::pack::Listed::default();
    for hash in &hashes {
        assert!(blobs.logged_listed(hash, false, &listed));
    }
    assert!(listed.listings() <= 256, "{}", listed.listings());
    let missing = jig_types::Hash::of(b"never written");
    assert!(!blobs.logged_listed(&missing, false, &listed));
}

/// What a walk of the whole store counts.
fn walked(blobs: &crate::BlobStore) -> (u64, u64) {
    blobs
        .list_loose(std::time::Duration::ZERO, &|| {})
        .iter()
        .chain(&blobs.list_records(std::time::Duration::ZERO))
        .fold((0, 0), |(n, bytes), (_, _, size, _)| (n + 1, bytes + size))
}

fn counted(blobs: &crate::BlobStore) -> (u64, u64) {
    let usage = blobs.usage();
    (usage.loose_count, usage.loose_bytes)
}

#[test]
fn the_loose_figures_follow_writes_removals_and_packing() {
    let dir = tempfile::tempdir().unwrap();
    let blobs = crate::BlobStore::open(dir.path()).unwrap();
    let hashes: Vec<_> = (0..80u32)
        .map(|i| blobs.put_bytes(&vec![i as u8; 100 + i as usize]).unwrap())
        .collect();
    assert_eq!(counted(&blobs), walked(&blobs));
    blobs.put_bytes(b"one more").unwrap();
    blobs.remove_loose(&hashes[0]).unwrap();
    assert_eq!(counted(&blobs), walked(&blobs));
    // Enough of them to become a pack, which takes their loose copies away.
    let mut series = blobs.series().unwrap();
    for i in 1..80u32 {
        series.add(vec![i as u8; 100 + i as usize]).unwrap();
    }
    series.publish().unwrap();
    assert_eq!(counted(&blobs), walked(&blobs));
    assert!(counted(&blobs).0 < 5);
    blobs.save_usage();
    let note = dir.path().join(crate::tally::NOTE);
    assert!(note.exists());
    let again = crate::BlobStore::open(dir.path()).unwrap();
    again.reset_tmp().unwrap();
    assert!(!note.exists(), "an open takes the note away");
    assert_eq!(counted(&again), walked(&again));
}

#[test]
fn a_note_counts_only_from_the_build_that_reads_it() {
    let dir = tempfile::tempdir().unwrap();
    let note = dir.path().join(crate::tally::NOTE);
    crate::BlobStore::open(dir.path())
        .unwrap()
        .put_bytes(&[1; 100])
        .unwrap();
    for (build, trusted) in [(crate::tally::build(), true), ("0.0.0 1".into(), false)] {
        // A figure no walk would give.
        std::fs::write(&note, format!("{build} 7 700\n")).unwrap();
        let blobs = crate::BlobStore::open(dir.path()).unwrap();
        blobs.reset_tmp().unwrap();
        assert!(!note.exists());
        let expected = if trusted { (7, 700) } else { walked(&blobs) };
        assert_eq!(counted(&blobs), expected, "{build}");
    }
}

#[test]
fn after_a_cut_the_count_runs_behind_and_a_write_without_a_ceiling_does_not_wait() {
    let dir = tempfile::tempdir().unwrap();
    let before = crate::BlobStore::open(dir.path()).unwrap();
    before.put_bytes(&[1; 1000]).unwrap();
    // No `save_usage`: the process was cut.
    drop(before);
    let blobs = crate::BlobStore::open(dir.path()).unwrap();
    blobs.reset_tmp().unwrap();
    let held = blobs.tally.walking.lock().unwrap();
    std::thread::scope(|scope| {
        let asked = scope.spawn(|| counted(&blobs));
        while !blobs.tally.is_counting() {
            std::thread::yield_now();
        }
        // These come back with the count stopped.
        blobs.put_bytes(&[2; 500]).unwrap();
        blobs.put_bytes(&[3; 500]).unwrap();
        drop(held);
        assert_eq!(asked.join().unwrap(), (3, 2000));
    });
    assert_eq!(counted(&blobs), walked(&blobs));
    blobs.set_ceiling(Some(2100));
    let refused = blobs.put_bytes(&[4; 500]).unwrap_err();
    assert_eq!(refused.code, jig_types::ErrorCode::QuotaExceeded);
    blobs.put_bytes(&[5; 100]).unwrap();
    assert!(blobs.put_bytes(&[6; 1]).is_err());
}

#[test]
fn the_mark_of_a_full_history_keeps_its_shape() {
    let mark = crate::FullHistory {
        version: 1,
        upto: 830,
    };
    let text = serde_json::to_string(&mark).unwrap();
    assert_eq!(text, r#"{"version":1,"upto":830}"#);
    assert_eq!(
        serde_json::from_str::<crate::FullHistory>(&text).unwrap(),
        mark
    );
    assert_eq!(crate::FULL_HISTORY_FILE, "history_full.json");
}

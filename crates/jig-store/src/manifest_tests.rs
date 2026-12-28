//! Manifests kept as records: chains, candidates, old whole ones, torn writes, and the size measure.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use jig_types::{Entry, EntryKind, Hash, Manifest, RelPath, TxId};

use crate::manifests::record_path;
use crate::mlist;
use crate::tests_support::{record_for, setup};
use crate::{FULL_EVERY, RepackOptions, Store};

fn path(text: &str) -> RelPath {
    RelPath::new(text).unwrap()
}

fn file(n: u64) -> Entry {
    Entry {
        mode: None,
        kind: EntryKind::File { executable: false },
        hash: Hash::of(&n.to_le_bytes()),
        size: 8,
    }
}

/// A store that holds the contents the trees here name: a trunk only opens when its tip's are there.
fn fixture() -> (tempfile::TempDir, Store) {
    let (home, store) = setup();
    for n in (0..100).chain(1000..1202).chain(5000..5203) {
        store.put_bytes(&u64::to_le_bytes(n)).unwrap();
    }
    (home, store)
}

fn base_tree() -> Manifest {
    let mut m = Manifest::new();
    for i in 0..100 {
        m.insert(path(&format!("dir/file{i:03}.txt")), file(i));
    }
    m
}

/// The tree of `@n`: one more file than the one before, and one rewritten.
fn tree(n: u64) -> Manifest {
    let mut m = base_tree();
    for i in 1..n {
        m.insert(path(&format!("new/{i:04}.txt")), file(1000 + i));
    }
    m.insert(path("dir/file000.txt"), file(5000 + n));
    m
}

fn append(store: &Store, manifest: Hash) {
    let id = store.tip().0 + 1;
    let mut record = record_for(store, id);
    record.manifest = manifest;
    record.changes = Vec::new();
    store.sync_blobs().unwrap();
    store.append(&record).unwrap();
}

fn header(store: &Store, hash: &Hash) -> mlist::Header {
    let record = store.blobs().manifest_record(hash).unwrap().unwrap();
    mlist::header(&record).unwrap()
}

#[test]
fn a_chain_is_whole_every_200_links_and_reads_back_under_the_same_hash() {
    let (home, store) = fixture();
    for n in 1..=u64::from(FULL_EVERY) + 1 {
        let hash = store.put_manifest(&tree(n)).unwrap();
        // The name of a manifest is what it was before: the hash of its canonical JSON.
        assert_eq!(hash, Hash::of(&tree(n).canonical_bytes()));
        append(&store, hash);
    }
    drop(store);
    let store = Store::open(home.path(), "demo").unwrap();
    for (n, depth) in [(1, 0), (2, 1), (200, 199), (201, 0)] {
        let hash = store.record(TxId(n)).unwrap().manifest;
        assert_eq!(header(&store, &hash).depth, depth, "@{n}");
        assert_eq!(store.manifest(TxId(n)).unwrap(), tree(n));
        assert_eq!(
            store.blobs().read(&hash).unwrap(),
            tree(n).canonical_bytes()
        );
        assert!(
            store
                .blobs()
                .has_content(&hash, tree(n).canonical_bytes().len() as u64)
        );
    }
    let top = store.record(TxId(200)).unwrap().manifest;
    for (name, entry) in [
        ("dir/file000.txt", Some(file(5200))),
        ("new/0001.txt", Some(file(1001))),
        ("dir/file050.txt", Some(file(50))),
        ("nothing", None),
    ] {
        assert_eq!(store.manifest_entry(&top, &path(name)).unwrap(), entry);
    }
}

#[test]
fn candidates_are_children_of_the_tip_and_a_removal_reads_back() {
    let (_home, store) = fixture();
    let first = store.put_manifest(&base_tree()).unwrap();
    append(&store, first);
    let mut gone = base_tree();
    gone.entries.remove(&path("dir/file007.txt"));
    let a = store.put_manifest(&gone).unwrap();
    let b = store.put_manifest(&tree(3)).unwrap();
    for hash in [a, b] {
        let head = header(&store, &hash);
        assert_eq!((head.depth, head.base), (1, Some(first)));
    }
    assert_eq!(store.read_manifest(&a).unwrap(), gone);
    assert_eq!(
        store.manifest_entry(&a, &path("dir/file007.txt")).unwrap(),
        None
    );
    let (contents, base) = store.blobs().manifest_refs(&b).unwrap().unwrap();
    assert!(contents.contains(&file(1001).hash));
    assert_eq!(base, Some(first));
}

#[test]
fn a_whole_json_manifest_of_an_older_jig_reads_and_is_built_upon() {
    let (home, store) = fixture();
    let old = store.put_bytes(&base_tree().canonical_bytes()).unwrap();
    append(&store, old);
    drop(store);
    let store = Store::open(home.path(), "demo").unwrap();
    assert_eq!(store.manifest(TxId(1)).unwrap(), base_tree());
    let next = store.put_manifest(&tree(2)).unwrap();
    let head = header(&store, &next);
    assert_eq!((head.depth, head.base), (1, Some(old)));
    assert_eq!(store.read_manifest(&next).unwrap(), tree(2));
}

#[test]
fn a_sender_that_comes_back_to_a_tree_goes_on_from_its_own_depth() {
    let (_home, store) = fixture();
    let (first, second) = (tree(1), tree(2));
    let mut third = first.clone();
    third.entries.insert(path("after"), file(1));
    let mut sent: Vec<(Hash, Manifest, u8)> = Vec::new();
    // What a push sends for a history that changes a tree, undoes it and goes on.
    for next in [&first, &second, &first, &third] {
        let base = sent.last().map(|(hash, tree, depth)| crate::ManifestBase {
            hash: *hash,
            tree,
            depth: *depth,
        });
        let record = crate::manifest_record(next, base).unwrap();
        let kept = store
            .put_manifest_record(&record.hash, &record.bytes)
            .unwrap();
        assert_eq!(*kept, *next);
        assert!(usize::from(header(&store, &record.hash).depth) <= sent.len());
        sent.push((record.hash, next.clone(), record.depth));
    }
    assert_eq!(sent[3].2, 3);
    assert_eq!(header(&store, &sent[3].0).depth, 1);
}

fn repack(store: &Store, merge: bool) -> Result<crate::RepackReport, jig_types::JigError> {
    store.sync_blobs().unwrap();
    store.blobs().repack(&RepackOptions {
        grace: Duration::ZERO,
        max_depth: 50,
        is_live: &|_| true,
        hints: &HashMap::new(),
        dry_run: false,
        max_loose_bytes: None,
        keep_loose: &|_| false,
        keep_old_packs: !merge,
        cache_bytes: 1 << 20,
    })
}

/// A history in one pack where what is kept of `victim` is damaged, with a good loose copy of it.
fn damaged_pack(store: &Store, victim: &Hash, kept: &[u8], loose: PathBuf) -> PathBuf {
    let dir = store.root_dir().join("blobs/packs");
    let pack = (fs::read_dir(dir).unwrap().map(|f| f.unwrap().path()))
        .find(|f| f.extension().is_some_and(|e| e == "pack"))
        .unwrap();
    let mut held = fs::read(&pack).unwrap();
    let at = held.windows(kept.len()).position(|w| w == kept).unwrap();
    held[at + kept.len() - 1] ^= 0x55;
    jig_fs::os::set_mode(&pack, 0o644).unwrap();
    // In place: the store that has it open reads the damage.
    fs::write(&pack, held).unwrap();
    let told = store.blobs().verify_packs();
    assert!(
        told.problems.iter().any(|p| p.contains(&victim.to_hex())),
        "{told:?}"
    );
    fs::create_dir_all(loose.parent().unwrap()).unwrap();
    loose
}

/// A loose copy goes only after the one in the pack was read: that of a new pack, and that of a pack
/// that was already there.
#[test]
fn a_loose_copy_stays_while_the_pack_does_not_read_right() {
    for (merge, of_a_file) in [(true, false), (false, false), (true, true), (false, true)] {
        let (_home, store) = fixture();
        let mut line = vec![store.put_manifest(&tree(1)).unwrap()];
        for n in 2..=20 {
            line.push(
                store
                    .put_manifest_after(&line[line.len() - 1], &tree(n))
                    .unwrap(),
            );
        }
        let content: Vec<u8> = (0..4000u32)
            .flat_map(|n| blake3::hash(&n.to_le_bytes()).as_bytes()[..4].to_vec())
            .collect();
        let file = store.put_bytes(&content).unwrap();
        let blobs = store.root_dir().join("blobs");
        let (victim, whole, kept, loose) = if of_a_file {
            (
                file,
                content.clone(),
                content,
                store.blobs().get_path(&file),
            )
        } else {
            let record = store.blobs().manifest_record(&line[9]).unwrap().unwrap();
            let loose = record_path(&blobs, &line[9]);
            (line[9], record.clone(), record, loose)
        };
        repack(&store, true).unwrap();
        assert!(!loose.exists());
        let loose = damaged_pack(&store, &victim, &kept, loose);
        fs::write(&loose, &whole).unwrap();

        // With nothing new to pack, and with something.
        let first = repack(&store, false).unwrap();
        assert!(
            loose.is_file(),
            "merge {merge}, file {of_a_file}: {first:?}"
        );
        store.put_bytes(b"something new").unwrap();
        let done = repack(&store, merge);
        assert_eq!(done.is_err(), merge, "file {of_a_file}: {done:?}");
        assert_eq!(
            fs::read(&loose).unwrap(),
            whole,
            "merge {merge}, file {of_a_file}"
        );
        assert_eq!(store.read_manifest(&line[19]).unwrap(), tree(20));

        // Another copy of something the pack does keep right goes, as always.
        let other = record_path(&blobs, &line[3]);
        fs::create_dir_all(other.parent().unwrap()).unwrap();
        fs::write(
            &other,
            store.blobs().manifest_record(&line[3]).unwrap().unwrap(),
        )
        .unwrap();
        repack(&store, false).unwrap();
        assert!(!other.exists() && loose.is_file());
    }
}

#[test]
fn a_torn_record_is_refused_and_written_again() {
    let (home, store) = fixture();
    let first = store.put_manifest(&base_tree()).unwrap();
    append(&store, first);
    let next = store.put_manifest(&tree(2)).unwrap();
    store.sync_blobs().unwrap();
    let file = record_path(&store.dir().join("blobs"), &next);
    let mut bytes = fs::read(&file).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 0xff;
    fs::remove_file(&file).unwrap();
    fs::write(&file, &bytes).unwrap();
    drop(store);
    // The process died before the record that names it: the trunk opens at the one before.
    let store = Store::open(home.path(), "demo").unwrap();
    assert_eq!(store.tip(), TxId(1));
    assert!(store.read_manifest(&next).is_err());
    assert_eq!(store.put_manifest(&tree(2)).unwrap(), next);
    assert_eq!(store.read_manifest(&next).unwrap(), tree(2));
}

/// The frames of a trunk log, as JSON.
fn frames(log: &[u8]) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    let mut at = 8 + 4;
    while let Some(head) = log.get(at..at + 8) {
        let len = u32::from_le_bytes(head[..4].try_into().unwrap()) as usize;
        let Some(body) = log.get(at + 8..at + 8 + len) else {
            break;
        };
        let Ok(value) = serde_json::from_slice(body) else {
            break;
        };
        out.push(value);
        at += 8 + len;
    }
    out
}

/// Bytes the records of a real project's manifests take, and what reading them costs.
/// `JIG_MEASURE` is a folder with `trunk.log`, `frames` of it, and `blobs/` with loose manifests.
#[test]
#[ignore = "a measurement over the data of a real project"]
fn measure_bytes_per_land() {
    let Some(dir) = std::env::var_os("JIG_MEASURE").map(std::path::PathBuf::from) else {
        return;
    };
    let blobs = dir.join("blobs");
    let load = |hex: &str| -> Option<Manifest> {
        let bytes = fs::read(blobs.join(&hex[..2]).join(&hex[2..])).ok()?;
        Manifest::from_bytes(&bytes).ok()
    };
    let records = frames(&fs::read(dir.join("trunk.log")).unwrap());
    let logged: Vec<(Hash, u64)> = records
        .iter()
        .map(|r| {
            let hash = Hash::from_hex(r["manifest"].as_str().unwrap()).unwrap();
            (hash, r["time_unix_ms"].as_u64().unwrap())
        })
        .collect();
    // The longest run at the end of the log whose manifests are all here.
    let from = logged
        .iter()
        .rposition(|(h, _)| load(&h.to_hex()).is_none())
        .map_or(0, |i| i + 1);
    let run = &logged[from..];
    assert!(run.len() > 1, "no manifests to measure");
    let mut chain: Vec<(Hash, Manifest, u8, Vec<u8>)> = Vec::new();
    let (mut logged_bytes, mut json_bytes) = (0u64, 0u64);
    for (hash, _) in run {
        let tree = load(&hash.to_hex()).unwrap();
        let size = tree.canonical_bytes().len() as u64;
        let base = chain.last().map(|(h, t, d, _)| (*h, t, *d));
        let record = mlist::encode(&tree, size, base).unwrap();
        logged_bytes += record.len() as u64;
        json_bytes += size;
        let depth = mlist::header(&record).unwrap().depth;
        chain.push((*hash, tree, depth, record));
    }
    let lands = run.len() as u64;
    println!(
        "lands {lands}: as JSON {} B each, as records {} B each",
        json_bytes / lands,
        logged_bytes / lands
    );
    // The photos, bases and candidates written meanwhile: each against the tip of its time.
    let in_log: std::collections::HashSet<Hash> = logged.iter().map(|(h, _)| *h).collect();
    let (mut others, mut other_bytes, mut other_json) = (0u64, 0u64, 0u64);
    for shard in fs::read_dir(&blobs).unwrap().flatten() {
        for f in fs::read_dir(shard.path()).unwrap().flatten() {
            let hex = format!(
                "{}{}",
                shard.file_name().to_string_lossy(),
                f.file_name().to_string_lossy()
            );
            let written = f.metadata().unwrap().modified().unwrap();
            let ms = written
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64;
            if ms < run[0].1 || Hash::from_hex(&hex).is_ok_and(|h| in_log.contains(&h)) {
                continue;
            }
            let Some(tree) = load(&hex) else { continue };
            let at = run.partition_point(|(_, t)| *t <= ms).saturating_sub(1);
            let (base, from_tree, depth, _) = &chain[at];
            let size = tree.canonical_bytes().len() as u64;
            let record = mlist::encode(&tree, size, Some((*base, from_tree, *depth))).unwrap();
            others += 1;
            other_bytes += record.len() as u64;
            other_json += size;
        }
    }
    println!(
        "other manifests {others}: as JSON {} B per land, as records {} B per land",
        other_json / lands,
        other_bytes / lands
    );
    println!(
        "total per land: {} B -> {} B",
        (json_bytes + other_json) / lands,
        (logged_bytes + other_bytes) / lands
    );
    // Rebuilding and looking up at the deepest link.
    let Some(top) = chain.iter().rposition(|c| c.2 == FULL_EVERY - 1) else {
        println!("the run is too short for depth {}", FULL_EVERY - 1);
        return;
    };
    let links = &chain[top - usize::from(FULL_EVERY - 1)..=top];
    let mut rebuild = Vec::new();
    let mut lookup = Vec::new();
    let wanted = chain[top].1.entries.keys().next().unwrap().clone();
    for _ in 0..20 {
        let start = Instant::now();
        let mut entries = Default::default();
        for (_, _, _, record) in links {
            mlist::apply(record, &mut entries).unwrap();
        }
        let tree = Manifest::from_entries(entries).unwrap();
        assert_eq!(tree.hash(), chain[top].0);
        rebuild.push(start.elapsed());
        let start = Instant::now();
        for (_, _, _, record) in links.iter().rev() {
            if mlist::find(record, &wanted).unwrap().is_some() {
                break;
            }
        }
        lookup.push(start.elapsed());
    }
    rebuild.sort();
    lookup.sort();
    println!(
        "depth {}: rebuild p50 {:?}, lookup of a path only the whole list names p50 {:?}",
        FULL_EVERY - 1,
        rebuild[10],
        lookup[10]
    );
}

/// Lands entering at once: what each costs in wall time, flush included, and the records written
/// for each (the candidate that enters and three photos beside it, as a busy server keeps them).
#[test]
#[ignore = "a measurement of flushes, read with --nocapture"]
fn measure_concurrent_lands() {
    let (_home, store) = setup();
    let first = store.put_manifest(&base_tree()).unwrap();
    append(&store, first);
    for writers in [1u64, 8] {
        let before = store.blobs().list_records(std::time::Duration::ZERO).len();
        let each = 50u64;
        let start = Instant::now();
        std::thread::scope(|scope| {
            for w in 0..writers {
                let store = &store;
                scope.spawn(move || {
                    for i in 0..each {
                        for k in 0..4 {
                            let n = 10_000 * writers + 1_000 * w + 10 * i + k;
                            let mut next = base_tree();
                            next.insert(path("changed"), file(n));
                            store.put_manifest(&next).unwrap();
                        }
                        store.sync_blobs().unwrap();
                    }
                });
            }
        });
        let lands = writers * each;
        let written = store.blobs().list_records(std::time::Duration::ZERO).len() - before;
        println!(
            "{writers} writers: {:?} per land, {:.1} manifests per land",
            start.elapsed() / u32::try_from(lands).unwrap(),
            written as f64 / lands as f64
        );
    }
}

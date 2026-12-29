//! One path looked up in a manifest answers what the whole tree does, and what it costs.

use std::collections::{BTreeSet, HashMap};
use std::time::{Duration, Instant};

use jig_types::{Change, ChangeOp, Entry, EntryKind, Hash, Manifest, RelPath, TxId};

use super::entry_in_json;
use crate::tests_support::{record_for, setup};
use crate::{RepackOptions, Store, mlist};

fn path(text: &str) -> RelPath {
    RelPath::new(text).unwrap()
}

fn entry(kind: EntryKind, n: u64) -> Entry {
    let dir = kind == EntryKind::Dir;
    Entry {
        mode: (n.is_multiple_of(11) && matches!(kind, EntryKind::File { .. })).then_some(0o600),
        kind,
        hash: match dir {
            true => Hash::of(b""),
            false => Hash::of(&n.to_le_bytes()),
        },
        size: if dir { 0 } else { n % 1000 },
    }
}

fn next(seed: &mut u64, below: u64) -> u64 {
    *seed = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    (*seed >> 33) % below
}

/// Names that look like the JSON around them, folders and files that trade places.
const FOLDERS: [&str; 6] = ["a", "b", "a/b", "entries", "kind", "ñ"];
const NAMES: [&str; 10] = [
    "a",
    "b",
    "kind",
    "entries",
    "file",
    r#"x"kind"#,
    r#"y,"a"#,
    r"z\",
    ":{",
    "é.txt",
];

fn some_path(seed: &mut u64) -> RelPath {
    let name = NAMES[next(seed, 10) as usize];
    match next(seed, 3) {
        0 => path(name),
        _ => path(&format!("{}/{name}", FOLDERS[next(seed, 6) as usize])),
    }
}

fn under(tree: &Manifest, folder: &str) -> Vec<RelPath> {
    let prefix = format!("{folder}/");
    let inside = |p: &&RelPath| p.as_str().starts_with(&prefix);
    tree.entries.keys().filter(inside).cloned().collect()
}

/// Puts `e` at `at`, taking away what would be both a file and a folder.
fn put(tree: &mut Manifest, at: RelPath, e: Entry) {
    for p in under(tree, at.as_str()) {
        if e.kind != EntryKind::Dir {
            tree.entries.remove(&p);
        }
    }
    for (i, _) in at.as_str().match_indices('/') {
        tree.entries.remove(&path(&at.as_str()[..i]));
    }
    tree.entries.insert(at, e);
    tree.prune_dirs();
}

fn mutate(tree: &mut Manifest, seed: &mut u64) {
    for _ in 0..=next(seed, 4) {
        match next(seed, 8) {
            0 => {
                let at = some_path(seed);
                tree.entries.remove(&at);
            }
            1 => {
                // A folder renamed.
                let from = FOLDERS[next(seed, 6) as usize];
                let to = FOLDERS[next(seed, 6) as usize];
                for old in under(tree, from) {
                    if let Some(e) = tree.entries.remove(&old) {
                        let new = path(&format!("{to}{}", &old.as_str()[from.len()..]));
                        put(tree, new, e);
                    }
                }
            }
            n => {
                let kind = match n {
                    2 => EntryKind::Dir,
                    3 => EntryKind::Symlink,
                    4 => EntryKind::File { executable: true },
                    _ => EntryKind::File { executable: false },
                };
                let at = some_path(seed);
                let e = entry(kind, next(seed, 10_000));
                if kind != EntryKind::Dir || under(tree, at.as_str()).is_empty() {
                    put(tree, at, e);
                }
            }
        }
    }
    tree.validate().unwrap();
}

fn every_path() -> BTreeSet<RelPath> {
    let mut out: BTreeSet<RelPath> = NAMES.iter().map(|n| path(n)).collect();
    for folder in FOLDERS {
        out.insert(path(folder));
        out.extend(NAMES.iter().map(|n| path(&format!("{folder}/{n}"))));
    }
    out.insert(path("nothing/at/all"));
    out
}

fn same_answers(store: &Store, hash: &Hash, tree: &Manifest) {
    let bytes = tree.canonical_bytes();
    for at in every_path() {
        let expected = tree.entries.get(&at).copied();
        let at_name = at.as_str();
        assert_eq!(entry_in_json(&bytes, &at).unwrap(), expected, "{at_name}");
        assert_eq!(
            store.manifest_entry(hash, &at).unwrap(),
            expected,
            "{at_name}"
        );
        // Twice: without the tree and with it.
        for _ in 0..2 {
            assert_eq!(
                store.manifest_lookup(hash, &at).unwrap(),
                expected,
                "{at_name}"
            );
            store.forget_manifest(hash);
        }
    }
}

#[test]
fn one_path_answers_as_the_whole_tree_over_chains_of_every_kind_of_change() {
    for (start, whole_json) in [(1u64, false), (2, true), (3, false), (4, true)] {
        let (_home, store) = setup();
        let mut seed = start;
        let mut tree = Manifest::new();
        for _ in 0..25 {
            mutate(&mut tree, &mut seed);
        }
        let mut last = match whole_json {
            true => store.put_bytes(&tree.canonical_bytes()).unwrap(),
            false => store.put_manifest(&tree).unwrap(),
        };
        same_answers(&store, &last, &tree);
        for _ in 0..40 {
            mutate(&mut tree, &mut seed);
            last = store.put_manifest_after(&last, &tree).unwrap();
            same_answers(&store, &last, &tree);
        }
    }
}

#[test]
fn a_tree_over_one_at_hand_is_kept_as_over_one_that_is_read() {
    for (start, whole_json) in [(5u64, false), (6, true), (7, false)] {
        let ((_one, read), (_two, held)) = (setup(), setup());
        let mut seed = start;
        let mut tree = Manifest::new();
        for _ in 0..25 {
            mutate(&mut tree, &mut seed);
        }
        let mut last = tree.hash();
        for store in [&read, &held] {
            match whole_json {
                true => store.put_bytes(&tree.canonical_bytes()).unwrap(),
                false => store.put_manifest(&tree).unwrap(),
            };
        }
        // More than a chain holds: the ones kept whole in between too.
        for step in 0..80 {
            let before = tree.clone();
            mutate(&mut tree, &mut seed);
            let expected = read.put_manifest_after(&last, &tree).unwrap();
            assert_eq!(
                held.put_manifest_over(&last, &before, &tree).unwrap(),
                expected
            );
            assert_eq!(
                held.blobs.manifest_record(&expected).unwrap(),
                read.blobs.manifest_record(&expected).unwrap(),
                "seed {start}, step {step}"
            );
            assert_eq!(held.blobs.tree_on_disk(&expected).unwrap(), tree);
            last = expected;
        }
        // Over a tree this store does not keep, it is kept whole.
        let lost = tree.clone();
        mutate(&mut tree, &mut seed);
        mutate(&mut tree, &mut seed);
        let mut never = lost;
        never.insert(
            path("never-stored"),
            entry(EntryKind::File { executable: false }, 7),
        );
        tree.insert(
            path("over-it"),
            entry(EntryKind::File { executable: false }, 8),
        );
        let hash = (held.put_manifest_over(&never.hash(), &never, &tree)).unwrap();
        assert_eq!(held.blobs.manifest_base(&hash).unwrap(), None);
        assert_eq!(held.blobs.tree_on_disk(&hash).unwrap(), tree);
    }
}

#[test]
fn new_names_are_judged_the_same_with_the_tree_before_at_hand_or_not() {
    const SPELLINGS: [&str; 9] = [
        "src/a.txt",
        "src/A.txt",
        "SRC/a.txt",
        "src/b.txt",
        "Src/c/d",
        "src/C/d",
        "é.txt",
        "e\u{301}.txt",
        "other",
    ];
    let mut seed = 9;
    let (mut refused, mut taken) = (0, 0);
    for _ in 0..300 {
        let (_home, store) = setup();
        let mut some = |tree: &mut Manifest| {
            for name in SPELLINGS {
                if next(&mut seed, 3) == 0 {
                    let file = entry(EntryKind::File { executable: false }, next(&mut seed, 5));
                    tree.insert(path(name), file);
                }
            }
        };
        let mut before = Manifest::new();
        some(&mut before);
        let mut record = record_for(&store, 1);
        record.manifest = store.put_manifest(&before).unwrap();
        store.append_unsynced(&record).unwrap();
        let mut after = before.clone();
        some(&mut after);
        let verdict = |held: bool| {
            store.forget_manifest(&record.manifest);
            if held {
                store.manifest_at(TxId(1)).unwrap();
            }
            let said = store.check_new_names(&after, TxId(1));
            said.map_err(|e| e.message)
        };
        let expected = after.check_new_names(&before).map_err(|e| e.message);
        assert_eq!(verdict(false), expected);
        assert_eq!(verdict(true), expected);
        match expected {
            Ok(()) => taken += 1,
            Err(_) => refused += 1,
        }
    }
    assert!(refused > 20 && taken > 20, "{refused} {taken}");
}

#[test]
fn a_record_that_names_a_path_twice_and_out_of_order_counts_the_last() {
    let file = |n| entry(EntryKind::File { executable: false }, n);
    let change = |p: &str, e| Change {
        path: path(p),
        op: ChangeOp::Add(e),
    };
    let changes = [
        change("z", file(1)),
        change("b", file(2)),
        change("z", file(3)),
    ];
    let mut tree = Manifest::new();
    for i in 0..20 {
        tree.insert(path(&format!("f{i}")), file(i));
    }
    let record = mlist::encode_changes(&tree, 0, Some((Hash([1; 32]), 0)), &changes).unwrap();
    assert_eq!(
        mlist::find(&record, &path("z")).unwrap(),
        Some(Some(file(3)))
    );
    assert_eq!(
        mlist::find(&record, &path("b")).unwrap(),
        Some(Some(file(2)))
    );
    assert_eq!(mlist::find(&record, &path("c")).unwrap(), None);
}

/// 10 000 files and 5 000 changes of three files each.
fn big_history(change: &mut dyn FnMut(u64, &Manifest, &[Change])) -> Manifest {
    let file = |n| entry(EntryKind::File { executable: false }, n);
    let name = |i: u64| {
        path(&format!(
            "crates/crate-{:02}/src/module_{:03}/file_{i:05}.rs",
            i % 40,
            i % 250
        ))
    };
    let mut tree = Manifest::new();
    for i in 0..10_000 {
        tree.insert(name(i), file(i));
    }
    let first = tree.clone();
    change(1, &first, &[]);
    let mut seed = 9;
    for n in 2..=5_000u64 {
        let mut changes: Vec<Change> = (0..3)
            .map(|k| {
                let at = name(next(&mut seed, 10_000));
                let to = file(100_000 + n * 3 + k);
                let from = tree.entries.insert(at.clone(), to).unwrap();
                Change {
                    path: at,
                    op: ChangeOp::Modify { from, to },
                }
            })
            .collect();
        // A path drawn twice keeps its last content.
        changes.reverse();
        changes.sort_by(|a, b| a.path.cmp(&b.path));
        changes.dedup_by(|a, b| a.path == b.path);
        change(n, &tree, &changes);
    }
    first
}

fn median(mut times: Vec<Duration>) -> Duration {
    times.sort();
    times[times.len() / 2]
}

/// The old way (the whole tree) against one path, on the same manifests, nothing parsed before.
fn measure(what: &str, store: &Store, versions: &[Hash], wanted: &[RelPath]) {
    let (mut old, mut new) = (Vec::new(), Vec::new());
    for _pass in 0..3 {
        for (hash, at) in versions.iter().zip(wanted) {
            crate::release_unused(Duration::ZERO);
            let start = Instant::now();
            let tree = store.manifest_shared(hash).unwrap();
            let expected = tree.entries.get(at).copied();
            old.push(start.elapsed());
            drop(tree);
            crate::release_unused(Duration::ZERO);
            let start = Instant::now();
            let found = store.manifest_entry(hash, at).unwrap();
            new.push(start.elapsed());
            assert_eq!(found, expected);
        }
    }
    println!(
        "{what}: whole tree {:?}, one path {:?} (median of {})",
        median(old.clone()),
        median(new),
        old.len()
    );
}

#[test]
#[ignore = "a measure: run with --release --nocapture"]
fn measure_a_path_of_an_old_change() {
    let wanted: Vec<RelPath> = {
        let mut seed = 77;
        (0..40)
            .map(|_| {
                let i = next(&mut seed, 10_000);
                path(&format!(
                    "crates/crate-{:02}/src/module_{:03}/file_{i:05}.rs",
                    i % 40,
                    i % 250
                ))
            })
            .collect()
    };

    let (_home, store) = setup();
    let mut versions = Vec::new();
    let mut chain = None;
    big_history(&mut |n, tree, changes| {
        let hash = match chain.as_mut() {
            None => {
                let hash = store.put_manifest(tree).unwrap();
                chain = Some(store.manifest_chain(Some(&hash), tree).unwrap());
                hash
            }
            Some(chain) => store.put_in_chain(chain, tree, changes).unwrap(),
        };
        if n % 125 == 0 {
            versions.push(hash);
        }
    });
    measure("records", &store, &versions, &wanted);

    // As the history of before manifest records: whole JSON, packed as deltas.
    let (_home, store) = setup();
    let mut versions = Vec::new();
    big_history(&mut |n, tree, _| {
        if n <= 40 {
            versions.push(store.put_bytes(&tree.canonical_bytes()).unwrap());
        }
    });
    store.sync_blobs().unwrap();
    measure("whole JSON, loose", &store, &versions, &wanted);
    let hints: HashMap<Hash, Hash> = versions.windows(2).map(|w| (w[0], w[1])).collect();
    store
        .blobs()
        .repack(&RepackOptions {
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
    measure("whole JSON, packed", &store, &versions, &wanted);
}

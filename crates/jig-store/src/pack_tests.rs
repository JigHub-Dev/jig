use std::collections::HashMap;
use std::time::Duration;

use jig_types::{ErrorCode, Hash};

use crate::{BlobStore, RepackOptions};

fn lcg(seed: &mut u64) -> u8 {
    *seed = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    (*seed >> 33) as u8
}

fn random(n: usize, seed: u64) -> Vec<u8> {
    let mut s = seed;
    (0..n).map(|_| lcg(&mut s)).collect()
}

/// `n` versions of a file, each a small edit of the previous one.
fn versions(n: usize, size: usize) -> Vec<Vec<u8>> {
    let mut cur = random(size, 7);
    let mut out = vec![cur.clone()];
    for i in 1..n {
        let at = (i * 977) % (size - 40);
        cur[at..at + 12].copy_from_slice(format!("edit-{i:06}!").as_bytes());
        if i % 7 == 0 {
            cur.extend_from_slice(format!("line {i}\n").as_bytes());
        }
        out.push(cur.clone());
    }
    out
}

fn opts<'a>(
    hints: &'a HashMap<Hash, Hash>,
    live: &'a (dyn Fn(&Hash) -> bool + Sync),
    max_depth: u8,
) -> RepackOptions<'a> {
    RepackOptions {
        grace: Duration::ZERO,
        max_depth,
        is_live: live,
        hints,
        dry_run: false,
        max_loose_bytes: None,
        keep_old_packs: false,
        cache_bytes: usize::MAX,
    }
}

fn chain_hints(hashes: &[Hash]) -> HashMap<Hash, Hash> {
    hashes.windows(2).map(|w| (w[1], w[0])).collect()
}

fn loose_count(store: &BlobStore) -> usize {
    let mut n = 0;
    for shard in std::fs::read_dir(
        store
            .get_path(&Hash([0; 32]))
            .parent()
            .unwrap()
            .parent()
            .unwrap(),
    )
    .unwrap()
    .flatten()
    {
        if shard.file_name().len() == 2 {
            n += std::fs::read_dir(shard.path()).unwrap().count();
        }
    }
    n
}

#[test]
fn repack_reads_back_identically_and_saves_space() {
    let dir = tempfile::tempdir().unwrap();
    let store = BlobStore::open(dir.path()).unwrap();
    let vs = versions(30, 64 * 1024);
    let hashes: Vec<Hash> = vs.iter().map(|v| store.put_bytes(v).unwrap()).collect();
    let tiny = store.put_bytes(b"tiny").unwrap();
    let unrelated = store.put_bytes(&random(50_000, 99)).unwrap();
    store.sync().unwrap();
    let hints = chain_hints(&hashes);
    let live = |_: &Hash| true;
    let report = store.repack(&opts(&hints, &live, 50)).unwrap();
    assert_eq!(report.loose_packed, 32, "{report:?}");
    assert!(report.deltas >= 29, "{report:?}");
    assert!(report.pack_bytes < 64 * 1024 * 3, "{report:?}");
    assert_eq!(loose_count(&store), 0);
    for (h, v) in hashes.iter().zip(&vs) {
        assert_eq!(&store.read(h).unwrap(), v);
        assert_eq!(&store.read_verified(h).unwrap(), v);
        assert!(store.contains(h) && store.has_content(h, v.len() as u64));
        assert!(!store.has_content(h, v.len() as u64 + 1));
        assert_eq!(store.size_of(h), Some(v.len() as u64));
        assert_eq!(store.read_range(h, 100, 50).unwrap(), v[100..150]);
        assert_eq!(
            store.read_range(h, v.len() as u64 - 5, 50).unwrap(),
            v[v.len() - 5..]
        );
    }
    assert_eq!(store.read(&tiny).unwrap(), b"tiny");
    assert_eq!(store.read(&unrelated).unwrap(), random(50_000, 99));
    // A copy and a readable path give the same bytes.
    let out = dir.path().join("copy");
    store.copy_to(&hashes[10], &out).unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), vs[10]);
    let p = store.readable_path(&hashes[20]).unwrap();
    assert_eq!(std::fs::read(p).unwrap(), vs[20]);
    // Reopening finds the pack; nothing left to do.
    drop(store);
    let store = BlobStore::open(dir.path()).unwrap();
    assert_eq!(store.read(&hashes[29]).unwrap(), vs[29]);
    assert!(
        store
            .repack(&opts(&hints, &live, 50))
            .unwrap()
            .nothing_to_do
    );
    let check = store.verify_packs();
    assert!(check.problems.is_empty(), "{check:?}");
    assert_eq!(check.objects, 32);
    // Storing known content again does not create a loose copy.
    assert_eq!(store.put_bytes(&vs[3]).unwrap(), hashes[3]);
    assert_eq!(loose_count(&store), 0);
}

#[test]
fn chains_are_bounded_and_mixed_loose_and_packed_work() {
    let dir = tempfile::tempdir().unwrap();
    let store = BlobStore::open(dir.path()).unwrap();
    let vs = versions(130, 20_000);
    let hashes: Vec<Hash> = vs.iter().map(|v| store.put_bytes(v).unwrap()).collect();
    store.sync().unwrap();
    let hints = chain_hints(&hashes);
    let live = |_: &Hash| true;
    // First 100 versions go into a pack...
    let first: std::collections::HashSet<Hash> = hashes[..100].iter().copied().collect();
    let live_first = |h: &Hash| first.contains(h);
    let r1 = store.repack(&opts(&hints, &live_first, 50)).unwrap();
    assert_eq!(r1.loose_packed, 100);
    assert!(r1.max_depth_seen <= 50 && r1.max_depth_seen >= 40, "{r1:?}");
    // ...the rest, delta-ed against the packed ones, merge into the same pack.
    let r2 = store.repack(&opts(&hints, &live, 50)).unwrap();
    assert_eq!(r2.loose_packed, 30, "{r2:?}");
    assert_eq!(r2.carried, 100);
    assert!(r2.max_depth_seen <= 50, "{r2:?}");
    assert_eq!(store.pack_stats().packs, 1);
    for (h, v) in hashes.iter().zip(&vs) {
        assert_eq!(&store.read(h).unwrap(), v);
    }
    assert!(store.verify_packs().problems.is_empty());
    // A depth of 3 re-keys the chain more often (a fresh store, same data).
    let dir2 = tempfile::tempdir().unwrap();
    let s2 = BlobStore::open(dir2.path()).unwrap();
    for v in &vs {
        s2.put_bytes(v).unwrap();
    }
    s2.sync().unwrap();
    let r = s2.repack(&opts(&hints, &live, 3)).unwrap();
    assert!(r.max_depth_seen <= 3 && r.fulls >= 130 / 4, "{r:?}");
}

#[test]
fn a_dropped_base_is_kept_while_something_needs_it() {
    let dir = tempfile::tempdir().unwrap();
    let store = BlobStore::open(dir.path()).unwrap();
    let vs = versions(6, 30_000);
    let hashes: Vec<Hash> = vs.iter().map(|v| store.put_bytes(v).unwrap()).collect();
    store.sync().unwrap();
    let hints = chain_hints(&hashes);
    let all = |_: &Hash| true;
    store.repack(&opts(&hints, &all, 50)).unwrap();
    // Only the last version is referenced now; the older ones are bases of its chain.
    let only_last = |h: &Hash| *h == hashes[5];
    let r = store.repack(&opts(&hints, &only_last, 50)).unwrap();
    assert_eq!(r.dropped_unreferenced, 0, "{r:?}");
    assert_eq!(store.read(&hashes[5]).unwrap(), vs[5]);
    // Dropping a whole unreferenced blob that nothing needs.
    let extra = store.put_bytes(&random(10_000, 5)).unwrap();
    store.sync().unwrap();
    let r = store.repack(&opts(&hints, &all, 50)).unwrap();
    assert_eq!(r.loose_packed, 1);
    let live_no_extra = |h: &Hash| *h != extra;
    let r = store.repack(&opts(&hints, &live_no_extra, 50)).unwrap();
    assert_eq!(r.dropped_unreferenced, 1, "{r:?}");
    assert!(!store.contains(&extra));
    assert_eq!(store.read(&extra).unwrap_err().code, ErrorCode::NotFound);
    assert_eq!(store.read(&hashes[5]).unwrap(), vs[5]);
}

#[test]
fn a_crash_at_any_step_leaves_the_store_readable() {
    let dir = tempfile::tempdir().unwrap();
    let store = BlobStore::open(dir.path()).unwrap();
    let vs = versions(10, 30_000);
    let hashes: Vec<Hash> = vs.iter().map(|v| store.put_bytes(v).unwrap()).collect();
    store.sync().unwrap();
    // Remember the loose files to put them back later.
    let saved: Vec<(std::path::PathBuf, Vec<u8>)> = hashes
        .iter()
        .map(|h| (store.get_path(h), std::fs::read(store.get_path(h)).unwrap()))
        .collect();
    let hints = chain_hints(&hashes);
    let live = |_: &Hash| true;
    store.repack(&opts(&hints, &live, 50)).unwrap();
    let packs = dir.path().join("packs");
    let name = std::fs::read_dir(&packs)
        .unwrap()
        .flatten()
        .find_map(|e| {
            e.file_name()
                .to_str()?
                .strip_suffix(".idx")
                .map(String::from)
        })
        .unwrap();
    drop(store);

    // Crash before publishing: a half-written temporary pack and a pack without an index.
    std::fs::write(packs.join("123-0.pack.tmp"), b"JIGPACK1 half").unwrap();
    std::fs::write(packs.join("deadbeefdeadbeef.pack"), b"JIGPACK1 no index").unwrap();
    let store = BlobStore::open(dir.path()).unwrap();
    store.reset_tmp().unwrap();
    assert!(!packs.join("123-0.pack.tmp").exists());
    assert!(!packs.join("deadbeefdeadbeef.pack").exists());
    for (h, v) in hashes.iter().zip(&vs) {
        assert_eq!(&store.read(h).unwrap(), v);
    }

    // Crash after the index was published but before the loose blobs were deleted.
    for (path, bytes) in &saved {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }
    for (h, v) in hashes.iter().zip(&vs) {
        assert_eq!(&store.read(h).unwrap(), v);
    }
    let r = store.repack(&opts(&hints, &live, 50)).unwrap();
    assert_eq!(r.loose_removed, 10, "{r:?}");
    assert_eq!(loose_count(&store), 0);
    for (h, v) in hashes.iter().zip(&vs) {
        assert_eq!(&store.read(h).unwrap(), v);
    }

    // Crash with the old pack still there next to a new one: both are loaded, the next repack merges.
    let extra = store.put_bytes(&random(9_000, 11)).unwrap();
    store.sync().unwrap();
    let old_idx = std::fs::read(packs.join(format!("{name}.idx"))).unwrap();
    let old_pack = std::fs::read(packs.join(format!("{name}.pack"))).unwrap();
    store.repack(&opts(&hints, &live, 50)).unwrap();
    drop(store);
    std::fs::write(packs.join(format!("{name}.pack")), &old_pack).unwrap();
    std::fs::write(packs.join(format!("{name}.idx")), &old_idx).unwrap();
    let store = BlobStore::open(dir.path()).unwrap();
    assert_eq!(store.pack_stats().packs, 2);
    assert_eq!(store.read(&extra).unwrap(), random(9_000, 11));
    assert_eq!(store.read(&hashes[9]).unwrap(), vs[9]);
    let r = store.repack(&opts(&hints, &live, 50)).unwrap();
    // The merged pack is byte-identical to the newer one, which therefore stays.
    assert_eq!(r.old_packs_removed, 1, "{r:?}");
    assert_eq!(store.pack_stats().packs, 1);
    assert!(store.verify_packs().problems.is_empty());
}

#[test]
fn damage_is_detected_never_returned() {
    let dir = tempfile::tempdir().unwrap();
    let store = BlobStore::open(dir.path()).unwrap();
    let vs = versions(8, 30_000);
    let hashes: Vec<Hash> = vs.iter().map(|v| store.put_bytes(v).unwrap()).collect();
    store.sync().unwrap();
    let hints = chain_hints(&hashes);
    let live = |_: &Hash| true;
    store.repack(&opts(&hints, &live, 50)).unwrap();
    let packs = dir.path().join("packs");
    let pack = std::fs::read_dir(&packs)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|e| e == "pack"))
        .unwrap();
    drop(store);
    // Flip one byte inside the first (whole) record.
    let mut bytes = std::fs::read(&pack).unwrap();
    bytes[100] ^= 0x55;
    let mut perm = std::fs::metadata(&pack).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perm, 0o644);
    std::fs::set_permissions(&pack, perm).unwrap();
    std::fs::write(&pack, &bytes).unwrap();
    let store = BlobStore::open(dir.path()).unwrap();
    let mut bad = 0;
    for h in &hashes {
        match store.read(h) {
            Ok(v) => assert_eq!(Hash::of(&v), *h),
            Err(e) => {
                assert_eq!(e.code, ErrorCode::Corrupt, "{e:?}");
                bad += 1;
            }
        }
    }
    assert!(bad >= 1);
    let check = store.verify_packs();
    assert!(!check.problems.is_empty(), "{check:?}");

    // A damaged index disables the pack and says so.
    drop(store);
    let idx = pack.with_extension("idx");
    let mut ib = std::fs::read(&idx).unwrap();
    let n = ib.len();
    ib[n / 2] ^= 1;
    let mut perm = std::fs::metadata(&idx).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perm, 0o644);
    std::fs::set_permissions(&idx, perm).unwrap();
    std::fs::write(&idx, ib).unwrap();
    let store = BlobStore::open(dir.path()).unwrap();
    assert_eq!(store.pack_problems().len(), 1);
    assert_eq!(
        store.read(&hashes[0]).unwrap_err().code,
        ErrorCode::NotFound
    );
}

#[test]
fn unreferenced_loose_blobs_and_young_ones_stay_out() {
    let dir = tempfile::tempdir().unwrap();
    let store = BlobStore::open(dir.path()).unwrap();
    let a = store.put_bytes(&random(5_000, 1)).unwrap();
    let b = store.put_bytes(&random(5_000, 2)).unwrap();
    store.sync().unwrap();
    let hints = HashMap::new();
    let only_a = |h: &Hash| *h == a;
    let r = store.repack(&opts(&hints, &only_a, 50)).unwrap();
    assert_eq!(r.loose_packed, 1);
    assert!(store.get_path(&b).exists(), "unreferenced stays loose");
    // Nothing is old enough with a long grace.
    let c = store.put_bytes(&random(5_000, 3)).unwrap();
    let all = |_: &Hash| true;
    let mut o = opts(&hints, &all, 50);
    o.grace = Duration::from_secs(3600);
    assert!(store.repack(&o).unwrap().nothing_to_do);
    assert!(store.get_path(&c).exists());
}

#[test]
fn a_project_with_packs_is_marked_version_2_and_still_opens() {
    let home = tempfile::tempdir().unwrap();
    let store = crate::Store::create(home.path(), "p").unwrap();
    let a = store.put_bytes(&random(4_000, 1)).unwrap();
    store.sync_blobs().unwrap();
    store.mark_packs_allowed().unwrap();
    store.mark_packs_allowed().unwrap();
    let hints = HashMap::new();
    let live = |_: &Hash| true;
    store.blobs().repack(&opts(&hints, &live, 50)).unwrap();
    drop(store);
    let info: crate::ProjectInfo = serde_json::from_slice(
        &std::fs::read(crate::project_dir(home.path(), "p").join("project.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(info.format_version, crate::FORMAT_VERSION_PACKS);
    let again = crate::Store::open(home.path(), "p").unwrap();
    assert_eq!(again.read(&a).unwrap(), random(4_000, 1));
}

#[test]
fn a_batched_repack_keeps_the_old_packs_and_takes_the_oldest_first() {
    let dir = tempfile::tempdir().unwrap();
    let store = BlobStore::open(dir.path()).unwrap();
    let first: Vec<Hash> = (0..4u8)
        .map(|i| store.put_bytes(&vec![i; 4000]).unwrap())
        .collect();
    let live = |_: &Hash| true;
    let hints = HashMap::new();
    let mut o = RepackOptions {
        grace: std::time::Duration::ZERO,
        max_depth: 50,
        is_live: &live,
        hints: &hints,
        dry_run: false,
        max_loose_bytes: Some(8000),
        keep_old_packs: true,
        cache_bytes: 1 << 20,
    };
    assert_eq!(store.usage().loose_count, 4);
    let one = store.repack(&o).unwrap();
    assert_eq!((one.loose_packed, one.loose_deferred), (2, 2), "{one:?}");
    let after_one = store.usage();
    assert_eq!((after_one.loose_count, after_one.packs), (2, 1));
    // The usage counters follow a write without another walk.
    store.put_bytes(b"one more").unwrap();
    assert_eq!(store.usage().loose_count, 3);
    o.max_loose_bytes = None;
    store.repack(&o).unwrap();
    let after = store.usage();
    assert_eq!(
        (after.loose_count, after.packs, after.loose_bytes),
        (0, 2, 0)
    );
    for h in first {
        assert_eq!(store.read(&h).unwrap().len(), 4000);
    }
}

#[test]
fn a_prepared_repack_removes_nothing_until_it_is_swapped_in() {
    let dir = tempfile::tempdir().unwrap();
    let store = BlobStore::open(dir.path()).unwrap();
    let hash = store.put_bytes(&[7; 4000]).unwrap();
    let live = |_: &Hash| true;
    let hints = HashMap::new();
    let o = RepackOptions {
        grace: std::time::Duration::ZERO,
        max_depth: 50,
        is_live: &live,
        hints: &hints,
        dry_run: false,
        max_loose_bytes: None,
        keep_old_packs: false,
        cache_bytes: 1 << 20,
    };
    store.start_barrier();
    let mut prepared = store.repack_prepare(&o).unwrap();
    assert!(store.get_path(&hash).is_file());
    assert!(!store.barrier_holds(&hash));
    assert!(store.has_content(&hash, 4000));
    assert!(store.barrier_holds(&hash));
    store.repack_swap(&mut prepared, false).unwrap();
    assert!(store.repack_remove(&mut prepared, 1).unwrap());
    store.stop_barrier();
    assert!(!store.get_path(&hash).is_file());
    assert_eq!(store.read(&hash).unwrap(), [7; 4000]);
}

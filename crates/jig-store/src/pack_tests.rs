use std::collections::HashMap;
use std::time::Duration;

use jig_types::{ErrorCode, Hash};

use crate::pack::{Entry, GOING, PACK_MAGIC, PACK_MAGIC_V1, STEPS, encode_idx};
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
        keep_loose: &|_| false,
        keep_old_packs: false,
        cache_bytes: usize::MAX,
        pause: &|| {},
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
fn a_copy_just_handed_out_is_never_deleted_and_the_old_ones_go_past_the_ceiling() {
    let dir = tempfile::tempdir().unwrap();
    let store = BlobStore::open(dir.path()).unwrap();
    let vs = versions(4, 64 * 1024);
    let hashes: Vec<Hash> = vs.iter().map(|v| store.put_bytes(v).unwrap()).collect();
    store.sync().unwrap();
    let hints = chain_hints(&hashes);
    store.repack(&opts(&hints, &|_| true, 50)).unwrap();
    store.set_copies_limit(1, Duration::from_secs(3600));
    let first = store.readable_path(&hashes[0]).unwrap();
    let second = store.readable_path(&hashes[1]).unwrap();
    assert!(
        first.exists() && second.exists(),
        "a fresh copy was deleted"
    );
    store.set_copies_limit(1, Duration::ZERO);
    let third = store.readable_path(&hashes[2]).unwrap();
    assert!(
        !first.exists() && !second.exists(),
        "the ceiling was not held"
    );
    assert_eq!(std::fs::read(third).unwrap(), vs[2]);
}

#[test]
fn copies_of_a_burst_are_trimmed_once_their_time_passes_with_nothing_more_written() {
    let dir = tempfile::tempdir().unwrap();
    let store = BlobStore::open(dir.path()).unwrap();
    let vs = versions(8, 64 * 1024);
    let hashes: Vec<Hash> = vs.iter().map(|v| store.put_bytes(v).unwrap()).collect();
    store.sync().unwrap();
    let hints = chain_hints(&hashes);
    store.repack(&opts(&hints, &|_| true, 50)).unwrap();
    let ceiling = 2 * 64 * 1024;
    let kept = Duration::from_secs(2);
    store.set_copies_limit(ceiling, kept);
    let copies: Vec<_> = (hashes.iter())
        .map(|h| store.readable_path(h).unwrap())
        .collect();
    let held = || -> u64 {
        (copies.iter())
            .filter_map(|p| std::fs::metadata(p).ok())
            .map(|m| m.len())
            .sum()
    };
    let burst = held();
    assert!(burst > ceiling, "{burst}");
    crate::release_unused(Duration::from_secs(3600));
    assert_eq!(held(), burst, "a young copy was deleted");
    std::thread::sleep(kept);
    crate::release_unused(Duration::from_secs(3600));
    assert!(held() <= ceiling, "{} over {ceiling}", held());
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
    // Where the disk shares blocks, `copy_to` above left a loose copy, which this removes.
    let again = store.repack(&opts(&hints, &live, 50)).unwrap();
    assert_eq!(again.loose_packed, 0, "{again:?}");
    assert!(again.nothing_to_do || again.loose_removed == 1, "{again:?}");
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
    jig_fs::os::set_mode(&pack, 0o644).unwrap();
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
    jig_fs::os::set_mode(&idx, 0o644).unwrap();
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
    assert_eq!(info.format_version, crate::FORMAT_VERSION_ZSTD);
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
        keep_loose: &|_| false,
        keep_old_packs: true,
        cache_bytes: 1 << 20,
        pause: &|| {},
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
        keep_loose: &|_| false,
        keep_old_packs: false,
        cache_bytes: 1 << 20,
        pause: &|| {},
    };
    store.start_barrier();
    let mut prepared = store.repack_prepare(&o).unwrap();
    assert!(store.get_path(&hash).is_file());
    assert!(!store.barrier_holds(&hash));
    assert!(store.has_content(&hash, 4000));
    assert!(store.barrier_holds(&hash));
    store.repack_swap(&mut prepared, false).unwrap();
    assert!(store.repack_remove(&mut prepared, 1));
    store.repack_retire(&mut prepared);
    store.stop_barrier();
    assert!(!store.get_path(&hash).is_file());
    assert_eq!(store.read(&hash).unwrap(), [7; 4000]);
}

/// The copies a pack made redundant go while others read: whoever saw one and finds it gone has the
/// pack. It is taken away right between the look and the copy, twice where a cache is written.
#[test]
fn a_loose_copy_taken_away_while_it_is_copied_is_read_from_its_pack() {
    let dir = tempfile::tempdir().unwrap();
    let store = BlobStore::open(dir.path()).unwrap();
    let hints = HashMap::new();
    let live = |_: &Hash| true;
    for (n, stamped) in [(1, true), (2, false)] {
        let content = random(5000, n);
        let hash = store.put_bytes(&content).unwrap();
        let mut prepared = store.repack_prepare(&opts(&hints, &live, 50)).unwrap();
        store.repack_swap(&mut prepared, true).unwrap();
        let loose = store.get_path(&hash);
        GOING.lock().unwrap().extend([loose.clone(), loose.clone()]);
        let dest = dir.path().join(format!("copy-{n}"));
        let done = match stamped {
            true => store.copy_to(&hash, &dest),
            false => store.copy_content_to(&hash, &dest),
        };
        done.unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), content);
        let left = |p: &std::path::PathBuf| *p == loose;
        assert!(GOING.lock().unwrap().iter().filter(|p| left(p)).count() < 2);
        GOING.lock().unwrap().retain(|p| !left(p));
        store.repack_remove(&mut prepared, 9);
    }
}

/// A look that had the old packs at hand and found the loose file gone is made again.
#[test]
fn a_look_that_began_before_the_swap_finds_what_went_to_the_new_pack() {
    let dir = tempfile::tempdir().unwrap();
    let store = BlobStore::open(dir.path()).unwrap();
    let hash = store.put_bytes(&[7; 4000]).unwrap();
    let hints = HashMap::new();
    let live = |_: &Hash| true;
    let prepared = store.repack_prepare(&opts(&hints, &live, 50)).unwrap();
    let prepared = std::cell::RefCell::new(Some(prepared));
    let found = store.with_packs(|set| {
        if let Some(mut p) = prepared.borrow_mut().take() {
            store.repack_swap(&mut p, false)?;
            assert!(store.repack_remove(&mut p, 9));
        }
        match std::fs::read(store.get_path(&hash)) {
            Ok(bytes) => Ok(Some(bytes.len() as u64)),
            Err(_) => Ok(set.find(&hash)?.map(|(_, e)| e.size)),
        }
    });
    assert_eq!(found.unwrap(), Some(4000));
}

/// A power cut at any moment finds each content loose or in a pack that is on the disk.
#[test]
fn a_loose_copy_goes_only_when_its_pack_and_the_index_are_on_the_disk() {
    let dir = tempfile::tempdir().unwrap();
    let store = BlobStore::open(dir.path()).unwrap();
    store.put_bytes(&[7; 4000]).unwrap();
    let hints = HashMap::new();
    let live = |_: &Hash| true;
    STEPS.take();
    store.repack(&opts(&hints, &live, 50)).unwrap();
    assert_eq!(STEPS.take(), ["pack", "name", "index", "copy removed"]);
}

/// The pack left the ones in use, damaged or dropped, before the copies went: they are the good ones.
#[test]
fn a_loose_copy_no_pack_in_use_has_is_not_removed() {
    let dir = tempfile::tempdir().unwrap();
    let store = BlobStore::open(dir.path()).unwrap();
    let hash = store.put_bytes(&[7; 4000]).unwrap();
    let hints = HashMap::new();
    let live = |_: &Hash| true;
    let mut prepared = store.repack_prepare(&opts(&hints, &live, 50)).unwrap();
    let name = prepared.report.pack.clone();
    store.repack_swap(&mut prepared, false).unwrap();
    store.drop_pack(&name).unwrap();
    assert!(store.repack_remove(&mut prepared, 9));
    assert_eq!(prepared.report.loose_removed, 0);
    assert_eq!(store.read(&hash).unwrap(), [7; 4000]);
}

/// Text that zstd shrinks a lot and that no other `seed` shares much with.
fn text(n: usize, seed: u64) -> Vec<u8> {
    (0..)
        .flat_map(|i| format!("fn item_{seed}_{i}() -> u64 {{ {seed} + {i} }}\n").into_bytes())
        .take(n)
        .collect()
}

/// A record written by hand: what it claims to be and the payload as it goes to disk.
struct Raw {
    hash: Hash,
    kind: u8,
    size: u64,
    depth: u8,
    base: Hash,
    payload: Vec<u8>,
}

impl Raw {
    fn full(content: &[u8]) -> Raw {
        Raw {
            hash: Hash::of(content),
            kind: 0,
            size: content.len() as u64,
            depth: 0,
            base: Hash([0; 32]),
            payload: content.to_vec(),
        }
    }
}

/// Writes a pack and its index into `dir/packs`, exactly as `records` say.
fn hand_pack(dir: &std::path::Path, magic: &[u8; 8], records: &[Raw]) {
    let mut pack = magic.to_vec();
    let mut entries = Vec::new();
    for r in records {
        let offset = pack.len() as u64;
        pack.push(r.kind);
        pack.extend_from_slice(&r.size.to_le_bytes());
        pack.extend_from_slice(&(r.payload.len() as u64).to_le_bytes());
        if r.depth > 0 {
            pack.extend_from_slice(&r.base.0);
        }
        pack.extend_from_slice(&r.payload);
        entries.push((
            r.hash,
            Entry {
                offset,
                size: r.size,
                stored: r.payload.len() as u64,
                mtime_ns: 1,
                depth: r.depth,
                base: r.base,
            },
        ));
    }
    let hash = Hash::of(&pack);
    let packs = dir.join("packs");
    std::fs::create_dir_all(&packs).unwrap();
    let name = &hash.to_hex()[..16];
    std::fs::write(packs.join(format!("{name}.pack")), &pack).unwrap();
    let idx = encode_idx(pack.len() as u64, &hash, &entries);
    std::fs::write(packs.join(format!("{name}.idx")), idx).unwrap();
}

fn assert_reads(store: &BlobStore, contents: &[Vec<u8>]) {
    for v in contents {
        let h = Hash::of(v);
        assert_eq!(&store.read(&h).unwrap(), v);
        let mid = v.len() / 2;
        for off in [0, mid, v.len() - 11] {
            let end = (off + 4_000).min(v.len());
            assert_eq!(
                store.read_range(&h, off as u64, 4_000).unwrap(),
                v[off..end]
            );
        }
    }
}

#[test]
fn whole_records_and_deltas_are_compressed_and_read_back() {
    let dir = tempfile::tempdir().unwrap();
    let store = BlobStore::open(dir.path()).unwrap();
    let first = text(200_000, 1);
    let mut second = first.clone();
    // A change large and regular enough that the delta itself compresses.
    second.splice(50_000..50_000, text(20_000, 2));
    let contents = vec![first, second];
    let hashes: Vec<Hash> = contents
        .iter()
        .map(|v| store.put_bytes(v).unwrap())
        .collect();
    store.sync().unwrap();
    let live = |_: &Hash| true;
    let r = store
        .repack(&opts(&chain_hints(&hashes), &live, 50))
        .unwrap();
    assert_eq!((r.fulls, r.deltas), (1, 1), "{r:?}");
    assert!(r.pack_bytes < r.content_bytes / 4, "{r:?}");
    let stored: u64 = store.packed_stored().iter().map(|(_, n)| n).sum();
    assert!(stored < 60_000, "{stored}");
    assert_eq!(store.pack_stats().content_bytes, r.content_bytes);
    assert_reads(&store, &contents);
    assert!(store.verify_packs().problems.is_empty());
}

#[test]
fn what_does_not_shrink_stays_raw() {
    let dir = tempfile::tempdir().unwrap();
    let store = BlobStore::open(dir.path()).unwrap();
    // Random (small and past the probe) and tiny.
    let contents = [random(5_000, 1), random(300_000, 2), vec![b'a'; 100]];
    for v in &contents {
        store.put_bytes(v).unwrap();
    }
    store.sync().unwrap();
    let live = |_: &Hash| true;
    let hints = HashMap::new();
    store.repack(&opts(&hints, &live, 50)).unwrap();
    for (h, stored) in store.packed_stored() {
        assert_eq!(stored, store.size_of(&h).unwrap());
    }
}

#[test]
fn an_old_pack_is_read_and_a_merge_compresses_it_even_after_a_crash() {
    let dir = tempfile::tempdir().unwrap();
    let first = text(60_000, 1);
    let mut second = first.clone();
    second[30_000..30_005].copy_from_slice(b"EDIT!");
    let delta = crate::delta::encode(&first, &second, second.len() / 2).unwrap();
    let records = [
        Raw::full(&first),
        Raw {
            kind: 1,
            depth: 1,
            base: Hash::of(&first),
            payload: delta,
            hash: Hash::of(&second),
            size: second.len() as u64,
        },
    ];
    hand_pack(dir.path(), PACK_MAGIC_V1, &records);
    let contents = [first, second];
    let store = BlobStore::open(dir.path()).unwrap();
    assert_reads(&store, &contents);
    let before = store.pack_stats().pack_bytes;

    let live = |_: &Hash| true;
    let hints = HashMap::new();
    let o = opts(&hints, &live, 50);
    // Stopped after the new pack is published and before the old one goes.
    store.repack_prepare(&o).unwrap();
    drop(store);
    let store = BlobStore::open(dir.path()).unwrap();
    assert_eq!(store.pack_stats().packs, 2);
    assert_reads(&store, &contents);
    store.repack(&o).unwrap();
    assert_eq!(store.pack_stats().packs, 1);
    assert!(store.pack_stats().pack_bytes < before / 4);
    assert_reads(&store, &contents);
    assert!(store.verify_packs().problems.is_empty());
    assert!(store.repack(&o).unwrap().nothing_to_do);
}

#[test]
fn a_record_that_would_inflate_past_its_size_is_corrupt() {
    let zstd = |bytes: &[u8]| zstd::bulk::compress(bytes, 3).unwrap();
    let base = text(4_000, 1);
    let zeros = vec![0u8; 8 << 20];
    let lying = |name: &[u8], kind, size, depth, payload| Raw {
        hash: Hash::of(name),
        kind,
        size,
        depth,
        base: if depth > 0 {
            Hash::of(&base)
        } else {
            Hash([0; 32])
        },
        payload,
    };
    let mut huge_target = Vec::new();
    // base_len 4000, target_len 2^35.
    huge_target.extend_from_slice(&[0xa0, 0x1f, 0x80, 0x80, 0x80, 0x80, 0x80, 0x01]);
    let records = [
        Raw::full(&base),
        lying(b"bomb", 2, 1_000, 0, zstd(&zeros)),
        lying(b"short", 2, 1_000, 0, zstd(&zeros[..999])),
        lying(b"announces", 2, 1 << 40, 0, zstd(&zeros)),
        lying(b"garbage", 2, 1_000, 0, random(200, 3)),
        lying(b"unknown bit", 0x80, 200, 0, random(200, 4)),
        lying(b"big delta", 3, 1_000, 1, zstd(&zeros[..501])),
        lying(b"huge target", 1, 1_000, 1, huge_target),
    ];
    let dir = tempfile::tempdir().unwrap();
    hand_pack(dir.path(), PACK_MAGIC, &records);
    let store = BlobStore::open(dir.path()).unwrap();
    assert_eq!(store.read(&Hash::of(&base)).unwrap(), base);
    for r in &records[1..] {
        assert_eq!(store.read(&r.hash).unwrap_err().code, ErrorCode::Corrupt);
    }

    // The old format has no compressed records.
    let dir = tempfile::tempdir().unwrap();
    let records = [lying(b"old", 2, 4_000, 0, zstd(&base))];
    hand_pack(dir.path(), PACK_MAGIC_V1, &records);
    let store = BlobStore::open(dir.path()).unwrap();
    let e = store.read(&records[0].hash).unwrap_err();
    assert_eq!(e.code, ErrorCode::Corrupt);
}

#[test]
fn a_record_built_alone_rebuilds_and_matches_what_a_pack_holds() {
    let first = text(60_000, 1);
    let mut second = first.clone();
    second[30_000..30_005].copy_from_slice(b"EDIT!");
    let mut encoder = crate::RecordEncoder::new().unwrap();
    let whole = encoder.encode(&first, None).unwrap();
    let base = Hash::of(&first);
    let delta = encoder.encode(&second, Some((base, &first))).unwrap();
    assert!(whole.zstd && whole.base.is_none());
    assert_eq!(delta.base, Some(base));
    assert_eq!(whole.rebuild(None).unwrap(), first);
    assert_eq!(delta.rebuild(Some(&first)).unwrap(), second);
    assert!(delta.rebuild(None).is_err());
    let lying = crate::Record {
        size: 10,
        ..whole.clone()
    };
    assert_eq!(lying.rebuild(None).unwrap_err().code, ErrorCode::Corrupt);

    let dir = tempfile::tempdir().unwrap();
    let store = BlobStore::open(dir.path()).unwrap();
    store.put_bytes(&first).unwrap();
    store.sync().unwrap();
    let live = |_: &Hash| true;
    let hints = HashMap::new();
    store.repack(&opts(&hints, &live, 50)).unwrap();
    assert_eq!(store.packed_stored(), [(base, whole.payload.len() as u64)]);
}

#[test]
fn a_series_keeps_client_records_and_a_tiny_one_leaves_no_pack() {
    let dir = tempfile::tempdir().unwrap();
    let store = BlobStore::open(dir.path()).unwrap();
    let mut encoder = crate::RecordEncoder::new().unwrap();
    for n in 0..200 {
        let content = text(2_000, n);
        let record = encoder.encode(&content, None).unwrap();
        let mut series = store.series().unwrap();
        series
            .add_record(Hash::of(&content), record, content.clone())
            .unwrap();
        series.publish().unwrap();
        assert_eq!(store.read(&Hash::of(&content)).unwrap(), content);
    }
    assert_eq!(store.pack_stats().packs, 0);

    let versions: Vec<Vec<u8>> = (0..70).map(|n| text(20_000 + n * 50, 7)).collect();
    let mut series = store.series().unwrap();
    for (i, v) in versions.iter().enumerate() {
        let base = i.checked_sub(1).map(|p| &versions[p]);
        let record = encoder
            .encode(v, base.map(|b| (Hash::of(b), b.as_slice())))
            .unwrap();
        series.add_record(Hash::of(v), record, v.clone()).unwrap();
    }
    series.publish().unwrap();
    assert_eq!(store.pack_stats().packs, 1);
    assert_reads(&store, &versions);
    assert!(store.verify_packs().problems.is_empty());
}

#[test]
fn a_series_packs_what_is_loose_and_removes_the_loose_copy() {
    let dir = tempfile::tempdir().unwrap();
    let store = BlobStore::open(dir.path()).unwrap();
    let mut encoder = crate::RecordEncoder::new().unwrap();
    let contents: Vec<Vec<u8>> = (0..70).map(|n| text(2_000, n)).collect();
    let mut series = store.series().unwrap();
    for v in &contents {
        let hash = store.put_bytes(v).unwrap();
        let record = encoder.encode(v, None).unwrap();
        series.add_record(hash, record, v.clone()).unwrap();
    }
    series.publish().unwrap();
    assert_eq!(loose_count(&store), 0);
    assert_eq!(store.pack_stats().objects, 70);
    for v in &contents {
        assert_eq!(&store.read(&Hash::of(v)).unwrap(), v);
    }
}

#[test]
fn a_new_pack_cut_before_its_index_does_not_count_and_is_written_again() {
    let dir = tempfile::tempdir().unwrap();
    let store = BlobStore::open(dir.path()).unwrap();
    let contents: Vec<Vec<u8>> = (0..70).map(|n| text(2_000, n)).collect();
    let fill = |store: &BlobStore| {
        let mut series = store.series().unwrap();
        // The same content twice is one record.
        for v in contents.iter().chain(&contents[..1]) {
            series.add_new(Hash::of(v), v).unwrap();
        }
        series.publish_new().unwrap();
    };
    fill(&store);
    assert_eq!(store.pack_stats().objects, 70);
    assert_reads(&store, &contents);
    // The cut: the pack has its name, its index never got written.
    for entry in std::fs::read_dir(store.packs_dir()).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "idx") {
            std::fs::remove_file(path).unwrap();
        }
    }
    let again = BlobStore::open(dir.path()).unwrap();
    again.reset_tmp().unwrap();
    assert!(!again.contains(&Hash::of(&contents[1])));
    assert_eq!(std::fs::read_dir(again.packs_dir()).unwrap().count(), 0);
    fill(&again);
    assert_reads(&again, &contents);
}

#[test]
fn a_record_whose_frame_asks_for_a_large_window_is_refused() {
    // A header declaring a window of 2^27 and one raw last block of 4 bytes.
    let wide = [
        0x28, 0xb5, 0x2f, 0xfd, 0x00, 0x88, 0x21, 0x00, 0x00, b'a', b'b', b'c', b'd',
    ];
    let record = |payload: &[u8]| crate::Record {
        base: None,
        size: 4,
        zstd: true,
        payload: payload.to_vec(),
    };
    assert_eq!(
        record(&wide).rebuild(None).unwrap_err().code,
        ErrorCode::Corrupt
    );
    let mut narrow = wide;
    narrow[5] = 0x80; // 2^26
    assert_eq!(record(&narrow).rebuild(None).unwrap(), b"abcd");
    let twice = [narrow, narrow].concat();
    assert!(record(&twice).rebuild(None).is_err());
}

/// A content in several packs is read from the last one, found or walked, and counted once.
#[test]
fn a_content_in_two_packs_is_the_last_ones() {
    let dir = tempfile::tempdir().unwrap();
    let store = BlobStore::open(dir.path()).unwrap();
    let packs = dir.path().join("packs");
    let files = versions(20, 4000);
    let hashes: Vec<Hash> = files
        .iter()
        .map(|f| store.put_bytes(f).expect("put"))
        .collect();
    store.sync().unwrap();
    let hints = chain_hints(&hashes);
    store.repack(&opts(&hints, &|_| true, 50)).unwrap();
    let name = |ext: &str| {
        std::fs::read_dir(&packs)
            .expect("packs")
            .flatten()
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|x| x == ext))
            .expect("one file")
    };
    let (pack, idx) = (name("pack"), name("idx"));
    for ext in ["pack", "idx"] {
        let from = if ext == "pack" { &pack } else { &idx };
        std::fs::copy(from, packs.join(format!("ffffffffffffffff.{ext}"))).expect("copy");
    }
    let set = crate::pack::PackSet::load(&packs, None);
    assert!(set.problems.is_empty(), "{:?}", set.problems);
    for h in &hashes {
        assert_eq!(set.find(h).expect("read").expect("present").0, 1);
    }
    let walked: Vec<(Hash, usize)> = set
        .walk()
        .map(|r| r.map(|(h, pi, _)| (h, pi)).expect("read"))
        .collect();
    let mut want: Vec<(Hash, usize)> = hashes.iter().map(|h| (*h, 1)).collect();
    want.sort();
    assert_eq!(walked, want);
    assert_eq!(set.in_file_order(0).expect("read").len(), 0);
    assert_eq!(set.in_file_order(1).expect("read").len(), 20);
}

#[test]
fn caching_a_packed_blob_counts_it_without_walking_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let store = BlobStore::open(dir.path()).unwrap();
    let hash = store.put_bytes(&[7; 4000]).unwrap();
    let live = |_: &Hash| true;
    let hints = HashMap::new();
    store.repack(&opts(&hints, &live, 50)).unwrap();
    assert_eq!(store.usage().loose_count, 0);
    // A file the counters never heard of: only a walk would find it.
    let stray = store.get_path(&Hash::of(b"stray"));
    std::fs::create_dir_all(stray.parent().unwrap()).unwrap();
    std::fs::write(&stray, b"stray").unwrap();
    store.cache_loose(&hash, &[7; 4000], 0).unwrap();
    let usage = store.usage();
    assert_eq!((usage.loose_count, usage.loose_bytes), (1, 4000));
}

#[test]
fn a_damaged_link_rebuilt_on_the_way_is_never_served_as_itself() {
    let dir = tempfile::tempdir().unwrap();
    let vs = versions(3, 8_000);
    let mut bad = vs[1].clone();
    bad[100] ^= 1;
    // The delta of the middle version builds another content of the same length, and the one on
    // top of it was made against that: the top one still comes out right.
    let chain = [(&vs[0], &bad), (&bad, &vs[2])];
    let mut records = vec![Raw::full(&vs[0])];
    for (n, (from, to)) in (1..).zip(chain) {
        records.push(Raw {
            hash: Hash::of(&vs[n]),
            kind: 1,
            size: to.len() as u64,
            depth: n as u8,
            base: Hash::of(&vs[n - 1]),
            payload: crate::delta::encode(from, to, to.len() / 2).unwrap(),
        });
    }
    hand_pack(dir.path(), PACK_MAGIC, &records);
    let store = BlobStore::open(dir.path()).unwrap();
    let middle = Hash::of(&vs[1]);
    let walked = store.read_range(&middle, 0, vs[1].len()).unwrap();
    assert_eq!(store.read(&Hash::of(&vs[2])).unwrap(), vs[2]);
    for _ in 0..2 {
        assert_eq!(store.read(&middle).unwrap_err().code, ErrorCode::Corrupt);
    }
    // A range walks the chain as it did with nothing held.
    assert_eq!(store.read_range(&middle, 0, vs[1].len()).unwrap(), walked);
    assert_eq!(store.read(&Hash::of(&vs[2])).unwrap(), vs[2]);
}

#[test]
fn a_range_reads_the_same_walked_or_from_the_rebuilt_copy() {
    let dir = tempfile::tempdir().unwrap();
    let store = BlobStore::open(dir.path()).unwrap();
    let vs = versions(12, 8_000);
    let hashes: Vec<Hash> = vs.iter().map(|v| store.put_bytes(v).unwrap()).collect();
    store.sync().unwrap();
    let live = |_: &Hash| true;
    let r = store
        .repack(&opts(&chain_hints(&hashes), &live, 50))
        .unwrap();
    assert_eq!(r.max_depth_seen, 11, "{r:?}");
    drop(store);
    // Opened again, so that nothing rebuilt before is at hand.
    let store = BlobStore::open(dir.path()).unwrap();
    let ranges = |len: usize| {
        [
            (0, 0),
            (0, 1),
            (0, 64),
            (len / 2, 100),
            (len - 5, 5),
            (len - 5, 100),
            (len, 10),
            (len + 7, 10),
            (3, usize::MAX),
        ]
    };
    let read = |store: &BlobStore| -> Vec<Vec<u8>> {
        (vs.iter().zip(&hashes))
            .flat_map(|(v, h)| {
                ranges(v.len()).map(|(off, len)| {
                    let got = store.read_range(h, off as u64, len).unwrap();
                    let from = off.min(v.len());
                    assert_eq!(got, v[from..from.saturating_add(len).min(v.len())]);
                    got
                })
            })
            .collect()
    };
    let walked = read(&store);
    for h in &hashes {
        store.read(h).unwrap();
    }
    assert_eq!(read(&store), walked);
    assert_eq!(
        (store.read_range(&Hash::of(b"nobody"), 0, 4))
            .unwrap_err()
            .code,
        ErrorCode::NotFound
    );
}

#[test]
fn a_damaged_delta_in_the_middle_of_a_chain_fails_ranges_too() {
    let dir = tempfile::tempdir().unwrap();
    let vs = versions(6, 8_000);
    let mut records = vec![Raw::full(&vs[0])];
    for n in 1..vs.len() {
        let delta = crate::delta::encode(&vs[n - 1], &vs[n], vs[n].len() / 2).unwrap();
        // The fourth one says it is compressed and is not.
        records.push(Raw {
            hash: Hash::of(&vs[n]),
            kind: if n == 3 { 1 | 2 } else { 1 },
            size: vs[n].len() as u64,
            depth: n as u8,
            base: Hash::of(&vs[n - 1]),
            payload: delta,
        });
    }
    hand_pack(dir.path(), PACK_MAGIC, &records);
    let store = BlobStore::open(dir.path()).unwrap();
    // What is under the damage is read, and stays at hand.
    for v in &vs[..3] {
        assert_eq!(&store.read(&Hash::of(v)).unwrap(), v);
    }
    for v in &vs[3..] {
        let h = Hash::of(v);
        for _ in 0..2 {
            assert_eq!(store.read(&h).unwrap_err().code, ErrorCode::Corrupt);
            let ranged = store.read_range(&h, 0, v.len());
            assert_eq!(ranged.unwrap_err().code, ErrorCode::Corrupt);
        }
    }
    assert_eq!(
        store.read_range(&Hash::of(&vs[2]), 0, 64).unwrap(),
        vs[2][..64]
    );
}

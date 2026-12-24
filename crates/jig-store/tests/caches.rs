//! What stays in memory between reads. A process of its own: the caches are shared by all stores.

use std::time::Duration;

use jig_store::{Store, manifest_cache_held, release_unused};
use jig_types::{Entry, EntryKind, Hash, Manifest, RelPath};

#[test]
fn walking_versions_leaves_the_shared_cache_alone_and_what_is_used_can_be_let_go() {
    let home = tempfile::tempdir().unwrap();
    let store = Store::create(home.path(), "p").unwrap();
    let entry = Entry {
        kind: EntryKind::File { executable: false },
        hash: Hash::of(b"x"),
        size: 1,
        mode: None,
    };
    let mut tree = Manifest::new();
    let mut versions = Vec::new();
    for n in 0..10 {
        tree.entries
            .insert(RelPath::new(&format!("dir/file-{n}")).unwrap(), entry);
        versions.push(store.put_manifest(&tree).unwrap());
    }
    release_unused(Duration::ZERO);
    for (n, hash) in versions.iter().enumerate() {
        assert_eq!(store.read_manifest(hash).unwrap().entries.len(), n + 1);
    }
    assert_eq!(manifest_cache_held(), 0, "a walk filled the cache");
    let shared = store.manifest_shared(&versions[9]).unwrap();
    assert_eq!(*shared, tree);
    // 10 paths of at most 16 bytes, rounded, and 140 for each.
    assert_eq!(manifest_cache_held(), 10 * 156);
    release_unused(Duration::ZERO);
    assert_eq!(manifest_cache_held(), 0);
    assert_eq!(*store.manifest_shared(&versions[9]).unwrap(), tree);
}

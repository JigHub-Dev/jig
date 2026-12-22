#![allow(dead_code)]

use std::collections::BTreeMap;

use jig_core::{ContentMerge, ContentMerger};
use jig_types::{
    Change, ChangeOp, Entry, EntryKind, Hash, Manifest, RelPath, check_case_collisions,
};

pub fn p(s: &str) -> RelPath {
    RelPath::new(s).unwrap()
}

pub fn file(n: u8) -> Entry {
    Entry {
        mode: None,
        kind: EntryKind::File { executable: false },
        hash: Hash([n; 32]),
        size: n as u64,
    }
}

pub fn exec(n: u8) -> Entry {
    Entry {
        mode: None,
        kind: EntryKind::File { executable: true },
        hash: Hash([n; 32]),
        size: n as u64,
    }
}

pub fn link(n: u8) -> Entry {
    Entry {
        mode: None,
        kind: EntryKind::Symlink,
        hash: Hash([n; 32]),
        size: n as u64,
    }
}

pub fn m(items: &[(&str, Entry)]) -> Manifest {
    let mut manifest = Manifest::new();
    for (path, entry) in items {
        manifest.insert(p(path), *entry);
    }
    assert_valid(&manifest);
    manifest
}

/// Applies changes to a manifest, checking each change's `from` matches.
pub fn apply(manifest: &Manifest, changes: &[Change]) -> Manifest {
    let mut out = manifest.clone();
    for change in changes {
        match &change.op {
            ChangeOp::Add(e) => assert!(out.entries.insert(change.path.clone(), *e).is_none()),
            ChangeOp::Modify { from, to } => {
                assert_eq!(out.entries.insert(change.path.clone(), *to), Some(*from));
            }
            ChangeOp::Delete(e) => assert_eq!(out.entries.remove(&change.path), Some(*e)),
        }
    }
    out
}

/// A merger that always takes the trunk's side when it exists.
pub struct PreferTheirs;

impl ContentMerger for PreferTheirs {
    fn merge(
        &self,
        _path: &RelPath,
        _base: Option<&Entry>,
        mine: Option<&Entry>,
        theirs: Option<&Entry>,
    ) -> ContentMerge {
        match theirs.or(mine) {
            Some(e) => ContentMerge::Merged(*e),
            None => ContentMerge::NoMerge,
        }
    }
}

/// Deterministic xorshift64* generator.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    pub fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

/// Paths mixing files and directories that share prefixes, plus case variants.
pub const POOL: &[&str] = &[
    "a", "a/x", "a/y/z", "b.txt", "b", "c/d", "c/e", "c/f/g", "h", "h/i", "k/one", "K/two", "m/n",
    "m/o", "q",
];

pub fn random_entry(rng: &mut Rng) -> Entry {
    let n = rng.below(4) as u8 + 1;
    match rng.below(6) {
        0 => link(n),
        1 => exec(n),
        _ => file(n),
    }
}

/// Inserts `entry` at `path` only if the manifest stays valid.
fn try_set(manifest: &mut Manifest, path: &str, entry: Entry) {
    let key = p(path);
    let old = manifest.entries.insert(key.clone(), entry);
    // Trees here hold no two spellings of a name: what a trunk gets today.
    if manifest.validate().is_err() || check_case_collisions(manifest.entries.keys()).is_err() {
        match old {
            Some(o) => manifest.entries.insert(key, o),
            None => manifest.entries.remove(&key),
        };
    }
}

pub fn random_manifest(rng: &mut Rng) -> Manifest {
    let mut manifest = Manifest::new();
    for path in POOL {
        if rng.chance(55) {
            let entry = random_entry(rng);
            try_set(&mut manifest, path, entry);
        }
    }
    manifest
}

/// A random valid edit of `base`: each pool path is touched with probability `percent`.
pub fn random_edit(rng: &mut Rng, base: &Manifest, percent: u64) -> Manifest {
    let mut out = base.clone();
    for path in POOL {
        if !rng.chance(percent) {
            continue;
        }
        if out.get(&p(path)).is_some() && rng.chance(40) {
            out.entries.remove(&p(path));
        } else {
            let entry = random_entry(rng);
            try_set(&mut out, path, entry);
        }
    }
    out
}

/// A random edit restricted to `allowed` paths (used to make disjoint edits).
pub fn random_edit_in(rng: &mut Rng, base: &Manifest, allowed: &[&str]) -> Manifest {
    let mut out = base.clone();
    for path in allowed {
        if !rng.chance(60) {
            continue;
        }
        if out.get(&p(path)).is_some() && rng.chance(40) {
            out.entries.remove(&p(path));
        } else {
            let entry = random_entry(rng);
            try_set(&mut out, path, entry);
        }
    }
    out
}

pub fn entries(manifest: &Manifest) -> &BTreeMap<RelPath, Entry> {
    &manifest.entries
}

/// Valid, and with no two spellings of a name.
pub fn assert_valid(manifest: &Manifest) {
    manifest.validate().unwrap();
    check_case_collisions(manifest.entries.keys()).unwrap();
}

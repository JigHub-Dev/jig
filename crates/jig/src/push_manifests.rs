// lang:file
//! The trees a push publishes: the origin's `@N` after `@N`, each filtered and written as its
//! changes against the one published before (the manifest records of `jig-store`), so the receiver
//! stores them as they come.
//!
//! One tree is held, never the history: [`Filtered::step`] takes what one `@N` changes and answers
//! what travels for it. What each path becomes (left out, renamed, rewritten) is the [`Filter`]'s.
//!
//! An omitted version leaves its path as last published; one never published is not there. A change
//! the origin deletes is deleted. An `@N` with nothing left of it keeps its number.

use std::collections::BTreeMap;

use jig_store::{ManifestBase, manifest_record, manifest_record_base};
use jig_types::tr;
use jig_types::{Change, ChangeOp, Entry, ErrorCode, Hash, JigError, Manifest, RelPath};
use serde::{Deserialize, Serialize};
use serde_json::json;

type Result<T> = std::result::Result<T, JigError>;

/// What one version of a file of the origin becomes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Version {
    /// Its path does not leave the origin.
    Unlisted,
    /// This version does not leave: `to` keeps what was last published there.
    Omitted { to: RelPath },
    /// It leaves as `entry` at `to`. Whoever answers this has kept the content `entry` names.
    Published { to: RelPath, entry: Entry },
}

/// The rules of a push. Where a path goes depends on the path alone, the same all along a history.
pub trait Filter {
    fn version(&mut self, from: &RelPath, source: &Entry) -> Result<Version>;
}

/// What travels for one `@N`.
#[derive(Debug, Clone)]
pub struct Step {
    /// The name of the published tree (the hash of its canonical JSON).
    pub manifest: Hash,
    /// Its record against the one before; `None` when it is the same tree.
    pub record: Option<Vec<u8>>,
    /// Published paths with a version left out here, for the local report only.
    pub omitted: Vec<RelPath>,
}

/// The published history as far as it has been computed.
#[derive(Default, Serialize, Deserialize)]
pub struct Filtered {
    tree: Manifest,
    /// The hash and record depth of `tree`; `None` before the first `@N`.
    last: Option<(Hash, u8)>,
    /// The depth of the first record of each tree: a receiver keeps that one when a tree comes back
    /// (a revert, an addition and its removal), and what follows is checked against it.
    depths: BTreeMap<Hash, u8>,
    /// Each path of the origin that is published, to where.
    placed: BTreeMap<RelPath, RelPath>,
    /// Each published path, to the one of the origin it comes from.
    owners: BTreeMap<RelPath, RelPath>,
}

fn collision(to: &RelPath, a: &RelPath, b: &RelPath) -> JigError {
    JigError::new(
        ErrorCode::InvalidArgument,
        tr!(es: "{:?} y {:?} salen los dos como {:?}: cambia un renombre en las reglas de rutas", en: "{:?} and {:?} both come out as {:?}: change a rename in the path rules",
            a.as_str(),
            b.as_str(),
            to.as_str()
        ),
    )
    .with_details(json!({"reason": "path_collision", "to": to.as_str(),
        "from": [a.as_str(), b.as_str()]}))
}

impl Filtered {
    pub fn new() -> Filtered {
        Filtered::default()
    }

    /// The tree published by the last step.
    pub fn tree(&self) -> &Manifest {
        &self.tree
    }

    /// Goes on from what the destination holds instead of what was computed: what differs enters
    /// with the next `@N`.
    pub fn rebase(&mut self, tree: Manifest, hash: Hash, depth: u8) {
        self.tree = tree;
        self.last = Some((hash, depth));
        // What was computed up to here was never sent under these rules.
        self.depths.clear();
    }

    /// The next `@N`, which makes `changes` to the origin's tree. After an error the history is not
    /// to be gone on with.
    pub fn step(&mut self, changes: &[Change], filter: &mut dyn Filter) -> Result<Step> {
        let mut next = self.tree.clone();
        let mut omitted = Vec::new();
        // Deletions first: a file may become a directory, or a path free the place another takes.
        for change in changes {
            if matches!(change.op, ChangeOp::Delete(_))
                && let Some(to) = self.placed.remove(&change.path)
                && self.owners.get(&to) == Some(&change.path)
            {
                self.owners.remove(&to);
                next.entries.remove(&to);
            }
        }
        let mut entered = Vec::new();
        for change in changes {
            let source = match &change.op {
                ChangeOp::Add(e) | ChangeOp::Modify { to: e, .. } => e,
                ChangeOp::Delete(_) => continue,
            };
            let (to, entry) = match filter.version(&change.path, source)? {
                Version::Unlisted => continue,
                Version::Omitted { to } => (to, None),
                Version::Published { to, entry } => (to, Some(entry)),
            };
            if let Some(other) = self.owners.get(&to).filter(|o| **o != change.path) {
                return Err(collision(&to, other, &change.path));
            }
            let Some(entry) = entry else {
                omitted.push(to);
                continue;
            };
            self.owners.insert(to.clone(), change.path.clone());
            self.placed.insert(change.path.clone(), to.clone());
            next.entries.insert(to.clone(), entry);
            entered.push(to);
        }
        next.prune_dirs();
        if next.clashes_at(&entered) {
            next.validate().map_err(|e| {
                JigError::new(ErrorCode::InvalidArgument, e.message)
                    .with_details(json!({"reason": "path_collision"}))
            })?;
        }
        let (manifest, record) = match self.last {
            Some((hash, _)) if next == self.tree => (hash, None),
            last => {
                let base = last.map(|(hash, depth)| ManifestBase {
                    hash,
                    tree: &self.tree,
                    depth,
                });
                let made = manifest_record(&next, base)?;
                let (_, depth) = manifest_record_base(&made.bytes)?;
                // The receiver holds the empty tree since its project was made, whole.
                let first = if next.is_empty() { 0 } else { depth };
                let kept = *self.depths.entry(made.hash).or_insert(first);
                self.last = Some((made.hash, kept));
                (made.hash, Some(made.bytes))
            }
        };
        self.tree = next;
        Ok(Step {
            manifest,
            record,
            omitted,
        })
    }
}

#[cfg(test)]
mod tests {
    use jig_store::manifest_from_record;
    use jig_types::EntryKind;

    use super::*;

    fn path(s: &str) -> RelPath {
        RelPath::new(s).unwrap()
    }

    fn file(n: u64) -> Entry {
        Entry {
            kind: EntryKind::File { executable: false },
            hash: Hash::of(&n.to_le_bytes()),
            size: n,
            mode: None,
        }
    }

    /// A tree that comes back is kept by the receiver with its first record: what follows it has
    /// to chain on that depth, or the receiver refuses it.
    #[test]
    fn records_after_a_tree_that_comes_back_are_taken_by_a_store() {
        let home = tempfile::tempdir().unwrap();
        let store = jig_store::Store::create(home.path(), "p").unwrap();
        let mut filtered = Filtered::new();
        let history = [
            vec![add("a", 1), add("b", 2), add("c", 3)],
            vec![add("d", 4)],
            vec![add("e", 5)],
            // Back to the tree of the first change, deeper in the chain.
            vec![delete("d"), delete("e")],
            vec![add("f", 6)],
            vec![add("g", 7)],
        ];
        for (at, changes) in history.iter().enumerate() {
            let step = filtered.step(changes, &mut Rules).unwrap();
            let record = step.record.unwrap();
            if let Err(e) = store.put_manifest_record(&step.manifest, &record) {
                panic!("@{}: {}", at + 1, e.message);
            }
        }
        // And again and again, past where a list is written whole.
        for turn in 0..3 * u64::from(jig_store::FULL_EVERY) {
            let changes = match turn % 4 {
                0 => vec![add("x", turn / 8)],
                1 => vec![add("y", turn)],
                2 => vec![delete("y")],
                _ => vec![delete("x")],
            };
            if let Some(record) = filtered.step(&changes, &mut Rules).unwrap().record {
                let hash = Hash::of(&filtered.tree().canonical_bytes());
                if let Err(e) = store.put_manifest_record(&hash, &record) {
                    panic!("turn {turn}: {}", e.message);
                }
            }
        }
    }

    /// Versions of size 666 are omitted, `no/` does not leave and `old/` leaves as `new/`.
    struct Rules;

    impl Filter for Rules {
        fn version(&mut self, from: &RelPath, source: &Entry) -> Result<Version> {
            let s = from.as_str();
            if s.starts_with("no/") {
                return Ok(Version::Unlisted);
            }
            let to = match s.strip_prefix("old/") {
                Some(rest) => path(&format!("new/{rest}")),
                None => from.clone(),
            };
            Ok(match source.size {
                666 => Version::Omitted { to },
                _ => Version::Published { to, entry: *source },
            })
        }
    }

    fn add(p: &str, n: u64) -> Change {
        Change {
            path: path(p),
            op: ChangeOp::Add(file(n)),
        }
    }

    fn delete(p: &str) -> Change {
        Change {
            path: path(p),
            op: ChangeOp::Delete(file(0)),
        }
    }

    fn held(f: &Filtered) -> Vec<(&str, u64)> {
        (f.tree().entries.iter())
            .map(|(p, e)| (p.as_str(), e.size))
            .collect()
    }

    #[test]
    fn an_omitted_version_keeps_the_last_published_and_a_deletion_removes_it() {
        let mut f = Filtered::new();
        f.step(&[add("a", 1), add("b", 666), add("no/c", 2)], &mut Rules)
            .unwrap();
        assert_eq!(held(&f), [("a", 1)]);
        let step = f.step(&[add("a", 666)], &mut Rules).unwrap();
        assert_eq!(step.omitted, [path("a")]);
        assert!(step.record.is_none());
        assert_eq!(held(&f), [("a", 1)]);
        f.step(&[delete("a"), delete("b")], &mut Rules).unwrap();
        assert_eq!(held(&f), []);
    }

    #[test]
    fn a_change_with_nothing_left_of_it_keeps_its_number_and_tree() {
        let mut f = Filtered::new();
        let first = f.step(&[add("no/a", 1)], &mut Rules).unwrap();
        assert!(first.record.is_some(), "the first one carries its tree");
        let second = f.step(&[add("no/b", 2)], &mut Rules).unwrap();
        assert!(second.record.is_none());
        assert_eq!(first.manifest, second.manifest);
    }

    #[test]
    fn two_origins_in_one_place_are_refused_unless_one_leaves_first() {
        let mut f = Filtered::new();
        let refused = f.step(&[add("new/a", 1), add("old/a", 2)], &mut Rules);
        assert_eq!(refused.unwrap_err().details["reason"], "path_collision");
        let mut f = Filtered::new();
        f.step(&[add("old/a", 1)], &mut Rules).unwrap();
        f.step(&[delete("old/a"), add("new/a", 2)], &mut Rules)
            .unwrap();
        assert_eq!(held(&f), [("new/a", 2)]);
    }

    #[test]
    fn the_records_rebuild_every_tree_past_a_whole_one() {
        let mut f = Filtered::new();
        let mut theirs = Manifest::new();
        for n in 0..450u64 {
            let changes = [add(&format!("f{}", n % 40), n), add("old/x", n)];
            let step = f.step(&changes, &mut Rules).unwrap();
            let record = step.record.unwrap();
            theirs = manifest_from_record(&record, &theirs, &step.manifest).unwrap();
            assert_eq!(&theirs, f.tree());
        }
    }
}

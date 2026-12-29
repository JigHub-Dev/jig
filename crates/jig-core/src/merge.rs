use std::collections::{BTreeMap, HashMap, HashSet};

use jig_types::{Entry, Manifest, RelPath, name_key};

use crate::diff::deltas;
use crate::follow::{History, Moved, RenameClash, follow};
use crate::lines::ConflictHunk;
use crate::sequence::{Renumbered, SequenceOutcome};

/// Detail of a content conflict: which rule ran and exactly what clashes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConflictInfo {
    /// The rule that was applied (`lines`, `keys`, `regenerate`, ...).
    pub rule: String,
    /// The rule that actually ran when the configured one could not apply.
    pub fallback: Option<String>,
    /// Clashing stretches of lines (`lines` rule).
    pub hunks: Vec<ConflictHunk>,
    /// Clashing JSON keys, dotted (`keys` rule).
    pub keys: Vec<String>,
    /// A one-line remark for the report.
    pub note: Option<String>,
}

/// What a [`ContentMerger`] decided for one path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContentMerge {
    /// The two versions were combined into this entry.
    Merged(Entry),
    /// Combined by a named rule (reported to the agent).
    Joined {
        /// The merged entry.
        entry: Entry,
        /// The rule that combined the versions.
        rule: String,
    },
    /// There is no automatic merge: the path is a conflict.
    NoMerge,
    /// There is no automatic merge, and here is exactly why.
    Conflict(ConflictInfo),
    /// Take the trunk's version and run `command` to produce the file again from the merged sources.
    Regenerate {
        /// The regeneration command declared by the project.
        command: String,
    },
}

/// A path whose content the server must regenerate after writing the merged tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegenRequest {
    /// The generated path.
    pub path: RelPath,
    /// The command that regenerates it.
    pub command: String,
}

/// A path whose two versions a rule combined.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeNote {
    /// The merged path.
    pub path: RelPath,
    /// The rule that combined it.
    pub rule: String,
}

/// Extension point for merging one path that both sides changed differently (F2: lines, typed rules).
pub trait ContentMerger {
    /// Tries to combine `mine` and `theirs` (any of the three may be absent) into one entry.
    fn merge(
        &self,
        path: &RelPath,
        base: Option<&Entry>,
        mine: Option<&Entry>,
        theirs: Option<&Entry>,
    ) -> ContentMerge;

    /// Adjusts the merged tree as a whole after every path was decided (renumbering migrations).
    /// `merged` starts as the folder's tree plus what was taken from the trunk.
    fn after_merge(
        &self,
        _base: &Manifest,
        _mine: &Manifest,
        _theirs: &Manifest,
        _merged: &mut BTreeMap<RelPath, Entry>,
    ) -> SequenceOutcome {
        SequenceOutcome::default()
    }

    /// How the trunk got to its tip, to follow the files it or the folder renamed. `None` (the
    /// default) merges each path by itself.
    fn history(&self) -> Option<&dyn History> {
        None
    }
}

/// The F1 merger: never merges content, so every double change is a conflict.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoContentMerge;

impl ContentMerger for NoContentMerge {
    fn merge(
        &self,
        _path: &RelPath,
        _base: Option<&Entry>,
        _mine: Option<&Entry>,
        _theirs: Option<&Entry>,
    ) -> ContentMerge {
        ContentMerge::NoMerge
    }
}

/// Why a path could not be merged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictKind {
    /// Both sides changed an existing path to different entries.
    ModifyModify,
    /// Mine changed the path, theirs deleted it.
    ModifyDelete,
    /// Mine deleted the path, theirs changed it.
    DeleteModify,
    /// Both sides created the path with different entries.
    AddAdd,
    /// A file on one side is a directory prefix of a path on the other.
    FileDirectory,
    /// Two paths from different sides differ only in letter case.
    CaseCollision,
    /// Two different numbered files (migrations) want the same number and the rule says reject.
    SequenceDuplicate,
}

/// One path that needs a decision; `merged` keeps `mine` there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileConflict {
    /// The conflicted path.
    pub path: RelPath,
    /// What kind of conflict it is.
    pub kind: ConflictKind,
    /// The entry in the common ancestor.
    pub base: Option<Entry>,
    /// The entry on the folder's side.
    pub mine: Option<Entry>,
    /// The entry on the trunk's side.
    pub theirs: Option<Entry>,
    /// What a content rule found, when one ran.
    pub detail: Option<ConflictInfo>,
    /// Set when the two sides disagree about a name.
    pub rename: Option<RenameClash>,
}

/// Outcome of [`merge_files`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeResult {
    /// The merged tree; conflicted paths hold `mine`.
    pub merged: Manifest,
    /// Paths whose merged entry differs from `mine` (to be written into the folder), sorted.
    pub taken_from_theirs: Vec<RelPath>,
    /// Paths the folder changed from `base` and that survive unchanged and unconflicted, sorted.
    pub kept_mine: Vec<RelPath>,
    /// Paths that need a decision, sorted by path.
    pub conflicts: Vec<FileConflict>,
    /// Paths a rule combined from both sides, sorted.
    pub joined: Vec<MergeNote>,
    /// Generated paths to recompute after the merged tree is written, sorted.
    pub regenerate: Vec<RegenRequest>,
    /// Migrations renamed to give them a free number.
    pub renumbered: Vec<Renumbered>,
    /// Files merged under the name one side gave them.
    pub moved: Vec<Moved>,
}

fn classify(base: Option<&Entry>, mine: Option<&Entry>, theirs: Option<&Entry>) -> ConflictKind {
    match (base, mine, theirs) {
        (None, _, _) => ConflictKind::AddAdd,
        (Some(_), Some(_), Some(_)) => ConflictKind::ModifyModify,
        (Some(_), Some(_), None) => ConflictKind::ModifyDelete,
        (Some(_), None, _) => ConflictKind::DeleteModify,
    }
}

fn put(map: &mut BTreeMap<RelPath, Entry>, path: &RelPath, entry: Option<&Entry>) {
    match entry {
        Some(e) => {
            map.insert(path.clone(), *e);
        }
        None => {
            map.remove(path);
        }
    }
}

/// Pairs of merged paths that cannot coexist: a file under a file, or a case-only difference.
/// A pair of spellings that `trunk` already holds is not a clash.
fn find_clashes(
    entries: &BTreeMap<RelPath, Entry>,
    trunk: &Manifest,
) -> Vec<(RelPath, RelPath, ConflictKind)> {
    let held = |prefix: &str| {
        trunk.entries.keys().any(|p| {
            p.as_str()
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        })
    };
    let mut out = Vec::new();
    let by_str: HashMap<&str, &RelPath> = entries.keys().map(|p| (p.as_str(), p)).collect();
    let mut folded: HashMap<String, (&str, &RelPath)> = HashMap::new();
    for path in entries.keys() {
        let s = path.as_str();
        for (i, _) in s.match_indices('/') {
            if let Some(file) = by_str.get(&s[..i]) {
                out.push(((*file).clone(), path.clone(), ConflictKind::FileDirectory));
            }
        }
        let ends = s
            .match_indices('/')
            .map(|(i, _)| i)
            .chain(std::iter::once(s.len()));
        for end in ends {
            let prefix = &s[..end];
            match folded.get(&name_key(prefix)) {
                Some(&(other, witness)) if other != prefix && !(held(other) && held(prefix)) => {
                    out.push((witness.clone(), path.clone(), ConflictKind::CaseCollision));
                }
                Some(_) => {}
                None => {
                    folded.insert(name_key(prefix), (prefix, path));
                }
            }
        }
    }
    out
}

/// Three-way merge per file of the folder's tree (`mine`) with the trunk's (`theirs`) over `base`.
///
/// Same on both sides, or changed on one side only: that side wins. Changed differently on both:
/// the `merger` is asked; if it declines the path is a conflict and `merged` keeps `mine`.
/// A result that would need a file and a directory (or two case variants) at once is also reported
/// as a conflict on every path that would change the folder.
///
/// With a [`ContentMerger::history`], a file one side renamed and the other edited is merged under
/// the new name.
pub fn merge_files(
    base: &Manifest,
    mine: &Manifest,
    theirs: &Manifest,
    merger: &dyn ContentMerger,
) -> MergeResult {
    let Some(history) = merger.history() else {
        return merge_paths(base, mine, theirs, merger);
    };
    let followed = follow(base, mine, theirs, history);
    let mut out = merge_paths(&followed.base, &followed.mine, &followed.theirs, merger);
    out.moved = followed.moved;
    if out.moved.is_empty() && followed.clashes.is_empty() {
        return out;
    }
    let held: HashSet<&RelPath> = followed
        .clashes
        .iter()
        .flat_map(|c| {
            let others = c.rename.iter().flat_map(RenameClash::held);
            others.chain(std::iter::once(&c.path))
        })
        .collect();
    out.conflicts.retain(|c| !held.contains(&c.path));
    for path in &held {
        put(&mut out.merged.entries, path, mine.get(path));
    }
    out.moved
        .retain(|m| !held.contains(&m.from) && !held.contains(&m.to));
    out.merged.prune_dirs();
    out.joined.retain(|j| !held.contains(&j.path));
    out.regenerate.retain(|r| !held.contains(&r.path));
    out.kept_mine.retain(|p| !held.contains(p));
    out.conflicts.extend(followed.clashes.iter().cloned());
    out.conflicts.sort_by(|a, b| a.path.cmp(&b.path));
    out.taken_from_theirs = deltas(mine, &out.merged)
        .into_iter()
        .map(|(p, _, _)| p.clone())
        .collect();
    out
}

fn merge_paths(
    base: &Manifest,
    mine: &Manifest,
    theirs: &Manifest,
    merger: &dyn ContentMerger,
) -> MergeResult {
    let mut merged = mine.entries.clone();
    let mut conflicts: BTreeMap<RelPath, FileConflict> = BTreeMap::new();
    let mut joined: Vec<MergeNote> = Vec::new();
    let mut regenerate: Vec<RegenRequest> = Vec::new();

    for (path, b, t) in deltas(base, theirs) {
        // Only paths the trunk changed matter: elsewhere `mine` already is the answer.
        let m = mine.get(path);
        if m == t {
            continue;
        }
        if m == b {
            put(&mut merged, path, t);
            continue;
        }
        let decision = merger.merge(path, b, m, t);
        let detail = match decision {
            ContentMerge::Merged(entry) => {
                put(&mut merged, path, Some(&entry));
                continue;
            }
            ContentMerge::Joined { entry, rule } => {
                put(&mut merged, path, Some(&entry));
                joined.push(MergeNote {
                    path: path.clone(),
                    rule,
                });
                continue;
            }
            ContentMerge::Regenerate { command } => {
                put(&mut merged, path, t);
                regenerate.push(RegenRequest {
                    path: path.clone(),
                    command,
                });
                continue;
            }
            ContentMerge::NoMerge => None,
            ContentMerge::Conflict(info) => Some(info),
        };
        conflicts.insert(
            path.clone(),
            FileConflict {
                path: path.clone(),
                kind: classify(b, m, t),
                base: b.copied(),
                mine: m.copied(),
                theirs: t.copied(),
                detail,
                rename: None,
            },
        );
    }

    let after = merger.after_merge(base, mine, theirs, &mut merged);
    for path in after.rejected {
        conflicts.insert(
            path.clone(),
            FileConflict {
                kind: ConflictKind::SequenceDuplicate,
                base: None,
                mine: mine.get(&path).copied(),
                theirs: None,
                detail: None,
                rename: None,
                path,
            },
        );
    }

    resolve_clashes(base, mine, theirs, &mut merged, &mut conflicts);

    let mut merged = Manifest { entries: merged };
    merged.prune_dirs();
    let taken_from_theirs = deltas(mine, &merged)
        .into_iter()
        .map(|(p, _, _)| p.clone())
        .collect();
    let kept_mine = deltas(base, mine)
        .into_iter()
        .map(|(p, _, _)| p)
        .filter(|p| !conflicts.contains_key(*p) && merged.get(p) == mine.get(p))
        .cloned()
        .collect();
    regenerate.retain(|r| !conflicts.contains_key(&r.path));
    joined.retain(|j| !conflicts.contains_key(&j.path));
    joined.sort_by(|a, b| a.path.cmp(&b.path));
    regenerate.sort_by(|a, b| a.path.cmp(&b.path));
    MergeResult {
        merged,
        taken_from_theirs,
        kept_mine,
        conflicts: conflicts.into_values().collect(),
        joined,
        regenerate,
        renumbered: after.renumbered,
        moved: Vec::new(),
    }
}

/// Whether `merged` has a path `mine` has not: both are in order, so they are walked side by side
/// instead of looking each path up.
fn brings_a_path(merged: &BTreeMap<RelPath, Entry>, mine: &Manifest) -> bool {
    let mut held = mine.entries.keys().peekable();
    merged.keys().any(|path| {
        while held.next_if(|had| *had < path).is_some() {}
        held.next_if_eq(&path).is_none()
    })
}

/// Reverts to `mine` every clashing path that would change the folder, recording a conflict.
fn resolve_clashes(
    base: &Manifest,
    mine: &Manifest,
    theirs: &Manifest,
    merged: &mut BTreeMap<RelPath, Entry>,
    conflicts: &mut BTreeMap<RelPath, FileConflict>,
) {
    loop {
        // Mine is valid, so a clash needs at least one path that is new in `merged`.
        if !brings_a_path(merged, mine) {
            return;
        }
        let clashes = find_clashes(merged, theirs);
        let mut reverted: HashSet<RelPath> = HashSet::new();
        for (a, b, kind) in clashes {
            if reverted.contains(&a) || reverted.contains(&b) {
                continue;
            }
            for path in [a, b] {
                if merged.get(&path) == mine.get(&path) {
                    continue;
                }
                put(merged, &path, mine.get(&path));
                conflicts
                    .entry(path.clone())
                    .or_insert_with(|| FileConflict {
                        path: path.clone(),
                        kind,
                        base: base.get(&path).copied(),
                        mine: mine.get(&path).copied(),
                        theirs: theirs.get(&path).copied(),
                        detail: None,
                        rename: None,
                    });
                reverted.insert(path);
            }
        }
        if reverted.is_empty() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// [`brings_a_path`] against looking each path up, over invented trees.
    #[test]
    fn a_new_path_is_found_side_by_side_as_looking_each_one_up() {
        let names = [
            "a", "A", "a-b", "a.b", "a/b", "a/b/c", "ab", "b", "b/a", "c", "z", "\u{e9}",
        ];
        let mut seed = 31u64;
        let mut roll = |n: usize| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as usize % n
        };
        let (mut brought, mut kept) = (0, 0);
        for _ in 0..6000 {
            let mut mine = Manifest::new();
            for _ in 0..roll(8) {
                let path = RelPath::new(names[roll(names.len())]).unwrap();
                mine.insert(path, Entry::empty_dir());
            }
            let mut merged = mine.entries.clone();
            for _ in 0..roll(4) {
                let path = RelPath::new(names[roll(names.len())]).unwrap();
                if roll(3) == 0 {
                    merged.insert(path, Entry::empty_dir());
                } else {
                    merged.remove(&path);
                }
            }
            let want = merged.keys().any(|p| mine.get(p).is_none());
            assert_eq!(brings_a_path(&merged, &mine), want, "{mine:?} {merged:?}");
            brought += usize::from(want);
            kept += usize::from(!want);
        }
        assert!(brought > 500 && kept > 500, "{brought} {kept}");
    }
}

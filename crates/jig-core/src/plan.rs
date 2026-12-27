use std::collections::{HashMap, HashSet};
use std::fmt;

use jig_types::{Change, Entry, EntryKind, Manifest, RelPath, name_key};

use crate::diff::diff;
use crate::follow::{Moved, RenameClash};
use crate::merge::{ContentMerger, FileConflict, MergeNote, RegenRequest, merge_files};
use crate::sequence::Renumbered;

/// The folder's work cannot land: these paths conflict with the trunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflicts(pub Vec<FileConflict>);

impl fmt::Display for Conflicts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} conflicting path(s)", self.0.len())
    }
}

impl std::error::Error for Conflicts {}

/// What landing a folder's work onto the trunk tip would do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LandPlan {
    /// The draft is empty or already contained in the tip: nothing to commit.
    Empty,
    /// A new trunk transaction.
    Changes {
        /// The trunk manifest after the transaction.
        new_trunk: Manifest,
        /// The transaction's changes relative to the tip the plan was made against.
        changes_vs_tip: Vec<Change>,
        /// The folder's base after landing, assuming its files are brought to `new_trunk`.
        new_base: Manifest,
        /// Paths a rule combined from both sides.
        joined: Vec<MergeNote>,
        /// Generated paths to recompute once `new_trunk` is written into the folder.
        regenerate: Vec<RegenRequest>,
        /// Migrations renamed to a free number.
        renumbered: Vec<Renumbered>,
        /// Files that entered under the name one side gave them.
        moved: Vec<Moved>,
    },
}

/// Merges the folder's work (`base` to `photo`) onto the trunk `tip`; any conflict refuses the plan.
pub fn land_plan(
    base: &Manifest,
    photo: &Manifest,
    tip: &Manifest,
    merger: &dyn ContentMerger,
) -> Result<LandPlan, Conflicts> {
    let result = merge_files(base, photo, tip, merger);
    if !result.conflicts.is_empty() {
        return Err(Conflicts(result.conflicts));
    }
    let changes_vs_tip = diff(tip, &result.merged);
    if changes_vs_tip.is_empty() {
        return Ok(LandPlan::Empty);
    }
    Ok(LandPlan::Changes {
        new_base: result.merged.clone(),
        new_trunk: result.merged,
        changes_vs_tip,
        joined: result.joined,
        regenerate: result.regenerate,
        renumbered: result.renumbered,
        moved: result.moved,
    })
}

/// How to bring a folder up to date with the trunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncPlan {
    /// What the folder holds now (its latest photo), the start of the `apply`.
    pub to_apply_from: Manifest,
    /// What the folder must hold afterwards: the photo merged with the tip.
    pub to_apply_to: Manifest,
    /// The folder's per-path base afterwards; conflicted paths keep their old base entry.
    pub new_base: Manifest,
    /// The changes that enter the folder (`to_apply_from` to `to_apply_to`).
    pub incoming: Vec<Change>,
    /// Paths left as they were in the folder, awaiting `resolve`.
    pub conflicts: Vec<FileConflict>,
    /// Paths a rule combined from both sides.
    pub joined: Vec<MergeNote>,
    /// Generated paths to recompute once `to_apply_to` is written into the folder.
    pub regenerate: Vec<RegenRequest>,
    /// Migrations renamed to a free number.
    pub renumbered: Vec<Renumbered>,
}

fn dirs(manifest: &Manifest) -> HashSet<&str> {
    let mut out = HashSet::new();
    for (path, entry) in &manifest.entries {
        let s = path.as_str();
        out.extend(s.match_indices('/').map(|(i, _)| &s[..i]));
        if entry.kind == EntryKind::Dir {
            out.insert(s);
        }
    }
    out
}

/// `side` (the folder's base, or what it holds) with the paths of `base` under a directory that
/// the trunk dropped for another spelling (`Dir` for `dir`) under the trunk's. Only for a folder
/// whose disk folds names, where both are one directory. Paths the base does not hold stay.
pub fn respell(side: &Manifest, base: &Manifest, tip: &Manifest) -> Manifest {
    let (old, now) = (dirs(base), dirs(tip));
    let new: HashMap<String, &str> = now.difference(&old).map(|d| (name_key(d), *d)).collect();
    let mut out = side.clone();
    if new.is_empty() {
        return out;
    }
    for (path, entry) in &side.entries {
        if !base.entries.contains_key(path) {
            continue;
        }
        let s = path.as_str();
        let own = (entry.kind == EntryKind::Dir).then_some(s.len());
        let mut ends: Vec<usize> = s.match_indices('/').map(|(i, _)| i).chain(own).collect();
        ends.reverse();
        let respelled = ends
            .into_iter()
            .filter(|end| !now.contains(&s[..*end]))
            .find_map(|end| {
                let to = new.get(&name_key(&s[..end]))?;
                RelPath::new(&format!("{to}{}", &s[end..])).ok()
            });
        if let Some(to) = respelled.filter(|to| !side.entries.contains_key(to)) {
            out.entries.remove(path);
            out.entries.insert(to, *entry);
        }
    }
    out
}

/// Plans bringing a folder up to date: merge its photo with the tip, rebase every clean path onto the tip.
pub fn sync_plan(
    base: &Manifest,
    photo: &Manifest,
    tip: &Manifest,
    merger: &dyn ContentMerger,
) -> SyncPlan {
    let result = merge_files(base, photo, tip, merger);
    let mut new_base = tip.clone();
    for conflict in &result.conflicts {
        match conflict.base {
            // A conflict about names has no base under the folder's new one.
            Some(entry) if conflict.rename.is_none() || conflict.mine.is_none() => {
                new_base.entries.insert(conflict.path.clone(), entry)
            }
            _ => new_base.entries.remove(&conflict.path),
        };
        // What it holds back keeps the old base, or the conflict would be gone the next time.
        for path in conflict.rename.iter().flat_map(RenameClash::held) {
            match base.get(path) {
                Some(entry) => new_base.entries.insert(path.clone(), *entry),
                None => new_base.entries.remove(path),
            };
        }
    }
    new_base.prune_dirs();
    SyncPlan {
        incoming: diff(photo, &result.merged),
        to_apply_from: photo.clone(),
        to_apply_to: result.merged,
        new_base,
        conflicts: result.conflicts,
        joined: result.joined,
        regenerate: result.regenerate,
        renumbered: result.renumbered,
    }
}

/// Which side wins a conflicted path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Take {
    /// Keep the folder's content.
    Mine,
    /// Replace the folder's content with the trunk's.
    Theirs,
}

/// What `resolve` asks of the folder's file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FolderAction {
    /// Leave the folder's file as it is.
    Keep,
    /// Write this entry's content.
    Write(Entry),
    /// Remove the path from the folder.
    Remove,
}

/// The result of resolving one conflicted path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolution {
    /// The resolved path.
    pub path: RelPath,
    /// The folder's base with this path moved to the trunk's entry.
    pub new_base: Manifest,
    /// What to do to the folder's file.
    pub folder: FolderAction,
}

/// Closes one conflict: the path's base becomes the trunk's entry, so the draft shows the folder's
/// content against the tip (`Mine`) or nothing (`Theirs`, after the folder takes the trunk's content).
pub fn resolve(base: &Manifest, tip: &Manifest, path: &RelPath, take: Take) -> Resolution {
    let theirs = tip.get(path).copied();
    let mut new_base = base.clone();
    match theirs {
        Some(entry) => new_base.entries.insert(path.clone(), entry),
        None => new_base.entries.remove(path),
    };
    new_base.prune_dirs();
    let folder = match (take, theirs) {
        (Take::Mine, _) => FolderAction::Keep,
        (Take::Theirs, Some(entry)) => FolderAction::Write(entry),
        (Take::Theirs, None) => FolderAction::Remove,
    };
    Resolution {
        path: path.clone(),
        new_base,
        folder,
    }
}

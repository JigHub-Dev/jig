use jig_core::{
    Conflicts, ContentMerger, FileConflict, LandPlan, MergeNote, RegenRequest, land_plan,
};
use jig_types::Manifest;

/// Undoing one change at the tip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Undo {
    /// The tip without the change.
    Tree {
        /// The merged tree (before any regeneration).
        tree: Manifest,
        /// Generated paths to recompute once the tree is written.
        regenerate: Vec<RegenRequest>,
        /// Paths a rule combined from both sides.
        joined: Vec<MergeNote>,
    },
    /// The tip already holds nothing of the change: there is nothing to undo.
    Nothing,
    /// Later changes touched the same places: not undoable cleanly.
    Conflicts(Vec<FileConflict>),
}

/// The tip with the change `before -> after` taken out: a three-way merge whose base is the changed
/// tree, whose "mine" is the tree before the change and whose "theirs" is the tip.
pub fn undo_change(
    before: &Manifest,
    after: &Manifest,
    tip: &Manifest,
    merger: &dyn ContentMerger,
) -> Undo {
    match land_plan(after, before, tip, merger) {
        Err(Conflicts(list)) => Undo::Conflicts(list),
        Ok(LandPlan::Empty) => Undo::Nothing,
        Ok(LandPlan::Changes {
            new_trunk,
            regenerate,
            joined,
            ..
        }) => Undo::Tree {
            tree: new_trunk,
            regenerate,
            joined,
        },
    }
}

/// Redoing one change on top of the tip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Redo {
    /// The tip with the change applied where it merges; conflicting paths keep the tip's version.
    pub tree: Manifest,
    /// Paths that could not be merged, with what clashes.
    pub conflicts: Vec<FileConflict>,
    /// Generated paths to recompute.
    pub regenerate: Vec<RegenRequest>,
}

/// The tip with the change `before -> after` applied (the draft a reverted author gets back): the
/// same merge as landing it. Conflicting paths keep the tip's version and are listed.
pub fn redo_change(
    before: &Manifest,
    after: &Manifest,
    tip: &Manifest,
    merger: &dyn ContentMerger,
) -> Redo {
    let result = jig_core::merge_files(before, after, tip, merger);
    // `merge_files` leaves a conflicting path at the folder's side; the draft keeps the tip's instead.
    let mut tree = result.merged;
    for conflict in &result.conflicts {
        match tip.get(&conflict.path) {
            Some(entry) => tree.entries.insert(conflict.path.clone(), *entry),
            None => tree.entries.remove(&conflict.path),
        };
    }
    tree.prune_dirs();
    Redo {
        tree,
        conflicts: result.conflicts,
        regenerate: result.regenerate,
    }
}

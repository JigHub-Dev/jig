//! Batch entry (contract F2 §B): joining several `land`s onto one tip and finding the culprits
//! when the shared gate fails. Pure logic over manifests; the server runs the commands.

use std::collections::BTreeMap;
use std::sync::Arc;

use jig_types::{Change, Entry, Manifest, RelPath};

use crate::sequence::SequenceOutcome;

use crate::follow::{History, Moved, RenameClash, Step};
use crate::merge::{ContentMerge, ContentMerger, FileConflict, MergeNote, RegenRequest};
use crate::plan::{LandPlan, land_plan};
use crate::sequence::Renumbered;

/// One change waiting to enter: the folder's base and its latest photo.
#[derive(Debug, Clone, Copy)]
pub struct BatchInput<'a> {
    /// The folder's per-path base.
    pub base: &'a Manifest,
    /// What the folder holds.
    pub photo: &'a Manifest,
}

/// A change that joined the batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedMember {
    /// Position of the change in the input list.
    pub index: usize,
    /// The trunk after this change and every member before it (before any regeneration).
    pub after: Arc<Manifest>,
    /// What this change added to the previous member's tree (or to the tip).
    pub changes: Vec<Change>,
    /// Paths a rule combined from both sides.
    pub joined: Vec<MergeNote>,
    /// Generated paths to recompute once the tree is written.
    pub regenerate: Vec<RegenRequest>,
    /// Migrations renamed to a free number.
    pub renumbered: Vec<Renumbered>,
    /// Files that entered under the name one side gave them.
    pub moved: Vec<Moved>,
}

/// Why a change did not join the batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rejection<E> {
    /// The change clashes with the tip or with an earlier member.
    Conflict {
        /// The paths that clash.
        conflicts: Vec<FileConflict>,
        /// For a path an earlier member of this batch changed, that member's input position;
        /// a path absent from the map clashes with the tip.
        blocking: BTreeMap<RelPath, usize>,
    },
    /// Nothing to enter: the tree already holds the folder's change.
    Empty,
    /// The caller's check refused the merged tree.
    Vetoed(E),
}

/// The outcome of merging a list of changes in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchPlan<E> {
    /// The changes that joined, in order.
    pub members: Vec<PlannedMember>,
    /// The ones that did not, with the input position.
    pub rejected: Vec<(usize, Rejection<E>)>,
}

/// The merger of the batch with the members already joined as the newest part of the history.
struct Ahead<'a> {
    merger: &'a dyn ContentMerger,
    history: &'a dyn History,
    joined: &'a [Step],
}

impl History for Ahead<'_> {
    fn since_removal(&self, path: &RelPath) -> Vec<Step> {
        let removes = |step: &Step| {
            step.changes
                .iter()
                .any(|c| c.path == *path && matches!(c.op, jig_types::ChangeOp::Delete(_)))
        };
        if let Some(at) = self.joined.iter().rposition(removes) {
            return self.joined[at..].to_vec();
        }
        let mut steps = self.history.since_removal(path);
        if !steps.is_empty() {
            steps.extend_from_slice(self.joined);
        }
        steps
    }

    fn follows(&self) -> bool {
        self.history.follows()
    }

    fn ignores(&self, path: &RelPath) -> bool {
        self.history.ignores(path)
    }

    fn spellings_are_apart(&self) -> bool {
        self.history.spellings_are_apart()
    }

    fn alike(&self, a: &Entry, b: &Entry) -> bool {
        self.history.alike(a, b)
    }
}

impl ContentMerger for Ahead<'_> {
    fn merge(
        &self,
        path: &RelPath,
        base: Option<&Entry>,
        mine: Option<&Entry>,
        theirs: Option<&Entry>,
    ) -> ContentMerge {
        self.merger.merge(path, base, mine, theirs)
    }

    fn after_merge(
        &self,
        base: &Manifest,
        mine: &Manifest,
        theirs: &Manifest,
        merged: &mut BTreeMap<RelPath, Entry>,
    ) -> SequenceOutcome {
        self.merger.after_merge(base, mine, theirs, merged)
    }

    fn history(&self) -> Option<&dyn History> {
        Some(self)
    }
}

/// Merges `inputs` in order over `tip`: each one against the tree the earlier members left. A change
/// that clashes, is already contained, or is vetoed leaves the batch without touching the tree.
/// `veto(position, tree before, merged tree)` lets the caller refuse a merged tree.
///
/// The result is what landing the same changes one at a time, in this order, would give.
pub fn plan_batch<E>(
    tip: &Manifest,
    inputs: &[BatchInput<'_>],
    merger: &dyn ContentMerger,
    veto: &mut dyn FnMut(usize, &Manifest, &Manifest) -> Result<(), E>,
) -> BatchPlan<E> {
    let mut last: Option<Arc<Manifest>> = None;
    let mut touched: BTreeMap<RelPath, usize> = BTreeMap::new();
    let mut members = Vec::new();
    let mut rejected = Vec::new();
    let mut joined_steps: Vec<Step> = Vec::new();
    for (index, input) in inputs.iter().enumerate() {
        let ahead = merger.history().map(|history| Ahead {
            merger,
            history,
            joined: &joined_steps,
        });
        let merger_now: &dyn ContentMerger = match &ahead {
            Some(ahead) => ahead,
            None => merger,
        };
        let acc = last.as_deref().unwrap_or(tip);
        match land_plan(input.base, input.photo, acc, merger_now) {
            Err(conflicts) => {
                let blocking = conflicts
                    .0
                    .iter()
                    .filter_map(|c| {
                        let held = c.rename.iter().flat_map(RenameClash::held);
                        std::iter::once(&c.path)
                            .chain(held)
                            .find_map(|p| touched.get(p))
                            .map(|i| (c.path.clone(), *i))
                    })
                    .collect();
                rejected.push((
                    index,
                    Rejection::Conflict {
                        conflicts: conflicts.0,
                        blocking,
                    },
                ));
            }
            Ok(LandPlan::Empty) => rejected.push((index, Rejection::Empty)),
            Ok(LandPlan::Changes {
                new_trunk,
                changes_vs_tip,
                joined,
                regenerate,
                renumbered,
                moved,
                ..
            }) => {
                if let Err(e) = veto(index, acc, &new_trunk) {
                    rejected.push((index, Rejection::Vetoed(e)));
                    continue;
                }
                for change in &changes_vs_tip {
                    touched.insert(change.path.clone(), index);
                }
                let after = Arc::new(new_trunk);
                members.push(PlannedMember {
                    index,
                    after: Arc::clone(&after),
                    changes: changes_vs_tip,
                    joined,
                    regenerate,
                    renumbered,
                    moved,
                });
                joined_steps.push(Step {
                    tx: None,
                    changes: Arc::new(
                        members
                            .last()
                            .map_or_else(Vec::new, |m: &PlannedMember| m.changes.clone()),
                    ),
                });
                last = Some(after);
            }
        }
    }
    BatchPlan { members, rejected }
}

/// What the culprit search needs from the world: the current list of members and a way to run the
/// gate (`check` plus delicate zones) on the tree of the first `n` of them.
pub trait BatchOps {
    /// How many members the list has now.
    fn members(&self) -> usize;
    /// Runs the gate on the tree of the first `n` members; `true` when it passes. One call is one
    /// run of the budget.
    fn run(&mut self, n: usize) -> bool;
    /// Takes the member at `pos` out of the list as the culprit. The members after it are joined
    /// again onto the shorter list (some may drop out of the list too).
    fn remove(&mut self, pos: usize);
}

/// How the culprit search ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settled {
    /// The first `commit` members of the final list are covered by a passing run and may enter.
    pub commit: usize,
    /// The members of the final list after `commit` have no verdict (the budget ran out).
    pub unverified: usize,
    /// How many gate runs were spent.
    pub runs: usize,
}

/// Finds the shortest failing prefix by binary search, removes its last member as the culprit, joins
/// the rest again and repeats, spending at most `max_runs` gate runs (the first one included).
///
/// Nothing is committed that no passing run covers: at the end `commit` members have a passing run
/// over their exact tree (or are the empty prefix, which is the tip itself) and the rest are
/// `unverified`. A list of one that fails is the culprit without another run.
pub fn settle(ops: &mut dyn BatchOps, max_runs: usize) -> Settled {
    let mut runs = 0usize;
    // The longest prefix of the current list a passing run covers; the tip (0) is trusted.
    let mut good = 0usize;
    loop {
        let len = ops.members();
        if len == good {
            return Settled {
                commit: len,
                unverified: 0,
                runs,
            };
        }
        if runs >= max_runs {
            return Settled {
                commit: good,
                unverified: len - good,
                runs,
            };
        }
        runs += 1;
        if ops.run(len) {
            return Settled {
                commit: len,
                unverified: 0,
                runs,
            };
        }
        // `lo` passes (or is the tip), `hi` fails: the member that closes `hi` is the culprit.
        let (mut lo, mut hi) = (good, len);
        while hi - lo > 1 {
            if runs >= max_runs {
                return Settled {
                    commit: lo,
                    unverified: len - lo,
                    runs,
                };
            }
            let mid = lo + (hi - lo) / 2;
            runs += 1;
            if ops.run(mid) {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        good = lo;
        ops.remove(hi - 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Members are `bad` flags; the gate fails when any member of the prefix is bad.
    struct Model {
        list: Vec<bool>,
        runs: Vec<usize>,
        removed: usize,
    }

    impl BatchOps for Model {
        fn members(&self) -> usize {
            self.list.len()
        }
        fn run(&mut self, n: usize) -> bool {
            self.runs.push(n);
            !self.list[..n].iter().any(|b| *b)
        }
        fn remove(&mut self, pos: usize) {
            assert!(self.list[pos], "only a bad member can be the culprit");
            self.list.remove(pos);
            self.removed += 1;
        }
    }

    fn model(bad: &[usize], n: usize) -> Model {
        Model {
            list: (0..n).map(|i| bad.contains(&i)).collect(),
            runs: Vec::new(),
            removed: 0,
        }
    }

    #[test]
    fn a_clean_batch_costs_one_run() {
        let mut m = model(&[], 30);
        let s = settle(&mut m, 12);
        assert_eq!((s.commit, s.unverified, s.runs), (30, 0, 1));
    }

    #[test]
    fn a_lone_failing_member_is_the_culprit_without_a_search() {
        let mut m = model(&[0], 1);
        let s = settle(&mut m, 12);
        assert_eq!((s.commit, s.runs, m.removed), (0, 1, 1));
    }

    #[test]
    fn one_culprit_in_thirty_stays_within_the_contract_bound() {
        for bad in 0..30 {
            let mut m = model(&[bad], 30);
            let s = settle(&mut m, 12);
            assert_eq!(s.commit, 29, "culprit {bad}");
            assert_eq!(m.removed, 1);
            assert!(s.runs <= 2 * 5 + 2, "culprit {bad} took {} runs", s.runs);
        }
    }

    #[test]
    fn a_budget_that_runs_out_commits_only_the_verified_prefix() {
        let mut m = model(&[20], 30);
        let s = settle(&mut m, 2);
        // The full run fails, one probe at 15 passes, then no budget is left.
        assert_eq!((s.commit, s.unverified, s.runs), (15, 15, 2));
        assert!(m.list[..s.commit].iter().all(|b| !b));
    }

    #[test]
    fn a_zero_member_list_needs_no_run() {
        let mut m = model(&[], 0);
        assert_eq!(settle(&mut m, 12).runs, 0);
    }
}

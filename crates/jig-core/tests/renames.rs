//! Following renames: each way two sides can disagree about a name.

mod common;

use std::sync::Arc;

use common::{m, p};
use jig_core::{
    BatchInput, Clash, ConflictKind, ContentMerge, ContentMerger, History, MergeResult, Step, diff,
    merge_files, plan_batch, resolve_rename, sync_plan,
};
use jig_types::{Entry, EntryKind, Hash, Manifest, RelPath};

/// A file with content `n`; two files look alike when they have the same `like`.
fn f(n: u8, like: u8) -> Entry {
    Entry {
        mode: None,
        kind: EntryKind::File { executable: false },
        hash: Hash([n; 32]),
        size: like as u64,
    }
}

/// A merger that knows the trunk went through `trees`, and joins no content.
struct Trunk(Vec<Step>);

impl Trunk {
    fn through(trees: &[&Manifest]) -> Trunk {
        Trunk(
            trees
                .windows(2)
                .enumerate()
                .map(|(i, w)| Step {
                    tx: Some(i as u64 + 1),
                    changes: Arc::new(diff(w[0], w[1])),
                })
                .collect(),
        )
    }
}

impl History for Trunk {
    fn since_removal(&self, path: &RelPath) -> Vec<Step> {
        let at = self.0.iter().rposition(|s| {
            s.changes
                .iter()
                .any(|c| c.path == *path && matches!(c.op, jig_types::ChangeOp::Delete(_)))
        });
        at.map_or_else(Vec::new, |at| self.0[at..].to_vec())
    }

    fn alike(&self, a: &Entry, b: &Entry) -> bool {
        a.size == b.size
    }
}

impl ContentMerger for Trunk {
    fn merge(
        &self,
        _: &RelPath,
        _: Option<&Entry>,
        _: Option<&Entry>,
        _: Option<&Entry>,
    ) -> ContentMerge {
        ContentMerge::NoMerge
    }

    fn history(&self) -> Option<&dyn History> {
        Some(self)
    }
}

fn run(base: &Manifest, mine: &Manifest, theirs: &Manifest) -> MergeResult {
    merge_files(base, mine, theirs, &Trunk::through(&[base, theirs]))
}

fn only(r: &MergeResult) -> (&str, ConflictKind, &Clash) {
    assert_eq!(r.conflicts.len(), 1, "{:?}", r.conflicts);
    let c = &r.conflicts[0];
    (c.path.as_str(), c.kind, &c.rename.as_ref().unwrap().clash)
}

/// Resolves the only conflict and merges again: nothing may be left, and the result is returned.
fn resolved(base: &Manifest, mine: &Manifest, theirs: &Manifest, take_theirs: bool) -> Manifest {
    let trunk = Trunk::through(&[base, theirs]);
    let r = merge_files(base, mine, theirs, &trunk);
    let c = &r.conflicts[0];
    let rename = c.rename.as_ref().unwrap();
    let (new_base, after) =
        resolve_rename(base, mine, theirs, &c.path, rename, take_theirs, &trunk);
    let again = merge_files(&new_base, &after, theirs, &trunk);
    assert!(again.conflicts.is_empty(), "{:?}", again.conflicts);
    again.merged
}

#[test]
fn an_edit_follows_the_trunks_rename_through_a_chain() {
    let base = m(&[("a", f(1, 1))]);
    let mid = m(&[("b", f(1, 1))]);
    let tip = m(&[("c", f(1, 1))]);
    let mine = m(&[("a", f(2, 1))]);
    let trunk = Trunk::through(&[&base, &mid, &tip]);
    let r = merge_files(&base, &mine, &tip, &trunk);
    assert!(r.conflicts.is_empty(), "{:?}", r.conflicts);
    assert_eq!(r.merged, m(&[("c", f(2, 1))]));
}

#[test]
fn a_rename_takes_the_trunks_edit_with_it() {
    let base = m(&[("a", f(1, 1))]);
    let r = run(&base, &m(&[("b", f(1, 1))]), &m(&[("a", f(2, 1))]));
    assert!(r.conflicts.is_empty(), "{:?}", r.conflicts);
    assert_eq!(r.merged, m(&[("b", f(2, 1))]));
}

#[test]
fn the_same_rename_on_both_sides_is_no_conflict() {
    let base = m(&[("a", f(1, 1))]);
    let moved = m(&[("b", f(1, 1))]);
    let r = run(&base, &moved, &moved);
    assert!(r.conflicts.is_empty(), "{:?}", r.conflicts);
    assert_eq!(r.merged, moved);
}

#[test]
fn two_renames_of_one_file_clash_and_never_leave_two() {
    let base = m(&[("a", f(1, 1))]);
    let mine = m(&[("b", f(1, 1))]);
    let tip = m(&[("c", f(1, 1))]);
    let r = run(&base, &mine, &tip);
    let (path, kind, clash) = only(&r);
    assert_eq!((path, kind), ("b", ConflictKind::ModifyModify));
    assert!(matches!(clash, Clash::BothRenamed { .. }));
    assert_eq!(r.merged, mine, "the trunk's name must not enter");
    assert_eq!(resolved(&base, &mine, &tip, true), tip);
    assert_eq!(resolved(&base, &mine, &tip, false), mine);
}

#[test]
fn delete_against_rename() {
    let base = m(&[("a", f(1, 1)), ("z", f(9, 9))]);
    let mine = m(&[("z", f(9, 9))]);
    let tip = m(&[("c", f(1, 1)), ("z", f(9, 9))]);
    let r = run(&base, &mine, &tip);
    let (path, kind, clash) = only(&r);
    assert_eq!((path, kind), ("a", ConflictKind::DeleteModify));
    assert!(matches!(clash, Clash::IDeleted { .. }));
    assert_eq!(r.merged, mine);
    assert_eq!(resolved(&base, &mine, &tip, true), tip);
    assert_eq!(resolved(&base, &mine, &tip, false), mine);
}

#[test]
fn rename_against_delete() {
    let base = m(&[("a", f(1, 1)), ("z", f(9, 9))]);
    let mine = m(&[("b", f(1, 1)), ("z", f(9, 9))]);
    let tip = m(&[("z", f(9, 9))]);
    let r = run(&base, &mine, &tip);
    let (path, kind, clash) = only(&r);
    assert_eq!((path, kind), ("b", ConflictKind::ModifyDelete));
    assert!(matches!(clash, Clash::TheyDeleted { .. }));
    assert_eq!(resolved(&base, &mine, &tip, true), tip);
    assert_eq!(resolved(&base, &mine, &tip, false), mine);
}

#[test]
fn a_file_added_to_a_folder_the_trunk_moved() {
    let base = m(&[("d/x", f(1, 1)), ("d/y", f(2, 2))]);
    let tip = m(&[("e/x", f(1, 1)), ("e/y", f(2, 2))]);
    let mine = m(&[("d/n", f(5, 5)), ("d/x", f(3, 1)), ("d/y", f(2, 2))]);
    let r = run(&base, &mine, &tip);
    let (path, kind, clash) = only(&r);
    assert_eq!((path, kind), ("d/n", ConflictKind::ModifyDelete));
    assert!(matches!(clash, Clash::FolderMoved { .. }));
    assert_eq!(
        r.merged, mine,
        "nothing of the move enters while it is open"
    );
    assert_eq!(
        resolved(&base, &mine, &tip, true),
        m(&[("e/n", f(5, 5)), ("e/x", f(3, 1)), ("e/y", f(2, 2))])
    );
    assert_eq!(
        resolved(&base, &mine, &tip, false),
        m(&[("d/n", f(5, 5)), ("e/x", f(3, 1)), ("e/y", f(2, 2))])
    );
}

#[test]
fn an_edit_in_a_moved_folder_follows() {
    let base = m(&[("d/x", f(1, 1)), ("d/y", f(2, 2))]);
    let tip = m(&[("e/x", f(1, 1)), ("e/y", f(2, 2))]);
    let mine = m(&[("d/x", f(3, 1)), ("d/y", f(2, 2))]);
    let r = run(&base, &mine, &tip);
    assert!(r.conflicts.is_empty(), "{:?}", r.conflicts);
    assert_eq!(r.merged, m(&[("e/x", f(3, 1)), ("e/y", f(2, 2))]));
}

#[test]
fn renames_that_differ_only_in_case() {
    let base = m(&[("Foo", f(1, 1))]);
    let lower = m(&[("foo", f(1, 1))]);
    let r = run(&base, &m(&[("Foo", f(2, 1))]), &lower);
    assert!(r.conflicts.is_empty(), "{:?}", r.conflicts);
    assert_eq!(r.merged, m(&[("foo", f(2, 1))]));

    let upper = m(&[("FOO", f(1, 1))]);
    let r = run(&base, &lower, &upper);
    assert_eq!(only(&r).0, "foo");
    assert_eq!(r.merged, lower);
    assert_eq!(resolved(&base, &lower, &upper, true), upper);
}

#[test]
fn two_files_that_end_with_one_name() {
    let base = m(&[("a", f(1, 1)), ("b", f(1, 1))]);
    let mine = m(&[("b", f(1, 1)), ("x", f(1, 1))]);
    let tip = m(&[("a", f(1, 1)), ("x", f(1, 1))]);
    let r = run(&base, &mine, &tip);
    let (path, kind, _) = only(&r);
    assert_eq!((path, kind), ("x", ConflictKind::AddAdd));
}

#[test]
fn what_is_not_clearly_a_rename_is_never_joined() {
    // Renamed and changed by the trunk: the edit stays a conflict.
    let base = m(&[("a", f(1, 1))]);
    let mine = m(&[("a", f(2, 1))]);
    let tip = m(&[("c", f(3, 1))]);
    let r = run(&base, &mine, &tip);
    assert_eq!(r.conflicts[0].kind, ConflictKind::ModifyDelete);
    assert_eq!(r.merged.get(&p("a")), Some(&f(2, 1)));
    // Two copies of what was removed: neither is taken.
    let tip = m(&[("c", f(1, 1)), ("d", f(1, 1))]);
    let r = run(&base, &mine, &tip);
    assert_eq!(r.conflicts[0].kind, ConflictKind::ModifyDelete);
    // An empty file is never followed.
    let empty = Entry { size: 0, ..f(7, 0) };
    let base = m(&[("a", empty)]);
    let r = run(&base, &m(&[("a", f(8, 1))]), &m(&[("c", empty)]));
    assert_eq!(r.conflicts[0].kind, ConflictKind::ModifyDelete);
    // Both removed it and neither rename is exact: a conflict, not two files.
    let base = m(&[("a", f(1, 1))]);
    let r = run(&base, &m(&[("b", f(2, 1))]), &m(&[("c", f(3, 1))]));
    assert_eq!(only(&r).0, "b");
    assert_eq!(r.merged, m(&[("b", f(2, 1))]));
}

#[test]
fn a_sync_keeps_the_clash_until_it_is_resolved() {
    let base = m(&[("a", f(1, 1))]);
    let mine = m(&[("b", f(1, 1))]);
    let tip = m(&[("c", f(1, 1))]);
    let trunk = Trunk::through(&[&base, &tip]);
    let first = sync_plan(&base, &mine, &tip, &trunk);
    let again = sync_plan(&first.new_base, &first.to_apply_to, &tip, &trunk);
    assert_eq!(again.conflicts, first.conflicts);
    assert_eq!(again.to_apply_to, mine);
}

#[test]
fn a_batch_gives_what_landing_one_by_one_gives() {
    let base = m(&[("a", f(1, 1))]);
    let rename = m(&[("b", f(1, 1))]);
    let edit = m(&[("a", f(2, 1))]);
    let other = m(&[("c", f(1, 1))]);
    let trunk = Trunk(Vec::new());
    let inputs = [&rename, &edit, &other].map(|photo| BatchInput { base: &base, photo });
    let plan = plan_batch::<()>(&base, &inputs, &trunk, &mut |_, _, _| Ok(()));
    assert_eq!(plan.members.len(), 2);
    assert_eq!(*plan.members[1].after, m(&[("b", f(2, 1))]));
    assert_eq!(plan.rejected.len(), 1);
    assert_eq!(plan.rejected[0].0, 2);
}

#[test]
fn both_sides_moving_copies_the_same_way_is_no_conflict() {
    let base = m(&[("d/l", f(1, 1)), ("d/s/l", f(1, 1))]);
    let moved = m(&[("e/l", f(1, 1)), ("e/s/l", f(1, 1))]);
    let r = run(&base, &moved, &moved);
    assert!(r.conflicts.is_empty(), "{:?}", r.conflicts);
    assert_eq!(r.merged, moved);
}

#[test]
fn without_records_of_the_removal_nothing_changes() {
    let base = m(&[("a", f(1, 1))]);
    let mine = m(&[("b", f(1, 1))]);
    let tip = m(&[("c", f(1, 1))]);
    let r = merge_files(&base, &mine, &tip, &Trunk(Vec::new()));
    assert!(r.conflicts.is_empty(), "{:?}", r.conflicts);
    assert_eq!(r.merged, m(&[("b", f(1, 1)), ("c", f(1, 1))]));
}

mod common;

use common::*;
use jig_core::{
    ConflictKind, FolderAction, LandPlan, NoContentMerge, Take, diff, draft, land_plan,
    merge_files, resolve, sync_plan, touches,
};
use jig_types::{ChangeOp, Manifest};

fn kinds(conflicts: &[jig_core::FileConflict]) -> Vec<(String, ConflictKind)> {
    conflicts
        .iter()
        .map(|c| (c.path.to_string(), c.kind))
        .collect()
}

#[test]
fn diff_is_sorted_and_classified() {
    let a = m(&[("a", file(1)), ("b", file(2)), ("c", file(3))]);
    let b = m(&[("a", file(1)), ("b", file(9)), ("d", file(4))]);
    let changes = diff(&a, &b);
    let paths: Vec<_> = changes.iter().map(|c| c.path.as_str()).collect();
    assert_eq!(paths, ["b", "c", "d"]);
    assert!(matches!(changes[0].op, ChangeOp::Modify { .. }));
    assert!(matches!(changes[1].op, ChangeOp::Delete(_)));
    assert!(matches!(changes[2].op, ChangeOp::Add(_)));
    assert_eq!(draft(&a, &b), changes);
    assert_eq!(apply(&a, &changes), b);
}

#[test]
fn modify_modify_conflict_keeps_mine() {
    let base = m(&[("f", file(1))]);
    let mine = m(&[("f", file(2))]);
    let theirs = m(&[("f", file(3))]);
    let r = merge_files(&base, &mine, &theirs, &NoContentMerge);
    assert_eq!(
        kinds(&r.conflicts),
        [("f".into(), ConflictKind::ModifyModify)]
    );
    assert_eq!(r.merged, mine);
    assert!(r.taken_from_theirs.is_empty());
    assert!(r.kept_mine.is_empty());
    let c = &r.conflicts[0];
    assert_eq!(
        (c.base, c.mine, c.theirs),
        (Some(file(1)), Some(file(2)), Some(file(3)))
    );
}

#[test]
fn modify_delete_and_delete_modify() {
    let base = m(&[("f", file(1)), ("g", file(1))]);
    let mine = m(&[("f", file(2))]);
    let theirs = m(&[("g", file(2))]);
    let r = merge_files(&base, &mine, &theirs, &NoContentMerge);
    assert_eq!(
        kinds(&r.conflicts),
        [
            ("f".into(), ConflictKind::ModifyDelete),
            ("g".into(), ConflictKind::DeleteModify)
        ]
    );
    let base = m(&[("f", file(1))]);
    let r = merge_files(&base, &m(&[("f", file(2))]), &m(&[]), &NoContentMerge);
    assert_eq!(
        kinds(&r.conflicts),
        [("f".into(), ConflictKind::ModifyDelete)]
    );
    assert_eq!(r.merged, m(&[("f", file(2))]));
    let r = merge_files(&base, &m(&[]), &m(&[("f", file(2))]), &NoContentMerge);
    assert_eq!(
        kinds(&r.conflicts),
        [("f".into(), ConflictKind::DeleteModify)]
    );
    assert_eq!(r.merged, m(&[]));
}

#[test]
fn add_add_conflict_and_identical_add() {
    let base = m(&[]);
    let r = merge_files(
        &base,
        &m(&[("n", file(1))]),
        &m(&[("n", file(2))]),
        &NoContentMerge,
    );
    assert_eq!(kinds(&r.conflicts), [("n".into(), ConflictKind::AddAdd)]);
    let r = merge_files(
        &base,
        &m(&[("n", file(1))]),
        &m(&[("n", file(1))]),
        &NoContentMerge,
    );
    assert!(r.conflicts.is_empty());
    assert_eq!(r.merged, m(&[("n", file(1))]));
}

#[test]
fn same_change_and_one_sided_changes() {
    let base = m(&[
        ("a", file(1)),
        ("b", file(1)),
        ("c", file(1)),
        ("d", file(1)),
    ]);
    let mine = m(&[("a", file(2)), ("b", file(1)), ("c", file(5))]);
    let theirs = m(&[
        ("a", file(2)),
        ("b", file(3)),
        ("c", file(1)),
        ("d", file(1)),
        ("e", file(7)),
    ]);
    let r = merge_files(&base, &mine, &theirs, &NoContentMerge);
    assert!(r.conflicts.is_empty());
    // a: both same; b: theirs; c: mine; d: mine deleted, theirs unchanged; e: theirs added.
    assert_eq!(
        r.merged,
        m(&[
            ("a", file(2)),
            ("b", file(3)),
            ("c", file(5)),
            ("e", file(7))
        ])
    );
    let taken: Vec<_> = r.taken_from_theirs.iter().map(|p| p.as_str()).collect();
    assert_eq!(taken, ["b", "e"]);
    let kept: Vec<_> = r.kept_mine.iter().map(|p| p.as_str()).collect();
    assert_eq!(kept, ["a", "c", "d"]);
}

#[test]
fn file_versus_directory_both_directions() {
    // Theirs adds a file where mine has a directory's content.
    let base = m(&[("p/x", file(1))]);
    let mine = m(&[("p/x", file(1)), ("p/y", file(2))]);
    let theirs = m(&[("p", file(9))]);
    let r = merge_files(&base, &mine, &theirs, &NoContentMerge);
    // p/x: mine unchanged, theirs deleted => taken; p: theirs file clashes with mine's p/y.
    assert_eq!(
        kinds(&r.conflicts),
        [("p".into(), ConflictKind::FileDirectory)]
    );
    assert_valid(&r.merged);
    assert!(r.merged.get(&p("p/y")).is_some());

    // Mine adds a file, theirs adds files under it.
    let base = m(&[]);
    let mine = m(&[("p", file(1))]);
    let theirs = m(&[("p/a", file(2)), ("p/b", file(3))]);
    let r = merge_files(&base, &mine, &theirs, &NoContentMerge);
    assert_eq!(
        kinds(&r.conflicts),
        [
            ("p/a".into(), ConflictKind::FileDirectory),
            ("p/b".into(), ConflictKind::FileDirectory)
        ]
    );
    assert_eq!(r.merged, mine);
    assert_valid(&r.merged);
}

#[test]
fn file_replaced_by_directory_on_theirs_with_untouched_mine_is_clean() {
    let base = m(&[("p", file(1))]);
    let theirs = m(&[("p/x", file(2))]);
    let r = merge_files(&base, &base, &theirs, &NoContentMerge);
    assert!(r.conflicts.is_empty());
    assert_eq!(r.merged, theirs);
}

#[test]
fn modified_file_blocks_theirs_directory() {
    let base = m(&[("p", file(1))]);
    let mine = m(&[("p", file(2))]);
    let theirs = m(&[("p/x", file(3))]);
    let r = merge_files(&base, &mine, &theirs, &NoContentMerge);
    assert_eq!(
        kinds(&r.conflicts),
        [
            ("p".into(), ConflictKind::ModifyDelete),
            ("p/x".into(), ConflictKind::FileDirectory)
        ]
    );
    assert_eq!(r.merged, mine);
}

#[test]
fn case_variants_added_on_both_sides_conflict() {
    let base = m(&[]);
    let r = merge_files(
        &base,
        &m(&[("Readme", file(1))]),
        &m(&[("README", file(2))]),
        &NoContentMerge,
    );
    assert_eq!(
        kinds(&r.conflicts),
        [("README".into(), ConflictKind::CaseCollision)]
    );
    assert_valid(&r.merged);
}

#[test]
fn exec_bit_and_symlink_changes_are_ordinary() {
    let base = m(&[("s", file(1)), ("l", link(1))]);
    // Mine flips only the exec bit, theirs untouched: kept.
    let mine = m(&[("s", exec(1)), ("l", link(1))]);
    let r = merge_files(&base, &mine, &base, &NoContentMerge);
    assert!(r.conflicts.is_empty());
    assert_eq!(r.merged, mine);
    // Theirs retargets the link, mine untouched: taken.
    let theirs = m(&[("s", file(1)), ("l", link(2))]);
    let r = merge_files(&base, &base, &theirs, &NoContentMerge);
    assert_eq!(r.merged, theirs);
    // File replaced by a symlink on one side, content change on the other: conflict.
    let r = merge_files(
        &base,
        &m(&[("s", link(1)), ("l", link(1))]),
        &m(&[("s", file(7)), ("l", link(1))]),
        &NoContentMerge,
    );
    assert_eq!(
        kinds(&r.conflicts),
        [("s".into(), ConflictKind::ModifyModify)]
    );
    // Same exec flip on both sides: no conflict.
    let r = merge_files(&base, &mine, &mine, &NoContentMerge);
    assert!(r.conflicts.is_empty());
    // The diff reports an exec-only change as a modification.
    assert!(matches!(diff(&base, &mine)[0].op, ChangeOp::Modify { .. }));
}

#[test]
fn content_merger_resolves_double_changes() {
    let base = m(&[("f", file(1))]);
    let r = merge_files(
        &base,
        &m(&[("f", file(2))]),
        &m(&[("f", file(3))]),
        &PreferTheirs,
    );
    assert!(r.conflicts.is_empty());
    assert_eq!(r.merged, m(&[("f", file(3))]));
    assert_eq!(r.taken_from_theirs.len(), 1);
}

#[test]
fn land_empty_draft_and_draft_already_in_tip() {
    let base = m(&[("a", file(1))]);
    let tip = m(&[("a", file(1)), ("b", file(2))]);
    assert_eq!(
        land_plan(&base, &base, &tip, &NoContentMerge),
        Ok(LandPlan::Empty)
    );
    // Folder made exactly the change the trunk already has.
    let photo = m(&[("a", file(1)), ("b", file(2))]);
    assert_eq!(
        land_plan(&base, &photo, &tip, &NoContentMerge),
        Ok(LandPlan::Empty)
    );
}

#[test]
fn land_merges_onto_moved_tip() {
    let base = m(&[("a", file(1)), ("b", file(1))]);
    let photo = m(&[("a", file(2)), ("b", file(1))]);
    let tip = m(&[("a", file(1)), ("b", file(3))]);
    let Ok(LandPlan::Changes {
        new_trunk,
        changes_vs_tip,
        new_base,
        ..
    }) = land_plan(&base, &photo, &tip, &NoContentMerge)
    else {
        panic!("expected a plan");
    };
    assert_eq!(new_trunk, m(&[("a", file(2)), ("b", file(3))]));
    assert_eq!(changes_vs_tip.len(), 1);
    assert_eq!(changes_vs_tip[0].path.as_str(), "a");
    assert_eq!(new_base, new_trunk);
}

#[test]
fn land_with_conflict_is_refused() {
    let base = m(&[("a", file(1))]);
    let err = land_plan(
        &base,
        &m(&[("a", file(2))]),
        &m(&[("a", file(3))]),
        &NoContentMerge,
    )
    .unwrap_err();
    assert_eq!(kinds(&err.0), [("a".into(), ConflictKind::ModifyModify)]);
}

#[test]
fn sync_conflicted_path_keeps_old_base_and_folder_content() {
    let base = m(&[("a", file(1)), ("b", file(1)), ("c", file(1))]);
    let photo = m(&[
        ("a", file(2)),
        ("b", file(1)),
        ("c", file(1)),
        ("n", file(5)),
    ]);
    let tip = m(&[("a", file(3)), ("b", file(4)), ("c", file(1))]);
    let plan = sync_plan(&base, &photo, &tip, &NoContentMerge);
    assert_eq!(
        kinds(&plan.conflicts),
        [("a".into(), ConflictKind::ModifyModify)]
    );
    assert_eq!(plan.to_apply_from, photo);
    assert_eq!(
        plan.to_apply_to,
        m(&[
            ("a", file(2)),
            ("b", file(4)),
            ("c", file(1)),
            ("n", file(5))
        ])
    );
    assert_eq!(
        plan.new_base,
        m(&[("a", file(1)), ("b", file(4)), ("c", file(1))])
    );
    let incoming: Vec<_> = plan.incoming.iter().map(|c| c.path.as_str()).collect();
    assert_eq!(incoming, ["b"]);

    // A second sync after applying the plan reports the same conflict and nothing new.
    let again = sync_plan(&plan.new_base, &plan.to_apply_to, &tip, &NoContentMerge);
    assert_eq!(again.conflicts, plan.conflicts);
    assert!(again.incoming.is_empty());
    assert_eq!(again.new_base, plan.new_base);
}

#[test]
fn resolve_mine_and_theirs() {
    let base = m(&[("a", file(1))]);
    let photo = m(&[("a", file(2))]);
    let tip = m(&[("a", file(3))]);
    let plan = sync_plan(&base, &photo, &tip, &NoContentMerge);

    let mine = resolve(&plan.new_base, &tip, &p("a"), Take::Mine);
    assert_eq!(mine.folder, FolderAction::Keep);
    assert_eq!(mine.new_base, tip);
    // The draft is now folder-vs-tip, and landing wins over the tip.
    let Ok(LandPlan::Changes { new_trunk, .. }) =
        land_plan(&mine.new_base, &photo, &tip, &NoContentMerge)
    else {
        panic!("expected a plan");
    };
    assert_eq!(new_trunk, photo);

    let theirs = resolve(&plan.new_base, &tip, &p("a"), Take::Theirs);
    assert_eq!(theirs.folder, FolderAction::Write(file(3)));
    assert_eq!(theirs.new_base, tip);
}

#[test]
fn resolve_theirs_of_deleted_path_removes_it() {
    let base = m(&[("a", file(1))]);
    let tip = m(&[]);
    let r = resolve(&base, &tip, &p("a"), Take::Theirs);
    assert_eq!(r.folder, FolderAction::Remove);
    assert_eq!(r.new_base, tip);
    let r = resolve(&base, &tip, &p("a"), Take::Mine);
    assert_eq!(r.new_base, tip);
}

#[test]
fn sync_with_file_directory_conflict_has_valid_base() {
    let base = m(&[("p", file(1))]);
    let photo = m(&[("p", file(2))]);
    let tip = m(&[("p/x", file(3))]);
    let plan = sync_plan(&base, &photo, &tip, &NoContentMerge);
    assert_valid(&plan.new_base);
    assert_valid(&plan.to_apply_to);
    assert_eq!(plan.new_base, base);
    assert_eq!(plan.to_apply_to, photo);
}

#[test]
fn touches_cases() {
    let ch = |from: &Manifest, to: &Manifest| diff(from, to);
    let e = m(&[]);
    let a = ch(&e, &m(&[("src/a.rs", file(1))]));
    assert!(touches(&a, &ch(&e, &m(&[("src/a.rs", file(2))]))));
    assert!(!touches(&a, &ch(&e, &m(&[("src/b.rs", file(2))]))));
    assert!(!touches(&a, &ch(&e, &m(&[("src/a.rs.bak", file(2))]))));
    assert!(!touches(&a, &ch(&e, &m(&[("src/a", file(2))]))));
    // File-vs-directory prefix, both directions.
    let f = ch(&e, &m(&[("src", file(1))]));
    assert!(touches(&a, &f));
    assert!(touches(&f, &a));
    assert!(!touches(&[], &a));
}

#[test]
fn conflict_never_changes_the_trunk_in_a_land() {
    let base = m(&[("a", file(1)), ("b", file(1))]);
    let tip = m(&[("a", file(3)), ("b", file(1))]);
    let photo = m(&[("a", file(2)), ("b", file(2))]);
    assert!(land_plan(&base, &photo, &tip, &NoContentMerge).is_err());
}

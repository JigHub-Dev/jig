mod common;

use std::collections::HashSet;

use common::*;
use jig_core::{LandPlan, NoContentMerge, diff, land_plan, merge_files, sync_plan, touches};
use jig_types::Manifest;

const CASES: u64 = 4000;

fn trunk_after(plan: Result<LandPlan, jig_core::Conflicts>, tip: &Manifest) -> Manifest {
    match plan.expect("no conflicts expected") {
        LandPlan::Empty => tip.clone(),
        LandPlan::Changes { new_trunk, .. } => new_trunk,
    }
}

#[test]
fn diff_round_trips_and_is_sorted() {
    let mut rng = Rng::new(1);
    for _ in 0..CASES {
        let a = random_manifest(&mut rng);
        let b = random_edit(&mut rng, &a, 40);
        let changes = diff(&a, &b);
        assert_eq!(apply(&a, &changes), b);
        assert!(changes.windows(2).all(|w| w[0].path < w[1].path));
        assert!(diff(&a, &a).is_empty());
    }
}

#[test]
fn merge_with_unchanged_side_is_identity() {
    let mut rng = Rng::new(2);
    for _ in 0..CASES {
        let base = random_manifest(&mut rng);
        let x = random_edit(&mut rng, &base, 40);
        let r = merge_files(&base, &x, &base, &NoContentMerge);
        assert!(r.conflicts.is_empty());
        assert_eq!(r.merged, x);
        assert!(r.taken_from_theirs.is_empty());
        let r = merge_files(&base, &base, &x, &NoContentMerge);
        assert!(r.conflicts.is_empty());
        assert_eq!(r.merged, x);
    }
}

#[test]
fn nothing_from_mine_is_ever_lost() {
    let mut rng = Rng::new(3);
    let mut with_conflicts = 0;
    for case in 0..CASES {
        let base = random_manifest(&mut rng);
        let mine = random_edit(&mut rng, &base, 35);
        let theirs = random_edit(&mut rng, &base, 35);
        let r = if case % 4 == 3 {
            merge_files(&base, &mine, &theirs, &PreferTheirs)
        } else {
            merge_files(&base, &mine, &theirs, &NoContentMerge)
        };
        assert_valid(&r.merged);
        let conflicted: HashSet<_> = r.conflicts.iter().map(|c| c.path.clone()).collect();
        if !conflicted.is_empty() {
            with_conflicts += 1;
        }
        let prefer_theirs = case % 4 == 3;
        for change in diff(&base, &mine) {
            let kept = r.merged.get(&change.path) == mine.get(&change.path);
            let same_as_theirs = theirs.get(&change.path) == mine.get(&change.path);
            assert!(
                conflicted.contains(&change.path) || kept || prefer_theirs,
                "lost {} (case {case})",
                change.path
            );
            assert!(!same_as_theirs || kept);
        }
        for c in &r.conflicts {
            assert_eq!(r.merged.get(&c.path), mine.get(&c.path));
        }
        // Whatever the trunk changed and the folder did not touch comes through, unless blocked.
        for change in diff(&base, &theirs) {
            if mine.get(&change.path) == base.get(&change.path)
                && !conflicted.contains(&change.path)
            {
                assert_eq!(r.merged.get(&change.path), theirs.get(&change.path));
            }
        }
        let taken: HashSet<_> = r.taken_from_theirs.iter().cloned().collect();
        let differ: HashSet<_> = diff(&mine, &r.merged).into_iter().map(|c| c.path).collect();
        assert_eq!(taken, differ);
    }
    assert!(
        with_conflicts > CASES / 10,
        "generator should exercise conflicts"
    );
}

#[test]
fn landing_disjoint_work_commutes_and_folders_converge() {
    let mut rng = Rng::new(4);
    let mut checked = 0;
    for _ in 0..CASES {
        let base = random_manifest(&mut rng);
        let work_a = random_edit(&mut rng, &base, 25);
        let work_b = random_edit(&mut rng, &base, 25);
        if touches(&diff(&base, &work_a), &diff(&base, &work_b)) {
            continue;
        }
        checked += 1;

        // A lands, then B.
        let plan_a = land_plan(&base, &work_a, &base, &NoContentMerge);
        let tip1 = trunk_after(plan_a, &base);
        let plan_b = land_plan(&base, &work_b, &tip1, &NoContentMerge);
        let tip_ab = trunk_after(plan_b, &tip1);

        // B lands, then A.
        let plan_b = land_plan(&base, &work_b, &base, &NoContentMerge);
        let tip1b = trunk_after(plan_b, &base);
        let plan_a = land_plan(&base, &work_a, &tip1b, &NoContentMerge);
        let tip_ba = trunk_after(plan_a, &tip1b);
        assert_eq!(tip_ab, tip_ba);
        assert_valid(&tip_ab);

        // Folder A (which landed first and now holds tip1) syncs to the final tip.
        let sync_a = sync_plan(&tip1, &tip1, &tip_ab, &NoContentMerge);
        assert!(sync_a.conflicts.is_empty());
        assert_eq!(sync_a.to_apply_to, tip_ab);
        assert_eq!(sync_a.new_base, tip_ab);

        // Folder B syncs before landing, then lands: the trunk is the same, and nothing is left to do.
        let sync_b = sync_plan(&base, &work_b, &tip1, &NoContentMerge);
        assert!(sync_b.conflicts.is_empty());
        let after_sync = sync_b.to_apply_to.clone();
        let landed = land_plan(&sync_b.new_base, &after_sync, &tip1, &NoContentMerge);
        assert_eq!(trunk_after(landed, &tip1), tip_ab);
        // Two folders that both end up synced hold identical manifests.
        let resync = sync_plan(&sync_b.new_base, &after_sync, &tip_ab, &NoContentMerge);
        assert_eq!(resync.to_apply_to, tip_ab);
    }
    assert!(
        checked > CASES / 10,
        "only {checked} disjoint cases generated"
    );
}

#[test]
fn land_never_loses_trunk_work_and_conflicts_leave_no_plan() {
    let mut rng = Rng::new(5);
    let (mut refused, mut landed) = (0, 0);
    for _ in 0..CASES {
        let base = random_manifest(&mut rng);
        let photo = random_edit(&mut rng, &base, 30);
        let tip = random_edit(&mut rng, &base, 30);
        match land_plan(&base, &photo, &tip, &NoContentMerge) {
            Err(conflicts) => {
                refused += 1;
                assert!(!conflicts.0.is_empty());
                // A conflict is a real double change, or a structural clash.
                let r = merge_files(&base, &photo, &tip, &NoContentMerge);
                assert_eq!(r.conflicts, conflicts.0);
            }
            Ok(plan) => {
                landed += 1;
                let new_trunk = match plan {
                    LandPlan::Empty => tip.clone(),
                    LandPlan::Changes {
                        new_trunk,
                        changes_vs_tip,
                        new_base,
                        ..
                    } => {
                        assert_eq!(apply(&tip, &changes_vs_tip), new_trunk);
                        assert!(!changes_vs_tip.is_empty());
                        assert_eq!(new_base, new_trunk);
                        new_trunk
                    }
                };
                assert_valid(&new_trunk);
                // Every path the folder changed is in the trunk with the folder's entry.
                for change in diff(&base, &photo) {
                    assert_eq!(new_trunk.get(&change.path), photo.get(&change.path));
                }
                // Every path only the trunk changed is untouched.
                for change in diff(&base, &tip) {
                    if photo.get(&change.path) == base.get(&change.path) {
                        assert_eq!(new_trunk.get(&change.path), tip.get(&change.path));
                    }
                }
            }
        }
    }
    assert!(
        refused > 100 && landed > 100,
        "refused {refused}, landed {landed}"
    );
}

#[test]
fn sync_plans_are_consistent_and_idempotent() {
    let mut rng = Rng::new(6);
    let mut conflicted_cases = 0;
    for _ in 0..CASES {
        let base = random_manifest(&mut rng);
        let photo = random_edit(&mut rng, &base, 30);
        let tip = random_edit(&mut rng, &base, 30);
        let plan = sync_plan(&base, &photo, &tip, &NoContentMerge);
        assert_valid(&plan.to_apply_to);
        assert_valid(&plan.new_base);
        assert_eq!(apply(&photo, &plan.incoming), plan.to_apply_to);
        let conflicted: HashSet<_> = plan.conflicts.iter().map(|c| c.path.clone()).collect();
        if !conflicted.is_empty() {
            conflicted_cases += 1;
        }
        for c in &plan.conflicts {
            assert_eq!(plan.new_base.get(&c.path), base.get(&c.path));
            assert_eq!(plan.to_apply_to.get(&c.path), photo.get(&c.path));
        }
        for (path, entry) in tip.entries.iter() {
            if !conflicted.contains(path) {
                assert_eq!(plan.new_base.get(path), Some(entry));
            }
        }
        // The folder's own work is still a draft against the new base.
        for change in diff(&base, &photo) {
            if !conflicted.contains(&change.path) {
                assert_eq!(plan.to_apply_to.get(&change.path), photo.get(&change.path));
            }
        }
        // Syncing again to the same tip changes nothing.
        let again = sync_plan(&plan.new_base, &plan.to_apply_to, &tip, &NoContentMerge);
        assert!(again.incoming.is_empty());
        assert_eq!(again.conflicts, plan.conflicts);
        assert_eq!(again.new_base, plan.new_base);
        // A conflicted path can never land silently.
        if !conflicted.is_empty() {
            assert!(land_plan(&plan.new_base, &plan.to_apply_to, &tip, &NoContentMerge).is_err());
        }
    }
    assert!(conflicted_cases > CASES / 10);
}

#[test]
fn touches_matches_a_naive_oracle() {
    let mut rng = Rng::new(7);
    let mut hits = 0;
    for _ in 0..CASES {
        let base = random_manifest(&mut rng);
        let a = diff(&base, &random_edit(&mut rng, &base, 15));
        let b = diff(&base, &random_edit(&mut rng, &base, 15));
        let prefixes = |s: &str| -> Vec<String> {
            let mut out: Vec<String> = s
                .match_indices('/')
                .map(|(i, _)| s[..i].to_string())
                .collect();
            out.push(s.to_string());
            out
        };
        let oracle = a.iter().any(|x| {
            b.iter().any(|y| {
                let (xp, yp) = (prefixes(x.path.as_str()), prefixes(y.path.as_str()));
                let (xs, ys) = (x.path.as_str(), y.path.as_str());
                let nested = xs == ys
                    || xs.starts_with(&format!("{ys}/"))
                    || ys.starts_with(&format!("{xs}/"));
                // Some prefix is equal up to letter case but not exactly.
                let case_only = xp.iter().any(|u| {
                    yp.iter()
                        .any(|v| u != v && u.to_lowercase() == v.to_lowercase())
                });
                nested || case_only
            })
        });
        assert_eq!(touches(&a, &b), oracle);
        assert_eq!(touches(&b, &a), oracle);
        hits += usize::from(oracle);
    }
    assert!(hits > 100);
}

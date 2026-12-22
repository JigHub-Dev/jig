//! Properties of the batch logic (contract F2 §B.9 and the task's point 3): the culprit search finds
//! exactly the culprits, nothing enters without a passing run, and a batch equals landing one by one.

mod common;

use common::*;
use jig_core::{
    BatchInput, BatchOps, LandPlan, NoContentMerge, Rejection, land_plan, plan_batch, settle,
};
use jig_types::Manifest;

const CASES: u64 = 3000;

/// The gate fails when the prefix holds any bad member.
struct AnyBad {
    list: Vec<(usize, bool)>,
    removed: Vec<usize>,
    runs: usize,
}

impl BatchOps for AnyBad {
    fn members(&self) -> usize {
        self.list.len()
    }
    fn run(&mut self, n: usize) -> bool {
        self.runs += 1;
        self.list[..n].iter().all(|(_, bad)| !bad)
    }
    fn remove(&mut self, pos: usize) {
        let (id, bad) = self.list.remove(pos);
        assert!(bad, "member {id} is not bad but was named the culprit");
        self.removed.push(id);
    }
}

#[test]
fn the_search_finds_exactly_the_bad_members() {
    let mut rng = Rng::new(11);
    for _ in 0..CASES {
        let n = rng.below(41) as usize;
        let bad_pct = [0, 5, 20, 60][rng.below(4) as usize];
        let list: Vec<(usize, bool)> = (0..n).map(|i| (i, rng.chance(bad_pct))).collect();
        let bad: Vec<usize> = list.iter().filter(|(_, b)| *b).map(|(i, _)| *i).collect();
        let mut ops = AnyBad {
            list,
            removed: Vec::new(),
            runs: 0,
        };
        let settled = settle(&mut ops, usize::MAX);
        let mut found = ops.removed.clone();
        found.sort_unstable();
        assert_eq!(found, bad, "culprits of {n} members");
        assert_eq!((settled.commit, settled.unverified), (n - bad.len(), 0));
        assert_eq!(settled.runs, ops.runs);
        // Each culprit costs one binary search and the survivors one more run.
        let bound = (bad.len() + 1) * (n.max(2).ilog2() as usize + 2);
        assert!(
            settled.runs <= bound,
            "{} runs for {n} members",
            settled.runs
        );
    }
}

#[test]
fn a_limited_budget_never_commits_a_bad_member() {
    let mut rng = Rng::new(12);
    for _ in 0..CASES {
        let n = rng.below(41) as usize;
        let list: Vec<(usize, bool)> = (0..n).map(|i| (i, rng.chance(15))).collect();
        let budget = 1 + rng.below(12) as usize;
        let mut ops = AnyBad {
            list,
            removed: Vec::new(),
            runs: 0,
        };
        let settled = settle(&mut ops, budget);
        assert!(settled.runs <= budget);
        assert_eq!(settled.commit + settled.unverified, ops.list.len());
        assert!(
            ops.list[..settled.commit].iter().all(|(_, bad)| !bad),
            "a bad member would enter"
        );
    }
}

/// The gate fails when two particular members are both in the prefix (an interaction).
struct Pair {
    list: Vec<usize>,
    pair: (usize, usize),
    removed: Vec<usize>,
}

impl BatchOps for Pair {
    fn members(&self) -> usize {
        self.list.len()
    }
    fn run(&mut self, n: usize) -> bool {
        let has = |x: usize| self.list[..n].contains(&x);
        !(has(self.pair.0) && has(self.pair.1))
    }
    fn remove(&mut self, pos: usize) {
        self.removed.push(self.list.remove(pos));
    }
}

#[test]
fn an_interaction_costs_the_later_member_only() {
    let mut rng = Rng::new(13);
    for _ in 0..CASES {
        let n = 2 + rng.below(30) as usize;
        let a = rng.below(n as u64) as usize;
        let mut b = rng.below(n as u64) as usize;
        if a == b {
            b = (b + 1) % n;
        }
        let mut ops = Pair {
            list: (0..n).collect(),
            pair: (a, b),
            removed: Vec::new(),
        };
        let settled = settle(&mut ops, usize::MAX);
        assert_eq!(ops.removed, vec![a.max(b)]);
        assert_eq!(settled.commit, n - 1);
    }
}

fn plan_one_by_one(tip: &Manifest, inputs: &[BatchInput<'_>]) -> (Manifest, Vec<usize>) {
    let mut acc = tip.clone();
    let mut entered = Vec::new();
    for (i, input) in inputs.iter().enumerate() {
        if let Ok(LandPlan::Changes { new_trunk, .. }) =
            land_plan(input.base, input.photo, &acc, &NoContentMerge)
        {
            acc = new_trunk;
            entered.push(i);
        }
    }
    (acc, entered)
}

#[test]
fn a_batch_equals_landing_the_same_changes_one_at_a_time() {
    let mut rng = Rng::new(14);
    for _ in 0..CASES {
        let base = random_manifest(&mut rng);
        let tip = random_edit(&mut rng, &base, 25);
        let n = 1 + rng.below(8) as usize;
        let photos: Vec<Manifest> = (0..n).map(|_| random_edit(&mut rng, &base, 20)).collect();
        let inputs: Vec<BatchInput<'_>> = photos
            .iter()
            .map(|photo| BatchInput { base: &base, photo })
            .collect();
        let plan = plan_batch::<()>(&tip, &inputs, &NoContentMerge, &mut |_, _, _| Ok(()));
        let (sequential, entered) = plan_one_by_one(&tip, &inputs);
        let members: Vec<usize> = plan.members.iter().map(|m| m.index).collect();
        assert_eq!(members, entered);
        let last = plan.members.last().map_or(tip.clone(), |m| m.after.clone());
        assert_eq!(last, sequential);
        // Every member's tree is the previous one plus its own changes.
        let mut prev = tip.clone();
        for m in &plan.members {
            assert_eq!(apply(&prev, &m.changes), m.after);
            prev = m.after.clone();
        }
        // Every input is a member or has a rejection, once.
        assert_eq!(plan.members.len() + plan.rejected.len(), n);
    }
}

#[test]
fn a_conflict_names_the_earlier_member_that_changed_the_path() {
    let mut rng = Rng::new(15);
    let mut named = 0;
    for _ in 0..CASES {
        let base = random_manifest(&mut rng);
        let n = 2 + rng.below(6) as usize;
        let photos: Vec<Manifest> = (0..n).map(|_| random_edit(&mut rng, &base, 25)).collect();
        let inputs: Vec<BatchInput<'_>> = photos
            .iter()
            .map(|photo| BatchInput { base: &base, photo })
            .collect();
        let plan = plan_batch::<()>(&base, &inputs, &NoContentMerge, &mut |_, _, _| Ok(()));
        for (index, rejection) in &plan.rejected {
            let Rejection::Conflict { blocking, .. } = rejection else {
                continue;
            };
            for (path, by) in blocking {
                assert!(by < index, "a member can only be blocked by an earlier one");
                let member = plan
                    .members
                    .iter()
                    .find(|m| m.index == *by)
                    .expect("the blocker is a member");
                assert!(member.changes.iter().any(|c| &c.path == path));
                named += 1;
            }
        }
    }
    assert!(
        named > 100,
        "the generator should exercise batch conflicts ({named})"
    );
}

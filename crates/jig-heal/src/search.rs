use std::collections::VecDeque;

/// The result of asking the world for a battery run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Probe {
    /// The battery passed; `ran` is false when a stored receipt answered without running anything.
    Pass { ran: bool },
    /// The battery failed.
    Fail { ran: bool },
    /// The run budget is spent: nothing was run.
    OutOfBudget,
    /// The run says nothing about the code: it timed out, the command was not found, a signal
    /// killed it. Never blame a change for it, never revert on it (review RB9).
    NoSignal,
}

/// The result of asking for the tip without one change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Without {
    /// The change cannot be undone cleanly (three-way merge conflict, nothing to undo, check failed).
    Unclean,
    /// The tree without the change was tried.
    Probe(Probe),
}

/// What the search needs from the outside. Candidates are numbered `1..=n` in trunk order; prefix `k`
/// is the trunk state after candidate `k`; prefix `0` (the verified green) passes and prefix `n` (the
/// tip) failed twice, and neither is ever asked for.
pub trait World {
    /// Runs, or recalls, the battery on prefix `k` (`1 <= k < n`).
    fn prefix(&mut self, k: usize) -> Probe;
    /// Runs the battery on prefix `k` again, on purpose (the repeat that confirms a failure).
    fn repeat_prefix(&mut self, k: usize) -> Probe;
    /// The tip tree without candidate `c` (`1 <= c <= n`): is it clean, and does the battery pass on it?
    fn without(&mut self, c: usize) -> Without;
    /// The verified green with only the candidates `set` (ascending, each in `1..=n`) applied on top of
    /// it: does the battery pass? `None` when that tree cannot be built (the changes depend on each
    /// other textually). The default knows nothing, so a world without it never detects interactions.
    fn only(&mut self, set: &[usize]) -> Option<Probe> {
        let _ = set;
        None
    }
}

/// Why no change is reverted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// The tip still fails with the first breaking change removed: more than one change breaks it.
    MultipleCulprits,
    /// The run budget ended before the search closed.
    SearchExhausted,
    /// The culprit is known but cannot be undone cleanly.
    RevertNotClean,
    /// The failure did not reproduce on the breaking prefix.
    UnstableFailure,
    /// A run gave no usable signal (a time limit, a missing command, a signal): the environment, not a change.
    NoSignal,
    /// Each of two changes passes without the other and the two together fail (contract F7 §6).
    Interaction,
}

/// What to do about a failing tip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Revert this candidate (a reliable signal: reproduced, passes without it, undoes cleanly).
    Revert {
        /// The candidate, `1..=n`.
        culprit: usize,
    },
    /// Do not revert; open an incident with one responsible.
    Incident {
        /// Why there is no reliable signal.
        reason: Reason,
        /// Candidates that may be to blame, ascending.
        suspects: Vec<usize>,
        /// The single candidate whose author is responsible.
        responsible: usize,
    },
}

/// A decision and what it cost.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// What to do.
    pub decision: Decision,
    /// Battery runs actually executed (receipts and known results are free).
    pub runs: usize,
}

/// Finds the first candidate whose prefix fails and decides what to do about it.
///
/// `hint` (1-based) is where the failure output points to; its neighbouring prefixes are probed first,
/// then the interval `(pass, fail]` is bisected. Requires `n >= 1`.
pub fn investigate<W: World>(world: &mut W, n: usize, hint: Option<usize>) -> Outcome {
    let first: Vec<usize> = hint
        .filter(|h| (1..=n).contains(h))
        .map(|h| vec![h - 1, h])
        .unwrap_or_default();
    investigate_with(world, n, &first, hint)
}

/// Like [`investigate`], with the prefixes to probe first (in order; the ones outside the open
/// interval are skipped) and the candidate to blame when the budget ends. The prefixes are the
/// boundaries of groups of suspects: when the candidates are laid out as `rest, deps, lines` the
/// boundary before the `lines` group costs one run and, if it passes, the search is inside that group.
pub fn investigate_with<W: World>(
    world: &mut W,
    n: usize,
    probes: &[usize],
    hint: Option<usize>,
) -> Outcome {
    assert!(n >= 1, "a failing tip needs at least one candidate");
    let (mut lo, mut hi) = (0usize, n);
    let mut runs = 0usize;
    let mut first: VecDeque<usize> = probes.iter().copied().collect();
    let exhausted = |lo: usize, hi: usize, runs: usize| Outcome {
        decision: Decision::Incident {
            reason: Reason::SearchExhausted,
            suspects: (lo + 1..=hi).collect(),
            responsible: hint.filter(|h| (lo + 1..=hi).contains(h)).unwrap_or(hi),
        },
        runs,
    };
    let no_signal = |lo: usize, hi: usize, runs: usize| Outcome {
        decision: Decision::Incident {
            reason: Reason::NoSignal,
            suspects: (lo + 1..=hi).collect(),
            responsible: hint.filter(|h| (lo + 1..=hi).contains(h)).unwrap_or(hi),
        },
        runs,
    };
    while hi - lo > 1 {
        let point = loop {
            match first.pop_front() {
                Some(p) if p > lo && p < hi => break p,
                Some(_) => {}
                None => break lo + (hi - lo) / 2,
            }
        };
        match world.prefix(point) {
            Probe::Pass { ran } => {
                runs += usize::from(ran);
                lo = point;
            }
            Probe::Fail { ran } => {
                runs += usize::from(ran);
                hi = point;
            }
            Probe::OutOfBudget => return exhausted(lo, hi, runs),
            Probe::NoSignal => return no_signal(lo, hi, runs),
        }
    }
    let culprit = hi;
    let incident = |reason: Reason, suspects: Vec<usize>, runs: usize| Outcome {
        decision: Decision::Incident {
            reason,
            suspects,
            responsible: culprit,
        },
        runs,
    };
    // The tip already failed twice; a breaking prefix before the tip must fail twice as well.
    if culprit < n {
        match world.repeat_prefix(culprit) {
            Probe::Fail { ran } => runs += usize::from(ran),
            Probe::Pass { ran } => {
                runs += usize::from(ran);
                return incident(Reason::UnstableFailure, vec![culprit], runs);
            }
            Probe::OutOfBudget => return exhausted(lo, hi, runs),
            Probe::NoSignal => return no_signal(lo, hi, runs),
        }
    }
    match world.without(culprit) {
        Without::Unclean => incident(Reason::RevertNotClean, vec![culprit], runs),
        Without::Probe(Probe::Pass { ran }) => {
            runs += usize::from(ran);
            if culprit > 1 {
                match interaction(world, culprit, &mut runs) {
                    Ok(None) => {}
                    Ok(Some(partner)) => {
                        return Outcome {
                            decision: Decision::Incident {
                                reason: Reason::Interaction,
                                suspects: vec![partner, culprit],
                                responsible: culprit,
                            },
                            runs,
                        };
                    }
                    Err(Probe::NoSignal) => return no_signal(lo, hi, runs),
                    Err(_) => return exhausted(lo, hi, runs),
                }
            }
            Outcome {
                decision: Decision::Revert { culprit },
                runs,
            }
        }
        Without::Probe(Probe::Fail { ran }) => incident(
            Reason::MultipleCulprits,
            (culprit..=n).collect(),
            runs + usize::from(ran),
        ),
        Without::Probe(Probe::OutOfBudget) => exhausted(lo, hi, runs),
        Without::Probe(Probe::NoSignal) => no_signal(lo, hi, runs),
    }
}

/// Whether the culprit `c` fails by itself. `Ok(None)`: it does (or this cannot be told), a plain culprit.
/// `Ok(Some(p))`: it passes alone and fails together with candidate `p` (the first earlier candidate
/// whose presence makes it fail). `Err`: a run was out of budget or gave no signal.
fn interaction<W: World>(
    world: &mut W,
    c: usize,
    runs: &mut usize,
) -> Result<Option<usize>, Probe> {
    match world.only(&[c]) {
        None => return Ok(None),
        Some(Probe::Fail { ran }) => {
            *runs += usize::from(ran);
            return Ok(None);
        }
        Some(Probe::Pass { ran }) => *runs += usize::from(ran),
        Some(other) => return Err(other),
    }
    // `{c}` passes and `{1..c}` fails: the smallest `j` for which `{1..j, c}` fails names the partner.
    let (mut pass, mut fail) = (0usize, c - 1);
    while fail - pass > 1 {
        let mid = pass + (fail - pass) / 2;
        let set: Vec<usize> = (1..=mid).chain([c]).collect();
        match world.only(&set) {
            Some(Probe::Pass { ran }) => {
                *runs += usize::from(ran);
                pass = mid;
            }
            Some(Probe::Fail { ran }) => {
                *runs += usize::from(ran);
                fail = mid;
            }
            // Cannot build a subset tree: the pair is known to exist, the partner is among the earlier ones.
            None => return Ok(Some(fail)),
            Some(other) => return Err(other),
        }
    }
    Ok(Some(fail))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A world where candidate `bad` breaks the battery for every prefix that contains it.
    struct Fake {
        bad: Vec<usize>,
        unclean: bool,
        flaky_repeat: bool,
        budget: usize,
        executed: usize,
    }

    impl Fake {
        fn new(bad: &[usize], budget: usize) -> Fake {
            Fake {
                bad: bad.to_vec(),
                unclean: false,
                flaky_repeat: false,
                budget,
                executed: 0,
            }
        }
        fn run(&mut self, fails: bool) -> Probe {
            if self.executed >= self.budget {
                return Probe::OutOfBudget;
            }
            self.executed += 1;
            if fails {
                Probe::Fail { ran: true }
            } else {
                Probe::Pass { ran: true }
            }
        }
    }

    impl World for Fake {
        fn prefix(&mut self, k: usize) -> Probe {
            let fails = self.bad.iter().any(|&b| b <= k);
            self.run(fails)
        }
        fn repeat_prefix(&mut self, k: usize) -> Probe {
            let fails = self.bad.iter().any(|&b| b <= k) && !self.flaky_repeat;
            self.run(fails)
        }
        fn without(&mut self, c: usize) -> Without {
            if self.unclean {
                return Without::Unclean;
            }
            let fails = self.bad.iter().any(|&b| b != c);
            Without::Probe(self.run(fails))
        }
    }

    #[test]
    fn the_only_candidate_is_the_culprit() {
        let mut w = Fake::new(&[1], 12);
        let out = investigate(&mut w, 1, None);
        assert_eq!(out.decision, Decision::Revert { culprit: 1 });
    }

    #[test]
    fn a_right_hint_costs_two_runs_plus_the_proof() {
        let mut w = Fake::new(&[17], 12);
        let out = investigate(&mut w, 40, Some(17));
        assert_eq!(out.decision, Decision::Revert { culprit: 17 });
        // prefix 16, prefix 17, its repeat, the tip without it.
        assert_eq!(out.runs, 4);
    }

    #[test]
    fn a_wrong_hint_still_finds_the_culprit() {
        let mut w = Fake::new(&[3], 12);
        let out = investigate(&mut w, 40, Some(30));
        assert_eq!(out.decision, Decision::Revert { culprit: 3 });
    }

    #[test]
    fn two_culprits_open_an_incident_on_the_first_one() {
        let mut w = Fake::new(&[5, 9], 12);
        let out = investigate(&mut w, 12, None);
        assert_eq!(
            out.decision,
            Decision::Incident {
                reason: Reason::MultipleCulprits,
                suspects: (5..=12).collect(),
                responsible: 5
            }
        );
    }

    #[test]
    fn a_failure_that_does_not_repeat_on_the_prefix_is_unstable() {
        let mut w = Fake::new(&[4], 12);
        w.flaky_repeat = true;
        let out = investigate(&mut w, 8, None);
        assert!(matches!(
            out.decision,
            Decision::Incident {
                reason: Reason::UnstableFailure,
                responsible: 4,
                ..
            }
        ));
    }

    #[test]
    fn an_unclean_revert_is_an_incident() {
        let mut w = Fake::new(&[2], 12);
        w.unclean = true;
        let out = investigate(&mut w, 6, None);
        assert!(matches!(
            out.decision,
            Decision::Incident {
                reason: Reason::RevertNotClean,
                responsible: 2,
                ..
            }
        ));
    }

    /// A world whose runs say nothing about the code (time limits, missing commands).
    struct Silent {
        at: &'static str,
    }

    impl World for Silent {
        fn prefix(&mut self, _: usize) -> Probe {
            if self.at == "prefix" {
                Probe::NoSignal
            } else {
                Probe::Fail { ran: true }
            }
        }
        fn repeat_prefix(&mut self, _: usize) -> Probe {
            if self.at == "repeat" {
                Probe::NoSignal
            } else {
                Probe::Fail { ran: true }
            }
        }
        fn without(&mut self, _: usize) -> Without {
            Without::Probe(if self.at == "without" {
                Probe::NoSignal
            } else {
                Probe::Pass { ran: true }
            })
        }
    }

    #[test]
    fn a_run_with_no_signal_never_reverts_anything() {
        for at in ["prefix", "repeat", "without"] {
            let out = investigate(&mut Silent { at }, 6, None);
            assert!(
                matches!(
                    out.decision,
                    Decision::Incident {
                        reason: Reason::NoSignal,
                        ..
                    }
                ),
                "{at}: {:?}",
                out.decision
            );
        }
    }

    /// Candidates `a` and `b` break the battery only together (an interaction); `solo` breaks it alone.
    struct Pair {
        a: usize,
        b: usize,
        solo: Option<usize>,
        executed: usize,
    }

    impl Pair {
        fn fails(&self, set: &dyn Fn(usize) -> bool) -> bool {
            (set(self.a) && set(self.b)) || self.solo.is_some_and(set)
        }
    }

    impl World for Pair {
        fn prefix(&mut self, k: usize) -> Probe {
            self.executed += 1;
            let f = self.fails(&|c| c <= k);
            if f {
                Probe::Fail { ran: true }
            } else {
                Probe::Pass { ran: true }
            }
        }
        fn repeat_prefix(&mut self, k: usize) -> Probe {
            self.prefix(k)
        }
        fn without(&mut self, c: usize) -> Without {
            self.executed += 1;
            let f = self.fails(&|x| x != c && x < 1000);
            Without::Probe(if f {
                Probe::Fail { ran: true }
            } else {
                Probe::Pass { ran: true }
            })
        }
        fn only(&mut self, set: &[usize]) -> Option<Probe> {
            self.executed += 1;
            let f = self.fails(&|x| set.contains(&x));
            Some(if f {
                Probe::Fail { ran: true }
            } else {
                Probe::Pass { ran: true }
            })
        }
    }

    #[test]
    fn two_changes_that_only_break_together_are_an_interaction_not_a_revert() {
        for (a, b) in [(1usize, 2usize), (3, 17), (10, 40), (39, 40)] {
            let mut w = Pair {
                a,
                b,
                solo: None,
                executed: 0,
            };
            let out = investigate(&mut w, 40, None);
            assert_eq!(
                out.decision,
                Decision::Incident {
                    reason: Reason::Interaction,
                    suspects: vec![a, b],
                    responsible: b
                },
                "pair {a},{b}"
            );
        }
    }

    #[test]
    fn a_culprit_that_fails_alone_is_still_reverted() {
        let mut w = Pair {
            a: 1000,
            b: 1001,
            solo: Some(20),
            executed: 0,
        };
        let out = investigate(&mut w, 40, None);
        assert_eq!(out.decision, Decision::Revert { culprit: 20 });
    }

    #[test]
    fn the_group_probes_find_a_culprit_in_the_likely_group_in_few_runs() {
        // Candidates laid out as rest(1..=90), deps(91..=96), lines(97..=100); the culprit is 98.
        let mut w = Fake::new(&[98], 40);
        let out = investigate_with(&mut w, 100, &[96, 90], Some(98));
        assert_eq!(out.decision, Decision::Revert { culprit: 98 });
        // boundary 96 passes, then 2 more in the 4-wide group, the repeat and the proof.
        assert!(out.runs <= 6, "{}", out.runs);
        // A culprit in the unlikely group: both boundaries fail, then the bisection of the rest.
        let mut w = Fake::new(&[40], 40);
        let out = investigate_with(&mut w, 100, &[96, 90], None);
        assert_eq!(out.decision, Decision::Revert { culprit: 40 });
    }

    #[test]
    fn the_budget_ends_the_search_without_reverting() {
        let mut w = Fake::new(&[20], 2);
        let out = investigate(&mut w, 40, None);
        match out.decision {
            Decision::Incident {
                reason: Reason::SearchExhausted,
                suspects,
                responsible,
            } => {
                assert!(suspects.contains(&20) && suspects.contains(&responsible));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(out.runs, 2);
    }
}

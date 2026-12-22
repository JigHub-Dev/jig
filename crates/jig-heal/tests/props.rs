//! Properties of the culprit search and of undoing and redoing a change.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};

use jig_core::{Blobs, RuleMerger, RuleSet};
use jig_heal::{
    Decision, Probe, Reason, Redo, Undo, Without, World, investigate, redo_change, undo_change,
};
use jig_types::{Entry, EntryKind, Hash, Manifest, RelPath};

/// Deterministic xorshift64* generator.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// A world with a known set of breaking candidates (a prefix fails when it holds one).
struct Fake {
    bad: BTreeSet<usize>,
    unclean: bool,
    budget: usize,
    executed: usize,
}

impl Fake {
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
        self.prefix(k)
    }
    fn without(&mut self, c: usize) -> Without {
        if self.unclean {
            return Without::Unclean;
        }
        let fails = self.bad.iter().any(|&b| b != c);
        Without::Probe(self.run(fails))
    }
}

fn log2_ceil(n: usize) -> usize {
    (usize::BITS - (n.max(1) - 1).leading_zeros()) as usize
}

fn pick_hint(rng: &mut Rng, n: usize, culprit: usize) -> Option<usize> {
    match rng.below(4) {
        0 => None,
        1 => Some(culprit),
        2 => Some(1 + rng.below(n)),
        _ => Some(n + 1 + rng.below(5)), // out of range: ignored
    }
}

#[test]
fn one_culprit_is_found_exactly_within_the_bound() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for case in 0..3000 {
        let n = 1 + rng.below(60);
        let c = 1 + rng.below(n);
        let hint = pick_hint(&mut rng, n, c);
        let mut w = Fake {
            bad: BTreeSet::from([c]),
            unclean: false,
            budget: 64,
            executed: 0,
        };
        let out = investigate(&mut w, n, hint);
        assert_eq!(
            out.decision,
            Decision::Revert { culprit: c },
            "case {case}: n={n} c={c} hint={hint:?}"
        );
        // Hint probes (2) + bisection + the repeat + the proof; a bad hint costs at most two more runs.
        assert!(
            out.runs <= log2_ceil(n) + 2 + 2,
            "case {case}: {} runs for n={n}",
            out.runs
        );
        assert_eq!(out.runs, w.executed);
    }
}

#[test]
fn two_or_more_culprits_never_revert() {
    let mut rng = Rng(0xDEAD_BEEF_1234_5678);
    for case in 0..3000 {
        let n = 2 + rng.below(59);
        let mut bad = BTreeSet::new();
        let count = 2 + rng.below(3);
        while bad.len() < count.min(n) {
            bad.insert(1 + rng.below(n));
        }
        if bad.len() < 2 {
            continue;
        }
        let first = *bad.iter().next().unwrap();
        let hint = pick_hint(&mut rng, n, first);
        let mut w = Fake {
            bad: bad.clone(),
            unclean: false,
            budget: 64,
            executed: 0,
        };
        let out = investigate(&mut w, n, hint);
        match out.decision {
            Decision::Incident {
                reason: Reason::MultipleCulprits,
                responsible,
                suspects,
            } => {
                assert_eq!(responsible, first, "case {case}: {bad:?}");
                assert!(bad.iter().all(|b| suspects.contains(b)), "case {case}");
            }
            other => panic!("case {case}: n={n} bad={bad:?} hint={hint:?}: {other:?}"),
        }
    }
}

#[test]
fn a_short_budget_never_reverts_an_innocent_change() {
    let mut rng = Rng(0x0123_4567_89AB_CDEF);
    for case in 0..3000 {
        let n = 1 + rng.below(50);
        let mut bad = BTreeSet::new();
        for _ in 0..(1 + rng.below(3)) {
            bad.insert(1 + rng.below(n));
        }
        let budget = rng.below(8);
        let unclean = rng.below(5) == 0;
        let hint = pick_hint(&mut rng, n, *bad.iter().next().unwrap());
        let mut w = Fake {
            bad: bad.clone(),
            unclean,
            budget,
            executed: 0,
        };
        let out = investigate(&mut w, n, hint);
        assert!(w.executed <= budget, "case {case}: over budget");
        if let Decision::Revert { culprit } = out.decision {
            assert_eq!(
                bad,
                BTreeSet::from([culprit]),
                "case {case}: reverted an innocent"
            );
            assert!(!unclean, "case {case}: reverted what cannot be undone");
        }
        if let Decision::Incident {
            responsible,
            suspects,
            ..
        } = &out.decision
        {
            assert!(
                suspects.contains(responsible) || suspects.is_empty(),
                "case {case}"
            );
            assert!((1..=n).contains(responsible), "case {case}");
        }
    }
}

// ---- undoing and redoing a change over real file contents ----

#[derive(Default)]
struct Mem(RefCell<HashMap<Hash, Vec<u8>>>);

impl Blobs for Mem {
    fn read(&self, h: &Hash) -> Option<Vec<u8>> {
        self.0.borrow().get(h).cloned()
    }
    fn put(&self, bytes: &[u8]) -> Option<Hash> {
        let h = Hash::of(bytes);
        self.0.borrow_mut().insert(h, bytes.to_vec());
        Some(h)
    }
}

impl Mem {
    fn tree(&self, files: &[(String, Vec<String>)]) -> Manifest {
        let mut m = Manifest::new();
        for (path, lines) in files {
            let mut text = lines.join("\n");
            text.push('\n');
            m.entries.insert(
                RelPath::new(path).unwrap(),
                Entry {
                    mode: None,
                    kind: EntryKind::File { executable: false },
                    hash: self.put(text.as_bytes()).unwrap(),
                    size: text.len() as u64,
                },
            );
        }
        m
    }
}

const FILES: usize = 3;
const LINES: usize = 40;

type Files = Vec<(String, Vec<String>)>;

fn base_files() -> Files {
    (0..FILES)
        .map(|f| {
            (
                format!("src/f{f}.txt"),
                (0..LINES).map(|i| format!("line {f}-{i}")).collect(),
            )
        })
        .collect()
}

/// Edits `count` lines of random files, only at positions `allowed` says are free, marking them `tag`.
fn edit(
    rng: &mut Rng,
    files: &mut Files,
    count: usize,
    tag: &str,
    allowed: &dyn Fn(usize, usize) -> bool,
) -> Vec<(usize, usize)> {
    let mut done = Vec::new();
    for _ in 0..count * 8 {
        if done.len() >= count {
            break;
        }
        let (f, i) = (rng.below(FILES), rng.below(LINES));
        if allowed(f, i) && !done.contains(&(f, i)) {
            files[f].1[i] = format!("{tag} {f}-{i}");
            done.push((f, i));
        }
    }
    done
}

#[test]
fn undoing_a_change_and_redoing_it_leaves_the_original_content() {
    let mut rng = Rng(0xFEED_FACE_CAFE_BEEF);
    let mem = Mem::default();
    let rules = RuleSet::factory();
    let merger = RuleMerger::new(&rules, &mem);
    for case in 0..1500 {
        let before_files = base_files();
        let mut after_files = before_files.clone();
        let how_many = 1 + rng.below(4);
        let mine = edit(&mut rng, &mut after_files, how_many, "CHANGE", &|_, _| true);
        if rng.below(3) == 0 {
            after_files.push(("src/new.txt".into(), vec!["a new file".into()]));
        }
        // Later changes by others, at least 3 lines away from every line the change touched.
        let mut tip_files = after_files.clone();
        let near = |f: usize, i: usize| mine.iter().any(|&(mf, mi)| mf == f && mi.abs_diff(i) < 3);
        let how_many = 1 + rng.below(5);
        edit(&mut rng, &mut tip_files, how_many, "OTHER", &|f, i| {
            !near(f, i)
        });
        let (before, after, tip) = (
            mem.tree(&before_files),
            mem.tree(&after_files),
            mem.tree(&tip_files),
        );
        let undone = match undo_change(&before, &after, &tip, &merger) {
            Undo::Tree { tree, .. } => tree,
            other => panic!("case {case}: {other:?}"),
        };
        // Nothing of the change is left, everything of the others is.
        for (f, (path, lines)) in tip_files.iter().enumerate().take(FILES) {
            let _ = path;
            for (i, line) in lines.iter().enumerate() {
                let expected = if line.starts_with("CHANGE") {
                    &before_files[f].1[i]
                } else {
                    line
                };
                let entry = undone
                    .get(&RelPath::new(&format!("src/f{f}.txt")).unwrap())
                    .unwrap();
                let text = String::from_utf8(mem.read(&entry.hash).unwrap()).unwrap();
                assert_eq!(
                    text.lines().nth(i),
                    Some(expected.as_str()),
                    "case {case}: f{f} line {i}"
                );
            }
        }
        assert!(
            undone.get(&RelPath::new("src/new.txt").unwrap()).is_none(),
            "case {case}: the added file stays"
        );
        let Redo {
            tree, conflicts, ..
        } = redo_change(&before, &after, &undone, &merger);
        assert!(conflicts.is_empty(), "case {case}: {conflicts:?}");
        assert_eq!(
            tree, tip,
            "case {case}: redo after undo differs from the original tip"
        );
    }
}

#[test]
fn undoing_over_a_later_change_to_the_same_lines_is_a_conflict_not_a_guess() {
    let mem = Mem::default();
    let rules = RuleSet::factory();
    let merger = RuleMerger::new(&rules, &mem);
    let before_files = base_files();
    let mut after_files = before_files.clone();
    after_files[0].1[5] = "CHANGE".into();
    let mut tip_files = after_files.clone();
    tip_files[0].1[5] = "OTHER rewrote the same line".into();
    let (before, after, tip) = (
        mem.tree(&before_files),
        mem.tree(&after_files),
        mem.tree(&tip_files),
    );
    match undo_change(&before, &after, &tip, &merger) {
        Undo::Conflicts(list) => assert_eq!(list.len(), 1),
        other => panic!("{other:?}"),
    }
}

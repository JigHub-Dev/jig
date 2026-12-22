//! Batches with the real merger (not `NoContentMerge`) and failure models that are not monotone
//! (review of F2: «pruebas flojas» of `batch_props.rs`).

use std::cell::RefCell;
use std::collections::HashMap;

use jig_core::{
    BatchInput, BatchOps, Blobs, Glob, LandPlan, Rule, RuleMerger, RuleSet, RuleSpec, diff,
    land_plan, plan_batch, settle,
};
use jig_types::{Entry, EntryKind, Hash, Manifest, RelPath};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

// ---------------------------------------------------------------------------------------------
// settle: failures that are not monotone, flaky ones, and what a committed prefix must have had.
// ---------------------------------------------------------------------------------------------

/// A gate that records every run as (the ids of the prefix it ran on, whether it passed).
struct Recorded<F: FnMut(&[usize], usize) -> bool> {
    list: Vec<usize>,
    gate: F,
    runs: Vec<(Vec<usize>, bool)>,
}

impl<F: FnMut(&[usize], usize) -> bool> BatchOps for Recorded<F> {
    fn members(&self) -> usize {
        self.list.len()
    }
    fn run(&mut self, n: usize) -> bool {
        let prefix = self.list[..n].to_vec();
        let ok = (self.gate)(&prefix, self.runs.len());
        self.runs.push((prefix, ok));
        ok
    }
    fn remove(&mut self, pos: usize) {
        self.list.remove(pos);
    }
}

/// Whatever the gate does, what `settle` commits is a prefix some passing run covered exactly.
fn assert_covered<F: FnMut(&[usize], usize) -> bool>(
    ops: &Recorded<F>,
    commit: usize,
    max_runs: usize,
) {
    assert!(ops.runs.len() <= max_runs, "{} runs", ops.runs.len());
    if commit == 0 {
        return;
    }
    let committed = &ops.list[..commit];
    assert!(
        ops.runs.iter().any(|(ids, ok)| *ok && ids == committed),
        "committed {committed:?} without a passing run on exactly it: {:?}",
        ops.runs
    );
}

#[test]
fn a_prefix_is_committed_only_after_a_passing_run_over_exactly_it() {
    let mut rng = Rng(0x5E77);
    for round in 0..4000 {
        let n = rng.below(24);
        let budget = 1 + rng.below(16);
        // Four failure models; the last two are not monotone in the prefix.
        let model = round % 4;
        let culprit = rng.below(n.max(1));
        let fixer = rng.below(n.max(1));
        let seed = rng.next();
        let gate = move |prefix: &[usize], call: usize| -> bool {
            match model {
                // Any prefix holding the culprit fails.
                0 => !prefix.contains(&culprit),
                // Two members that fail together.
                1 => !(prefix.contains(&culprit) && prefix.contains(&fixer) && culprit != fixer),
                // Non-monotone: the culprit fails unless the fixer is also in (and after it).
                2 => {
                    let at = |x: usize| prefix.iter().position(|v| *v == x);
                    match (at(culprit), at(fixer)) {
                        (Some(c), Some(f)) => f < c,
                        (Some(_), None) => false,
                        _ => true,
                    }
                }
                // Flaky: about a quarter of the runs fail whatever they run on.
                _ => {
                    let h = seed
                        .wrapping_add(call as u64)
                        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
                        >> 33;
                    !h.is_multiple_of(4)
                }
            }
        };
        let mut ops = Recorded {
            list: (0..n).collect(),
            gate,
            runs: Vec::new(),
        };
        let settled = settle(&mut ops, budget);
        assert_covered(&ops, settled.commit, budget);
        assert_eq!(settled.commit + settled.unverified, ops.list.len());
        assert_eq!(settled.runs, ops.runs.len());
    }
}

// ---------------------------------------------------------------------------------------------
// A batch with the real merger equals landing the same changes one at a time, by an oracle.
// ---------------------------------------------------------------------------------------------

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
    fn tree(&self, files: &[(String, String)]) -> Manifest {
        let mut m = Manifest::new();
        for (p, c) in files {
            let entry = Entry {
                mode: None,
                kind: EntryKind::File { executable: false },
                hash: self.put(c.as_bytes()).unwrap(),
                size: c.len() as u64,
            };
            m.entries.insert(RelPath::new(p).unwrap(), entry);
        }
        m
    }
    fn text(&self, m: &Manifest, path: &str) -> Option<String> {
        let e = m.get(&RelPath::new(path).unwrap())?;
        Some(String::from_utf8(self.read(&e.hash)?).unwrap())
    }
}

fn rules() -> RuleSet {
    let mut set = RuleSet::factory();
    set.rules.insert(
        0,
        RuleSpec {
            globs: vec![Glob::new("registry.ts").unwrap()],
            rule: Rule::Union,
        },
    );
    set.rules.insert(
        0,
        RuleSpec {
            globs: vec![Glob::new("lock.txt").unwrap()],
            rule: Rule::Regenerate(Some("sort inputs.txt > lock.txt".into())),
        },
    );
    set
}

const SRC_LINES: usize = 14;

fn base_files() -> Vec<(String, String)> {
    let src: String = (0..SRC_LINES).map(|i| format!("line{i}\n")).collect();
    vec![
        ("src/a.txt".into(), src),
        (
            "msg/en.json".into(),
            "{\n  \"a\": \"A\",\n  \"b\": \"B\"\n}\n".into(),
        ),
        ("registry.ts".into(), "all = [\n  one,\n]\n".into()),
        ("db/migrations/0001_init.sql".into(), "create".into()),
        ("lock.txt".into(), "a\n".into()),
        ("inputs.txt".into(), "a\n".into()),
    ]
}

/// What a member does to the base files.
fn member_files(rng: &mut Rng, id: usize) -> Vec<(String, String)> {
    let mut files = base_files();
    let set = |files: &mut Vec<(String, String)>, path: &str, text: String| {
        files.iter_mut().find(|(p, _)| p == path).unwrap().1 = text;
    };
    if rng.below(3) != 0 {
        // Edit a line of the source (neighbours may clash).
        let mut lines: Vec<String> = (0..SRC_LINES).map(|i| format!("line{i}")).collect();
        let at = rng.below(SRC_LINES);
        match rng.below(3) {
            0 => lines[at] = format!("edit{id}"),
            1 => lines.insert(at, format!("new{id}")),
            _ => {
                lines.remove(at);
            }
        }
        set(
            &mut files,
            "src/a.txt",
            lines.iter().map(|l| format!("{l}\n")).collect(),
        );
    }
    if rng.below(2) == 0 {
        let at = rng.below(3);
        let mut keys = vec!["\"a\": \"A\"".to_string(), "\"b\": \"B\"".to_string()];
        keys.insert(at.min(2), format!("\"k{id}\": \"v{id}\""));
        set(
            &mut files,
            "msg/en.json",
            format!("{{\n  {}\n}}\n", keys.join(",\n  ")),
        );
    }
    if rng.below(2) == 0 {
        set(
            &mut files,
            "registry.ts",
            format!("all = [\n  one,\n  entry{id},\n]\n"),
        );
    }
    if rng.below(3) == 0 {
        let number = 2 + rng.below(2);
        files.push((
            format!("db/migrations/{number:04}_m{id}.sql"),
            format!("migration {id}"),
        ));
        if rng.below(2) == 0 {
            files.push((
                format!("db/migrations/{:04}_m{id}b.sql", number + 1),
                format!("migration {id} part b"),
            ));
        }
    }
    if rng.below(3) == 0 {
        files.push((format!("in/{id}.txt"), format!("input {id}")));
        set(&mut files, "lock.txt", format!("a\nz{id}\n"));
    }
    files
}

#[test]
fn a_batch_with_the_real_merger_joins_like_one_at_a_time_and_keeps_every_edit() {
    let mem = Mem::default();
    let set = rules();
    let merger = RuleMerger::new(&set, &mem);
    let mut rng = Rng(0xBA7C4);
    let (mut joined_content, mut renumbered, mut regenerated, mut rejected_total) = (0, 0, 0, 0);
    for _ in 0..600 {
        let base = mem.tree(&base_files());
        let n = 2 + rng.below(6);
        let photos: Vec<Manifest> = (0..n)
            .map(|id| {
                let files = member_files(&mut rng, id);
                mem.tree(&files)
            })
            .collect();
        let inputs: Vec<BatchInput<'_>> = photos
            .iter()
            .map(|photo| BatchInput { base: &base, photo })
            .collect();
        let plan = plan_batch::<()>(&base, &inputs, &merger, &mut |_, _, _| Ok(()));

        // The reference: land them one at a time, each against what the earlier ones left.
        let mut acc = base.clone();
        let mut entered = Vec::new();
        for (i, input) in inputs.iter().enumerate() {
            if let Ok(LandPlan::Changes { new_trunk, .. }) =
                land_plan(input.base, input.photo, &acc, &merger)
            {
                acc = new_trunk;
                entered.push(i);
            }
        }
        let members: Vec<usize> = plan.members.iter().map(|m| m.index).collect();
        assert_eq!(members, entered);
        let last = plan
            .members
            .last()
            .map_or(base.clone(), |m| m.after.clone());
        assert_eq!(last, acc);
        rejected_total += plan.rejected.len();
        let mut prev = base.clone();
        for m in &plan.members {
            assert_eq!(m.changes, diff(&prev, &m.after));
            prev = m.after.clone();
            joined_content += m.joined.len();
            renumbered += m.renumbered.len();
            regenerated += m.regenerate.len();
        }

        // Independent expectations on the final tree.
        // 1. The source: no member's own edit is lost or duplicated.
        let src = mem.text(&last, "src/a.txt").unwrap();
        for id in &members {
            let own_new = |tag: &str| src.lines().filter(|l| *l == format!("{tag}{id}")).count();
            assert!(own_new("edit") <= 1 && own_new("new") <= 1, "{src}");
        }
        // 2. Messages: every key a member added is there once, the original keys keep their values.
        let msg = mem.text(&last, "msg/en.json").unwrap();
        assert!(msg.contains("\"a\": \"A\"") && msg.contains("\"b\": \"B\""));
        for id in &members {
            let added = photos[*id]
                .get(&RelPath::new("msg/en.json").unwrap())
                .is_some_and(|e| {
                    mem.read(&e.hash).is_some_and(|b| {
                        String::from_utf8_lossy(&b).contains(&format!("\"k{id}\""))
                    })
                });
            assert_eq!(
                msg.matches(&format!("\"k{id}\":")).count(),
                usize::from(added),
                "{msg}"
            );
        }
        // 3. The registry (rule `union`): the members' entries come in the order they entered.
        let registry = mem.text(&last, "registry.ts").unwrap();
        let order: Vec<usize> = registry
            .lines()
            .filter_map(|l| {
                l.trim()
                    .strip_prefix("entry")?
                    .strip_suffix(',')?
                    .parse()
                    .ok()
            })
            .collect();
        let mut sorted = order.clone();
        sorted.sort_unstable();
        assert_eq!(order, sorted, "{registry}");
        // 4. Migrations: no two different migrations share a number.
        let mut numbers: HashMap<String, String> = HashMap::new();
        for path in last.entries.keys() {
            let Some(name) = path.as_str().strip_prefix("db/migrations/") else {
                continue;
            };
            let (number, rest) = name.split_at(4);
            let stem = rest.trim_end_matches(".sql").to_string();
            let stem = stem.trim_end_matches('b').to_string();
            if let Some(other) = numbers.insert(number.to_string(), stem.clone()) {
                assert_eq!(
                    other,
                    stem,
                    "number {number} is shared: {:?}",
                    last.entries.keys()
                );
            }
        }
    }
    assert!(
        joined_content > 200,
        "weak generator: joined {joined_content}"
    );
    assert!(renumbered > 50, "weak generator: renumbered {renumbered}");
    assert!(
        regenerated > 50,
        "weak generator: regenerated {regenerated}"
    );
    assert!(
        rejected_total > 50,
        "weak generator: rejected {rejected_total}"
    );
}

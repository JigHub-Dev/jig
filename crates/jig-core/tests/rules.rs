//! The F2 rules through `merge_files` with an in-memory blob store.

use std::cell::RefCell;
use std::collections::HashMap;

use jig_core::{Blobs, ConflictKind, Glob, Rule, RuleMerger, RuleSet, RuleSpec, merge_files};
use jig_types::{Entry, EntryKind, Hash, Manifest, RelPath};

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
    fn entry(&self, bytes: &[u8]) -> Entry {
        Entry {
            mode: None,
            kind: EntryKind::File { executable: false },
            hash: self.put(bytes).unwrap(),
            size: bytes.len() as u64,
        }
    }
    fn tree(&self, files: &[(&str, &str)]) -> Manifest {
        let mut m = Manifest::new();
        for (p, c) in files {
            m.entries
                .insert(RelPath::new(p).unwrap(), self.entry(c.as_bytes()));
        }
        m
    }
    fn text(&self, m: &Manifest, path: &str) -> String {
        let e = m.get(&RelPath::new(path).unwrap()).unwrap();
        String::from_utf8(self.read(&e.hash).unwrap()).unwrap()
    }
}

fn run(
    mem: &Mem,
    rules: &RuleSet,
    b: &Manifest,
    m: &Manifest,
    t: &Manifest,
) -> jig_core::MergeResult {
    merge_files(b, m, t, &RuleMerger::new(rules, mem))
}

#[test]
fn lines_join_in_the_merge_and_are_reported() {
    let mem = Mem::default();
    let rules = RuleSet::factory();
    let base = mem.tree(&[("src/a.rs", "1\n2\n3\n4\n5\n6\n"), ("keep", "k")]);
    let mine = mem.tree(&[("src/a.rs", "ONE\n2\n3\n4\n5\n6\n"), ("keep", "k")]);
    let theirs = mem.tree(&[("src/a.rs", "1\n2\n3\n4\n5\nSIX\n"), ("keep", "k")]);
    let r = run(&mem, &rules, &base, &mine, &theirs);
    assert!(r.conflicts.is_empty());
    assert_eq!(mem.text(&r.merged, "src/a.rs"), "ONE\n2\n3\n4\n5\nSIX\n");
    assert_eq!(r.joined.len(), 1);
    assert_eq!(r.joined[0].rule, "lines");
    assert!(r.taken_from_theirs.iter().any(|p| p.as_str() == "src/a.rs"));
}

#[test]
fn same_lines_conflict_with_the_hunk() {
    let mem = Mem::default();
    let rules = RuleSet::factory();
    let base = mem.tree(&[("a.rs", "x\ny\nz\n")]);
    let mine = mem.tree(&[("a.rs", "x\nMINE\nz\n")]);
    let theirs = mem.tree(&[("a.rs", "x\nTHEIRS\nz\n")]);
    let r = run(&mem, &rules, &base, &mine, &theirs);
    assert_eq!(r.conflicts.len(), 1);
    let c = &r.conflicts[0];
    assert_eq!(c.kind, ConflictKind::ModifyModify);
    let d = c.detail.as_ref().unwrap();
    assert_eq!(d.rule, "lines");
    assert_eq!(d.hunks[0].base.start, 2);
    assert_eq!(d.hunks[0].mine_lines, vec!["MINE"]);
    assert_eq!(d.hunks[0].theirs_lines, vec!["THEIRS"]);
    assert_eq!(r.merged.get(&c.path), Some(&c.mine.unwrap()));
}

#[test]
fn messages_json_joins_by_key_and_names_a_clashing_key() {
    let mem = Mem::default();
    let rules = RuleSet::factory();
    let p = "web/messages/en/home.json";
    let base = mem.tree(&[(p, "{\n  \"a\": \"1\"\n}\n")]);
    let mine = mem.tree(&[(p, "{\n  \"a\": \"1\",\n  \"m\": \"M\"\n}\n")]);
    let theirs = mem.tree(&[(p, "{\n  \"a\": \"1\",\n  \"t\": \"T\"\n}\n")]);
    // Plain lines would clash (same insertion point); keys joins.
    let r = run(&mem, &rules, &base, &mine, &theirs);
    assert!(r.conflicts.is_empty());
    assert_eq!(r.joined[0].rule, "keys");
    assert_eq!(
        mem.text(&r.merged, p),
        "{\n  \"a\": \"1\",\n  \"m\": \"M\",\n  \"t\": \"T\"\n}\n"
    );
    let mine = mem.tree(&[(p, "{\n  \"a\": \"mine\"\n}\n")]);
    let theirs = mem.tree(&[(p, "{\n  \"a\": \"theirs\"\n}\n")]);
    let r = run(&mem, &rules, &base, &mine, &theirs);
    let d = r.conflicts[0].detail.as_ref().unwrap();
    assert_eq!(
        (d.rule.as_str(), d.keys.clone()),
        ("keys", vec!["a".to_string()])
    );
}

#[test]
fn keys_falls_back_to_lines_on_odd_json() {
    let mem = Mem::default();
    let rules = RuleSet::factory();
    let p = "web/messages/x.json";
    let base = mem.tree(&[(p, "{\"a\":1}")]);
    let mine = mem.tree(&[(p, "{\"a\":2}")]);
    let theirs = mem.tree(&[(p, "{\"a\":3}")]);
    let r = run(&mem, &rules, &base, &mine, &theirs);
    let d = r.conflicts[0].detail.as_ref().unwrap();
    assert_eq!(d.rule, "keys");
    assert_eq!(d.fallback.as_deref(), Some("lines"));
}

#[test]
fn set_lines_for_ignore_files() {
    let mem = Mem::default();
    let rules = RuleSet::factory();
    let base = mem.tree(&[(".gitignore", "target\n")]);
    let mine = mem.tree(&[(".gitignore", "target\n.env\n")]);
    let theirs = mem.tree(&[(".gitignore", "target\ndist\n")]);
    let r = run(&mem, &rules, &base, &mine, &theirs);
    assert!(r.conflicts.is_empty());
    assert_eq!(r.joined[0].rule, "set-lines");
    assert_eq!(mem.text(&r.merged, ".gitignore"), "target\n.env\ndist\n");
}

#[test]
fn regenerate_with_command_takes_the_trunk_and_asks_for_regeneration() {
    let mem = Mem::default();
    let project = vec![RuleSpec {
        globs: vec![Glob::new("**/Cargo.lock").unwrap()],
        rule: Rule::Regenerate(Some("cargo metadata".into())),
    }];
    let rules = RuleSet::with_factory(project, Vec::new(), 1 << 20);
    let base = mem.tree(&[("Cargo.lock", "v1\n")]);
    let mine = mem.tree(&[("Cargo.lock", "mine\n")]);
    let theirs = mem.tree(&[("Cargo.lock", "theirs\n")]);
    let r = run(&mem, &rules, &base, &mine, &theirs);
    assert!(r.conflicts.is_empty());
    assert_eq!(r.regenerate.len(), 1);
    assert_eq!(r.regenerate[0].command, "cargo metadata");
    assert_eq!(mem.text(&r.merged, "Cargo.lock"), "theirs\n");
    // Deleted by the trunk and edited here: still regenerated, the trunk's deletion taken.
    let gone = mem.tree(&[]);
    let r = run(&mem, &rules, &base, &mine, &gone);
    assert_eq!(r.regenerate.len(), 1);
    assert!(r.merged.get(&RelPath::new("Cargo.lock").unwrap()).is_none());
}

#[test]
fn regenerate_without_command_is_a_conflict_that_says_so() {
    let mem = Mem::default();
    let rules = RuleSet::factory();
    let base = mem.tree(&[("pnpm-lock.yaml", "1\n")]);
    let mine = mem.tree(&[("pnpm-lock.yaml", "2\n")]);
    let theirs = mem.tree(&[("pnpm-lock.yaml", "3\n")]);
    let r = run(&mem, &rules, &base, &mine, &theirs);
    let d = r.conflicts[0].detail.as_ref().unwrap();
    assert_eq!(d.rule, "regenerate");
    assert!(d.note.as_deref().unwrap().contains("comando"));
    // Generated by mark.
    let base = mem.tree(&[("x/out.go", "// Code generated by x. DO NOT EDIT.\na\n")]);
    let mine = mem.tree(&[("x/out.go", "// Code generated by x. DO NOT EDIT.\nb\n")]);
    let theirs = mem.tree(&[("x/out.go", "// Code generated by x. DO NOT EDIT.\nc\n")]);
    let r = run(&mem, &rules, &base, &mine, &theirs);
    assert_eq!(r.conflicts[0].detail.as_ref().unwrap().rule, "regenerate");
}

#[test]
fn binary_huge_and_symlink_stay_file_conflicts() {
    let mem = Mem::default();
    let rules = RuleSet::with_factory(Vec::new(), Vec::new(), 64);
    let bin = |c: u8| -> String { String::from_utf8_lossy(&[b'a', 0, c]).into_owned() };
    let base = mem.tree(&[("img", &bin(1))]);
    let r = run(
        &mem,
        &rules,
        &base,
        &mem.tree(&[("img", &bin(2))]),
        &mem.tree(&[("img", &bin(3))]),
    );
    assert!(r.conflicts[0].detail.is_none());
    let big = "x\n".repeat(100);
    let base = mem.tree(&[("big.txt", &big)]);
    let r = run(
        &mem,
        &rules,
        &base,
        &mem.tree(&[("big.txt", &format!("a\n{big}"))]),
        &mem.tree(&[("big.txt", &format!("{big}z\n"))]),
    );
    assert_eq!(r.conflicts.len(), 1);
}

#[test]
fn executable_bit_merges_three_way_with_content() {
    let mem = Mem::default();
    let rules = RuleSet::factory();
    let base = mem.tree(&[("run.sh", "1\n2\n3\n4\n5\n6\n")]);
    let mut mine = mem.tree(&[("run.sh", "ONE\n2\n3\n4\n5\n6\n")]);
    let mut theirs = mem.tree(&[("run.sh", "1\n2\n3\n4\n5\nSIX\n")]);
    let path = RelPath::new("run.sh").unwrap();
    let e = *theirs.get(&path).unwrap();
    theirs.entries.insert(
        path.clone(),
        Entry {
            mode: None,
            kind: EntryKind::File { executable: true },
            ..e
        },
    );
    let r = run(&mem, &rules, &base, &mine, &theirs);
    let merged = r.merged.get(&path).unwrap();
    assert_eq!(merged.kind, EntryKind::File { executable: true });
    assert_eq!(mem.text(&r.merged, "run.sh"), "ONE\n2\n3\n4\n5\nSIX\n");
    // Both set the bit: equal on both sides, no conflict.
    let e2 = *mine.get(&path).unwrap();
    mine.entries.insert(
        path.clone(),
        Entry {
            mode: None,
            kind: EntryKind::File { executable: true },
            ..e2
        },
    );
    assert!(
        run(&mem, &rules, &base, &mine, &theirs)
            .conflicts
            .is_empty()
    );
}

#[test]
fn duplicate_migration_numbers_are_renumbered_through_merge_files() {
    let mem = Mem::default();
    let rules = RuleSet::factory();
    let base = mem.tree(&[("backend/migrations/0041_a.sql", "a")]);
    let mine = mem.tree(&[
        ("backend/migrations/0041_a.sql", "a"),
        ("backend/migrations/0042_mine.sql", "m"),
    ]);
    let theirs = mem.tree(&[
        ("backend/migrations/0041_a.sql", "a"),
        ("backend/migrations/0042_theirs.sql", "t"),
    ]);
    let r = run(&mem, &rules, &base, &mine, &theirs);
    assert!(r.conflicts.is_empty());
    assert_eq!(r.renumbered.len(), 1);
    assert_eq!(
        r.renumbered[0].to.as_str(),
        "backend/migrations/0043_mine.sql"
    );
    assert!(
        r.merged
            .get(&RelPath::new("backend/migrations/0042_theirs.sql").unwrap())
            .is_some()
    );
    // The folder must be told to remove the old name: it shows in what changes against `mine`.
    assert!(
        r.taken_from_theirs
            .iter()
            .any(|p| p.as_str() == "backend/migrations/0042_mine.sql")
    );
}

#[test]
fn add_add_with_identical_content_is_not_a_conflict_and_different_is() {
    let mem = Mem::default();
    let rules = RuleSet::factory();
    let base = mem.tree(&[]);
    let r = run(
        &mem,
        &rules,
        &base,
        &mem.tree(&[("n.txt", "same\n")]),
        &mem.tree(&[("n.txt", "same\n")]),
    );
    assert!(r.conflicts.is_empty());
    let r = run(
        &mem,
        &rules,
        &base,
        &mem.tree(&[("n.txt", "a\n")]),
        &mem.tree(&[("n.txt", "b\n")]),
    );
    assert_eq!(r.conflicts[0].kind, ConflictKind::AddAdd);
}

#[test]
fn project_rules_win_over_factory_ones_and_none_disables_merging() {
    let mem = Mem::default();
    let project = vec![RuleSpec {
        globs: vec![Glob::new("**/*.dic").unwrap()],
        rule: Rule::None,
    }];
    let rules = RuleSet::with_factory(project, Vec::new(), 1 << 20);
    let base = mem.tree(&[("w.dic", "a\n")]);
    let r = run(
        &mem,
        &rules,
        &base,
        &mem.tree(&[("w.dic", "a\nb\n")]),
        &mem.tree(&[("w.dic", "a\nc\n")]),
    );
    assert_eq!(r.conflicts.len(), 1);
    assert!(r.conflicts[0].detail.is_none());
}

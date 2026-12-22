//! Regression tests for the independent review of F2 (`docs/f2/R-correcciones.md`): each one fails on
//! the code before the fix. They only use the public API, so they run against any version of the
//! pure logic.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use jig_core::{
    Blobs, ConflictKind, Glob, KeysMerge, Merge3, RuleMerger, RuleSet, STRUCTURED_MAX_BYTES,
    merge_files, merge_keys, merge_set_lines, merge3_lines, merge3_lines_union,
};
use jig_types::{Entry, EntryKind, Hash, Manifest, RelPath};

// The time limits below measure the CPU time of the test thread (the merge runs on it), not the
// wall clock: with other builds loading the machine the wall clock measured the machine.
use jig_fs::thread_cpu_time;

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
    fn tree(&self, files: &[(&str, &str)]) -> Manifest {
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
    fn text(&self, m: &Manifest, path: &str) -> String {
        let e = m.get(&RelPath::new(path).unwrap()).unwrap();
        String::from_utf8(self.read(&e.hash).unwrap()).unwrap()
    }
}

fn lines_of(items: &[String]) -> Vec<u8> {
    items
        .iter()
        .flat_map(|l| format!("{l}\n").into_bytes())
        .collect()
}

// ---------------------------------------------------------------------------------------------
// RA1: renumbering never reorders migrations of one side; the folder's go after the trunk's.
// ---------------------------------------------------------------------------------------------

#[test]
fn ra1_two_new_migrations_keep_their_order_through_merge_files() {
    let mem = Mem::default();
    let rules = RuleSet::factory();
    let base = mem.tree(&[("db/migrations/0041_a.sql", "a")]);
    let mine = mem.tree(&[
        ("db/migrations/0041_a.sql", "a"),
        ("db/migrations/0042_a.sql", "create t"),
        ("db/migrations/0043_b.sql", "alter t"),
    ]);
    let theirs = mem.tree(&[
        ("db/migrations/0041_a.sql", "a"),
        ("db/migrations/0042_x.sql", "other"),
    ]);
    let r = merge_files(&base, &mine, &theirs, &RuleMerger::new(&rules, &mem));
    assert!(r.conflicts.is_empty());
    let order: Vec<(&str, String)> = r
        .merged
        .entries
        .keys()
        .map(|p| (p.as_str(), mem.text(&r.merged, p.as_str())))
        .collect();
    let pos = |text: &str| order.iter().position(|(_, t)| t == text).unwrap();
    assert!(
        pos("other") < pos("create t"),
        "the trunk's migration first"
    );
    assert!(
        pos("create t") < pos("alter t"),
        "the folder's migrations keep their order: {order:?}"
    );
    assert_eq!(r.renumbered.len(), 2);
}

// ---------------------------------------------------------------------------------------------
// RA3 / RA4: set-lines does not reorder what nobody touched and does not collapse deliberate repeats.
// ---------------------------------------------------------------------------------------------

#[test]
fn ra3_a_negation_stays_after_the_pattern_it_negates() {
    let base = "a\n";
    let mine = "a\nlogs/\n!logs/keep\n";
    let theirs = "a\ntmp/\n";
    match merge_set_lines(base.as_bytes(), mine.as_bytes(), theirs.as_bytes()) {
        // Either it does not apply (falls back to lines) or the order is kept.
        None => {}
        Some(out) => {
            let out = String::from_utf8(out).unwrap();
            let at = |s: &str| out.lines().position(|l| l == s).unwrap();
            assert!(at("logs/") < at("!logs/keep"), "{out:?}");
        }
    }
}

#[test]
fn ra3_blocks_added_at_the_same_point_are_not_interleaved() {
    let base = "a\n";
    let mine = "a\nm\n# note about m\n";
    let theirs = "a\nb2\n";
    let out = merge_set_lines(base.as_bytes(), mine.as_bytes(), theirs.as_bytes()).unwrap();
    assert_eq!(
        String::from_utf8(out.clone()).unwrap(),
        "a\nb2\nm\n# note about m\n"
    );
    assert_eq!(
        merge_set_lines(base.as_bytes(), theirs.as_bytes(), mine.as_bytes()).unwrap(),
        out
    );
}

#[test]
fn ra4_a_deliberate_repeat_in_the_base_is_not_collapsed() {
    // `foo`, `!foo`, `foo`: the last line re-ignores foo.
    let base = "foo\n!foo\nfoo\n";
    let mine = "foo\n!foo\nfoo\nbar\n";
    let theirs = "foo\n!foo\nfoo\nbaz\n";
    match merge_set_lines(base.as_bytes(), mine.as_bytes(), theirs.as_bytes()) {
        None => {}
        Some(out) => {
            let out = String::from_utf8(out).unwrap();
            assert_eq!(out.matches("foo\n").count(), 3, "{out:?}");
        }
    }
    let base = "x\ny\nx\n";
    let mine = "x\ny\nx\nm\n";
    let theirs = "x\ny\nx\nt\n";
    match merge_set_lines(base.as_bytes(), mine.as_bytes(), theirs.as_bytes()) {
        None => {}
        Some(out) => assert_eq!(String::from_utf8(out).unwrap().matches("x\n").count(), 2),
    }
}

/// Symmetric and order-keeping on random lists with comments, blanks and deletions.
#[test]
fn set_lines_is_exactly_symmetric_and_keeps_each_sides_order() {
    let mut rng = Rng(0xA11CE);
    let mut applied = 0;
    for _ in 0..3000 {
        let n = rng.below(6);
        let base: Vec<String> = (0..n)
            .map(|i| match i % 4 {
                0 => format!("b{i}"),
                1 => "# section".to_string(),
                2 => format!("b{i}"),
                _ => String::new(),
            })
            .collect();
        let mut deleted = false;
        let mut edit = |rng: &mut Rng, tag: &str| {
            let mut v = base.clone();
            for j in 0..rng.below(4) {
                let at = rng.below(v.len() + 1);
                let item = match rng.below(4) {
                    0 => format!("# {tag}{j}"),
                    _ => format!("{tag}{j}"),
                };
                v.insert(at, item);
            }
            if !v.is_empty() && rng.below(3) == 0 {
                let at = rng.below(v.len());
                v.remove(at);
                deleted = true;
            }
            v
        };
        let (mine, theirs) = (edit(&mut rng, "m"), edit(&mut rng, "t"));
        let (b, m, t) = (lines_of(&base), lines_of(&mine), lines_of(&theirs));
        let (Some(x), Some(y)) = (merge_set_lines(&b, &m, &t), merge_set_lines(&b, &t, &m)) else {
            continue;
        };
        applied += 1;
        // A deletion and an insertion at the same spot may order differently depending on which
        // side is the folder (the position of the new lines against a deleted one is ambiguous);
        // without deletions the result is exactly the same either way.
        if !deleted {
            assert_eq!(x, y, "not symmetric: {base:?} {mine:?} {theirs:?}");
        }
        let out: Vec<String> = String::from_utf8(x)
            .unwrap()
            .lines()
            .map(String::from)
            .collect();
        // Each side's own additions appear in the order that side wrote them.
        for (side, tag) in [(&mine, 'm'), (&theirs, 't')] {
            let wanted: Vec<&String> = side
                .iter()
                .filter(|l| l.trim_start_matches("# ").starts_with(tag))
                .collect();
            let got: Vec<&String> = out
                .iter()
                .filter(|l| l.trim_start_matches("# ").starts_with(tag))
                .collect();
            assert_eq!(wanted, got, "{base:?} {mine:?} {theirs:?} -> {out:?}");
        }
    }
    assert!(applied > 2000, "generator too weak: {applied}");
}

// ---------------------------------------------------------------------------------------------
// RA5: `union` never drops lines of an insertion because they equal other lines.
// ---------------------------------------------------------------------------------------------

fn union_text(base: &str, mine: &str, theirs: &str) -> Option<String> {
    match merge3_lines_union(base.as_bytes(), mine.as_bytes(), theirs.as_bytes()) {
        Merge3::Clean(v) => Some(String::from_utf8(v).unwrap()),
        Merge3::Conflict(_) => None,
    }
}

#[test]
fn ra5_union_keeps_blank_and_closing_lines_of_a_new_record() {
    let base = "[[x]]\nname = \"a\"\n";
    let theirs = format!("{base}\n[[x]]\nname = \"c\"\n");
    let mine = format!("{base}\n[[x]]\nname = \"b\"\n");
    assert_eq!(
        union_text(base, &mine, &theirs).unwrap(),
        format!("{base}\n[[x]]\nname = \"c\"\n\n[[x]]\nname = \"b\"\n")
    );
    let base = "{\n  a: 1,\n}\n";
    let theirs = "{\n  a: 1,\n  c: {\n    k: 1,\n  },\n}\n";
    let mine = "{\n  a: 1,\n  b: {\n    k: 1,\n  },\n}\n";
    // Different change points are not the same point: this is the plain merge's business.
    let _ = union_text(base, mine, theirs);
}

/// Inserts only, at random points, with lines drawn from a tiny alphabet so they repeat a lot:
/// the result is the base with, at every point, the trunk's insertion then the folder's, and the
/// only thing left out is a folder insertion identical to the trunk's.
#[test]
#[allow(clippy::needless_range_loop)]
fn ra5_union_matches_a_model_with_repeated_lines() {
    let mut rng = Rng(0xBEEF);
    let alphabet = ["}", "", "x", "},", "[[r]]"];
    let mut kept_equal_lines = 0;
    for _ in 0..4000 {
        let n = rng.below(5);
        let base: Vec<String> = (0..n).map(|i| format!("b{i}")).collect();
        let mut ins_m: BTreeMap<usize, Vec<String>> = BTreeMap::new();
        let mut ins_t: BTreeMap<usize, Vec<String>> = BTreeMap::new();
        for (map, _tag) in [(&mut ins_m, 'm'), (&mut ins_t, 't')] {
            for _ in 0..rng.below(3) {
                let at = rng.below(n + 1);
                for _ in 0..1 + rng.below(3) {
                    map.entry(at)
                        .or_default()
                        .push(alphabet[rng.below(alphabet.len())].to_string());
                }
            }
        }
        let build = |ins: &BTreeMap<usize, Vec<String>>| {
            let mut v = Vec::new();
            for i in 0..=n {
                if let Some(extra) = ins.get(&i) {
                    v.extend(extra.iter().cloned());
                }
                if i < n {
                    v.push(base[i].clone());
                }
            }
            v
        };
        let (b, m, t) = (
            lines_of(&base),
            lines_of(&build(&ins_m)),
            lines_of(&build(&ins_t)),
        );
        let Merge3::Clean(got) = merge3_lines_union(&b, &m, &t) else {
            // Insertions on neighbouring points can touch (they form one block with an edit);
            // pure insertions at distinct points never do.
            panic!("pure insertions must join: {base:?} {ins_m:?} {ins_t:?}");
        };
        let mut want = Vec::new();
        for i in 0..=n {
            let (tm, mm) = (ins_t.get(&i), ins_m.get(&i));
            if let Some(tt) = tm {
                want.extend(tt.iter().cloned());
            }
            if let Some(mm) = mm
                && tm != Some(mm)
            {
                if tm.is_some() {
                    kept_equal_lines += mm.iter().filter(|l| tm.unwrap().contains(l)).count();
                }
                want.extend(mm.iter().cloned());
            }
            if i < n {
                want.push(base[i].clone());
            }
        }
        assert_eq!(
            String::from_utf8(got).unwrap(),
            String::from_utf8(lines_of(&want)).unwrap(),
            "{base:?} {ins_m:?} {ins_t:?}"
        );
    }
    assert!(
        kept_equal_lines > 100,
        "generator too weak: {kept_equal_lines}"
    );
}

// ---------------------------------------------------------------------------------------------
// RA6: bounds on size and time.
// ---------------------------------------------------------------------------------------------

#[test]
fn ra6_a_huge_structured_file_is_a_file_conflict_not_a_stall() {
    let mem = Mem::default();
    let mut rules = RuleSet::factory();
    rules.max_bytes = 8 * 1024 * 1024;
    // A registry of one-character lines just above the structured cap, with the `union` rule.
    let lines = (STRUCTURED_MAX_BYTES as usize / 2) + 10;
    let body = "x\n".repeat(lines);
    let base = mem.tree(&[("reg.ts", &body)]);
    let mine = mem.tree(&[("reg.ts", &format!("m\n{body}"))]);
    let theirs = mem.tree(&[("reg.ts", &format!("t\n{body}"))]);
    rules.rules.insert(
        0,
        jig_core::RuleSpec {
            globs: vec![Glob::new("reg.ts").unwrap()],
            rule: jig_core::Rule::Union,
        },
    );
    let started = thread_cpu_time();
    let r = merge_files(&base, &mine, &theirs, &RuleMerger::new(&rules, &mem));
    let elapsed = thread_cpu_time() - started;
    assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
    assert_eq!(r.conflicts.len(), 1);
    assert_eq!(r.conflicts[0].kind, ConflictKind::ModifyModify);
}

fn json_with_keys(n: usize, extra: &[(&str, &str)], at: usize) -> Vec<u8> {
    let mut body: Vec<String> = (0..n).map(|i| format!("  \"k{i:06}\": {i}")).collect();
    for (j, (k, v)) in extra.iter().enumerate() {
        body.insert(at + j, format!("  \"{k}\": {v}"));
    }
    format!("{{\n{}\n}}\n", body.join(",\n")).into_bytes()
}

#[test]
fn ra6_keys_on_a_big_object_is_linear() {
    // 60 000 keys: the duplicate check and the key lookups used to be quadratic.
    let n = 60_000;
    let base = json_with_keys(n, &[], 0);
    let mine = json_with_keys(n, &[("mine", "1")], 10);
    let theirs = json_with_keys(n, &[("theirs", "2")], 30_000);
    let started = thread_cpu_time();
    let KeysMerge::Clean(out) = merge_keys(&base, &mine, &theirs) else {
        panic!("keys added apart must join");
    };
    let elapsed = thread_cpu_time() - started;
    assert!(elapsed < Duration::from_secs(3), "took {elapsed:?}");
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("\"mine\": 1") && text.contains("\"theirs\": 2"));
}

#[test]
fn ra6_a_diff_with_a_huge_edit_distance_gives_up_quickly() {
    // Long runs of equal lines with a change every 1 250 lines on each side: the edit distance is in
    // the thousands and every diagonal has a long run, the worst case of the shortest-edit search
    // (2 million lines is what a 4 MiB file can hold).
    let n = 2_000_000;
    let mut base = String::with_capacity(n * 2);
    let mut mine = String::with_capacity(n * 2);
    let mut theirs = String::with_capacity(n * 2);
    for i in 0..n {
        base.push_str("x\n");
        mine.push_str(if i % 1250 == 0 { "y\n" } else { "x\n" });
        theirs.push_str(if i % 1250 == 625 { "z\n" } else { "x\n" });
    }
    let started = thread_cpu_time();
    let merged = merge3_lines(base.as_bytes(), mine.as_bytes(), theirs.as_bytes());
    let elapsed = thread_cpu_time() - started;
    assert!(elapsed < Duration::from_secs(5), "took {elapsed:?}");
    // Whatever it decides, it never invents or loses bytes silently: a clean result holds both edits.
    if let Merge3::Clean(out) = merged {
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text.matches("y\n").count(), n / 1250);
        assert_eq!(text.matches("z\n").count(), n / 1250);
    }
}

// ---------------------------------------------------------------------------------------------
// RA11: the generated mark must sit in a comment.
// ---------------------------------------------------------------------------------------------

#[test]
fn ra11_prose_with_the_mark_is_still_merged_by_lines() {
    let mem = Mem::default();
    let rules = RuleSet::factory();
    let base = mem.tree(&[(
        "README.md",
        "intro\nDO NOT EDIT THIS SECTION\nbody1\n\nmore\nbody2\n",
    )]);
    let mine = mem.tree(&[(
        "README.md",
        "INTRO\nDO NOT EDIT THIS SECTION\nbody1\n\nmore\nbody2\n",
    )]);
    let theirs = mem.tree(&[(
        "README.md",
        "intro\nDO NOT EDIT THIS SECTION\nbody1\n\nmore\nBODY2\n",
    )]);
    let r = merge_files(&base, &mine, &theirs, &RuleMerger::new(&rules, &mem));
    assert!(r.conflicts.is_empty(), "{:?}", r.conflicts);
    assert_eq!(r.joined.len(), 1);
    // A real generated header still asks for regeneration.
    let g = |t: &str| format!("// Code generated by tool. DO NOT EDIT.\n{t}\n");
    let base = mem.tree(&[("x.go", &g("a"))]);
    let mine = mem.tree(&[("x.go", &g("b"))]);
    let theirs = mem.tree(&[("x.go", &g("c"))]);
    let r = merge_files(&base, &mine, &theirs, &RuleMerger::new(&rules, &mem));
    assert_eq!(r.conflicts.len(), 1);
    assert_eq!(r.conflicts[0].detail.as_ref().unwrap().rule, "regenerate");
}

// ---------------------------------------------------------------------------------------------
// RA12: `keys` accepts only what is JSON.
// ---------------------------------------------------------------------------------------------

#[test]
fn ra12_invalid_json_values_are_unfit() {
    let doc = |v: &str| format!("{{\n  \"a\": {v},\n  \"z\": 1\n}}\n").into_bytes();
    let ok = doc("1");
    for bad in [
        "-",
        "e",
        "1-2",
        "01",
        "1.",
        "+1",
        ".5",
        "1e",
        "[1,,2]",
        "[1,]",
        "[,1]",
        "[",
        "tru",
        "\"a\\qb\"",
        "\"\\u12G4\"",
        "[1 2]",
        "{\"k\" 1}",
    ] {
        let d = doc(bad);
        assert!(
            matches!(merge_keys(&d, &ok, &ok), KeysMerge::Unfit),
            "{bad} must not parse"
        );
        assert!(
            matches!(merge_keys(&ok, &d, &ok), KeysMerge::Unfit),
            "{bad} must not parse"
        );
    }
    for good in [
        "0",
        "-0.5E+3",
        "1e5",
        "123456789012345678901234567890",
        "[1, [2, {\"a\": null}]]",
        "[]",
        "true",
        "false",
        "null",
        "\"a\\u00e9\\n\"",
        "[ ]",
        "[\"x\", -1.5e-3]",
    ] {
        let d = doc(good);
        assert!(
            matches!(merge_keys(&d, &d, &d), KeysMerge::Clean(_)),
            "{good} must parse"
        );
    }
}

// ---------------------------------------------------------------------------------------------
// RA17: several `**` do not blow up.
// ---------------------------------------------------------------------------------------------

#[test]
fn ra17_many_double_stars_match_in_polynomial_time() {
    let started = thread_cpu_time();
    let g = Glob::new("**/**/**/**/**/**/**/**/**/**/**/**/x").unwrap();
    assert!(!g.matches(&format!("{}y", "dir/".repeat(60))));
    assert!(g.matches(&format!("{}x", "dir/".repeat(60))));
    let g = Glob::new("**/a/**/a/**/a/**/a/**/a/**/a/**/a/**/b").unwrap();
    assert!(!g.matches(&format!("{}c", "a/".repeat(60))));
    let elapsed = thread_cpu_time() - started;
    assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
}

// ---------------------------------------------------------------------------------------------
// Review of the weak tests: `Clean` against an independent oracle, keys that see the order.
// ---------------------------------------------------------------------------------------------

/// A hunk of a side over the base: base lines `a..b` became `lines`.
#[derive(Clone, Debug)]
struct OHunk {
    a: usize,
    b: usize,
    lines: Vec<String>,
}

/// The hunks of `side` over `base` when every line is unique, so the alignment is not a choice:
/// a base line is kept iff it appears in `side`, in the same relative order.
fn hunks_of(base: &[String], side: &[String]) -> Vec<OHunk> {
    let mut out = Vec::new();
    let (mut bi, mut si) = (0usize, 0usize);
    loop {
        let (from_b, from_s) = (bi, si);
        while bi < base.len() && !side.contains(&base[bi]) {
            bi += 1;
        }
        while si < side.len() && !base.contains(&side[si]) {
            si += 1;
        }
        if bi > from_b || si > from_s {
            out.push(OHunk {
                a: from_b,
                b: bi,
                lines: side[from_s..si].to_vec(),
            });
        }
        if bi >= base.len() && si >= side.len() {
            break;
        }
        // Both now sit on the same kept line.
        assert_eq!(base[bi], side[si]);
        bi += 1;
        si += 1;
    }
    out
}

/// The three-way merge by the contract's definition, written independently: hunks that touch
/// form one group; a group changed by one side takes that side; by both takes the result only if
/// identical, else it clashes.
fn oracle(base: &[String], mine: &[String], theirs: &[String]) -> Option<Vec<String>> {
    let (hm, ht) = (hunks_of(base, mine), hunks_of(base, theirs));
    let mut all: Vec<(OHunk, bool)> = hm.into_iter().map(|h| (h, true)).collect();
    all.extend(ht.into_iter().map(|h| (h, false)));
    all.sort_by_key(|(h, _)| (h.a, h.b));
    let mut out = Vec::new();
    let mut pos = 0;
    let mut i = 0;
    while i < all.len() {
        let start = all[i].0.a;
        let mut end = all[i].0.b;
        let mut j = i;
        while j < all.len() && all[j].0.a <= end {
            end = end.max(all[j].0.b);
            j += 1;
        }
        let group = &all[i..j];
        out.extend(base[pos..start].iter().cloned());
        let render = |own: bool| -> Vec<String> {
            let mut v = Vec::new();
            let mut at = start;
            for (h, _) in group.iter().filter(|(_, m)| *m == own) {
                v.extend(base[at..h.a].iter().cloned());
                v.extend(h.lines.iter().cloned());
                at = h.b;
            }
            v.extend(base[at..end].iter().cloned());
            v
        };
        let has_m = group.iter().any(|(_, m)| *m);
        let has_t = group.iter().any(|(_, m)| !*m);
        match (has_m, has_t) {
            (true, false) => out.extend(render(true)),
            (false, true) => out.extend(render(false)),
            _ => {
                let (a, b) = (render(true), render(false));
                if a != b {
                    return None;
                }
                out.extend(a);
            }
        }
        pos = end;
        i = j;
    }
    out.extend(base[pos..].iter().cloned());
    Some(out)
}

fn edit_unique(rng: &mut Rng, base: &[String], tag: &str) -> Vec<String> {
    let mut v = base.to_vec();
    for j in 0..rng.below(4) {
        match rng.below(3) {
            0 if !v.is_empty() => {
                let at = rng.below(v.len());
                v[at] = format!("{tag}r{j}");
            }
            1 => {
                let at = rng.below(v.len() + 1);
                v.insert(at, format!("{tag}i{j}"));
            }
            _ if !v.is_empty() => {
                let at = rng.below(v.len());
                v.remove(at);
            }
            _ => {}
        }
    }
    v
}

#[test]
fn clean_and_conflict_agree_with_an_independent_oracle_on_unique_lines() {
    let mut rng = Rng(0xD1FF3);
    let (mut clean, mut clash) = (0, 0);
    for _ in 0..6000 {
        let n = rng.below(10);
        let base: Vec<String> = (0..n).map(|i| format!("b{i}")).collect();
        let (mine, theirs) = (
            edit_unique(&mut rng, &base, "m"),
            edit_unique(&mut rng, &base, "t"),
        );
        let (b, m, t) = (lines_of(&base), lines_of(&mine), lines_of(&theirs));
        let got = merge3_lines(&b, &m, &t);
        let swapped = merge3_lines(&b, &t, &m);
        match (oracle(&base, &mine, &theirs), got) {
            (Some(want), Merge3::Clean(out)) => {
                clean += 1;
                assert_eq!(
                    String::from_utf8(out.clone()).unwrap(),
                    String::from_utf8(lines_of(&want)).unwrap(),
                    "{base:?} {mine:?} {theirs:?}"
                );
                assert_eq!(swapped, Merge3::Clean(out.clone()));
                // The contract's properties: every line only one side changed is there once, in
                // its side's order; applying b->m over t is the same thing.
                let text: Vec<String> = String::from_utf8(out)
                    .unwrap()
                    .lines()
                    .map(String::from)
                    .collect();
                for (side, tag) in [(&mine, "m"), (&theirs, "t")] {
                    let added: Vec<&String> = side.iter().filter(|l| l.starts_with(tag)).collect();
                    let got: Vec<&String> = text.iter().filter(|l| l.starts_with(tag)).collect();
                    assert_eq!(added, got);
                }
            }
            (None, Merge3::Conflict(_)) => clash += 1,
            (want, got) => panic!("oracle {want:?} vs jig {got:?}: {base:?} {mine:?} {theirs:?}"),
        }
    }
    assert!(
        clean > 1500 && clash > 500,
        "weak generator: {clean} / {clash}"
    );
}

/// `keys` with values of every shape: order, text of the values and symmetry are exact.
#[test]
fn keys_keep_order_values_and_are_exactly_symmetric() {
    let mut rng = Rng(0xFACE);
    let values = [
        "1",
        "-0.50",
        "1e5",
        "123456789012345678901234567890",
        "\"a\\\"b\"",
        "\"\\u00e9\"",
        "[1, 2]",
        "[\"x\",\"y\"]",
        "null",
        "true",
    ];
    for _ in 0..3000 {
        let n = 1 + rng.below(5);
        let base: Vec<(String, String)> = (0..n)
            .map(|i| (format!("k{i}"), values[rng.below(values.len())].to_string()))
            .collect();
        let mut mine = base.clone();
        let mut theirs = base.clone();
        for j in 0..rng.below(3) {
            let at = rng.below(mine.len() + 1);
            mine.insert(
                at,
                (format!("m{j}"), values[rng.below(values.len())].to_string()),
            );
        }
        for j in 0..rng.below(3) {
            let at = rng.below(theirs.len() + 1);
            theirs.insert(
                at,
                (format!("t{j}"), values[rng.below(values.len())].to_string()),
            );
        }
        let mut deleted = false;
        if rng.below(3) == 0 && mine.len() > 1 {
            // Deleted by the folder (only when the trunk left it alone: deletion joins).
            let key = base[rng.below(n)].0.clone();
            mine.retain(|(k, _)| *k != key);
            deleted = true;
        }
        let doc = |items: &[(String, String)]| -> Vec<u8> {
            let body: Vec<String> = items
                .iter()
                .map(|(k, v)| format!("  \"{k}\": {v}"))
                .collect();
            format!("{{\n{}\n}}\n", body.join(",\n")).into_bytes()
        };
        let (b, m, t) = (doc(&base), doc(&mine), doc(&theirs));
        let (KeysMerge::Clean(x), KeysMerge::Clean(y)) =
            (merge_keys(&b, &m, &t), merge_keys(&b, &t, &m))
        else {
            panic!("keys added apart must join: {mine:?} {theirs:?}");
        };
        if !deleted {
            assert_eq!(x, y, "not symmetric: {mine:?} {theirs:?}");
        }
        let text = String::from_utf8(x).unwrap();
        // Each side's keys come out in that side's order, with the value text untouched.
        let order: Vec<&str> = text
            .lines()
            .filter_map(|l| l.trim().strip_prefix('"')?.split('"').next())
            .collect();
        for side in [&mine, &theirs] {
            let want: Vec<&str> = side
                .iter()
                .map(|(k, _)| k.as_str())
                .filter(|k| order.contains(k))
                .collect();
            let got: Vec<&str> = order.iter().copied().filter(|k| want.contains(k)).collect();
            assert_eq!(want, got, "{text}");
        }
        for (k, v) in mine.iter().chain(&theirs) {
            if base.iter().any(|(bk, _)| bk == k) && !text.contains(&format!("\"{k}\":")) {
                continue;
            }
            assert!(
                text.contains(&format!("\"{k}\": {v}")),
                "{k}: {v} in {text}"
            );
        }
    }
}

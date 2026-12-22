//! Properties of the line merge and of the typed rules (contract F2 §A.9 points 2 and 3).

use jig_core::{KeysMerge, Merge3, merge_keys, merge_set_lines, merge3_lines, merge3_lines_union};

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

fn join(lines: &[String]) -> Vec<u8> {
    lines
        .iter()
        .flat_map(|l| format!("{l}\n").into_bytes())
        .collect()
}

/// A random text over a tiny alphabet, with repeated lines, CRLF lines and an optional missing final newline.
fn random_text(rng: &mut Rng) -> Vec<u8> {
    let n = rng.below(12);
    let mut out = Vec::new();
    for _ in 0..n {
        out.extend_from_slice(format!("l{}", rng.below(5)).as_bytes());
        out.extend_from_slice(if rng.below(10) == 0 { b"\r\n" } else { b"\n" });
    }
    if rng.below(6) == 0 && !out.is_empty() {
        out.pop();
    }
    out
}

fn mutate(rng: &mut Rng, text: &[u8]) -> Vec<u8> {
    let mut lines: Vec<Vec<u8>> = jig_core::split_lines(text)
        .iter()
        .map(|l| l.to_vec())
        .collect();
    for _ in 0..rng.below(4) {
        match rng.below(3) {
            0 if !lines.is_empty() => {
                let i = rng.below(lines.len());
                lines[i] = format!("x{}\n", rng.below(4)).into_bytes();
            }
            1 => {
                let i = rng.below(lines.len() + 1);
                lines.insert(i, format!("n{}\n", rng.below(4)).into_bytes());
            }
            _ if !lines.is_empty() => {
                let i = rng.below(lines.len());
                lines.remove(i);
            }
            _ => {}
        }
    }
    lines.concat()
}

#[test]
fn identity_and_symmetry_on_random_texts() {
    let mut rng = Rng(0x9E3779B97F4A7C15);
    let (mut clean, mut clash) = (0, 0);
    for _ in 0..4000 {
        let base = random_text(&mut rng);
        let mine = mutate(&mut rng, &base);
        let theirs = mutate(&mut rng, &base);
        assert_eq!(
            merge3_lines(&base, &mine, &base),
            Merge3::Clean(mine.clone())
        );
        assert_eq!(
            merge3_lines(&base, &base, &theirs),
            Merge3::Clean(theirs.clone())
        );
        let ab = merge3_lines(&base, &mine, &theirs);
        let ba = merge3_lines(&base, &theirs, &mine);
        match (&ab, &ba) {
            (Merge3::Clean(x), Merge3::Clean(y)) => {
                assert_eq!(x, y, "order changed a clean merge");
                clean += 1;
            }
            (Merge3::Conflict(_), Merge3::Conflict(_)) => clash += 1,
            _ => panic!("one order merged, the other clashed"),
        }
        // Merging the same text on both sides is always clean.
        assert_eq!(
            merge3_lines(&base, &mine, &mine),
            Merge3::Clean(mine.clone())
        );
    }
    assert!(
        clean > 300 && clash > 300,
        "weak generator: {clean} clean, {clash} clash"
    );
}

/// Edits separated by at least two untouched lines never clash and no line is lost or duplicated.
#[test]
fn separate_edits_join_to_the_expected_text_in_any_order() {
    let mut rng = Rng(0xDEADBEEFCAFE1234);
    for _ in 0..3000 {
        let n = 8 + rng.below(30);
        let base: Vec<String> = (0..n).map(|i| format!("line {i}")).collect();
        // Choose edit sites 3 lines apart, then give each site to mine or theirs.
        let mut mine: Vec<String> = Vec::new();
        let mut theirs: Vec<String> = Vec::new();
        let mut expected: Vec<String> = Vec::new();
        let mut i = 0;
        while i < n {
            let line = &base[i];
            let site = i % 3 == 1 && rng.below(2) == 0;
            if !site {
                for v in [&mut mine, &mut theirs, &mut expected] {
                    v.push(line.clone());
                }
                i += 1;
                continue;
            }
            let mine_owns = rng.below(2) == 0;
            let (own, other) = if mine_owns {
                (&mut mine, &mut theirs)
            } else {
                (&mut theirs, &mut mine)
            };
            match rng.below(3) {
                0 => {
                    own.push(format!("edited {i}"));
                    expected.push(format!("edited {i}"));
                    other.push(line.clone());
                }
                1 => {
                    own.push(line.clone());
                    own.push(format!("inserted after {i}"));
                    other.push(line.clone());
                    expected.push(line.clone());
                    expected.push(format!("inserted after {i}"));
                }
                _ => {
                    other.push(line.clone());
                }
            }
            i += 1;
        }
        let b = join(&base);
        let (m, t) = (join(&mine), join(&theirs));
        for (x, y) in [(&m, &t), (&t, &m)] {
            match merge3_lines(&b, x, y) {
                Merge3::Clean(r) => assert_eq!(r, join(&expected)),
                Merge3::Conflict(h) => panic!("unexpected clash {h:?}"),
            }
        }
    }
}

#[test]
fn touching_edits_of_the_same_line_always_clash() {
    let mut rng = Rng(77);
    for _ in 0..2000 {
        let n = 3 + rng.below(20);
        let base: Vec<String> = (0..n).map(|i| format!("line {i}")).collect();
        let at = rng.below(n);
        let (mut m, mut t) = (base.clone(), base.clone());
        m[at] = "mine".into();
        t[at] = "theirs".into();
        let result = merge3_lines(&join(&base), &join(&m), &join(&t));
        let Merge3::Conflict(h) = result else {
            panic!("expected a clash")
        };
        assert_eq!(h.len(), 1);
        assert_eq!((h[0].base.start, h[0].base.count), (at + 1, 1));
        assert_eq!(h[0].mine_lines, vec!["mine"]);
        assert_eq!(h[0].theirs_lines, vec!["theirs"]);
    }
}

#[test]
fn clean_merge_keeps_every_line_exactly_one_side_changed() {
    let mut rng = Rng(4242);
    for _ in 0..3000 {
        let base = random_text(&mut rng);
        let mine = mutate(&mut rng, &base);
        // Theirs only appends at the end: its lines must all appear, in order, at the end.
        let mut theirs = base.clone();
        if !theirs.is_empty() && !theirs.ends_with(b"\n") {
            theirs.push(b'\n');
        }
        theirs.extend_from_slice(b"tail one\ntail two\n");
        if let Merge3::Clean(r) = merge3_lines(&base, &mine, &theirs) {
            assert!(r.ends_with(b"tail one\ntail two\n"));
        }
    }
}

fn pretty(keys: &[(String, u32)]) -> Vec<u8> {
    let body: Vec<String> = keys
        .iter()
        .map(|(k, v)| format!("  \"{k}\": {v}"))
        .collect();
    format!("{{\n{}\n}}\n", body.join(",\n")).into_bytes()
}

#[test]
fn keys_added_apart_join_the_same_in_any_order() {
    let mut rng = Rng(99);
    for _ in 0..1500 {
        let n = 1 + rng.below(6);
        let base: Vec<(String, u32)> = (0..n).map(|i| (format!("k{i}"), i as u32)).collect();
        let mut mine = base.clone();
        let mut theirs = base.clone();
        for j in 0..rng.below(3) {
            mine.insert(rng.below(mine.len() + 1), (format!("m{j}"), 100 + j as u32));
        }
        for j in 0..rng.below(3) {
            theirs.insert(
                rng.below(theirs.len() + 1),
                (format!("t{j}"), 200 + j as u32),
            );
        }
        let (b, m, t) = (pretty(&base), pretty(&mine), pretty(&theirs));
        let (KeysMerge::Clean(x), KeysMerge::Clean(y)) =
            (merge_keys(&b, &m, &t), merge_keys(&b, &t, &m))
        else {
            panic!("keys added apart must join");
        };
        // Same set of keys either way, every key once; the order may differ only inside same-point groups.
        let text = String::from_utf8(x.clone()).unwrap();
        for (k, _) in mine.iter().chain(theirs.iter()) {
            assert_eq!(
                text.matches(&format!("\"{k}\":")).count(),
                1,
                "{k} in {text}"
            );
        }
        assert_eq!(x.len(), y.len());
    }
}

#[test]
fn set_lines_union_is_symmetric() {
    let mut rng = Rng(5);
    for _ in 0..1500 {
        let base: Vec<String> = (0..rng.below(5)).map(|i| format!("b{i}")).collect();
        let mut mine = base.clone();
        let mut theirs = base.clone();
        for j in 0..rng.below(3) {
            mine.insert(rng.below(mine.len() + 1), format!("m{j}"));
        }
        for j in 0..rng.below(3) {
            theirs.insert(rng.below(theirs.len() + 1), format!("t{j}"));
        }
        let (b, m, t) = (join(&base), join(&mine), join(&theirs));
        let x = merge_set_lines(&b, &m, &t).unwrap();
        let y = merge_set_lines(&b, &t, &m).unwrap();
        let mut xs: Vec<&[u8]> = x.split(|c| *c == b'\n').collect();
        let mut ys: Vec<&[u8]> = y.split(|c| *c == b'\n').collect();
        xs.sort();
        ys.sort();
        assert_eq!(xs, ys);
        for line in mine.iter().chain(&theirs) {
            assert!(String::from_utf8_lossy(&x).lines().any(|l| l == line));
        }
    }
}

/// The `union` rule never changes a merge that was already clean.
#[test]
fn union_agrees_with_lines_whenever_lines_is_clean() {
    let mut rng = Rng(0x1234_5678_9ABC_DEF1);
    let (mut clean, mut rescued) = (0, 0);
    for _ in 0..4000 {
        let base = random_text(&mut rng);
        let mine = mutate(&mut rng, &base);
        let theirs = mutate(&mut rng, &base);
        let plain = merge3_lines(&base, &mine, &theirs);
        let union = merge3_lines_union(&base, &mine, &theirs);
        match (&plain, &union) {
            (Merge3::Clean(a), Merge3::Clean(b)) => {
                assert_eq!(a, b);
                clean += 1;
            }
            (Merge3::Conflict(_), Merge3::Clean(_)) => rescued += 1,
            (Merge3::Conflict(a), Merge3::Conflict(b)) => assert!(b.len() <= a.len()),
            (Merge3::Clean(_), Merge3::Conflict(_)) => panic!("union clashed where lines merged"),
        }
        assert_eq!(union, merge3_lines_union(&base, &mine, &theirs));
    }
    assert!(
        clean > 300 && rescued > 50,
        "weak generator: {clean}, {rescued}"
    );
}

/// Both sides only append or insert new lines: everything joins, nothing is lost or duplicated, the
/// trunk's lines come first at a shared point and each side keeps its own order.
#[test]
fn union_keeps_every_inserted_line_once_trunk_first() {
    let mut rng = Rng(0x0FED_CBA9_8765_4321);
    for _ in 0..3000 {
        let n = rng.below(8);
        let base: Vec<String> = (0..n).map(|i| format!("base {i}")).collect();
        let (mut mine, mut theirs) = (base.clone(), base.clone());
        // Insert distinct new lines at random points of each side.
        for (side, name) in [(&mut mine, "mine"), (&mut theirs, "theirs")] {
            let mut gaps: Vec<usize> = (0..rng.below(4))
                .map(|_| rng.below(base.len() + 1))
                .collect();
            gaps.sort_unstable();
            for (k, gap) in gaps.into_iter().enumerate() {
                side.insert(gap + k, format!("{name} {k}"));
            }
        }
        let (b, m, t) = (join(&base), join(&mine), join(&theirs));
        let Merge3::Clean(out) = merge3_lines_union(&b, &m, &t) else {
            panic!(
                "pure insertions must always join:\nbase {base:?}\nmine {mine:?}\ntheirs {theirs:?}"
            );
        };
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        for line in mine.iter().chain(&theirs) {
            assert_eq!(
                lines.iter().filter(|l| *l == line).count(),
                1,
                "{line} in {lines:?}"
            );
        }
        let order = |prefix: &str| -> Vec<&str> {
            lines
                .iter()
                .copied()
                .filter(|l| l.starts_with(prefix))
                .collect()
        };
        for prefix in ["base ", "mine ", "theirs "] {
            let mut sorted = order(prefix);
            sorted.sort_by_key(|l| l.rsplit(' ').next().unwrap().parse::<usize>().unwrap());
            assert_eq!(order(prefix), sorted, "{prefix} lines changed order");
        }
        // At the very same gap the trunk's lines precede the folder's.
        let t_pos = |l: &str| lines.iter().position(|x| *x == l).unwrap();
        for (i, line) in mine
            .iter()
            .enumerate()
            .filter(|(_, l)| l.starts_with("mine"))
        {
            let gap_after = mine[..i]
                .iter()
                .rev()
                .find(|l| l.starts_with("base "))
                .cloned();
            for other in theirs.iter().filter(|l| l.starts_with("theirs")) {
                let j = theirs.iter().position(|l| l == other).unwrap();
                let t_gap = theirs[..j]
                    .iter()
                    .rev()
                    .find(|l| l.starts_with("base "))
                    .cloned();
                if t_gap == gap_after {
                    assert!(t_pos(other) < t_pos(line), "{other} must precede {line}");
                }
            }
        }
    }
}

#[test]
fn union_does_not_panic_on_arbitrary_bytes() {
    let mut rng = Rng(0xABCD_EF01_2345_6789);
    for _ in 0..3000 {
        let mut make = || -> Vec<u8> {
            (0..rng.below(24))
                .map(|_| [b'a', b'\n', b'\r', 0, 0xff, b'b'][rng.below(6)])
                .collect()
        };
        let (b, m, t) = (make(), make(), make());
        let _ = merge3_lines_union(&b, &m, &t);
    }
}

//! F7 (contract §2): `union` writes a block both insertions hold once; nothing else is dropped.

use jig_core::{Merge3, merge3_lines_union};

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

fn text(lines: &[String]) -> Vec<u8> {
    lines
        .iter()
        .flat_map(|l| format!("{l}\n").into_bytes())
        .collect()
}

/// `base` is `a`, `z`; a side inserts `ins` between them.
fn merged(mine: &[String], theirs: &[String]) -> Vec<String> {
    let build = |ins: &[String]| {
        let mut v = vec!["a".to_string()];
        v.extend(ins.iter().cloned());
        v.push("z".into());
        text(&v)
    };
    let base = text(&["a".to_string(), "z".to_string()]);
    match merge3_lines_union(&base, &build(mine), &build(theirs)) {
        Merge3::Clean(out) => {
            let all: Vec<String> = String::from_utf8(out)
                .unwrap()
                .lines()
                .map(str::to_string)
                .collect();
            assert_eq!(all.first().map(String::as_str), Some("a"));
            assert_eq!(all.last().map(String::as_str), Some("z"));
            all[1..all.len() - 1].to_vec()
        }
        Merge3::Conflict(h) => panic!("insertions at one point must join: {h:?}"),
    }
}

fn v(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

#[test]
fn the_pilot_case_two_insertions_sharing_seven_rows_keep_them_once() {
    let rows: Vec<String> = (1..=7)
        .map(|i| format!("| #{i} | decision numero {i} | hecho |"))
        .collect();
    let mut theirs = rows.clone();
    theirs.push("| #78 | la fila del tronco | hecho |".into());
    let mut mine = rows.clone();
    mine.push("| #73 | la fila de la carpeta | hecho |".into());
    let out = merged(&mine, &theirs);
    let mut want = rows.clone();
    want.push("| #78 | la fila del tronco | hecho |".into());
    want.push("| #73 | la fila de la carpeta | hecho |".into());
    assert_eq!(out, want);
}

#[test]
fn a_shared_block_in_the_middle_splits_the_two_insertions_around_it() {
    let shared = v(&[
        "| fila compartida uno | texto largo |",
        "| fila compartida dos | texto largo |",
    ]);
    let theirs = [v(&["t-antes"]), shared.clone(), v(&["t-despues"])].concat();
    let mine = [v(&["m-antes"]), shared.clone(), v(&["m-despues"])].concat();
    assert_eq!(
        merged(&mine, &theirs),
        [
            v(&["t-antes", "m-antes"]),
            shared,
            v(&["t-despues", "m-despues"])
        ]
        .concat()
    );
}

#[test]
fn scaffolding_shared_by_two_records_is_never_collapsed() {
    // The blank line and the header look the same; the records differ: both stay whole.
    let theirs = v(&["", "[[r]]", "name = \"c\""]);
    let mine = v(&["", "[[r]]", "name = \"b\""]);
    assert_eq!(
        merged(&mine, &theirs),
        v(&["", "[[r]]", "name = \"c\"", "", "[[r]]", "name = \"b\""])
    );
    // One equal line is not a block worth collapsing.
    assert_eq!(
        merged(&v(&["X", "M"]), &v(&["T", "X"])),
        v(&["T", "X", "X", "M"])
    );
}

/// Random insertions over an alphabet of long rows and short scaffolding lines: each side's lines
/// survive in their own order, nothing is invented, and the result is never longer than both together.
#[test]
fn each_side_survives_as_a_subsequence_and_nothing_is_invented() {
    let mut rng = Rng(0x0F7C_0FFE);
    let alphabet = [
        "",
        "}",
        "},",
        "[[r]]",
        "x",
        "| fila larga numero uno |",
        "| fila larga numero dos |",
        "| fila larga numero tres |",
    ];
    let pick = |rng: &mut Rng| -> Vec<String> {
        (0..rng.below(7))
            .map(|_| alphabet[rng.below(alphabet.len())].to_string())
            .collect()
    };
    let is_subsequence = |small: &[String], big: &[String]| {
        let mut it = big.iter();
        small.iter().all(|s| it.any(|b| b == s))
    };
    let mut collapsed = 0;
    for _ in 0..3000 {
        let (mine, theirs) = (pick(&mut rng), pick(&mut rng));
        let out = merged(&mine, &theirs);
        assert!(is_subsequence(&theirs, &out), "{theirs:?} in {out:?}");
        assert!(is_subsequence(&mine, &out), "{mine:?} in {out:?}");
        assert!(out.len() <= mine.len() + theirs.len());
        assert!(out.len() >= mine.len().max(theirs.len()));
        for line in &out {
            assert!(mine.contains(line) || theirs.contains(line));
        }
        if out.len() < mine.len() + theirs.len() {
            collapsed += 1;
        }
    }
    assert!(collapsed > 200, "generator too weak: {collapsed}");
}

/// Two sides that each add their own distinct rows around a shared run of rows: the run is written
/// once and the layout is exactly "trunk's, folder's, shared, trunk's, folder's".
#[test]
fn a_shared_run_is_written_once_and_the_rest_keeps_trunk_first() {
    let mut rng = Rng(0x005E_EDF7);
    for case in 0..2000 {
        let shared: Vec<String> = (0..1 + rng.below(4))
            .map(|i| format!("fila compartida {case} numero {i}"))
            .collect();
        let own = |tag: &str, rng: &mut Rng| -> Vec<String> {
            (0..rng.below(3))
                .map(|i| format!("fila propia {tag} {case} {i}"))
                .collect()
        };
        let (t1, t2) = (own("t1", &mut rng), own("t2", &mut rng));
        let (m1, m2) = (own("m1", &mut rng), own("m2", &mut rng));
        let theirs = [t1.clone(), shared.clone(), t2.clone()].concat();
        let mine = [m1.clone(), shared.clone(), m2.clone()].concat();
        let want = [t1, m1, shared, t2, m2].concat();
        assert_eq!(merged(&mine, &theirs), want, "case {case}");
    }
}

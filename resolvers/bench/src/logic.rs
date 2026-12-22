//! The pure parts of the bench: rebuilding what the author would have written in parallel, and the
//! metrics that compare a resolver's result with what really landed. No Git, no files, no clock.

use std::collections::BTreeSet;

use jig_core::{Merge3, line_hunks, merge3_lines, merge3_lines_marked, split_lines};

fn bare(line: &[u8]) -> &[u8] {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    line.strip_suffix(b"\r").unwrap_or(line)
}

/// Replaces every conflict block of `marked` (`<<<<<<< mine` .. `>>>>>>> theirs`) by its `mine` lines.
pub fn take_mine_blocks(marked: &[u8]) -> Vec<u8> {
    #[derive(PartialEq)]
    enum State {
        Outside,
        Mine,
        Base,
        Theirs,
    }
    let mut state = State::Outside;
    let mut out = Vec::with_capacity(marked.len());
    for line in split_lines(marked) {
        let text = bare(line);
        state = match state {
            State::Outside if text.starts_with(b"<<<<<<< mine") => State::Mine,
            State::Outside => {
                out.extend_from_slice(line);
                State::Outside
            }
            State::Mine if text.starts_with(b"||||||| base") => State::Base,
            State::Mine => {
                out.extend_from_slice(line);
                State::Mine
            }
            State::Base if text == b"=======" => State::Theirs,
            State::Base => State::Base,
            State::Theirs if text.starts_with(b">>>>>>> theirs") => State::Outside,
            State::Theirs => State::Theirs,
        };
    }
    out
}

/// Why a file could not be turned into a conflict.
pub const CLEAN: &str = "clean_merge";

/// What B would have written in parallel, from S (the base A started from), P (the trunk B landed
/// on) and R (what B landed). Squashed pull requests keep no such file, so it is rebuilt:
/// `merge3(base = P, mine = R, theirs = S)` takes B's edit off the trunk's changes; where that
/// clashes, B's own side wins. `Err` when the rebuilt file would merge cleanly with P (not a conflict).
pub fn rebuild_mine(s: &[u8], p: &[u8], r: &[u8]) -> Result<Vec<u8>, &'static str> {
    let mine = match merge3_lines_marked(p, r, s) {
        Some(marked) => take_mine_blocks(&marked),
        None => match merge3_lines(p, r, s) {
            Merge3::Clean(merged) => merged,
            Merge3::Conflict(_) => return Err(CLEAN),
        },
    };
    match merge3_lines(s, &mine, p) {
        Merge3::Conflict(_) => Ok(mine),
        Merge3::Clean(_) => Err(CLEAN),
    }
}

fn lines_text(bytes: &[u8]) -> Vec<String> {
    split_lines(bytes)
        .iter()
        .map(|l| String::from_utf8_lossy(bare(l)).into_owned())
        .collect()
}

/// Lines without trailing whitespace, empty lines dropped.
fn normalized(bytes: &[u8]) -> Vec<String> {
    lines_text(bytes)
        .into_iter()
        .map(|l| l.trim_end().to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

/// Equal once trailing whitespace and empty lines are ignored.
pub fn same_normalized(a: &[u8], b: &[u8]) -> bool {
    normalized(a) == normalized(b)
}

fn line_set(bytes: &[u8]) -> BTreeSet<String> {
    lines_text(bytes)
        .into_iter()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

/// Jaccard similarity of the sets of non-empty lines (1.0 when both are empty).
pub fn jaccard(a: &[u8], b: &[u8]) -> f64 {
    let (a, b) = (line_set(a), line_set(b));
    let union = a.union(&b).count();
    if union == 0 {
        return 1.0;
    }
    a.intersection(&b).count() as f64 / union as f64
}

/// The significant lines (trimmed, at least 3 characters) `side` adds to `base`, sorted and unique.
pub fn added_lines(base: &[u8], side: &[u8]) -> Vec<String> {
    let lines = lines_text(side);
    let mut out = BTreeSet::new();
    for h in line_hunks(base, side) {
        for l in &lines[h.b_start..h.b_end] {
            let t = l.trim();
            if t.chars().count() >= 3 {
                out.insert(t.to_string());
            }
        }
    }
    out.into_iter().collect()
}

/// `(lost_mine, lost_theirs)`: how many significant lines each side added to the base that the result
/// does not hold. A conservative proxy for "the tests of both sides still pass".
pub fn lost_lines(base: &[u8], mine: &[u8], theirs: &[u8], result: &[u8]) -> (usize, usize) {
    let present = line_set(result);
    let lost = |side: &[u8]| {
        added_lines(base, side)
            .iter()
            .filter(|l| !present.contains(*l))
            .count()
    };
    (lost(mine), lost(theirs))
}

/// Like [`lost_lines`], but only counting the lines the landed `expected` file keeps: where the real
/// history itself dropped a line of one side (B rewrote it), dropping it is not a loss.
pub fn lost_vs_landed(
    base: &[u8],
    mine: &[u8],
    theirs: &[u8],
    expected: &[u8],
    result: &[u8],
) -> (usize, usize) {
    let (kept, present) = (line_set(expected), line_set(result));
    let lost = |side: &[u8]| {
        added_lines(base, side)
            .iter()
            .filter(|l| kept.contains(*l) && !present.contains(*l))
            .count()
    };
    (lost(mine), lost(theirs))
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: &str = "a\nb\nc\nd\ne\nf\ng\n";

    #[test]
    fn blocks_are_replaced_by_the_mine_lines() {
        let marked = "x\n<<<<<<< mine\nM1\nM2\n||||||| base\nB\n=======\nT\n>>>>>>> theirs\ny\n<<<<<<< mine\nM3\n||||||| base\n=======\nT2\n>>>>>>> theirs\nz\n";
        assert_eq!(
            String::from_utf8(take_mine_blocks(marked.as_bytes())).unwrap(),
            "x\nM1\nM2\ny\nM3\nz\n"
        );
        let crlf = "x\r\n<<<<<<< mine\r\nM\r\n||||||| base\r\n=======\r\nT\r\n>>>>>>> theirs\r\n";
        assert_eq!(take_mine_blocks(crlf.as_bytes()), b"x\r\nM\r\n");
        assert_eq!(take_mine_blocks(b"plain\n"), b"plain\n");
    }

    #[test]
    fn mine_is_rebuilt_when_the_edit_clashes_with_the_trunk() {
        // The trunk (P) changed line c; B (R) changed it too, differently, and line g.
        let p = "a\nb\nC-trunk\nd\ne\nf\ng\n";
        let r = "a\nb\nC-b\nd\ne\nf\nG-b\n";
        let mine = rebuild_mine(S.as_bytes(), p.as_bytes(), r.as_bytes()).expect("conflict");
        assert_eq!(
            String::from_utf8(mine).unwrap(),
            "a\nb\nC-b\nd\ne\nf\nG-b\n"
        );
    }

    #[test]
    fn mine_comes_from_a_clean_merge_but_is_then_checked_against_the_trunk() {
        // R = P + B's edit of line g only: merge3(P, R, S) is clean (S's line c, B's line g), and its
        // result does not clash with P, so the pair is not a real conflict.
        let p = "a\nb\nC-trunk\nd\ne\nf\ng\n";
        let r = "a\nb\nC-trunk\nd\ne\nf\nG-b\n";
        assert_eq!(
            rebuild_mine(S.as_bytes(), p.as_bytes(), r.as_bytes()),
            Err(CLEAN)
        );
    }

    #[test]
    fn a_file_that_merges_cleanly_is_not_reproduced() {
        let p = "a\nb\nC-trunk\nd\ne\nf\ng\n";
        let r = "a\nb\nC-trunk\nd\ne\nf\ng\nh\n";
        assert_eq!(
            rebuild_mine(S.as_bytes(), p.as_bytes(), r.as_bytes()),
            Err(CLEAN)
        );
    }

    #[test]
    fn metrics_compare_with_what_landed() {
        assert!(same_normalized(b"a  \n\nb\n", b"a\nb"));
        assert!(!same_normalized(b"a\nb\n", b"b\na\n"));
        assert!((jaccard(b"a\nb\nc\n", b"b\nc\nd\n") - 0.5).abs() < 1e-9);
        assert!((jaccard(b"", b"\n\n") - 1.0).abs() < 1e-9);
        assert!((jaccard(b"a\n", b"b\n")).abs() < 1e-9);
    }

    #[test]
    fn keeps_both_counts_the_lines_each_side_added() {
        let base = "a\nb\nc\n";
        let mine = "a\nmine-line\nb\nc\n";
        let theirs = "a\nb\ntheirs-line\nx\nc\n";
        assert_eq!(
            added_lines(base.as_bytes(), mine.as_bytes()),
            vec!["mine-line"]
        );
        assert_eq!(
            added_lines(base.as_bytes(), theirs.as_bytes()),
            vec!["theirs-line"]
        );
        let both = "a\nmine-line\nb\ntheirs-line\nc\n";
        let at = |r: &str| {
            lost_lines(
                base.as_bytes(),
                mine.as_bytes(),
                theirs.as_bytes(),
                r.as_bytes(),
            )
        };
        assert_eq!(at(both), (0, 0));
        assert_eq!(at("a\nb\ntheirs-line\nc\n"), (1, 0));
        assert_eq!(at("a\nmine-line\nb\nc\n"), (0, 1));
        assert_eq!(at(base), (1, 1));
        // The landed file itself dropped the trunk's line: not dropping it again is no loss.
        let landed = "a\nmine-line\nb\nc\n";
        let vs = |r: &str| {
            lost_vs_landed(
                base.as_bytes(),
                mine.as_bytes(),
                theirs.as_bytes(),
                landed.as_bytes(),
                r.as_bytes(),
            )
        };
        assert_eq!(vs(landed), (0, 0));
        assert_eq!(vs("a\nb\nc\n"), (1, 0));
    }
}

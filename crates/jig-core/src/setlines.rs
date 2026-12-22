//! `set-lines` rule: union of line sets where order does not matter (contract F2 §A.3.2).

use std::collections::HashSet;

use crate::lines::split_lines;
use crate::order::merge_order;

/// One side of the merge: its distinct items in order, its line terminator and its final newline.
struct Side {
    items: Vec<(String, usize)>,
    /// Some line that is not structure appears more than once (as written, before collapsing).
    repeats: bool,
    /// Some line starts with `!` (an ignore negation: order decides what it means).
    negation: bool,
    crlf: bool,
    final_newline: bool,
    empty: bool,
}

/// Blank lines and comments are structure: they keep their place and are never collapsed.
fn is_structure(line: &str) -> bool {
    line.trim().is_empty() || line.starts_with('#')
}

fn read(data: &[u8]) -> Option<Side> {
    let lines = split_lines(data);
    let terminated: Vec<&&[u8]> = lines.iter().filter(|l| l.ends_with(b"\n")).collect();
    let crlf = !terminated.is_empty() && terminated.iter().all(|l| l.ends_with(b"\r\n"));
    let mut items = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let (mut repeats, mut negation) = (false, false);
    let mut structure_count: std::collections::HashMap<String, usize> = Default::default();
    for line in &lines {
        let mut body = line.strip_suffix(b"\n").unwrap_or(line);
        if crlf {
            body = body.strip_suffix(b"\r").unwrap_or(body);
        }
        let text = std::str::from_utf8(body).ok()?.to_string();
        if is_structure(&text) {
            let n = structure_count.entry(text.clone()).or_insert(0);
            items.push((text, *n));
            *n += 1;
        } else {
            negation |= text.starts_with('!');
            if seen.insert(text.clone()) {
                items.push((text, 0));
            } else {
                repeats = true;
            }
        }
    }
    Some(Side {
        items,
        repeats,
        negation,
        crlf,
        final_newline: data.ends_with(b"\n"),
        empty: data.is_empty(),
    })
}

/// Union of the line sets of `mine` and `theirs` over `base`.
///
/// `None` (the rule does not apply, the caller falls back to lines) when a side is not UTF-8 text,
/// when any version holds an ignore negation (`!pattern`: there the order of the lines is the
/// meaning), or when the base repeats a line (a repeated line may be deliberate, as in
/// `foo`, `!foo`, `foo`; collapsing it would change what the file says). A line a side repeats that
/// the base did not is collapsed: it is the same member of the set. Lines nobody added are never
/// reordered or collapsed (review RA3, RA4).
pub fn merge_set_lines(base: &[u8], mine: &[u8], theirs: &[u8]) -> Option<Vec<u8>> {
    let (b, m, t) = (read(base)?, read(mine)?, read(theirs)?);
    if b.repeats || b.negation || m.negation || t.negation {
        return None;
    }
    let keys = |s: &Side| -> Vec<(String, usize)> { s.items.clone() };
    let in_base: HashSet<&(String, usize)> = b.items.iter().collect();
    let in_mine: HashSet<&(String, usize)> = m.items.iter().collect();
    let in_theirs: HashSet<&(String, usize)> = t.items.iter().collect();
    let order = merge_order(&keys(&b), &keys(&m), &keys(&t));
    let kept: Vec<&(String, usize)> = order
        .iter()
        .filter(|k| !(in_base.contains(k) && (!in_mine.contains(k) || !in_theirs.contains(k))))
        .collect();
    let crlf =
        [&m, &t].iter().filter(|s| !s.empty).all(|s| s.crlf) && [&m, &t].iter().any(|s| !s.empty);
    // Three-way on a boolean: the side that left the base's form wins.
    let final_newline = if m.final_newline == b.final_newline {
        t.final_newline
    } else {
        m.final_newline
    };
    let eol = if crlf { "\r\n" } else { "\n" };
    let mut out = String::new();
    for (i, (text, _)) in kept.iter().enumerate() {
        out.push_str(text);
        if i + 1 < kept.len() || final_newline {
            out.push_str(eol);
        }
    }
    Some(out.into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn merge(base: &str, mine: &str, theirs: &str) -> String {
        String::from_utf8(
            merge_set_lines(base.as_bytes(), mine.as_bytes(), theirs.as_bytes()).unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn both_append_to_the_end_without_clash() {
        let base = "target\nnode_modules\n";
        let merged = merge(
            base,
            "target\nnode_modules\n.env\n",
            "target\nnode_modules\ndist\n",
        );
        assert_eq!(merged, "target\nnode_modules\n.env\ndist\n");
        assert_eq!(
            merge(
                base,
                "target\nnode_modules\ndist\n",
                "target\nnode_modules\n.env\n"
            ),
            merged
        );
    }

    #[test]
    fn deletions_by_either_side_stand_and_duplicates_collapse() {
        let base = "a\nb\nc\n";
        assert_eq!(merge(base, "a\nc\n", "a\nb\nc\nb\n"), "a\nc\n");
        assert_eq!(merge(base, "a\nb\nc\nx\n", "a\nb\nc\nx\n"), "a\nb\nc\nx\n");
        assert_eq!(merge(base, "a\nb\nc\nd\nd\n", "a\nb\nc\n"), "a\nb\nc\nd\n");
    }

    #[test]
    fn blanks_and_comments_are_kept_in_place() {
        let base = "# deps\na\n\n# build\nb\n";
        let mine = "# deps\na\nnew\n\n# build\nb\n";
        let theirs = "# deps\na\n\n# build\nb\nz\n";
        assert_eq!(
            merge(base, mine, theirs),
            "# deps\na\nnew\n\n# build\nb\nz\n"
        );
    }

    #[test]
    fn crlf_and_missing_final_newline() {
        assert_eq!(
            merge("a\r\n", "a\r\nb\r\n", "a\r\nc\r\n"),
            "a\r\nb\r\nc\r\n"
        );
        assert_eq!(merge("a\nb", "a\nb\nm", "a\nb"), "a\nb\nm");
    }

    fn unmerged(base: &str, mine: &str, theirs: &str) -> bool {
        merge_set_lines(base.as_bytes(), mine.as_bytes(), theirs.as_bytes()).is_none()
    }

    #[test]
    fn what_each_side_appended_keeps_its_own_order() {
        let base = "a\n";
        // The old rule sorted the whole group by bytes and split `m` from its comment.
        assert_eq!(
            merge(base, "a\nm\n# note\n", "a\nb2\n"),
            "a\nb2\nm\n# note\n"
        );
        assert_eq!(
            merge(base, "a\nb2\n", "a\nm\n# note\n"),
            "a\nb2\nm\n# note\n"
        );
        // Untouched lines are not reordered.
        assert_eq!(merge("z\ny\n", "z\ny\nx\n", "z\ny\nw\n"), "z\ny\nw\nx\n");
    }

    #[test]
    fn negations_and_repeated_base_lines_fall_back_to_lines() {
        // Review RA3: `!logs/keep` must stay after `logs/`; the order is the meaning there.
        assert!(unmerged("a\n", "a\nlogs/\n!logs/keep\n", "a\ntmp/\n"));
        assert!(unmerged("a\n!a\n", "a\n!a\nx\n", "a\n!a\ny\n"));
        // Review RA4: `foo`, `!foo`, `foo` re-ignores foo; a set would collapse it.
        assert!(unmerged(
            "foo\nbar\nfoo\n",
            "foo\nbar\nfoo\nm\n",
            "foo\nbar\nfoo\nt\n"
        ));
    }

    #[test]
    fn non_utf8_is_not_merged() {
        assert!(merge_set_lines(b"a\n", b"a\n\xff\n", b"a\n").is_none());
    }
}

//! Taking an old change out of the text of today (`jig remove`): the line hunks of the change are
//! inverted and placed on today's text through what was changed since. A hunk that a later change
//! overlaps or touches is not applied: it is told, by its lines in the tip, for somebody to do.

use crate::lines::{LineHunk, Span, line_hunks, split_lines};
use crate::rules::looks_generated;

/// The bytes looked at to tell a binary file.
const BINARY_HEAD: usize = 8192;

/// A text being worked on. Each line remembers which line of the trunk's tip it is, so what is
/// left to do can be named there after other hunks moved it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Lines {
    lines: Vec<(Vec<u8>, Option<usize>)>,
}

impl Lines {
    /// The text a file has at the tip.
    pub fn of_tip(data: &[u8]) -> Lines {
        Lines {
            lines: split_lines(data)
                .into_iter()
                .enumerate()
                .map(|(n, l)| (l.to_vec(), Some(n)))
                .collect(),
        }
    }

    /// A text that is not in the tip: one brought back.
    pub fn brought_back(data: &[u8]) -> Lines {
        Lines {
            lines: split_lines(data)
                .into_iter()
                .map(|l| (l.to_vec(), None))
                .collect(),
        }
    }

    /// The text as bytes.
    pub fn bytes(&self) -> Vec<u8> {
        self.lines
            .iter()
            .flat_map(|(l, _)| l.iter().copied())
            .collect()
    }

    /// How many lines it has.
    pub fn count(&self) -> usize {
        self.lines.len()
    }
}

/// What inverting a change in one text gave.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inversion {
    /// The text with the clean hunks undone.
    pub text: Lines,
    /// Lines the clean hunks took out.
    pub removed: usize,
    /// Lines the clean hunks brought back.
    pub restored: usize,
    /// Hunks that there is nothing left to do about.
    pub gone: usize,
    /// Hunks not applied, as lines of the tip (1-based).
    pub clashes: Vec<Span>,
}

/// Where lines `from..to` of `now` are in the tip.
fn in_tip(now: &Lines, from: usize, to: usize) -> Span {
    let mut held = now.lines[from..to].iter().filter_map(|(_, at)| *at);
    if let Some(first) = held.next() {
        let (low, high) = held.fold((first, first), |(a, b), n| (a.min(n), b.max(n)));
        return Span {
            start: low + 1,
            count: high - low + 1,
        };
    }
    let before = now.lines[..from].iter().rev().find_map(|(_, at)| *at);
    Span {
        start: before.map_or(1, |n| n + 2),
        count: 0,
    }
}

/// Undoes in `now` what turned `before` into `after`.
pub fn invert(before: &[u8], after: &[u8], now: &Lines) -> Inversion {
    let (old, new) = (split_lines(before), split_lines(after));
    let current = now.bytes();
    // Both are read from `after`: `a` is its side in each.
    let mine = line_hunks(after, before);
    let later = line_hunks(after, &current);
    let mut all: Vec<(LineHunk, bool)> = mine
        .into_iter()
        .map(|h| (h, true))
        .chain(later.into_iter().map(|h| (h, false)))
        .collect();
    all.sort_by_key(|(h, _)| (h.a_start, h.a_end));

    let mut edits: Vec<(usize, usize, LineHunk)> = Vec::new();
    let (mut removed, mut restored, mut gone) = (0, 0, 0);
    let mut clashes = Vec::new();
    // How far the lines of `now` are from those of `after`, before the cluster at hand.
    let mut shift: isize = 0;
    let mut i = 0;
    while i < all.len() {
        // A cluster: the hunks of both that overlap or touch.
        let low = all[i].0.a_start;
        let mut high = all[i].0.a_end;
        let mut j = i + 1;
        while j < all.len() && all[j].0.a_start <= high {
            high = high.max(all[j].0.a_end);
            j += 1;
        }
        let cluster = &all[i..j];
        i = j;
        let grown: isize = cluster
            .iter()
            .filter(|(_, ours)| !ours)
            .map(|(h, _)| (h.b_end - h.b_start) as isize - (h.a_end - h.a_start) as isize)
            .sum();
        let from = (low as isize + shift) as usize;
        let to = (high as isize + shift + grown) as usize;
        shift += grown;
        let ours: Vec<LineHunk> = cluster.iter().filter(|c| c.1).map(|c| c.0).collect();
        if ours.is_empty() {
            continue;
        }
        if ours.len() == cluster.len() {
            for h in ours {
                removed += h.a_end - h.a_start;
                restored += h.b_end - h.b_start;
                edits.push((from, to, h));
            }
            continue;
        }
        // Touched since: nothing to do if it reads as undone already, or if what the change put
        // there is not there any more.
        let mut undone: Vec<&[u8]> = Vec::new();
        let mut at = low;
        for h in &ours {
            undone.extend(&new[at..h.a_start]);
            undone.extend(&old[h.b_start..h.b_end]);
            at = h.a_end;
        }
        undone.extend(&new[at..high]);
        let same = now.lines[from..to]
            .iter()
            .map(|(l, _)| l.as_slice())
            .eq(undone.iter().copied());
        if same || (from == to && ours.iter().any(|h| h.a_end > h.a_start)) {
            gone += ours.len();
        } else {
            clashes.push(in_tip(now, from, to));
        }
    }

    let mut lines = Vec::with_capacity(now.lines.len());
    let mut at = 0;
    for (from, to, h) in edits {
        lines.extend_from_slice(&now.lines[at..from]);
        lines.extend(
            old[h.b_start..h.b_end]
                .iter()
                .map(|l| (l.to_vec(), None::<usize>)),
        );
        at = to;
    }
    lines.extend_from_slice(&now.lines[at..]);
    // A last line without its break must not glue to what now follows it.
    let last = lines.len().saturating_sub(1);
    for (line, _) in &mut lines[..last] {
        if !line.ends_with(b"\n") {
            line.push(b'\n');
        }
    }
    Inversion {
        text: Lines { lines },
        removed,
        restored,
        gone,
        clashes,
    }
}

/// A migration: once applied it is never deleted or edited.
pub fn is_migration(path: &str) -> bool {
    path.rsplit_once('/').is_some_and(|(dirs, _)| {
        dirs.split('/')
            .any(|d| d.eq_ignore_ascii_case("migrations") || d.eq_ignore_ascii_case("migrate"))
    })
}

fn is_binary(data: &[u8]) -> bool {
    data[..data.len().min(BINARY_HEAD)].contains(&0)
}

/// Why a file is left as it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kept {
    /// A migration.
    Migration,
    /// A program writes it.
    Generated,
    /// Not text.
    Binary,
    /// The change created it and it was changed since.
    ChangedSince,
    /// The change deleted it and something else is there now.
    Occupied,
}

/// What to do with one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// There is nothing to do.
    Nothing,
    /// Delete it; it has this many lines.
    Delete(usize),
    /// Bring back what it was before the change.
    Restore,
    /// Its hunks, inverted.
    Edit(Inversion),
    /// Left as it is.
    Keep(Kept),
}

/// What taking out a change means for one file of it: `before` and `after` are the file around the
/// change (`None`: it was not there), `now` what it holds today.
pub fn undo_file(
    path: &str,
    before: Option<&[u8]>,
    after: Option<&[u8]>,
    now: Option<&Lines>,
) -> Outcome {
    if is_migration(path) {
        return Outcome::Keep(Kept::Migration);
    }
    let current = now.map(Lines::bytes);
    let sides = [before, after, current.as_deref()];
    if sides.iter().flatten().any(|d| looks_generated(d)) {
        return Outcome::Keep(Kept::Generated);
    }
    if sides.iter().flatten().any(|d| is_binary(d)) {
        return Outcome::Keep(Kept::Binary);
    }
    match (before, after, current.as_deref()) {
        (None, Some(made), Some(held)) if made == held => {
            Outcome::Delete(now.map_or(0, Lines::count))
        }
        (None, Some(_), Some(_)) => Outcome::Keep(Kept::ChangedSince),
        (Some(_), None, None) => Outcome::Restore,
        (Some(was), None, Some(held)) if was != held => Outcome::Keep(Kept::Occupied),
        (Some(was), Some(made), Some(_)) => now.map_or(Outcome::Nothing, |now| {
            Outcome::Edit(invert(was, made, now))
        }),
        _ => Outcome::Nothing,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `a\nb\n` from "a b".
    fn text(words: &str) -> Vec<u8> {
        words
            .split_whitespace()
            .flat_map(|w| format!("{w}\n").into_bytes())
            .collect()
    }

    fn run(before: &str, after: &str, tip: &str) -> Inversion {
        invert(&text(before), &text(after), &Lines::of_tip(&text(tip)))
    }

    fn at(start: usize, count: usize) -> Span {
        Span { start, count }
    }

    #[test]
    fn what_later_changes_did_elsewhere_stays() {
        let got = run("a b c d e f", "a b X Y c d E f", "top a b X Y c d E f tail");
        assert_eq!(got.text.bytes(), text("top a b c d e f tail"));
        assert_eq!((got.removed, got.restored), (3, 1));
        assert!(got.clashes.is_empty());
    }

    #[test]
    fn a_hunk_written_over_is_left_and_named_in_the_tip_while_the_rest_goes() {
        // Two hunks of the change; the second was edited since, and lines entered above.
        let got = run(
            "a b c d e f g",
            "a X b c d Y e f g",
            "n1 n2 a X b c d Y2 e f g",
        );
        assert_eq!(got.text.bytes(), text("n1 n2 a b c d Y2 e f g"));
        assert_eq!(got.clashes, [at(8, 1)]);
        assert_eq!((got.removed, got.restored), (1, 0));
    }

    #[test]
    fn a_later_line_that_touches_the_hunk_is_a_clash() {
        let got = run("a d", "a X d", "a X later d");
        assert_eq!(got.text.bytes(), text("a X later d"));
        // What would go and the line against it, in one place.
        assert_eq!(got.clashes, [at(2, 2)]);
    }

    #[test]
    fn what_is_gone_or_undone_already_needs_nothing() {
        // Somebody deleted what the change added.
        let got = run("a d", "a X Y d", "a d");
        assert_eq!((got.gone, got.clashes.len(), got.removed), (1, 0, 0));
        // Somebody put the old line back.
        let got = run("a old d", "a new d", "a old d");
        assert_eq!((got.gone, got.clashes.len()), (1, 0));
        assert_eq!(got.text.bytes(), text("a old d"));
    }

    #[test]
    fn the_newer_of_a_group_is_not_a_later_change_of_the_older() {
        // @1 added X; @2 turned it into X2; both go.
        let tip = Lines::of_tip(&text("a X2 d"));
        let second = invert(&text("a X d"), &text("a X2 d"), &tip);
        let first = invert(&text("a d"), &text("a X d"), &second.text);
        assert_eq!(first.text.bytes(), text("a d"));
        assert!(second.clashes.is_empty() && first.clashes.is_empty());
    }

    #[test]
    fn migrations_and_generated_files_are_never_touched() {
        let now = Lines::of_tip(b"create table a;\n");
        let made = Some(&b"create table a;\n"[..]);
        for path in ["db/migrations/001.sql", "migrate/1.go"] {
            assert_eq!(
                undo_file(path, None, made, Some(&now)),
                Outcome::Keep(Kept::Migration)
            );
            assert_eq!(
                undo_file(path, made, None, None),
                Outcome::Keep(Kept::Migration)
            );
        }
        assert!(!is_migration("src/migrate.rs"));
        let gen_ = b"// Code generated by x. DO NOT EDIT.\nfn a() {}\n";
        let now = Lines::of_tip(gen_);
        assert_eq!(
            undo_file("a.rs", None, Some(gen_), Some(&now)),
            Outcome::Keep(Kept::Generated)
        );
        assert_eq!(
            undo_file("a.rs", Some(b"x\n"), Some(gen_), Some(&now)),
            Outcome::Keep(Kept::Generated)
        );
    }

    #[test]
    fn whole_files_go_or_come_back_only_when_nothing_else_is_at_stake() {
        let (made, edited) = (text("a b"), text("a c"));
        let now = Lines::of_tip(&made);
        assert_eq!(
            undo_file("n.rs", None, Some(&made), Some(&now)),
            Outcome::Delete(2)
        );
        let now = Lines::of_tip(&edited);
        assert_eq!(
            undo_file("n.rs", None, Some(&made), Some(&now)),
            Outcome::Keep(Kept::ChangedSince)
        );
        assert_eq!(undo_file("n.rs", Some(&made), None, None), Outcome::Restore);
        assert_eq!(
            undo_file("n.rs", Some(&made), None, Some(&now)),
            Outcome::Keep(Kept::Occupied)
        );
        assert_eq!(undo_file("n.rs", None, Some(&made), None), Outcome::Nothing);
        assert_eq!(
            undo_file("n.bin", None, Some(b"a\0b"), None),
            Outcome::Keep(Kept::Binary)
        );
    }
}

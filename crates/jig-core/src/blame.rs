//! Which change introduced a line (contract F6 §2.5): the file's history walked backwards, one
//! `line_hunks` diff per change that touched it. No renames: a delete and a later add start over.

use std::borrow::Cow;

use crate::line_hunks;

/// One step of a file's history, newest first when passed to [`origin_of_line`].
#[derive(Debug, Clone)]
pub struct Step {
    /// The change.
    pub tx: u64,
    /// The content before the change (`None` when the change created the file).
    pub before: Option<Vec<u8>>,
}

/// Walks `steps` (newest first; `after` of the first is the content being asked about) and returns
/// the change that introduced 0-based line `line` of the content `current`.
///
/// A step is asked for only while the line is not placed, so whoever reads its content when asked
/// reads no more history than that. The content after a step is the `before` of the step that
/// follows it in time, i.e. the previous element walked.
pub fn origin_of_line<E>(
    current: &[u8],
    steps: impl IntoIterator<Item = Result<Step, E>>,
    line: usize,
) -> Result<Option<u64>, E> {
    let mut after = Cow::Borrowed(current);
    let mut pos = line;
    for step in steps {
        let step = step?;
        let Some(before) = step.before else {
            return Ok(Some(step.tx));
        };
        let mut shift: isize = 0;
        for h in line_hunks(&before, &after) {
            if h.b_start <= pos && pos < h.b_end {
                return Ok(Some(step.tx));
            }
            if h.b_end <= pos {
                shift += (h.b_end - h.b_start) as isize - (h.a_end - h.a_start) as isize;
            }
        }
        pos = (pos as isize - shift).max(0) as usize;
        after = Cow::Owned(before);
    }
    Ok(None)
}

/// The change that introduced every line of `current`, in one walk over `steps` (newest first, as
/// for [`origin_of_line`]) that stops when no line is left to place. `None` for a line whose origin
/// cannot be told (the history that created the file is missing). Costs one diff per step, however
/// many lines the file has.
pub fn owners<E>(
    current: &[u8],
    steps: impl IntoIterator<Item = Result<Step, E>>,
) -> Result<Vec<Option<u64>>, E> {
    let total = crate::split_lines(current).len();
    let mut owner: Vec<Option<u64>> = vec![None; total];
    // The lines not placed yet: (position in the content after the step, line of `current`).
    let mut live: Vec<(usize, usize)> = (0..total).map(|i| (i, i)).collect();
    let mut after = Cow::Borrowed(current);
    let mut steps = steps.into_iter();
    while !live.is_empty() {
        let Some(step) = steps.next() else {
            break;
        };
        let step = step?;
        let Some(before) = step.before else {
            for (_, line) in live.drain(..) {
                owner[line] = Some(step.tx);
            }
            break;
        };
        let hunks = line_hunks(&before, &after);
        let mut next = Vec::with_capacity(live.len());
        let (mut h, mut shift) = (0usize, 0isize);
        for (pos, line) in live {
            while h < hunks.len() && hunks[h].b_end <= pos {
                shift += (hunks[h].b_end - hunks[h].b_start) as isize
                    - (hunks[h].a_end - hunks[h].a_start) as isize;
                h += 1;
            }
            if h < hunks.len() && hunks[h].b_start <= pos && pos < hunks[h].b_end {
                owner[line] = Some(step.tx);
            } else {
                next.push(((pos as isize - shift).max(0) as usize, line));
            }
        }
        live = next;
        after = Cow::Owned(before);
    }
    Ok(owner)
}

/// The most characters [`brief`] keeps.
pub const BRIEF_CHARS: usize = 160;

/// The first line of a text, cut to [`BRIEF_CHARS`]: what a report says about a change.
pub fn brief(text: &str) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#'))
        .or_else(|| text.lines().map(str::trim).find(|l| !l.is_empty()))
        .unwrap_or("");
    let flat: String = line.chars().filter(|c| !c.is_control()).collect();
    if flat.chars().count() > BRIEF_CHARS {
        let cut: String = flat.chars().take(BRIEF_CHARS).collect();
        format!("{cut}…")
    } else {
        flat
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(steps: &[Step]) -> impl Iterator<Item = Result<Step, ()>> + '_ {
        steps.iter().cloned().map(Ok)
    }

    fn origin_of_line(current: &[u8], steps: &[Step], line: usize) -> Option<u64> {
        super::origin_of_line(current, read(steps), line).unwrap()
    }

    fn owners(current: &[u8], steps: &[Step]) -> Vec<Option<u64>> {
        super::owners(current, read(steps)).unwrap()
    }

    #[test]
    fn nothing_older_than_the_answer_is_asked_for() {
        let (now, steps) = history();
        // Fails if the walk asks for what comes after `n` steps.
        let only = |n: usize| read(&steps[..n]).chain(std::iter::once_with(|| Err(())));
        assert_eq!(super::origin_of_line(&now, only(1), 0), Err(()));
        assert_eq!(super::origin_of_line(&now, only(3), 0), Ok(Some(2)));
        assert_eq!(super::origin_of_line(&now, only(2), 2), Ok(Some(3)));
        assert_eq!(
            super::owners(&now, only(4)),
            Ok(vec![Some(2), Some(1), Some(3)])
        );
        assert_eq!(super::owners(b"", only(0)), Ok(Vec::new()));
    }

    fn step(tx: u64, before: Option<&str>) -> Step {
        Step {
            tx,
            before: before.map(|s| s.as_bytes().to_vec()),
        }
    }

    // History of the file: @1 creates "a b c", @2 inserts "x" after a, @3 changes c to C,
    // @4 deletes the first line. Final content: "x b C".
    fn history() -> (Vec<u8>, Vec<Step>) {
        (
            b"x\nb\nC\n".to_vec(),
            vec![
                step(4, Some("a\nx\nb\nC\n")),
                step(3, Some("a\nx\nb\nc\n")),
                step(2, Some("a\nb\nc\n")),
                step(1, None),
            ],
        )
    }

    #[test]
    fn each_line_is_attributed_to_the_change_that_introduced_it() {
        let (now, steps) = history();
        assert_eq!(origin_of_line(&now, &steps, 0), Some(2), "x came with @2");
        assert_eq!(
            origin_of_line(&now, &steps, 1),
            Some(1),
            "b is from the creation"
        );
        assert_eq!(
            origin_of_line(&now, &steps, 2),
            Some(3),
            "C replaced c in @3"
        );
    }

    #[test]
    fn owners_agree_with_the_origin_of_every_single_line() {
        let (now, steps) = history();
        let all = owners(&now, &steps);
        assert_eq!(all, vec![Some(2), Some(1), Some(3)]);
        for (i, owner) in all.iter().enumerate() {
            assert_eq!(*owner, origin_of_line(&now, &steps, i));
        }
        let now = b"l1\nl2\nl3\nl4\nl5\n";
        let steps = vec![
            step(4, Some("l1\nl2\nl3\nl4\nold\n")),
            step(3, Some("l1\nl3\nl4\nold\n")),
            step(2, Some("l0\nl1\nl3\nl4\nold\n")),
            step(1, None),
        ];
        let all = owners(now, &steps);
        for (i, owner) in all.iter().enumerate() {
            assert_eq!(*owner, origin_of_line(now, &steps, i), "line {i}");
        }
        assert_eq!(all, vec![Some(1), Some(3), Some(1), Some(1), Some(4)]);
    }

    #[test]
    fn a_line_untouched_by_every_later_change_goes_back_to_the_creation() {
        let now = b"l1\nl2\nl3\nl4\n";
        let steps = vec![
            step(3, Some("l1\nl2\nl4\n")),
            step(2, Some("l0\nl1\nl2\nl4\n")),
            step(1, None),
        ];
        assert_eq!(origin_of_line(now, &steps, 2), Some(3));
        assert_eq!(origin_of_line(now, &steps, 0), Some(1));
        assert_eq!(origin_of_line(now, &steps, 3), Some(1));
    }

    #[test]
    fn an_identical_line_added_again_belongs_to_the_change_that_added_it() {
        let now = b"a\na\n";
        let steps = vec![step(2, Some("a\n")), step(1, None)];
        let who = origin_of_line(now, &steps, 1);
        assert!(who == Some(2) || who == Some(1));
        // Exactly one of the two lines is from @2.
        let owners: Vec<_> = (0..2).map(|i| origin_of_line(now, &steps, i)).collect();
        assert_eq!(owners.iter().filter(|o| **o == Some(2)).count(), 1);
    }

    #[test]
    fn brief_takes_the_first_real_line_and_cuts_it() {
        assert_eq!(brief("\n# Título\n\nPorque sí.\nmás"), "Porque sí.");
        assert_eq!(brief("# solo título"), "# solo título");
        assert_eq!(brief("a\u{1b}[2Jb"), "a[2Jb");
        assert!(brief(&"x".repeat(500)).chars().count() <= BRIEF_CHARS + 1);
        assert_eq!(brief(""), "");
    }
}

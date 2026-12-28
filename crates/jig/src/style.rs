// lang:file
//! The one shape of what `jig` prints, for people and agents alike: the same short text, with color
//! as the only difference.
//!
//! A renderer marks what stands out with characters that are not text; [`paint`] turns them into
//! color on a person's terminal and takes them away everywhere else. What others wrote cannot carry
//! them: `term::flatten` removes them from every answer before it is rendered.
//!
//! The shape of an answer:
//! * first line: what happened, [`good`] or [`bad`], two spaces and the rest ([`head`]);
//! * then details indented by two spaces, the secondary ones faint ([`detail`], [`plain`]);
//! * last, only when there is something to do, [`next`].

use std::io::IsTerminal as _;

use jig_types::msg;

/// Marks: noncharacters of Unicode, which no text is written with.
const BLUE: char = '\u{fdd0}';
const RED: char = '\u{fdd1}';
const BOLD: char = '\u{fdd2}';
const DIM: char = '\u{fdd3}';
const END: char = '\u{fdd4}';

/// Whether `c` is one of the marks.
pub(crate) fn is_mark(c: char) -> bool {
    matches!(c, BLUE..=END)
}

fn marked(mark: char, text: &str) -> String {
    format!("{mark}{text}{END}")
}

/// What happened, or what matters most.
pub(crate) fn good(text: &str) -> String {
    marked(BLUE, text)
}

/// A failure or a refusal. Nothing else is red.
pub(crate) fn bad(text: &str) -> String {
    marked(RED, text)
}

pub(crate) fn bold(text: &str) -> String {
    marked(BOLD, text)
}

/// Secondary text.
pub(crate) fn dim(text: &str) -> String {
    marked(DIM, text)
}

/// The first line: `word` (from [`good`] or [`bad`]), and the rest of it.
pub(crate) fn head(word: String, rest: &str) -> String {
    if rest.is_empty() {
        format!("{word}\n")
    } else {
        format!("{word}  {rest}\n")
    }
}

/// A faint line under the first one.
pub(crate) fn detail(text: &str) -> String {
    format!("  {}\n", dim(text))
}

/// A line under the first one that is read or copied: a path, a file, code.
pub(crate) fn plain(text: &str) -> String {
    format!("  {text}\n")
}

/// What to do now. The last line of an answer.
pub(crate) fn next(text: &str) -> String {
    let label = msg!(es: "siguiente:", en: "next:").get();
    format!("  {} {text}\n", dim(label))
}

/// `answer` with `extra` under its first line.
pub(crate) fn under_head(answer: &str, extra: &str) -> String {
    let at = answer.find('\n').map_or(answer.len(), |end| end + 1);
    format!("{}{extra}{}", &answer[..at], &answer[at..])
}

/// `answer` with `extra` before its `next:` lines, which stay last; at its end when it has none.
pub(crate) fn before_next(answer: String, extra: &str) -> String {
    let lead = format!("\n{}", next("").trim_end_matches('\n'));
    match answer.rfind(&lead) {
        Some(at) => format!("{}{extra}{}", &answer[..=at], &answer[at + 1..]),
        None => answer + extra,
    }
}

/// Color is for a person at a terminal: no agent declared, no `NO_COLOR`, a `TERM` that has it.
pub(crate) fn color(terminal: bool) -> bool {
    let empty = |name: &str| std::env::var_os(name).is_none_or(|v| v.is_empty());
    terminal
        && empty("JIG_AGENT")
        && empty("NO_COLOR")
        && std::env::var_os("TERM").is_none_or(|t| t != "dumb")
}

pub(crate) fn color_on_stdout() -> bool {
    color(std::io::stdout().is_terminal())
}

pub(crate) fn color_on_stderr() -> bool {
    color(std::io::stderr().is_terminal())
}

/// `printed` with its marks as color, or without them; `escape` is applied to the text between them.
pub(crate) fn paint(printed: &str, colored: bool, escape: impl Fn(&str) -> String) -> String {
    let mut out = String::with_capacity(printed.len());
    let mut from = 0;
    for (at, mark) in printed.char_indices().filter(|&(_, c)| is_mark(c)) {
        out.push_str(&escape(&printed[from..at]));
        from = at + mark.len_utf8();
        if colored {
            out.push_str(match mark {
                BLUE => "\x1b[1;34m",
                RED => "\x1b[1;31m",
                BOLD => "\x1b[1m",
                DIM => "\x1b[2m",
                _ => "\x1b[0m",
            });
        }
    }
    out.push_str(&escape(&printed[from..]));
    out
}

#[cfg(test)]
mod tests {
    use super::{bad, detail, good, head, paint};

    #[test]
    fn without_color_only_the_text_is_left() {
        let answer = head(good("Landed @2"), "add coupons") + &detail("1 new file");
        assert_eq!(
            paint(&answer, false, str::to_string),
            "Landed @2  add coupons\n  1 new file\n"
        );
    }

    #[test]
    fn color_is_the_only_difference_and_the_text_between_is_escaped() {
        let answer = head(bad("Not landed"), "a\x1b[2Jb");
        assert_eq!(
            paint(&answer, true, crate::term::text),
            "\x1b[1;31mNot landed\x1b[0m  a\\u{1b}[2Jb\n"
        );
    }
}

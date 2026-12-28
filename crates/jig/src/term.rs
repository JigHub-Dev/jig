// lang:file
//! The one way text reaches the terminal. Much of what `jig` prints was written elsewhere (a server,
//! another agent, a tree): none of it may move the cursor, recolor, reorder or hide characters, or
//! fake a line of the screen.
//!
//! Two ways of escaping:
//! * [`strict`] shows every control, format, separator, variation selector and tag character as
//!   `\u{..}`. For what is run, compared or approved: commands, paths, hashes, names, servers.
//!   [`line`] is `strict` on one line.
//! * [`text`] is for prose (motives, notes, notices, tips, file contents): as `strict`, but the
//!   characters some scripts and emoji are written with stay where they belong.
//!
//! [`out`] and [`err`] are the only writers; they apply [`text`] to whatever they are given, so a
//! value that must be strict is escaped where it is taken (see [`flatten`]).

use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};

use jig_types::msg;
use serde_json::Value;
use unicode_normalization::char::is_combining_mark;

/// The longest run of blanks, and of combining marks, [`strict`] writes out.
const BLANKS_MAX: usize = 8;
const MARKS_MAX: usize = 4;

/// Set once by `--json` (and by what only speaks JSON): what is printed is then escaped as JSON.
static JSON: AtomicBool = AtomicBool::new(false);

/// The output of this process is JSON.
pub fn speak_json() {
    JSON.store(true, Ordering::Relaxed);
}

/// Acts on a terminal, reorders text or cannot be seen: the Unicode categories Cc, Cf, Zl and Zp,
/// the variation selectors, the tag block and the characters of other categories that draw nothing.
fn hidden(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            // Format characters (Cf), bidirectional controls among them.
            '\u{ad}' | '\u{600}'..='\u{605}' | '\u{61c}' | '\u{6dd}' | '\u{70f}' | '\u{890}'..='\u{891}'
            | '\u{8e2}' | '\u{180e}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{fff0}'..='\u{fffb}' | '\u{110bd}' | '\u{110cd}'
            | '\u{13430}'..='\u{1343f}' | '\u{1bca0}'..='\u{1bca3}' | '\u{1d173}'..='\u{1d17a}'
            // Line and paragraph separators (Zl, Zp).
            | '\u{2028}' | '\u{2029}'
            // Variation selectors, and the tags.
            | '\u{180b}'..='\u{180d}' | '\u{180f}' | '\u{fe00}'..='\u{fe0f}' | '\u{e0000}'..='\u{e0fff}'
            // Drawn as nothing or as a blank: the grapheme joiner, the Hangul fillers, the Khmer
            // inherent vowels, the blank braille pattern and the ideographic space.
            | '\u{34f}' | '\u{115f}' | '\u{1160}' | '\u{17b4}' | '\u{17b5}' | '\u{2800}' | '\u{3000}'
            | '\u{3164}' | '\u{ffa0}'
        )
}

/// Whether the Hangul filler or ideographic space at `chars[i]` is written there: a filler standing
/// for the missing consonant or vowel of a syllable of jamo, or one space between visible text (two or
/// more are padding).
fn belongs(chars: &[char], i: usize) -> bool {
    let at = |j: Option<usize>| j.and_then(|j| chars.get(j)).copied().unwrap_or('\n');
    let leading = |c| matches!(c, '\u{1100}'..='\u{115e}' | '\u{a960}'..='\u{a97c}');
    let vowel = |c| matches!(c, '\u{1161}'..='\u{11a7}' | '\u{d7b0}'..='\u{d7c6}');
    let trailing = |c| matches!(c, '\u{11a8}'..='\u{11ff}' | '\u{d7cb}'..='\u{d7fb}');
    let (before, after) = (at(i.checked_sub(1)), at(Some(i + 1)));
    match chars[i] {
        '\u{115f}' => vowel(after) || (after == '\u{1160}' && trailing(at(Some(i + 2)))),
        '\u{1160}' => leading(before) || (before == '\u{115f}' && trailing(after)),
        '\u{3000}' => {
            let visible = |c: char| !c.is_whitespace() && !hidden(c);
            visible(before) && visible(after)
        }
        _ => false,
    }
}

/// A combining sign that sits on the letter before it: it is skipped to find that letter.
fn mark(c: char) -> bool {
    matches!(
        c,
        // Combining accents, Arabic vowel signs and the viramas of the Indic scripts.
        '\u{300}'..='\u{36f}' | '\u{64b}'..='\u{65f}' | '\u{670}' | '\u{93c}' | '\u{94d}' | '\u{9bc}'
        | '\u{9cd}' | '\u{a3c}' | '\u{a4d}' | '\u{abc}' | '\u{acd}' | '\u{b3c}' | '\u{b4d}' | '\u{bcd}'
        | '\u{c4d}' | '\u{cbc}' | '\u{ccd}' | '\u{d4d}' | '\u{dca}'
    )
}

/// Close to `Extended_Pictographic`: the blocks emoji are drawn from.
fn pictograph(c: char) -> bool {
    matches!(
        c,
        '\u{a9}' | '\u{ae}' | '\u{203c}' | '\u{2049}' | '\u{2122}' | '\u{2139}' | '\u{2194}'..='\u{21aa}'
        | '\u{2300}'..='\u{23ff}' | '\u{25aa}'..='\u{27bf}' | '\u{2934}'..='\u{2935}'
        | '\u{2b00}'..='\u{2bff}' | '\u{3030}' | '\u{303d}' | '\u{3297}' | '\u{3299}'
        | '\u{1f000}'..='\u{1faff}'
    )
}

/// Whether the zero width joiner or non-joiner at `chars[i]` is between two letters or two emoji.
fn joins(chars: &[char], i: usize) -> bool {
    let before = chars[..i]
        .iter()
        .rev()
        .find(|&&c| !mark(c) && c != '\u{fe0f}');
    let (Some(&before), Some(&after)) = (before, chars.get(i + 1)) else {
        return false;
    };
    let letter = |c: char| c.is_alphabetic() && !hidden(c);
    (letter(before) && letter(after)) || (pictograph(before) && pictograph(after))
}

/// The end of the subdivision flag that starts at `chars[i]`: U+1F3F4, a few tag digits or small
/// letters, and the cancel tag.
fn flag_end(chars: &[char], i: usize) -> Option<usize> {
    if chars[i] != '\u{1f3f4}' {
        return None;
    }
    let tags = chars[i + 1..]
        .iter()
        .take_while(|c| matches!(c, '\u{e0030}'..='\u{e0039}' | '\u{e0061}'..='\u{e007a}'))
        .count();
    let end = i + 1 + tags;
    ((2..=7).contains(&tags) && chars.get(end) == Some(&'\u{e007f}')).then_some(end)
}

fn shown_as_code(out: &mut String, c: char) {
    out.push_str(&format!("\\u{{{:x}}}", c as u32));
}

/// Every control, format, separator, variation selector and tag character shown as `\u{..}`.
/// Newlines and tabs stay. A long run of blanks or of stacked marks, which would push what follows
/// out of sight or draw over the lines around, is said by its size.
pub fn strict(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let blank = |c: char| c.is_whitespace() && !matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}');
    let mut chars = value.chars().peekable();
    while let Some(c) = chars.next() {
        let (kind, max, name): (fn(char) -> bool, usize, &str) = if blank(c) && !hidden(c) {
            (
                |c| {
                    matches!(
                        c,
                        ' ' | '\t' | '\u{a0}' | '\u{1680}' | '\u{2000}'
                            ..='\u{200a}' | '\u{202f}' | '\u{205f}'
                    )
                },
                BLANKS_MAX,
                msg!(es: "espacios", en: "spaces").get(),
            )
        } else if is_combining_mark(c) && !hidden(c) {
            (
                |c| is_combining_mark(c) && !hidden(c),
                MARKS_MAX,
                msg!(es: "marcas", en: "marks").get(),
            )
        } else {
            if hidden(c) && c != '\n' && c != '\t' {
                shown_as_code(&mut out, c);
            } else {
                out.push(c);
            }
            continue;
        };
        let mut run = String::from(c);
        while let Some(next) = chars.next_if(|&n| kind(n)) {
            run.push(next);
        }
        let length = run.chars().count();
        if length > max {
            out.push_str(&format!("⟨{length} {name}⟩"));
        } else {
            out.push_str(&run);
        }
    }
    out
}

/// [`strict`] for prose: the joiners between two letters or two emoji, the variation selector after
/// a letter or an emoji, the tags of a flag, the jamo fillers of a syllable and a single ideographic
/// space stay.
pub fn text(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    let mut out = String::with_capacity(value.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if let Some(end) = flag_end(&chars, i) {
            out.extend(&chars[i..=end]);
            i = end + 1;
            continue;
        }
        let kept = match c {
            '\n' | '\t' => true,
            '\u{200c}' | '\u{200d}' => joins(&chars, i),
            '\u{115f}' | '\u{1160}' | '\u{3000}' => belongs(&chars, i),
            '\u{fe00}'..='\u{fe0f}' => {
                i > 0 && (chars[i - 1].is_alphabetic() || pictograph(chars[i - 1]))
            }
            _ => !hidden(c),
        };
        if kept {
            out.push(c);
        } else {
            shown_as_code(&mut out, c);
        }
        i += 1;
    }
    out
}

/// [`strict`] on one line: a line break shows as ` ⏎ ` and a tab as a space.
pub fn line(value: &str) -> String {
    strict(
        &value
            .replace("\r\n", "\n")
            .replace(['\n', '\r'], " ⏎ ")
            .replace('\t', " "),
    )
}

/// The keys of an answer whose value is prose, escaped with [`text`]; every other is [`strict`].
const PROSE: [&str; 17] = [
    "detail",
    "diff",
    "explanation",
    "lines",
    "message",
    "motive",
    "next",
    "note",
    "notes",
    "output",
    "output_tail",
    "snippet",
    "summary",
    "task",
    "text",
    "title",
    "warnings",
];
/// Those of [`PROSE`] with lines of their own.
const MULTILINE: [&str; 8] = [
    "detail",
    "diff",
    "lines",
    "notes",
    "output",
    "output_tail",
    "snippet",
    "text",
];
/// Those of [`MULTILINE`] that carry what a command said: every line is marked, so that none of
/// them reads as `jig`'s own.
const QUOTED: [&str; 3] = ["detail", "output", "output_tail"];
/// Keys whose value is used, not only shown: run, followed or written out as it came.
const AS_IT_CAME: [&str; 4] = ["commands", "content", "content_base64", "target"];

/// Escapes every string of an answer by its key and puts it on one line unless the key has lines by
/// design: what another wrote cannot fake a line of the screen. For the text a person reads, not for
/// `--json`.
pub fn flatten(value: &mut Value) {
    flatten_under("", value);
}

fn flatten_under(key: &str, value: &mut Value) {
    match value {
        Value::String(s) => {
            // What another wrote does not carry the marks of jig's own color.
            s.retain(|c| !crate::style::is_mark(c));
            if !MULTILINE.contains(&key) && s.contains(['\n', '\r']) {
                *s = s.replace("\r\n", "\n").replace(['\n', '\r'], " ⏎ ");
            }
            *s = if PROSE.contains(&key) {
                text(s)
            } else {
                strict(s)
            };
            if QUOTED.contains(&key) && !s.trim_end().is_empty() {
                *s = s
                    .trim_end()
                    .split('\n')
                    .map(|line| format!("│ {line}"))
                    .collect::<Vec<_>>()
                    .join("\n");
            }
        }
        Value::Object(map) => {
            for (key, v) in map.iter_mut() {
                if !AS_IT_CAME.contains(&key.as_str()) {
                    flatten_under(key, v);
                }
            }
            // Some keys are data too (names, paths): the same goes for them.
            if map.keys().any(|key| line(key) != *key) {
                *map = std::mem::take(map)
                    .into_iter()
                    .map(|(key, v)| (line(&key), v))
                    .collect();
            }
        }
        // A list is what its key says.
        Value::Array(items) => items.iter_mut().for_each(|v| flatten_under(key, v)),
        _ => {}
    }
}

/// What is printed for `printed`. JSON keeps its value: there the characters become JSON escapes,
/// which a JSON reader turns back.
fn shown(printed: &str, json: bool) -> String {
    // A line that is not JSON (an error) is prose in either mode.
    if !json || !printed.starts_with('{') {
        return crate::style::paint(printed, false, text);
    }
    let mut out = String::with_capacity(printed.len());
    for c in printed.chars() {
        // Outside its strings JSON only has plain spaces and newlines.
        if hidden(c) && c != '\n' && c != '\t' {
            let mut units = [0u16; 2];
            for unit in c.encode_utf16(&mut units) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// The content of a file, as `cat` gives it: as it is into a file or a pipe, escaped on a terminal.
pub fn content(bytes: &[u8]) {
    let mut stdout = std::io::stdout().lock();
    if stdout.is_terminal() {
        let _ = stdout.write_all(text(&String::from_utf8_lossy(bytes)).as_bytes());
    } else {
        let _ = stdout.write_all(bytes);
    }
    let _ = stdout.flush();
}

/// Writes `text` to the standard output, escaped.
pub fn out(printed: &str) {
    let mut stdout = std::io::stdout().lock();
    let json = JSON.load(Ordering::Relaxed);
    let written = if !json && crate::style::color_on_stdout() {
        crate::style::paint(printed, true, text)
    } else {
        shown(printed, json)
    };
    let _ = stdout.write_all(written.as_bytes());
    let _ = stdout.flush();
}

/// Writes `text` to the standard error, escaped.
pub fn err(printed: &str) {
    let mut stderr = std::io::stderr().lock();
    let json = JSON.load(Ordering::Relaxed);
    let written = if !json && crate::style::color_on_stderr() {
        crate::style::paint(printed, true, text)
    } else {
        shown(printed, json)
    };
    let _ = stderr.write_all(written.as_bytes());
    let _ = stderr.flush();
}

/// The most bytes of an unfinished line held before they are escaped as they are.
const HELD_MAX: usize = 64 * 1024;

/// A writer for output that arrives in pieces and was written elsewhere: each line goes through
/// [`text`] when it is whole, and what is left when the writer is dropped.
pub struct Escaped<W: Write> {
    to: W,
    held: Vec<u8>,
}

impl<W: Write> Escaped<W> {
    pub fn new(to: W) -> Self {
        Escaped {
            to,
            held: Vec::new(),
        }
    }

    fn emit(&mut self, upto: usize) -> std::io::Result<()> {
        let part: Vec<u8> = self.held.drain(..upto).collect();
        let part = String::from_utf8_lossy(&part).replace("\r\n", "\n");
        self.to.write_all(text(&part).as_bytes())
    }
}

impl<W: Write> Write for Escaped<W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.held.extend_from_slice(bytes);
        if let Some(end) = self.held.iter().rposition(|&b| b == b'\n') {
            self.emit(end + 1)?;
        } else if self.held.len() > HELD_MAX {
            // Not in the middle of a character.
            let upto = match std::str::from_utf8(&self.held) {
                Err(e) if e.error_len().is_none() => e.valid_up_to(),
                _ => self.held.len(),
            };
            self.emit(upto)?;
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.to.flush()
    }
}

impl<W: Write> Drop for Escaped<W> {
    fn drop(&mut self) {
        let left = self.held.len();
        if left > 0 {
            let _ = self.emit(left);
        }
        let _ = self.to.flush();
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{flatten, line, shown, strict, text};

    /// Cc, Cf, Zl and Zp of Unicode 15, the variation selectors and the tag block.
    const ALL: [(u32, u32); 30] = [
        (0x0, 0x8),
        (0xb, 0x1f),
        (0x7f, 0x9f),
        (0xad, 0xad),
        (0x600, 0x605),
        (0x61c, 0x61c),
        (0x6dd, 0x6dd),
        (0x70f, 0x70f),
        (0x890, 0x891),
        (0x8e2, 0x8e2),
        (0x180b, 0x180f),
        (0x200b, 0x200f),
        (0x2028, 0x202e),
        (0x2060, 0x2064),
        (0x2066, 0x206f),
        (0xfe00, 0xfe0f),
        (0xfeff, 0xfeff),
        (0xfff9, 0xfffb),
        (0x110bd, 0x110bd),
        (0x110cd, 0x110cd),
        (0x13430, 0x1343f),
        (0x1bca0, 0x1bca3),
        (0x1d173, 0x1d17a),
        (0xe0000, 0xe007f),
        (0xe0100, 0xe01ef),
        (0x9, 0x9),
        (0xa, 0xa),
        (0x2065, 0x2065),
        (0x202a, 0x202e),
        (0x2066, 0x2069),
    ];

    /// Persian with a non-joiner, a family and a flag made of several characters, and a Devanagari
    /// conjunct with a joiner.
    const WRITTEN: [&str; 5] = [
        "می\u{200c}خواهم",
        "👩\u{200d}👩\u{200d}👧",
        "🏴\u{e0067}\u{e0062}\u{e0073}\u{e0063}\u{e0074}\u{e007f}",
        "क\u{94d}\u{200d}ष",
        "🏳\u{fe0f}\u{200d}🌈",
    ];

    #[test]
    fn nothing_that_acts_or_hides_gets_through() {
        for (from, to) in ALL {
            for c in (from..=to).filter_map(char::from_u32) {
                if c == '\n' || c == '\t' {
                    continue;
                }
                let shown = format!("\\u{{{:x}}}", c as u32);
                assert_eq!(strict(&format!("1{c}2")), format!("1{shown}2"), "{shown}");
                // In prose too, between two signs that are neither letters nor emoji.
                assert_eq!(text(&format!("1{c}2")), format!("1{shown}2"), "{shown}");
            }
        }
        assert_eq!(strict("ñandú ✓ 日本\n\tx"), "ñandú ✓ 日本\n\tx");
        assert_eq!(line("a\nb\r\nc\td"), "a ⏎ b ⏎ c d");
    }

    #[test]
    fn prose_keeps_what_words_and_emoji_are_written_with() {
        for written in WRITTEN {
            assert_eq!(text(written), written, "{written:?}");
            assert_ne!(strict(written), written, "{written:?}");
            assert_ne!(line(written), written, "{written:?}");
        }
        for (bad, at) in [
            ("a\u{202e}b", "202e"),
            ("a\u{200b}b", "200b"),
            ("\u{200d}a", "200d"),
            ("a\u{200d}", "200d"),
            ("a\u{200d} b", "200d"),
            ("a\u{200c}👩", "200c"),
            ("x\u{e0067}\u{e007f}", "e0067"),
            ("🏴\u{e0067}\u{e0062}", "e0067"),
            ("1\u{fe0f}", "fe0f"),
        ] {
            assert!(
                text(bad).contains(&format!("\\u{{{at}}}")),
                "{bad:?}: {}",
                text(bad)
            );
        }
    }

    #[test]
    fn what_draws_nothing_is_shown_unless_a_script_writes_it_there() {
        for c in "\u{34f}\u{115f}\u{1160}\u{17b4}\u{17b5}\u{180b}\u{180c}\u{180d}\u{180e}\u{180f}\u{2800}\u{3000}\u{3164}\u{ffa0}"
            .chars()
        {
            let code = format!("\\u{{{:x}}}", c as u32);
            assert_eq!(strict(&format!("a{c}b")), format!("a{code}b"));
            assert_eq!(line(&format!("a{c}b")), format!("a{code}b"));
            // In prose too, at the edges, doubled or between digits.
            for bad in [format!("{c}"), format!("1{c}{c}2")] {
                assert!(text(&bad).starts_with(&bad.replace(c, &code)), "{code}: {}", text(&bad));
            }
            if c != '\u{3000}' {
                assert_eq!(text(&format!("1{c}2")), format!("1{code}2"));
            }
        }
        // Syllables that lack a consonant or a vowel, and one space between words.
        for written in [
            "\u{115f}\u{1161}",
            "\u{1100}\u{1160}",
            "\u{115f}\u{1160}\u{11a8}",
            "東京\u{3000}都",
        ] {
            assert_eq!(text(written), written, "{written:?}");
            assert_ne!(strict(written), written, "{written:?}");
        }
        assert_eq!(text("\u{115f}\u{1160}"), "\\u{115f}\\u{1160}");
        assert_eq!(text("a\u{3164}\u{200d}b"), "a\\u{3164}\\u{200d}b");
    }

    #[test]
    fn output_in_pieces_is_escaped_line_by_line() {
        let mut out = Vec::new();
        {
            let mut to = super::Escaped::new(&mut out);
            let text = "a\u{1b}[2J\r\nمی\u{200c}خواهم\u{202e}\nend\u{7}".as_bytes();
            for byte in text {
                std::io::Write::write_all(&mut to, &[*byte]).unwrap();
            }
        }
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "a\\u{1b}[2J\nمی\u{200c}خواهم\\u{202e}\nend\\u{7}"
        );
    }

    #[test]
    fn json_stays_json_with_the_same_value() {
        let value = json!({"a": "\u{1b}\u{9b}\u{200b}\u{202e}\u{e0001}", "b": "x\ny"});
        let printed = shown(&format!("{value}\n"), true);
        // Content that only looks like JSON is not taken for it.
        assert_eq!(shown("{\"a\":1}\r{}", false), "{\"a\":1}\\u{d}{}");
        assert_eq!(
            strict(&format!("a{}b{}", " ".repeat(20000), "\u{301}".repeat(9))),
            "a⟨20000 espacios⟩b⟨9 marcas⟩"
        );
        assert_eq!(strict("a    b e\u{301}\u{323}"), "a    b e\u{301}\u{323}");
        assert!(
            !printed.trim_end().chars().any(super::hidden),
            "{printed:?}"
        );
        assert_eq!(serde_json::from_str::<Value>(&printed).unwrap(), value);
    }

    #[test]
    fn each_key_of_an_answer_is_escaped_and_broken_in_its_own_way() {
        let zwnj = WRITTEN[0];
        let mut v = json!({"task": "a\nb", "paths": ["c\nd", zwnj], "motive": zwnj, "n": {"text": "e\nf"},
            "notes": {"by": "g\nh", "text": "i\nj"}, "diff": "k\nl", "lines": ["m\nn"],
            "commands": {"check": "o\np\u{200b}"}});
        flatten(&mut v);
        assert_eq!(
            v,
            json!({"task": "a ⏎ b", "paths": ["c ⏎ d", strict(zwnj)], "motive": zwnj, "n": {"text": "e\nf"},
                "notes": {"by": "g ⏎ h", "text": "i\nj"}, "diff": "k\nl", "lines": ["m\nn"],
                "commands": {"check": "o\np\u{200b}"}})
        );
    }
}

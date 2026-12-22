//! Which files are indexed and how their text is cut into chunks.
//!
//! A chunk is a run of whole lines. Cuts prefer the start of a definition (a function, a type, a class,
//! a heading), taking the comment lines right above it along; a run with no definition is cut into
//! windows. The cut depends only on the text, so the same file always gives the same chunks.

/// The largest file that is indexed, in bytes.
pub const MAX_FILE_BYTES: usize = 256 * 1024;
/// Chunks shorter than this many lines are not cut off a definition.
const MIN_LINES: usize = 6;
/// Longest chunk in lines.
const MAX_LINES: usize = 60;
/// Longest chunk in characters (what is embedded is capped at this).
pub const MAX_CHARS: usize = 2400;
/// A blank line ends a chunk that already has this many lines.
const BLANK_CUT_LINES: usize = 30;

/// One chunk of a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    /// First line, 1-based.
    pub start: u32,
    /// Last line, 1-based, inclusive.
    pub end: u32,
    /// The text of those lines (at most [`MAX_CHARS`] characters).
    pub text: String,
}

/// Whether a path names a file worth indexing (source, docs, configuration), judged by name only.
pub fn is_indexable_path(path: &str) -> bool {
    const SKIP_DIRS: [&str; 9] = [
        "target",
        "node_modules",
        ".git",
        "vendor",
        "dist",
        "build",
        ".next",
        "__pycache__",
        ".jig",
    ];
    const SKIP_EXT: [&str; 36] = [
        "png", "jpg", "jpeg", "gif", "webp", "ico", "icns", "svg", "pdf", "zip", "gz", "tgz", "xz",
        "bz2", "7z", "wasm", "o", "a", "dylib", "so", "rlib", "exe", "bin", "class", "jar", "ttf",
        "otf", "woff", "woff2", "mp3", "mp4", "mov", "lock", "map", "sum", "pyc",
    ];
    let mut parts = path.split('/').peekable();
    while let Some(part) = parts.next() {
        if parts.peek().is_some() && SKIP_DIRS.contains(&part) {
            return false;
        }
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    if name.ends_with(".min.js") || name.ends_with(".min.css") {
        return false;
    }
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => {
            !SKIP_EXT.contains(&ext.to_ascii_lowercase().as_str())
        }
        _ => true,
    }
}

/// Cuts `text` into chunks. Empty for blank text.
pub fn chunk_text(text: &str) -> Vec<Chunk> {
    let lines: Vec<&str> = text.lines().collect();
    let mut chunks = Vec::new();
    let mut start = 0usize;
    let mut chars = 0usize;
    for (i, line) in lines.iter().enumerate() {
        let len = i - start;
        let cut = if len >= MAX_LINES || (len > 0 && chars + line.len() + 1 > MAX_CHARS) {
            Some(i)
        } else if len >= MIN_LINES && starts_definition(line) {
            let mut b = i;
            while b > start && is_leading_comment(lines[b - 1]) {
                b -= 1;
            }
            (b - start >= MIN_LINES).then_some(b)
        } else if len >= BLANK_CUT_LINES && lines[i - 1].trim().is_empty() {
            Some(i)
        } else {
            None
        };
        if let Some(at) = cut {
            push(&mut chunks, &lines, start, at);
            start = at;
            chars = lines[start..i].iter().map(|l| l.len() + 1).sum();
        }
        chars += line.len() + 1;
    }
    push(&mut chunks, &lines, start, lines.len());
    chunks
}

fn push(chunks: &mut Vec<Chunk>, lines: &[&str], from: usize, to: usize) {
    let body = lines[from..to].join("\n");
    if body.trim().is_empty() {
        return;
    }
    let text: String = if body.chars().count() > MAX_CHARS {
        body.chars().take(MAX_CHARS).collect()
    } else {
        body
    };
    chunks.push(Chunk {
        start: from as u32 + 1,
        end: to as u32,
        text,
    });
}

fn indent(line: &str) -> usize {
    line.chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .map(|c| if c == '\t' { 4 } else { 1 })
        .sum()
}

fn starts_definition(line: &str) -> bool {
    const HEADS: [&str; 33] = [
        "fn ",
        "pub fn ",
        "pub(crate) fn ",
        "async fn ",
        "pub async fn ",
        "impl",
        "struct ",
        "pub struct ",
        "enum ",
        "pub enum ",
        "trait ",
        "pub trait ",
        "mod ",
        "pub mod ",
        "def ",
        "async def ",
        "class ",
        "func ",
        "function ",
        "async function ",
        "export ",
        "interface ",
        "type ",
        "pub type ",
        "const ",
        "pub const ",
        "static ",
        "# ",
        "## ",
        "### ",
        "[",
        "public ",
        "private ",
    ];
    if indent(line) > 4 {
        return false;
    }
    let t = line.trim_start();
    HEADS.iter().any(|h| t.starts_with(h))
}

fn is_leading_comment(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with("//")
        || t.starts_with("#[")
        || t.starts_with("@")
        || t.starts_with("/*")
        || t.starts_with("* ")
        || t.starts_with("\"\"\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_judged_by_name() {
        assert!(is_indexable_path("src/main.rs"));
        assert!(is_indexable_path("Makefile"));
        assert!(is_indexable_path("docs/DESIGN.md"));
        assert!(!is_indexable_path("target/debug/jig"));
        assert!(!is_indexable_path("web/node_modules/x/index.js"));
        assert!(!is_indexable_path("Cargo.lock"));
        assert!(!is_indexable_path("assets/logo.png"));
        assert!(!is_indexable_path("static/app.min.js"));
        assert!(is_indexable_path("targets.md"));
    }

    #[test]
    fn short_text_is_one_chunk_with_its_lines() {
        let c = chunk_text("a\nb\nc\n");
        assert_eq!(c.len(), 1);
        assert_eq!((c[0].start, c[0].end), (1, 3));
        assert!(chunk_text("  \n\n").is_empty());
        assert!(chunk_text("").is_empty());
    }

    #[test]
    fn cuts_at_definitions_taking_their_comments() {
        let mut text = String::new();
        for i in 0..8 {
            text.push_str(&format!("let a{i} = {i};\n"));
        }
        text.push_str("/// Docs of the second.\n#[inline]\nfn second() {\n    body();\n}\n");
        let c = chunk_text(&text);
        assert_eq!(c.len(), 2, "{c:?}");
        assert_eq!(c[0].end, 8);
        assert_eq!(c[1].start, 9);
        assert!(c[1].text.starts_with("/// Docs"));
    }

    #[test]
    fn long_runs_are_cut_into_windows_that_cover_every_line() {
        let text: String = (0..200).map(|i| format!("line {i}\n")).collect();
        let c = chunk_text(&text);
        assert!(c.len() >= 4);
        assert_eq!(c[0].start, 1);
        for w in c.windows(2) {
            assert_eq!(w[0].end + 1, w[1].start);
        }
        assert_eq!(c.last().unwrap().end, 200);
        assert!(c.iter().all(|c| c.text.chars().count() <= MAX_CHARS));
        assert_eq!(chunk_text(&text), c);
    }
}

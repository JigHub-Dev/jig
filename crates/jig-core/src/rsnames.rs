//! What a Rust file declares where a second declaration of the same name does not compile: the items
//! of a module and of an `impl` or `trait` block. Function bodies are not looked into, and what
//! carries a `cfg` other than `cfg(test)` is left out: it may be one of two alternatives.
//!
//! A name is written as the blocks that hold it and then its namespace and itself, apart with tabs:
//! `mod tests\timpl Foo\tv new`.

/// Blocks nested deeper than this are not looked into.
const DEPTH_MAX: usize = 16;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tok<'a> {
    Ident(&'a str),
    Punct(u8),
    /// A literal or a lifetime.
    Other,
}

fn tokens(src: &str) -> Vec<(Tok<'_>, u32)> {
    let b = src.as_bytes();
    let mut out: Vec<(Tok<'_>, u32)> = Vec::new();
    let (mut i, mut line) = (0, 1u32);
    let ident = |c: u8| c == b'_' || c.is_ascii_alphanumeric() || c >= 0x80;
    while i < b.len() {
        let c = b[i];
        let next = b.get(i + 1).copied();
        let from = i;
        if c.is_ascii_whitespace() {
            i += 1;
        } else if c == b'/' && next == Some(b'/') {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
        } else if c == b'/' && next == Some(b'*') {
            let mut open = 0usize;
            while i < b.len() {
                if b[i..].starts_with(b"/*") {
                    open += 1;
                    i += 2;
                } else if b[i..].starts_with(b"*/") {
                    open -= 1;
                    i += 2;
                    if open == 0 {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
        } else if c == b'"' {
            i = past_quote(b, i);
            out.push((Tok::Other, line));
        } else if c == b'\'' {
            // A lifetime has no closing quote.
            let after = src[i + 1..].chars().next().map_or(0, char::len_utf8);
            if next != Some(b'\\') && b.get(i + 1 + after) != Some(&b'\'') {
                i += 1;
                while i < b.len() && ident(b[i]) {
                    i += 1;
                }
            } else {
                i += 1;
                while i < b.len() && b[i] != b'\'' && b[i] != b'\n' {
                    i += if b[i] == b'\\' { 2 } else { 1 };
                }
                i += 1;
            }
            out.push((Tok::Other, line));
        } else if ident(c) {
            while i < b.len() && ident(b[i]) {
                i += 1;
            }
            let word = &src[from..i];
            let hashes = b[i..].iter().take_while(|h| **h == b'#').count();
            if matches!(word, "r" | "br" | "cr") && b.get(i + hashes) == Some(&b'"') {
                // A raw string ends at a quote followed by as many `#`.
                i += hashes + 1;
                while i < b.len()
                    && !(b[i] == b'"'
                        && b[i + 1..]
                            .iter()
                            .take(hashes)
                            .filter(|h| **h == b'#')
                            .count()
                            == hashes)
                {
                    i += 1;
                }
                i += hashes + 1;
                out.push((Tok::Other, line));
            } else if word == "r" && hashes == 1 && b.get(i + 1).is_some_and(|c| ident(*c)) {
                // `r#type` is the name `type`.
                i += 1;
            } else {
                out.push((Tok::Ident(word), line));
            }
        } else {
            out.push((Tok::Punct(c), line));
            i += 1;
        }
        i = i.min(b.len());
        line += b[from..i].iter().filter(|c| **c == b'\n').count() as u32;
    }
    out
}

/// The index after the string that opens at `i`.
fn past_quote(b: &[u8], mut i: usize) -> usize {
    i += 1;
    while i < b.len() && b[i] != b'"' {
        i += if b[i] == b'\\' { 2 } else { 1 };
    }
    i + 1
}

struct Walk<'a> {
    t: Vec<(Tok<'a>, u32)>,
    out: Vec<(String, u32)>,
}

impl<'a> Walk<'a> {
    fn punct(&self, i: usize, c: u8) -> bool {
        matches!(self.t.get(i), Some((Tok::Punct(p), _)) if *p == c)
    }

    fn ident(&self, i: usize) -> Option<&'a str> {
        match self.t.get(i) {
            Some((Tok::Ident(w), _)) => Some(w),
            _ => None,
        }
    }

    /// The index after the group that opens at `i`.
    fn past_group(&self, mut i: usize) -> usize {
        let mut depth = 0usize;
        while let Some((tok, _)) = self.t.get(i) {
            match tok {
                Tok::Punct(b'(' | b'[' | b'{') => depth += 1,
                Tok::Punct(b')' | b']' | b'}') => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return i + 1;
                    }
                }
                _ => {}
            }
            i += 1;
        }
        i
    }

    /// The first `;` or `{` from `i` that no parenthesis or bracket holds.
    fn head_end(&self, mut i: usize) -> usize {
        while i < self.t.len() && !self.punct(i, b';') && !self.punct(i, b'{') {
            if self.punct(i, b'(') || self.punct(i, b'[') {
                i = self.past_group(i);
            } else {
                i += 1;
            }
        }
        i
    }

    /// The index after the item that ends in `;` or in a block.
    fn past_item(&self, i: usize) -> usize {
        let end = self.head_end(i);
        if self.punct(end, b'{') {
            self.past_group(end)
        } else {
            end + 1
        }
    }

    /// The index after the `;` that ends a `const`, a `static` or a `use`, whose value may hold blocks.
    fn past_semi(&self, mut i: usize) -> usize {
        while i < self.t.len() && !self.punct(i, b';') {
            if matches!(self.t[i].0, Tok::Punct(b'(' | b'[' | b'{')) {
                i = self.past_group(i);
            } else {
                i += 1;
            }
        }
        i + 1
    }

    fn add(&mut self, scope: &str, space: char, at: usize) {
        if let Some((Tok::Ident(name), line)) = self.t.get(at).copied()
            && name != "_"
        {
            self.out.push((format!("{scope}{space} {name}"), line));
        }
    }

    /// The type (and trait) an `impl` is for, and where its block opens.
    fn impl_head(&self, mut i: usize) -> (String, usize) {
        // The parameters right after the keyword name no type.
        if self.punct(i, b'<') {
            let mut open = 0usize;
            while i < self.t.len() {
                if self.punct(i, b'<') {
                    open += 1;
                } else if self.punct(i, b'>') && !self.punct(i - 1, b'-') {
                    open -= 1;
                    if open == 0 {
                        i += 1;
                        break;
                    }
                }
                i += 1;
            }
        }
        let end = self.head_end(i);
        let mut head = String::new();
        let mut word = false;
        for (tok, _) in &self.t[i.min(end)..end] {
            match tok {
                Tok::Ident("where") => break,
                Tok::Ident(w) => {
                    if word {
                        head.push(' ');
                    }
                    head.push_str(w);
                    word = true;
                }
                Tok::Punct(p) => {
                    head.push(*p as char);
                    word = false;
                }
                Tok::Other => word = false,
            }
        }
        (head, end)
    }

    /// The items from `i` to the closer of the block; returns the index after it.
    fn items(&mut self, mut i: usize, scope: &str, depth: usize) -> usize {
        let mut skip = false;
        while i < self.t.len() {
            if self.punct(i, b'}') {
                return i + 1;
            }
            if self.punct(i, b'#') {
                let open = if self.punct(i + 1, b'!') {
                    i + 2
                } else {
                    i + 1
                };
                if self.punct(open, b'[') {
                    let end = self.past_group(open);
                    let words: Vec<&str> = (open..end).filter_map(|k| self.ident(k)).collect();
                    skip |= matches!(words.first(), Some(&("cfg" | "cfg_attr")))
                        && words != ["cfg", "test"];
                    i = end;
                    continue;
                }
            }
            let word = self.ident(i);
            match word {
                Some("pub") => {
                    i += 1;
                    if self.punct(i, b'(') {
                        i = self.past_group(i);
                    }
                    continue;
                }
                Some("async" | "unsafe" | "default" | "safe") => {
                    i += 1;
                    continue;
                }
                Some("extern") if self.ident(i + 1) != Some("crate") => {
                    i += 1;
                    // `extern "C" fn`, or a block of foreign items.
                    if matches!(self.t.get(i), Some((Tok::Other, _))) {
                        i += 1;
                    }
                    if self.punct(i, b'{') {
                        i = self.past_group(i);
                        skip = false;
                    }
                    continue;
                }
                Some("const")
                    if matches!(
                        self.ident(i + 1),
                        Some("fn" | "unsafe" | "async" | "extern")
                    ) =>
                {
                    i += 1;
                    continue;
                }
                _ => {}
            }
            let out_before = self.out.len();
            i = match word {
                Some("fn") => {
                    self.add(scope, 'v', i + 1);
                    self.past_item(i + 1)
                }
                Some("struct" | "enum") => {
                    self.add(scope, 't', i + 1);
                    self.past_item(i + 1)
                }
                Some("union") if self.ident(i + 1).is_some() => {
                    self.add(scope, 't', i + 1);
                    self.past_item(i + 1)
                }
                Some("type") => {
                    self.add(scope, 't', i + 1);
                    self.past_semi(i + 1)
                }
                Some("const" | "static") => {
                    let name = if self.ident(i + 1) == Some("mut") {
                        i + 2
                    } else {
                        i + 1
                    };
                    self.add(scope, 'v', name);
                    self.past_semi(name)
                }
                Some(kind @ ("trait" | "mod")) => {
                    self.add(scope, 't', i + 1);
                    let end = self.head_end(i + 1);
                    match self.ident(i + 1) {
                        Some(name) if self.punct(end, b'{') && depth < DEPTH_MAX && !skip => {
                            let inner = format!("{scope}{kind} {name}\t");
                            self.items(end + 1, &inner, depth + 1)
                        }
                        _ => self.past_item(i + 1),
                    }
                }
                Some("impl") => {
                    let (head, end) = self.impl_head(i + 1);
                    if self.punct(end, b'{') && depth < DEPTH_MAX && !skip {
                        let inner = format!("{scope}impl {head}\t");
                        self.items(end + 1, &inner, depth + 1)
                    } else {
                        self.past_item(end)
                    }
                }
                Some("macro_rules") if self.punct(i + 1, b'!') => {
                    self.add(scope, 'm', i + 2);
                    self.past_group(i + 3)
                }
                Some("use" | "extern") => self.past_semi(i + 1),
                _ => {
                    if matches!(self.t[i].0, Tok::Punct(b'(' | b'[' | b'{')) {
                        self.past_group(i)
                    } else {
                        // An attribute holds for the item, not for each of its words.
                        i += 1;
                        continue;
                    }
                }
            };
            if skip {
                self.out.truncate(out_before);
                skip = false;
            }
        }
        i
    }
}

/// Every name the file declares, with its line.
pub(crate) fn declarations(src: &str) -> Vec<(String, u32)> {
    let mut walk = Walk {
        t: tokens(src),
        out: Vec::new(),
    };
    let mut i = 0;
    // A stray closer of a broken file must not stop the walk.
    while i < walk.t.len() {
        i = walk.items(i, "", 0);
    }
    walk.out
}

/// The name as a person writes it: `Type::name` for what an `impl` or a `trait` holds.
pub(crate) fn shown(full: &str) -> String {
    let mut parts = full.rsplit('\t');
    let name = parts.next().unwrap_or("");
    let name = name.split_once(' ').map_or(name, |(_, n)| n);
    match parts.next().and_then(|p| p.split_once(' ')) {
        Some(("impl", head)) => match head.split_once(" for ") {
            Some((what, of)) => format!("<{of} as {what}>::{name}"),
            None => format!("{head}::{name}"),
        },
        Some(("trait" | "mod", holder)) => format!("{holder}::{name}"),
        _ => name.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(src: &str) -> Vec<String> {
        declarations(src).into_iter().map(|(n, _)| n).collect()
    }

    #[test]
    fn items_of_modules_and_blocks_and_nothing_of_bodies() {
        let src = "use a::{b, c};\n/* fn no() {} /* nested */ */\npub(crate) const LIST: &[&str] = &[\"fn no()\"];\nstatic mut N: u8 = { 1 };\npub struct S<'a>(&'a u8);\nenum E { A }\ntype T = u8;\nimpl<'a, F: Fn() -> u8> S<'a> {\n    pub const fn new() -> Self { fn inner() {} let x = '}'; todo!() }\n    async fn go(&self) {}\n}\nimpl std::fmt::Display for S<'_> {\n    fn fmt(&self) {}\n}\ntrait Do {\n    fn run(&self);\n}\nmod tests {\n    fn works() { let s = r#\"}\"#; }\n}\nmod other;\nmacro_rules! m {\n    () => { fn no() {} };\n}\nfn r#type() {}\n";
        assert_eq!(
            names(src),
            [
                "v LIST",
                "v N",
                "t S",
                "t E",
                "t T",
                "impl S<>\tv new",
                "impl S<>\tv go",
                "impl std::fmt::Display for S<>\tv fmt",
                "t Do",
                "trait Do\tv run",
                "t tests",
                "mod tests\tv works",
                "t other",
                "m m",
                "v type",
            ]
        );
    }

    #[test]
    fn what_may_be_an_alternative_is_left_out() {
        let src = "#[cfg(unix)]\nfn a() {}\n#[cfg(not(unix))]\nfn a() {}\n#[cfg(windows)]\nmod w {\n    fn b() {}\n}\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn c() {}\n}\n#[derive(Debug)]\nstruct D;\n";
        assert_eq!(names(src), ["t tests", "mod tests\tv c", "t D"]);
    }

    #[test]
    fn a_name_is_shown_with_its_type() {
        assert_eq!(shown("v free"), "free");
        assert_eq!(shown("impl Foo\tv new"), "Foo::new");
        assert_eq!(
            shown("mod a\timpl Show for Foo\tv fmt"),
            "<Foo as Show>::fmt"
        );
        assert_eq!(shown("mod tests\tv works"), "tests::works");
    }
}

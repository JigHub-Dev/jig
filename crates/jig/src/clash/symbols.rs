//! Which functions a change touches, told from the text alone: for each changed line, the nearest
//! definition above it that holds it, as git titles a hunk. No language is parsed. Lines that no
//! function or type holds (imports, registration lists, loose comments) give nothing.

use std::collections::BTreeSet;

/// Extensions of code; documents, data and lock files are not looked at.
const CODE: [&str; 27] = [
    "rs", "go", "py", "js", "jsx", "mjs", "ts", "tsx", "java", "kt", "swift", "c", "cc", "cpp",
    "h", "hpp", "cs", "rb", "php", "m", "mm", "scala", "sh", "zig", "lua", "dart", "ex",
];
/// Those whose functions may be declared without a keyword (`int main(void) {`).
const BARE: [&str; 17] = [
    "js", "jsx", "mjs", "ts", "tsx", "java", "kt", "swift", "c", "cc", "cpp", "h", "hpp", "cs",
    "dart", "sh", "php",
];
const MODIFIERS: [&str; 17] = [
    "pub",
    "async",
    "unsafe",
    "export",
    "default",
    "static",
    "public",
    "private",
    "protected",
    "internal",
    "override",
    "suspend",
    "final",
    "abstract",
    "open",
    "declare",
    "local",
];
/// Keywords that only group: a line that only the group holds is a list, not a function.
const GROUPS: [&str; 9] = [
    "impl",
    "mod",
    "class",
    "trait",
    "interface",
    "namespace",
    "object",
    "extension",
    "protocol",
];
const NOT_NAMES: [&str; 8] = [
    "if", "for", "while", "switch", "catch", "else", "return", "match",
];
const NAME_MAX: usize = 60;

fn extension(path: &str) -> Option<&str> {
    path.rsplit('/').next()?.rsplit_once('.').map(|(_, e)| e)
}

/// Whether the functions of this file are worth looking at.
pub fn is_code(path: &str) -> bool {
    extension(path).is_some_and(|e| CODE.contains(&e))
}

/// Whether the file says at its head that a program wrote it.
pub fn is_generated(text: &str) -> bool {
    text.lines()
        .take(5)
        .any(|l| l.contains("@generated") || l.contains("DO NOT EDIT"))
}

struct Def {
    group: bool,
    text: String,
}

fn ident(text: &str) -> String {
    text.chars()
        .take_while(|c| c.is_alphanumeric() || matches!(c, '_' | '$' | '.'))
        .take(NAME_MAX)
        .collect()
}

fn definition(line: &str, bare: bool) -> Option<Def> {
    let mut rest = line.trim();
    let (word, after) = loop {
        let (word, after) = rest
            .split_once(char::is_whitespace)
            .map_or((rest, ""), |(w, a)| (w, a.trim_start()));
        let skip = if word.starts_with("pub(") {
            // `pub(in crate::x)` has a space in it.
            rest = rest.split_once(')').map_or("", |(_, a)| a.trim_start());
            continue;
        } else if word == "extern" {
            rest = after.strip_prefix("\"C\"").map_or(after, str::trim_start);
            continue;
        } else {
            MODIFIERS.contains(&word)
                || (word == "const"
                    && ["fn ", "unsafe ", "async ", "extern "]
                        .iter()
                        .any(|k| after.starts_with(k)))
        };
        if !skip || after.is_empty() {
            break (word, after);
        }
        rest = after;
    };
    // `impl<T>` carries its parameters on the keyword.
    let keyword = word.split('<').next().unwrap_or(word);
    let named = |keyword: &str, name: String| {
        (!name.is_empty()).then(|| Def {
            group: false,
            text: format!("{keyword} {name}"),
        })
    };
    if GROUPS.contains(&keyword) {
        // `impl Trait for a::B` keeps its paths; the others end at their bounds or bases.
        let head = rest[keyword.len()..].split('{').next().unwrap_or("");
        let head = match keyword {
            "impl" => head,
            _ => head.split([':', '(']).next().unwrap_or(""),
        };
        let head = head.split(" where ").next().unwrap_or("").trim();
        return (!head.is_empty()).then(|| Def {
            group: true,
            text: format!(
                "{keyword} {}",
                head.chars().take(NAME_MAX).collect::<String>()
            ),
        });
    }
    match keyword.trim_end_matches('*') {
        "func" if after.starts_with('(') => {
            // Go: `func (s *Server) Name(`.
            let (receiver, name) = after[1..].split_once(')')?;
            let kind = ident(
                receiver
                    .split_whitespace()
                    .last()
                    .unwrap_or("")
                    .trim_start_matches('*'),
            );
            let name = ident(name.trim_start());
            return (!name.is_empty()).then(|| Def {
                group: false,
                text: format!("func {kind}.{name}"),
            });
        }
        k @ ("fn" | "func" | "def" | "function" | "fun" | "sub" | "struct" | "enum" | "union"
        | "type" | "macro_rules!") => return named(k, ident(after)),
        k @ ("const" | "let" | "var") => {
            let value = after.split_once('=').map_or("", |(_, v)| v.trim_start());
            let is_function = value.starts_with("function")
                || value.starts_with("async")
                || (value.contains("=>") || value.ends_with('('));
            return is_function.then(|| named(k, ident(after))).flatten();
        }
        _ => {}
    }
    if !bare {
        return None;
    }
    let line = line.trim();
    if !line.ends_with('{') {
        return None;
    }
    let (head, _) = line.split_once('(')?;
    if head.contains('=') || head.contains('.') {
        return None;
    }
    let name = head
        .split_whitespace()
        .last()?
        .trim_start_matches(['*', '&']);
    let name = ident(name);
    let first = head.split_whitespace().next()?;
    (!name.is_empty() && !NOT_NAMES.contains(&first) && !NOT_NAMES.contains(&name.as_str())).then(
        || Def {
            group: false,
            text: format!("fn {name}"),
        },
    )
}

fn indent(line: &str) -> usize {
    line.chars()
        .take_while(|c| matches!(c, ' ' | '\t'))
        .map(|c| if c == '\t' { 4 } else { 1 })
        .sum()
}

fn is_comment(trimmed: &str) -> bool {
    ["//", "#", "/*", "*", "--"]
        .iter()
        .any(|m| trimmed.starts_with(m))
}

/// The function or type that holds line `at`, with the group it sits in.
fn holder(lines: &[&str], at: usize, bare: bool) -> Option<String> {
    let trimmed = lines.get(at)?.trim();
    if trimmed.is_empty() || is_comment(trimmed) {
        return None;
    }
    let mut found: Option<String> = None;
    let mut below = indent(lines[at]);
    if let Some(def) = definition(trimmed, bare) {
        if def.group {
            return None;
        }
        found = Some(def.text);
    }
    for line in lines[..at].iter().rev() {
        if below == 0 {
            break;
        }
        let trimmed = line.trim();
        // The second line of a signature does not end what holds the line.
        if trimmed.is_empty()
            || is_comment(trimmed)
            || trimmed.starts_with([')', ']', '{', '|'])
            || trimmed.starts_with("where")
            || trimmed.starts_with("->")
        {
            continue;
        }
        let here = indent(line);
        if here >= below {
            continue;
        }
        below = here;
        match definition(trimmed, bare) {
            Some(def) if def.group => {
                return found.map(|f| format!("{} › {f}", def.text));
            }
            Some(def) if found.is_none() => found = Some(def.text),
            _ => {}
        }
    }
    found
}

/// The name that line `line` of `path` gives to a function, a type or a constant.
pub fn declared(path: &str, line: &str) -> Option<String> {
    let bare = extension(path).is_some_and(|e| BARE.contains(&e));
    let trimmed = line.trim();
    if is_comment(trimmed) {
        return None;
    }
    if let Some(def) = definition(trimmed, bare) {
        let (kind, name) = def.text.split_once(' ')?;
        // These name what is defined elsewhere, or a folder of the code.
        if matches!(kind.split('<').next()?, "impl" | "mod" | "extension") {
            return None;
        }
        let name = ident(name);
        let name = name.rsplit('.').next().unwrap_or("").to_string();
        return (!name.is_empty()).then_some(name);
    }
    let mut words = trimmed
        .split_whitespace()
        .skip_while(|w| MODIFIERS.contains(w) || w.starts_with("pub("));
    if !matches!(words.next()?, "const" | "static" | "var") {
        return None;
    }
    let name = ident(words.next()?);
    // Inside a function these are locals, unless the name says otherwise.
    let outer = indent(line) == 0 || name.starts_with(char::is_uppercase);
    (outer && !name.is_empty() && name != "mut").then_some(name)
}

/// The functions and types of `path` that differ between `old` and `new`.
pub fn touched(path: &str, old: &str, new: &str) -> BTreeSet<String> {
    let bare = extension(path).is_some_and(|e| BARE.contains(&e));
    let hunks = jig_core::line_hunks(old.as_bytes(), new.as_bytes());
    let old: Vec<&str> = old.split_inclusive('\n').collect();
    let new: Vec<&str> = new.split_inclusive('\n').collect();
    let out = hunks.iter().flat_map(|h| h.a_start..h.a_end);
    let into = hunks.iter().flat_map(|h| h.b_start..h.b_end);
    out.filter_map(|i| holder(&old, i, bare))
        .chain(into.filter_map(|i| holder(&new, i, bare)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(path: &str, old: &str, new: &str) -> Vec<String> {
        touched(path, old, new).into_iter().collect()
    }

    const RS: &str = "use a::b;\nuse c::{\n    d,\n};\n\nconst LIST: &[&str] = &[\n    \"uno\",\n];\n\nimpl Foo {\n    /// Doc.\n    pub(crate) fn land(\n        &self,\n        x: u8,\n    ) -> u8 {\n        let y = x;\n        y\n    }\n\n    fn other(&self) {\n        go();\n    }\n}\n";

    #[test]
    fn a_line_is_its_function_and_its_group() {
        let new = RS.replace("let y = x;", "let y = x + 1;");
        assert_eq!(of("a.rs", RS, &new), ["impl Foo › fn land"]);
        let new = RS.replace("go();", "stop();");
        assert_eq!(of("a.rs", RS, &new), ["impl Foo › fn other"]);
        let new = RS.replace("x: u8,", "x: u16,");
        assert_eq!(of("a.rs", RS, &new), ["impl Foo › fn land"]);
    }

    #[test]
    fn imports_lists_comments_and_new_neighbours_are_not_the_same_function() {
        for (from, to) in [
            ("use a::b;", "use a::{b, e};"),
            ("    d,\n", "    d,\n    e,\n"),
            ("    \"uno\",\n", "    \"uno\",\n    \"dos\",\n"),
            ("/// Doc.", "/// Other doc."),
        ] {
            assert_eq!(of("a.rs", RS, &RS.replace(from, to)), [""; 0], "{to}");
        }
        let new = RS.replace("    fn other", "    fn fresh(&self) {}\n\n    fn other");
        assert_eq!(of("a.rs", RS, &new), ["impl Foo › fn fresh"]);
    }

    #[test]
    fn the_name_a_line_declares() {
        for (path, line, name) in [
            (
                "a.rs",
                "pub(crate) fn notify_many(x: u8) {",
                Some("notify_many"),
            ),
            (
                "a.rs",
                "    pub const LIMIT_ALL: u8 = 1;",
                Some("LIMIT_ALL"),
            ),
            ("a.rs", "impl Foo {", None),
            ("a.rs", "// fn old() {}", None),
            ("a.go", "func (s *Server) MarkAll(a int) {", Some("MarkAll")),
            ("a.ts", "export class Basket<T> {", Some("Basket")),
            ("a.ts", "    const reply = await ask();", None),
        ] {
            assert_eq!(declared(path, line).as_deref(), name, "{line}");
        }
    }

    #[test]
    fn other_languages() {
        let go = "func (s *Server) Run(a int) {\n\tx()\n}\n";
        assert_eq!(
            of("a.go", go, &go.replace("x()", "y()")),
            ["func Server.Run"]
        );
        let py = "class A:\n    def f(self):\n        return 1\n";
        assert_eq!(of("a.py", py, &py.replace('1', "2")), ["class A › def f"]);
        let ts = "export const go = async (a) => {\n  a();\n};\nclass B {\n  run(x) {\n    if (x) {\n      y();\n    }\n  }\n}\n";
        assert_eq!(of("a.ts", ts, &ts.replace("a();", "b();")), ["const go"]);
        assert_eq!(
            of("a.ts", ts, &ts.replace("y();", "z();")),
            ["class B › fn run"]
        );
        assert!(!is_code("docs/a.md") && !is_code("Cargo.lock") && is_code("x/a.rs"));
        assert!(is_generated("// Code generated by x. DO NOT EDIT.\n"));
    }
}

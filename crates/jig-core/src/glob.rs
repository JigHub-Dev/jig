//! Path patterns of `jig.toml` (contract F2 §A.4.2): `*`, `?` and `**` components.

// lang:file

use jig_types::tr;
use jig_types::zone_key;

/// A compiled pattern over `/`-separated relative paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Glob {
    source: String,
    parts: Vec<Part>,
    /// `parts` over [`zone_key`], for paths that are another spelling of what the pattern says.
    keyed: Vec<Part>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Part {
    /// `**` as a whole component: zero or more directories.
    AnyDirs,
    /// A component with `*` and `?` wildcards.
    Name(Vec<Token>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Lit(char),
    One,
    Many,
}

impl Glob {
    /// Compiles `pattern`; `Err` explains what is wrong.
    pub fn new(pattern: &str) -> Result<Glob, String> {
        Ok(Glob {
            source: pattern.to_string(),
            parts: compile(pattern)?,
            keyed: compile(&zone_key(pattern))?,
        })
    }

    /// The pattern as written.
    pub fn as_str(&self) -> &str {
        &self.source
    }

    /// Whether the whole `path` matches, as written or as any disk may read it (letter case,
    /// normalization, `ß` for `ss`...). What protects a path uses this one.
    pub fn matches(&self, path: &str) -> bool {
        // Folding can make one character several (`ß`, `ﬁ`): there `?` takes up to three.
        self.matches_exact(path) || matches_parts(&self.keyed, &zone_key(path), !path.is_ascii())
    }

    /// Whether the whole `path` matches as written. For what a pattern grants (an exception, a
    /// selection), which another spelling must not get.
    pub fn matches_exact(&self, path: &str) -> bool {
        matches_parts(&self.parts, path, false)
    }
}

fn compile(pattern: &str) -> Result<Vec<Part>, String> {
    if pattern.is_empty() {
        return Err(tr!(es: "el patrón está vacío", en: "the pattern is empty"));
    }
    if pattern.starts_with('/') || pattern.contains('\0') || pattern.contains('\\') {
        return Err(
            tr!(es: "el patrón '{pattern}' no es una ruta relativa válida", en: "pattern '{pattern}' is not a valid relative path"
            ),
        );
    }
    if pattern.contains(['[', ']', '{', '}']) {
        return Err(
            tr!(es: "el patrón '{pattern}' usa clases o llaves, que no se admiten", en: "pattern '{pattern}' uses classes or braces, which are not supported"
            ),
        );
    }
    let mut parts = Vec::new();
    for comp in pattern.split('/') {
        if comp.is_empty() {
            return Err(
                tr!(es: "el patrón '{pattern}' tiene un componente vacío", en: "pattern '{pattern}' has an empty component"),
            );
        }
        if comp == "**" {
            parts.push(Part::AnyDirs);
        } else if comp.contains("**") {
            return Err(
                tr!(es: "el patrón '{pattern}': '**' debe ser un componente completo", en: "pattern '{pattern}': '**' must be a whole component"
                ),
            );
        } else {
            parts.push(Part::Name(
                comp.chars()
                    .map(|c| match c {
                        '*' => Token::Many,
                        '?' => Token::One,
                        c => Token::Lit(c),
                    })
                    .collect(),
            ));
        }
    }
    Ok(parts)
}

fn matches_parts(parts: &[Part], path: &str, wide: bool) -> bool {
    let comps: Vec<&str> = path.split('/').collect();
    // Memo of (pattern part, path component) pairs already decided: with several `**` the
    // naive recursion is exponential, this one takes at most parts x components steps.
    let mut memo = vec![None; (parts.len() + 1) * (comps.len() + 1)];
    match_parts(parts, &comps, 0, 0, &mut memo, wide)
}

fn match_parts(
    parts: &[Part],
    comps: &[&str],
    pi: usize,
    ci: usize,
    memo: &mut [Option<bool>],
    wide: bool,
) -> bool {
    let slot = pi * (comps.len() + 1) + ci;
    if let Some(known) = memo[slot] {
        return known;
    }
    let found = match parts.get(pi) {
        None => ci == comps.len(),
        // Zero or more whole directories.
        Some(Part::AnyDirs) => {
            (ci..=comps.len()).any(|at| match_parts(parts, comps, pi + 1, at, memo, wide))
        }
        Some(Part::Name(tokens)) => match comps.get(ci) {
            Some(first) => {
                let named = if wide {
                    match_wide(tokens, first)
                } else {
                    match_name(tokens, first)
                };
                named && match_parts(parts, comps, pi + 1, ci + 1, memo, wide)
            }
            None => false,
        },
    };
    memo[slot] = Some(found);
    found
}

/// [`match_name`] where `?` takes one to three characters.
fn match_wide(tokens: &[Token], name: &str) -> bool {
    let chars: Vec<char> = name.chars().collect();
    // `at[i]`: the tokens so far can take exactly the first `i` characters.
    let mut at = vec![false; chars.len() + 1];
    at[0] = true;
    for token in tokens {
        let mut next = vec![false; chars.len() + 1];
        for i in 0..=chars.len() {
            next[i] = match token {
                Token::Lit(l) => i > 0 && at[i - 1] && chars[i - 1] == *l,
                Token::One => (1..=i.min(3)).any(|n| at[i - n]),
                Token::Many => at[i] || (i > 0 && next[i - 1]),
            };
        }
        at = next;
    }
    at[chars.len()]
}

fn match_name(tokens: &[Token], name: &str) -> bool {
    let chars: Vec<char> = name.chars().collect();
    // Iterative wildcard matching with backtracking over the last `*`.
    let (mut t, mut c) = (0usize, 0usize);
    let mut star: Option<(usize, usize)> = None;
    while c < chars.len() {
        match tokens.get(t) {
            Some(Token::Lit(l)) if *l == chars[c] => {
                t += 1;
                c += 1;
            }
            Some(Token::One) => {
                t += 1;
                c += 1;
            }
            Some(Token::Many) => {
                star = Some((t, c));
                t += 1;
            }
            _ => match star {
                Some((st, sc)) => {
                    t = st + 1;
                    c = sc + 1;
                    star = Some((st, sc + 1));
                }
                None => return false,
            },
        }
    }
    tokens[t..].iter().all(|tok| *tok == Token::Many)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(pattern: &str, path: &str) -> bool {
        Glob::new(pattern).unwrap().matches(path)
    }

    #[test]
    fn star_stays_inside_a_component() {
        assert!(m("*.rs", "a.rs"));
        assert!(!m("*.rs", "src/a.rs"));
        assert!(m("src/*.rs", "src/a.rs"));
        assert!(!m("src/*.rs", "src/x/a.rs"));
        assert!(m("a*b*c", "aXXbYYc"));
        assert!(!m("a*b*c", "aXXbYY"));
    }

    #[test]
    fn double_star_spans_directories() {
        assert!(m("**/Cargo.lock", "Cargo.lock"));
        assert!(m("**/Cargo.lock", "a/b/Cargo.lock"));
        assert!(!m("**/Cargo.lock", "a/b/Cargo.lock.bak"));
        assert!(m("backend/migrations/**", "backend/migrations/001.sql"));
        assert!(m("**/messages/**/*.json", "web/messages/en/home.json"));
        assert!(m("**/messages/**/*.json", "messages/home.json"));
        assert!(!m("**/messages/**/*.json", "web/messages/en/home.txt"));
    }

    #[test]
    fn other_spellings_of_a_protected_path_match() {
        for (pattern, path) in [
            ("Docs/?.md", "docs/\u{df}.md"),
            ("Keys/?.pem", "keys/\u{130}.pem"),
            ("x/?.txt", "X/\u{fb01}.txt"),
            ("A?/**", "a\u{df}/x"),
            ("caf?/**", "CAFE\u{301}/x"),
            ("keys/**", "keys\u{200b}/a"),
            ("s?/*", "S\u{1e9e}/a"),
            ("pay/*.sql", "PAY/x.SQL"),
        ] {
            let glob = Glob::new(pattern).unwrap();
            assert!(glob.matches(path), "{pattern} {path:?}");
            assert!(!glob.matches_exact(path), "{pattern} {path:?}");
        }
        assert!(!m("a?c", "abbc"));
    }

    #[test]
    fn question_mark_and_case() {
        assert!(m("a?c", "abc"));
        assert!(!m("a?c", "ac"));
        assert!(!Glob::new("README.md").unwrap().matches_exact("readme.md"));
    }

    #[test]
    fn every_spelling_of_a_protected_path_matches() {
        for (pattern, path) in [
            ("README.md", "readme.md"),
            ("gross/**", "gro\u{1e9e}/x"),
            ("gro\u{df}/**", "GROSS/x"),
            ("s/*", "\u{17f}/x"),
            ("caf\u{e9}/**", "CAFE\u{301}/x"),
            ("cafe\u{301}/**", "caf\u{e9}/x"),
            ("keys/*", "\u{212a}eys/a"),
            ("**/admin/*", "x/ADM\u{131}N/a"),
            ("a?b/**", "a\u{df}b/x"),
        ] {
            assert!(m(pattern, path), "{pattern} {path}");
        }
    }

    #[test]
    fn no_slash_pattern_only_matches_the_root() {
        assert!(m("jig.toml", "jig.toml"));
        assert!(!m("jig.toml", "x/jig.toml"));
    }

    #[test]
    fn many_double_stars_do_not_blow_up() {
        // Review RA17: `**` pieces used to multiply (exponential time on a path that does not match).
        let pattern = "**/**/**/**/**/**/**/**/**/**/**/**/x";
        let long = format!("{}y", "dir/".repeat(60));
        let started = std::time::Instant::now();
        assert!(!m(pattern, &long));
        assert!(m(pattern, &format!("{}x", "dir/".repeat(60))));
        let alternating = "**/a/**/a/**/a/**/a/**/a/**/a/**/a/**/b";
        assert!(!m(alternating, &format!("{}c", "a/".repeat(60))));
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "matching took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn bad_patterns_are_rejected() {
        for bad in ["", "/a", "a//b", "a**b", "a[b]", "{a,b}", "a\\b"] {
            assert!(Glob::new(bad).is_err(), "{bad}");
        }
    }
}

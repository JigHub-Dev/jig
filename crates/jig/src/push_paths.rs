// lang:file
//! `<project>.paths` of `jig push`: the list of what goes out, in the syntax of `permitido.txt`.
//! `+ pattern` publishes, `- pattern` keeps, the first that matches wins and what matches none stays
//! here, named. `*` does not cross `/`, `**` does and `**/` may be nothing. `+ from -> to`
//! publishes under another name.
use jig_types::{msg, tr};

/// What the list says of one path.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Decision {
    /// Goes out, under this path.
    Publish(String),
    /// A `-` rule keeps it.
    Excluded,
    /// No rule matches it: it stays, and the report names it.
    Unclassified,
}

struct Rule {
    publish: bool,
    pattern: Vec<Piece>,
    rename: Option<String>,
}

enum Piece {
    Byte(u8),
    /// `*`: anything but `/`.
    Star,
    /// `**`: anything.
    All,
    /// `**/`: nothing, or anything that ends in `/`.
    Dirs,
}

pub(crate) struct PathRules(Vec<Rule>);

impl PathRules {
    /// The list in `text`; a wrong line is named by its number.
    pub(crate) fn parse(text: &str) -> Result<PathRules, String> {
        let mut rules = Vec::new();
        for (n, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let wrong = |why: &str| tr!(es: "línea {}: {why}", en: "line {}: {why}", n + 1);
            let (sign, rest) = line
                .split_once(' ')
                .ok_or_else(|| wrong(msg!(es: "la regla es «+ patrón» o «- patrón»", en: "the rule is “+ pattern” or “- pattern”").get()))?;
            let publish =
                match sign {
                    "+" => true,
                    "-" => false,
                    _ => return Err(wrong(
                        msg!(es: "la regla empieza por + o -", en: "the rule starts with + or -")
                            .get(),
                    )),
                };
            let (from, rename) = match rest.split_once(" -> ") {
                Some((from, to)) => (from, Some(to)),
                None => (rest, None),
            };
            if let Some(to) = rename {
                if !publish || from.contains('*') {
                    return Err(wrong(msg!(es: "solo se renombra una ruta concreta con +", en: "only a specific path can be renamed with +").get()));
                }
                jig_types::RelPath::new(to).map_err(|e| wrong(&e.message))?;
            }
            rules.push(Rule {
                publish,
                pattern: pieces(from),
                rename: rename.map(str::to_string),
            });
        }
        Ok(PathRules(rules))
    }

    pub(crate) fn decide(&self, path: &str) -> Decision {
        let rule = self.0.iter().find(|r| matches(&r.pattern, path.as_bytes()));
        match rule {
            None => Decision::Unclassified,
            Some(r) if !r.publish => Decision::Excluded,
            Some(r) => Decision::Publish(r.rename.clone().unwrap_or_else(|| path.to_string())),
        }
    }
}

fn pieces(pattern: &str) -> Vec<Piece> {
    let mut left = pattern.as_bytes();
    let mut out = Vec::new();
    while let Some(&first) = left.first() {
        let (piece, n) = if left.starts_with(b"**/") {
            (Piece::Dirs, 3)
        } else if left.starts_with(b"**") {
            (Piece::All, 2)
        } else if first == b'*' {
            (Piece::Star, 1)
        } else {
            (Piece::Byte(first), 1)
        };
        out.push(piece);
        left = &left[n..];
    }
    out
}

/// Whether the whole of `path` is the whole of `pattern`: which prefixes of the path each prefix of
/// the pattern reaches, so no pattern takes more than pieces times length.
fn matches(pattern: &[Piece], path: &[u8]) -> bool {
    let mut reached = vec![false; path.len() + 1];
    reached[0] = true;
    for piece in pattern {
        match piece {
            Piece::Byte(b) => {
                for at in (0..path.len()).rev() {
                    reached[at + 1] = reached[at] && path[at] == *b;
                }
                reached[0] = false;
            }
            Piece::Star | Piece::All => {
                let crosses = matches!(piece, Piece::All);
                for at in 0..path.len() {
                    if reached[at] && (crosses || path[at] != b'/') {
                        reached[at + 1] = true;
                    }
                }
            }
            Piece::Dirs => {
                let mut open = false;
                for at in 0..=path.len() {
                    let after_slash = open && at > 0 && path[at - 1] == b'/';
                    open |= reached[at];
                    reached[at] |= after_slash;
                }
            }
        }
    }
    reached[path.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: &str = "# comentario\n\n- **/*_templ.go\n- internal/web/dist/**\n\
        + scripts/publico/README.publico.md -> README.md\n- README.md\n+ internal/**.go\n+ *.md\n";

    fn said(path: &str) -> Decision {
        PathRules::parse(LIST).unwrap().decide(path)
    }

    fn out(path: &str) -> Decision {
        Decision::Publish(path.to_string())
    }

    #[test]
    fn the_first_rule_wins_and_the_unmatched_stays() {
        assert_eq!(said("a_templ.go"), Decision::Excluded);
        assert_eq!(said("internal/a/b_templ.go"), Decision::Excluded);
        assert_eq!(said("internal/web/dist/a/b.js"), Decision::Excluded);
        assert_eq!(said("internal/a.go"), out("internal/a.go"));
        assert_eq!(said("internal/a/b.go"), out("internal/a/b.go"));
        assert_eq!(said("LICENSE.md"), out("LICENSE.md"));
        assert_eq!(said("docs/a.md"), Decision::Unclassified);
        assert_eq!(said("README.md"), Decision::Excluded);
        assert_eq!(said("scripts/publico/README.publico.md"), out("README.md"));
    }

    #[test]
    fn a_wrong_line_is_named() {
        for wrong in ["a", "* a", "- a -> b", "+ a/* -> b", "+ a -> ../b"] {
            let said = PathRules::parse(&format!("# x\n{wrong}")).err().unwrap();
            assert!(said.starts_with("línea 2:"), "{wrong}: {said}");
        }
    }
}

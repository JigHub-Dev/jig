//! Names two drafts add at once: each one builds with its own and the two together do not. Only the
//! files a draft changes are read. Go goes by directory and package, as [`repeated_go_names`] does;
//! Rust by file, which is its module. No other language is parsed.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use jig_types::{Change, ChangeOp, Entry, Hash, Manifest};

use crate::gonames::{Cond, NameCache, Parsed, Syntax, brought, go_path, meet, readable};
use crate::{Merge3, Repeated, merge3_lines, repeated_go_names, rsnames};

/// Reads the content a draft names.
pub type ReadBlob<'a> = dyn FnMut(&Hash) -> Option<Vec<u8>> + 'a;

/// A name a draft declares that the file did not.
#[derive(Debug, Clone)]
pub struct Added {
    /// Where two declarations collide: for Go the directory and the package, for Rust the file.
    place: (String, String),
    /// The name with what holds it, as it is compared.
    full: String,
    /// The name as a person writes it.
    pub name: String,
    /// The file that declares it.
    pub path: String,
    cond: Option<Cond>,
    from: Option<Entry>,
    to: Entry,
}

/// The parser a file's declarations are read with; `None` for what no build reads.
fn syntax_of(path: &str) -> Option<Syntax> {
    if path.ends_with(".go") {
        go_path(path).map(|_| Syntax::Go)
    } else {
        (path.ends_with(".rs") && !path.split('/').any(|p| p == "target" || p == "vendor"))
            .then_some(Syntax::Rust)
    }
}

/// Whether the declarations of this file are read.
pub fn declares_names(path: &str) -> bool {
    syntax_of(path).is_some()
}

/// What `changes` declare anew. Files a program wrote give nothing.
pub fn added_names(changes: &[Change], cache: &NameCache, read: &mut ReadBlob<'_>) -> Vec<Added> {
    let mut out = Vec::new();
    for change in changes {
        let path = change.path.as_str();
        let (from, to) = match &change.op {
            ChangeOp::Add(e) => (None, e),
            ChangeOp::Modify { from, to } => (Some(from), to),
            ChangeOp::Delete(_) => continue,
        };
        let one = |place: (String, String), full: &str, name: String, cond: Option<Cond>| Added {
            place,
            full: full.to_string(),
            name,
            path: path.to_string(),
            cond,
            from: from.copied(),
            to: *to,
        };
        if syntax_of(path) == Some(Syntax::Go) {
            let Some(found) = brought(change, cache, read) else {
                continue;
            };
            if found.now.generated {
                continue;
            }
            for (package, name) in &found.names {
                let place = (found.dir.to_string(), package.clone());
                out.push(one(place, name, name.clone(), found.cond.clone()));
            }
        } else if syntax_of(path) == Some(Syntax::Rust)
            && readable(to)
            && from.is_none_or(|f| f.hash != to.hash)
        {
            let Some(now) = cache.get(&to.hash, Syntax::Rust, read) else {
                continue;
            };
            if now.generated {
                continue;
            }
            let before = from
                .filter(|e| readable(e))
                .and_then(|e| cache.get(&e.hash, Syntax::Rust, read));
            let had: BTreeSet<&str> = before
                .iter()
                .flat_map(|b| b.file.names.iter().map(|(n, _)| n.as_str()))
                .collect();
            let new: BTreeSet<&str> = (now.file.names.iter())
                .map(|(n, _)| n.as_str())
                .filter(|n| !had.contains(n))
                .collect();
            for full in new {
                let place = (path.to_string(), String::new());
                out.push(one(place, full, rsnames::shown(full), Some(Cond::Always)));
            }
        }
    }
    out
}

/// The names of `mine` that `theirs` adds too and that would end up declared twice with both in.
pub fn added_by_both<'a>(
    mine: &'a [Added],
    theirs: &[Added],
    cache: &NameCache,
    read: &mut ReadBlob<'_>,
) -> Vec<&'a Added> {
    let index: HashMap<(&(String, String), &str), &Added> = theirs
        .iter()
        .map(|t| ((&t.place, t.full.as_str()), t))
        .collect();
    mine.iter()
        .filter(|m| {
            index
                .get(&(&m.place, m.full.as_str()))
                .is_some_and(|t| collide(m, t, cache, read))
        })
        .collect()
}

fn collide(mine: &Added, theirs: &Added, cache: &NameCache, read: &mut ReadBlob<'_>) -> bool {
    if mine.path != theirs.path {
        return matches!((&mine.cond, &theirs.cond), (Some(a), Some(b)) if meet(a, b));
    }
    if mine.to.hash == theirs.to.hash {
        return false;
    }
    // The same file in both: what the join of the two would hold says it.
    let base = match &mine.from {
        Some(e) => read(&e.hash),
        None => Some(Vec::new()),
    };
    let (Some(base), Some(ours), Some(other)) = (base, read(&mine.to.hash), read(&theirs.to.hash))
    else {
        return false;
    };
    match merge3_lines(&base, &ours, &other) {
        Merge3::Conflict(_) => true,
        Merge3::Clean(joined) => {
            let syntax = if mine.path.ends_with(".rs") {
                Syntax::Rust
            } else {
                Syntax::Go
            };
            let hash = Hash::of(&joined);
            let parsed: Option<std::sync::Arc<Parsed>> =
                cache.get(&hash, syntax, &mut |_| Some(joined.clone()));
            parsed.is_some_and(|p| p.file.names.iter().filter(|(n, _)| *n == mine.full).count() > 1)
        }
    }
}

/// The names `changes` declare that `after`, the tree they end in, declares again: one more copy in
/// a file (also of a name the file already had, as after bringing in the same one from the trunk),
/// or one in another file of the Go package.
pub fn declared_twice(
    changes: &[Change],
    after: &Manifest,
    cache: &NameCache,
    read: &mut ReadBlob<'_>,
) -> Vec<Repeated> {
    let mut out = Vec::new();
    for change in changes {
        let path = change.path.as_str();
        let (from, to) = match &change.op {
            ChangeOp::Add(e) => (None, e),
            ChangeOp::Modify { from, to } => (Some(from), to),
            ChangeOp::Delete(_) => continue,
        };
        let Some(syntax) = syntax_of(path) else {
            continue;
        };
        if !readable(to) || from.is_some_and(|f| f.hash == to.hash) {
            continue;
        }
        let Some(now) = cache.get(&to.hash, syntax, read) else {
            continue;
        };
        if now.generated {
            continue;
        }
        let before = from
            .filter(|e| readable(e))
            .and_then(|e| cache.get(&e.hash, syntax, read));
        let mut lines: BTreeMap<&str, Vec<u32>> = BTreeMap::new();
        for (full, line) in &now.file.names {
            lines.entry(full).or_default().push(*line);
        }
        for (full, at) in lines.into_iter().filter(|(_, at)| at.len() > 1) {
            let had = before
                .iter()
                .flat_map(|b| &b.file.names)
                .filter(|(n, _)| n == full)
                .count();
            if at.len() > had {
                out.push(Repeated {
                    name: match syntax {
                        Syntax::Go => full.to_string(),
                        Syntax::Rust => rsnames::shown(full),
                    },
                    path: path.to_string(),
                    line: at[0],
                    other_path: path.to_string(),
                    other_line: at[1],
                    tests_only: path.ends_with("_test.go"),
                });
            }
        }
    }
    let added = added_names(changes, cache, read);
    if added.is_empty() {
        return out;
    }
    for r in repeated_go_names(changes, after, cache, read) {
        if added.iter().any(|a| a.name == r.name && a.path == r.path)
            && !out.iter().any(|o| o.name == r.name && o.path == r.path)
        {
            out.push(r);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use jig_types::{EntryKind, RelPath};

    #[derive(Default)]
    struct Blobs(HashMap<Hash, Vec<u8>>);

    impl Blobs {
        fn entry(&mut self, content: &str) -> Entry {
            let hash = Hash::of(content.as_bytes());
            self.0.insert(hash, content.as_bytes().to_vec());
            Entry {
                kind: EntryKind::File { executable: false },
                hash,
                size: content.len() as u64,
                mode: None,
            }
        }

        /// A draft over `base`: each file it writes, with its content.
        fn draft(&mut self, base: &[(&str, &str)], writes: &[(&str, &str)]) -> Vec<Change> {
            writes
                .iter()
                .map(|(path, content)| {
                    let to = self.entry(content);
                    let op = match base.iter().find(|(p, _)| p == path) {
                        Some((_, old)) => ChangeOp::Modify {
                            from: self.entry(old),
                            to,
                        },
                        None => ChangeOp::Add(to),
                    };
                    Change {
                        path: RelPath::new(path).unwrap(),
                        op,
                    }
                })
                .collect()
        }

        /// The names told to the first draft about the second.
        fn told(
            &mut self,
            base: &[(&str, &str)],
            one: &[(&str, &str)],
            two: &[(&str, &str)],
        ) -> Vec<String> {
            let (one, two) = (self.draft(base, one), self.draft(base, two));
            let cache = NameCache::default();
            let mut read = |h: &Hash| self.0.get(h).cloned();
            let mine = added_names(&one, &cache, &mut read);
            let theirs = added_names(&two, &cache, &mut read);
            added_by_both(&mine, &theirs, &cache, &mut read)
                .into_iter()
                .map(|a| a.name.clone())
                .collect()
        }
    }

    const BASE: &str = "package authz\n\ntype Authorizer struct{}\n\nfunc (a *Authorizer) One() {}\n\nfunc (a *Authorizer) Two() {}\n";
    const METHOD: &str = "\nfunc (a *Authorizer) Adelantar() {}\n";

    fn told(base: &[(&str, &str)], one: &[(&str, &str)], two: &[(&str, &str)]) -> Vec<String> {
        Blobs::default().told(base, one, two)
    }

    #[test]
    fn the_same_method_in_one_file_at_two_places() {
        let base = [("internal/authz/juntar.go", BASE)];
        let end = format!("{BASE}{METHOD}");
        let middle = BASE.replace(
            "func (a *Authorizer) One",
            "func (a *Authorizer) Adelantar() {}\n\nfunc (a *Authorizer) One",
        );
        assert_eq!(
            told(
                &base,
                &[("internal/authz/juntar.go", &end)],
                &[("internal/authz/juntar.go", &middle)]
            ),
            ["Authorizer.Adelantar"]
        );
    }

    #[test]
    fn the_same_method_in_two_files_of_a_package() {
        let one = format!("package authz\n{METHOD}");
        assert_eq!(
            told(&[], &[("a/x.go", &one)], &[("a/y.go", &one)]),
            ["Authorizer.Adelantar"]
        );
    }

    #[test]
    fn what_the_join_holds_once_is_silent() {
        let base = [("a/x.go", BASE)];
        let end = format!("{BASE}{METHOD}");
        // The same file in both.
        assert_eq!(
            told(&base, &[("a/x.go", &end)], &[("a/x.go", &end)]),
            [""; 0]
        );
        // The same new function at the same place, each with an edit of its own elsewhere.
        let one = end.replace("One() {}", "One() { _ = 1 }");
        assert_eq!(
            told(&base, &[("a/x.go", &one)], &[("a/x.go", &end)]),
            [""; 0]
        );
        // Both moved it to the same file.
        let moved = ("a/z.go", "package authz\n\nfunc (a *Authorizer) One() {}\n");
        let base = [("a/x.go", BASE), ("a/z.go", "package authz\n")];
        let cut = BASE.replace("func (a *Authorizer) One() {}\n\n", "");
        assert_eq!(
            told(
                &base,
                &[("a/x.go", &cut), moved],
                &[("a/x.go", &cut), moved]
            ),
            [""; 0]
        );
    }

    #[test]
    fn what_never_builds_together_is_silent() {
        for (path, one, two) in [
            // Another receiver.
            (
                "a/y.go",
                "package a\nfunc (x *X) Go() {}\n",
                "package a\nfunc (y *Y) Go() {}\n",
            ),
            // The external test package.
            (
                "a/y_test.go",
                "package a\nfunc Go() {}\n",
                "package a_test\nfunc Go() {}\n",
            ),
            // Build tags that exclude each other.
            (
                "a/y.go",
                "//go:build unix\n\npackage a\nfunc Go() {}\n",
                "//go:build !unix\n\npackage a\nfunc Go() {}\n",
            ),
            (
                "a/y.go",
                "package a\nfunc init() {}\n",
                "package a\nfunc init() {}\n",
            ),
            (
                "b/y.go",
                "package a\nfunc Go() {}\n",
                "package a\nfunc Go() {}\n",
            ),
            (
                "a/y.go",
                "// Code generated by x. DO NOT EDIT.\npackage a\nfunc Go() {}\n",
                "package a\nfunc Go() {}\n",
            ),
        ] {
            assert_eq!(
                told(&[], &[("a/x.go", one)], &[(path, two)]),
                [""; 0],
                "{two}"
            );
        }
    }

    #[test]
    fn a_name_the_file_had_is_not_added() {
        let base = [("a/x.go", BASE)];
        let edited = BASE.replace("One() {}", "One() { _ = 1 }");
        let more = format!("{BASE}{METHOD}");
        assert_eq!(
            told(&base, &[("a/x.go", &edited)], &[("a/x.go", &more)]),
            [""; 0]
        );
    }

    #[test]
    fn rust_methods_of_one_block_and_not_of_two_modules() {
        let base = [(
            "src/lib.rs",
            "struct S;\nimpl S {\n    fn a(&self) {}\n\n    fn b(&self) {}\n}\n",
        )];
        let one = base[0]
            .1
            .replace("    fn a", "    fn go(&self) {}\n\n    fn a");
        let two = base[0].1.replace(
            "    fn b(&self) {}\n",
            "    fn b(&self) {}\n\n    fn go(&self) {}\n",
        );
        assert_eq!(
            told(&base, &[("src/lib.rs", &one)], &[("src/lib.rs", &two)]),
            ["S::go"]
        );
        for (path, other) in [
            ("src/other.rs", "impl S {\n    fn go(&self) {}\n}\n"),
            ("src/lib.rs", "mod m {\n    fn go() {}\n}\n"),
            (
                "src/lib.rs",
                "#[cfg(unix)]\nimpl S {\n    fn go(&self) {}\n}\n",
            ),
        ] {
            assert_eq!(
                told(&base, &[("src/lib.rs", &one)], &[(path, other)]),
                [""; 0],
                "{other}"
            );
        }
        // Two edits that clash and add nothing: what the file had is not a new name.
        let body = |b: &str| base[0].1.replace("fn b(&self) {}", b);
        let (left, right) = (body("fn b(&self) { 1 }"), body("fn b(&self) { 2 }"));
        assert_eq!(
            told(&base, &[("src/lib.rs", &left)], &[("src/lib.rs", &right)]),
            [""; 0]
        );
    }

    #[test]
    fn a_name_one_draft_declares_twice_by_itself() {
        let cache = NameCache::default();
        for (name, path, base, more) in [
            ("Authorizer.Adelantar", "a/x.go", BASE, METHOD),
            ("go", "src/lib.rs", "fn a() {}\n", "fn go() {}\n"),
        ] {
            let had = format!("{base}{more}");
            let twice = format!("{had}{more}");
            // Two new copies, and one more of a name the file already had.
            for base in [base, had.as_str()] {
                let mut blobs = Blobs::default();
                let draft = blobs.draft(&[(path, base)], &[(path, &twice)]);
                let mut after = Manifest::new();
                after.insert(RelPath::new(path).unwrap(), blobs.entry(&twice));
                let found =
                    declared_twice(&draft, &after, &cache, &mut |h| blobs.0.get(h).cloned());
                let names: Vec<&str> = found.iter().map(|r| r.name.as_str()).collect();
                assert_eq!(names, [name]);
            }
        }
    }
}

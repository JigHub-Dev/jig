use std::collections::HashMap;

use super::*;

struct Tree {
    blobs: HashMap<Hash, Vec<u8>>,
    after: Manifest,
    changes: Vec<Change>,
}

fn entry(content: &str) -> Entry {
    Entry {
        kind: EntryKind::File { executable: false },
        hash: Hash::of(content.as_bytes()),
        size: content.len() as u64,
        mode: None,
    }
}

impl Tree {
    /// `there` is already in the trunk; `added` is what the change brings.
    fn new(there: &[(&str, &str)], added: &[(&str, &str)]) -> Tree {
        let mut tree = Tree {
            blobs: HashMap::new(),
            after: Manifest::new(),
            changes: Vec::new(),
        };
        for (path, content) in there.iter().chain(added) {
            tree.put(path, content);
        }
        for (path, content) in added {
            let to = entry(content);
            let op = match there.iter().find(|(p, _)| p == path) {
                Some((_, old)) => ChangeOp::Modify {
                    from: entry(old),
                    to,
                },
                None => ChangeOp::Add(to),
            };
            tree.changes.push(Change {
                path: RelPath::new(path).unwrap(),
                op,
            });
        }
        tree
    }

    fn put(&mut self, path: &str, content: &str) {
        let e = entry(content);
        self.blobs.insert(e.hash, content.as_bytes().to_vec());
        self.after.insert(RelPath::new(path).unwrap(), e);
    }

    fn run(&self) -> (Vec<Repeated>, usize) {
        self.run_with(&NameCache::default())
    }

    fn run_with(&self, cache: &NameCache) -> (Vec<Repeated>, usize) {
        let mut reads = 0;
        let found = repeated_go_names(&self.changes, &self.after, cache, &mut |h| {
            reads += 1;
            self.blobs.get(h).cloned()
        });
        (found, reads)
    }
}

/// The names told when `b` is added next to `a`.
fn told(a: (&str, &str), b: (&str, &str)) -> Vec<String> {
    let (found, _) = Tree::new(&[a], &[b]).run();
    found.into_iter().map(|r| r.name).collect()
}

fn clash(a: &str, b: &str) -> Vec<String> {
    told(("p/a.go", a), ("p/b.go", b))
}

fn names(src: &str) -> Vec<String> {
    parse(src).names.into_iter().map(|(n, _)| n).collect()
}

#[test]
fn every_kind_of_declaration_is_read() {
    let src = r#"// Package p.
package p

import (
	"fmt"
)

const One = 1
const (
	Two, Three = 2, 3
	Four       = iota
	Five
)
var (
	table = map[string]struct{ a, b int }{
		"x": {1, 2},
	}
	_ = fmt.Sprint
)
var later []func() error
type Row struct {
	Name string
}
type (
	ID    int
	Other = Row
	List[T any] []T
)

func Plain(a int) (b int, err error) {
	var inside = `type Hidden int
func Nope() {}`
	type local struct{}
	return len(inside), nil // func Comment()
}
/* func Block() {} */
func (r *Row) Method() {}
func (l List[T]) Len() int { return 0 }
func Generic[T comparable](x T) T { return x }
func init() {}
func _() {}
func (Row) _() {}
"#;
    assert_eq!(
        names(src),
        [
            "One",
            "Two",
            "Three",
            "Four",
            "Five",
            "table",
            "later",
            "Row",
            "ID",
            "Other",
            "List",
            "Plain",
            "Row.Method",
            "List.Len",
            "Generic"
        ]
    );
    assert_eq!(parse(src).package, "p");
}

#[test]
fn a_name_in_another_file_of_the_package_is_told_with_both_places() {
    let t = Tree::new(
        &[("p/a.go", "package p\n\ntype LimitRow struct{}\n")],
        &[("p/b.go", "package p\n\n\nfunc LimitRow() {}\n")],
    );
    assert_eq!(
        t.run().0,
        [Repeated {
            name: "LimitRow".into(),
            path: "p/b.go".into(),
            line: 4,
            other_path: "p/a.go".into(),
            other_line: 3,
            tests_only: false,
        }]
    );
}

#[test]
fn what_does_not_clash_is_not_told() {
    let a = "package p\nfunc (A) Run() {}\nfunc init() {}\nvar _ = 1\n";
    assert!(
        clash(
            a,
            "package p\nfunc (B) Run() {}\nfunc Run() {}\nfunc init() {}\nvar _ = 2\n"
        )
        .is_empty()
    );
    assert_eq!(clash(a, "package p\nfunc (a *A) Run() {}\n"), ["A.Run"]);
    let f = "package p\nfunc F() {}\n";
    // Another package of the directory, another directory, a fixture.
    assert!(
        told(
            ("p/a.go", f),
            ("p/a_test.go", "package p_test\nfunc F() {}\n")
        )
        .is_empty()
    );
    assert!(told(("p/a.go", f), ("p/q/b.go", f)).is_empty());
    assert!(told(("p/a.go", f), ("p-q/b.go", f)).is_empty());
    assert!(told(("p/testdata/a.go", f), ("p/testdata/b.go", f)).is_empty());
    assert!(told(("p/_a.go", f), ("p/b.go", f)).is_empty());
    // A test file of the same package clashes under `go test`.
    let t = Tree::new(&[("p/a.go", f)], &[("p/a_test.go", f)]);
    assert!(t.run().0[0].tests_only);
    // At the root of the tree.
    assert_eq!(told(("a.go", f), ("b.go", f)), ["F"]);
}

#[test]
fn files_that_never_build_together_are_not_told() {
    let f = "package p\nfunc F() {}\n";
    let tagged = |tag: &str| format!("//go:build {tag}\n\npackage p\nfunc F() {{}}\n");
    let pair = |a: &str, b: &str| clash(&tagged(a), &tagged(b));
    for (a, b) in [
        ("linux", "!linux"),
        ("linux", "darwin"),
        ("unix", "windows"),
        ("amd64", "arm64"),
        ("cgo", "!cgo"),
        ("debug", "!debug"),
        ("go1.22", "!go1.21"),
        ("mysql", "postgres"),
        ("ignore", "ignore"),
        ("linux && mysql", "amd64 && postgres"),
    ] {
        assert!(pair(a, b).is_empty(), "{a} / {b}");
    }
    for (a, b) in [
        ("linux", "linux"),
        ("linux", "unix"),
        ("linux", "amd64"),
        ("android", "linux"),
        ("!mysql", "!postgres"),
        ("integration", "integration && linux"),
        ("go1.21", "go1.22"),
    ] {
        assert_eq!(pair(a, b), ["F"], "{a} / {b}");
    }
    // The name of the file.
    assert!(told(("p/x_linux.go", f), ("p/x_windows.go", f)).is_empty());
    assert!(told(("p/x_amd64.go", f), ("p/x_linux_arm64_test.go", f)).is_empty());
    assert!(clash(&tagged("!linux"), f) == ["F"]);
    assert!(told(("p/a.go", &tagged("!linux")), ("p/b_linux.go", f)).is_empty());
    assert_eq!(told(("p/a.go", f), ("p/x_linux.go", f)), ["F"]);
    assert_eq!(told(("p/linux.go", f), ("p/windows.go", f)), ["F"]);
    // What cannot be read says nothing.
    assert!(clash(f, "// +build linux\n\npackage p\nfunc F() {}\n").is_empty());
    assert!(clash(f, "//go:build linux &&\n\npackage p\nfunc F() {}\n").is_empty());
}

#[test]
fn only_what_the_change_declares_is_told() {
    // The trunk already had it twice: editing a body does not repeat it.
    let old = "package p\nfunc F() {}\n";
    let t = Tree::new(
        &[("p/a.go", old), ("p/b.go", old)],
        &[("p/b.go", "package p\nfunc F() { println() }\n")],
    );
    assert_eq!(t.run(), (vec![], 2));
    // Moving it to another file is not repeating it.
    let mut t = Tree::new(&[], &[("p/b.go", old)]);
    t.changes.push(Change {
        path: RelPath::new("p/a.go").unwrap(),
        op: ChangeOp::Delete(entry(old)),
    });
    assert!(t.run().0.is_empty());
    // Twice in one file, as a merge of two copies leaves it.
    let t = Tree::new(&[], &[("p/a.go", "package p\nfunc F() {}\nfunc F() {}\n")]);
    let found = t.run().0;
    assert_eq!((found[0].line, found[0].other_line), (2, 3));
}

/// The cost: a change that declares nothing new reads its own two versions and nothing else.
#[test]
fn a_change_of_bodies_does_not_read_the_package() {
    let files: Vec<(String, String)> = (0..200)
        .map(|i| {
            (
                format!("p/f{i:03}.go"),
                format!("package p\nfunc F{i}() {{}}\n"),
            )
        })
        .collect();
    let there: Vec<(&str, &str)> = files
        .iter()
        .map(|(p, c)| (p.as_str(), c.as_str()))
        .collect();
    let t = Tree::new(
        &there,
        &[("p/f000.go", "package p\nfunc F0() { println() }\n")],
    );
    assert_eq!(t.run().1, 2);
    // A new name reads the package once, and the next one only what is new.
    let cache = NameCache::default();
    let t = Tree::new(&there, &[("p/new.go", "package p\nfunc Fresh() {}\n")]);
    assert_eq!(t.run_with(&cache).1, 201);
    assert_eq!(t.run_with(&cache).1, 0);
    let t = Tree::new(&there, &[("p/other.go", "package p\nfunc Other() {}\n")]);
    assert_eq!(t.run_with(&cache).1, 1);
    assert!(cache.bytes() > 0 && cache.bytes() <= CACHE_BYTES);
    cache.clear();
    assert_eq!(cache.bytes(), 0);
    let t = Tree::new(&there, &[("p/notes.md", "func F0")]);
    assert_eq!(t.run().1, 0);
}

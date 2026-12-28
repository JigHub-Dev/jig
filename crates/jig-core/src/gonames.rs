//! Go names declared twice in one package, which no line merge sees: two agents add `LimitRow` in
//! two files and the package no longer compiles.
//!
//! Only what certainly clashes is said. One package is one directory and one `package` clause, so
//! `x_test` is apart. A method is named with its receiver; `init` and `_` do not count. A `_test.go`
//! file of the package does count: `go build` passes, `go test` and `go vet` do not.
//!
//! Build constraints (`//go:build` and the `_GOOS` / `_GOARCH` suffixes) must let both files into one
//! build: with no tag of the project's own set, or because one condition contains the other. Two
//! unrelated tags of the project (`mysql`, `postgres`) may be meant as alternatives: nothing is said.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex, PoisonError};

use jig_types::{Change, ChangeOp, Entry, EntryKind, Hash, Manifest, RelPath};

/// Files bigger than this are not looked at.
const MAX_BYTES: u64 = 4 * 1024 * 1024;
/// The most repeated names one `land` is told.
pub const MAX_REPEATED: usize = 10;
/// The most tags of its own two conditions may mention before nothing is said.
const MAX_TAGS: usize = 8;

/// A name declared twice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repeated {
    /// `Name`, or `Type.Name` for a method.
    pub name: String,
    /// Where the change declares it.
    pub path: String,
    /// Line there, 1-based.
    pub line: u32,
    /// The other declaration.
    pub other_path: String,
    /// Line of the other one.
    pub other_line: u32,
    /// One of the two is a `_test.go` file: only `go test` fails.
    pub tests_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Tok<'a> {
    Ident(&'a str),
    Punct(u8),
    /// A literal or an operator that nothing here reads.
    Other,
    /// `;`, written or inserted at the end of a line.
    Semi,
}

/// The tokens of a Go file with their lines, with the semicolons the language inserts.
fn tokens(src: &str) -> Vec<(Tok<'_>, u32)> {
    let b = src.as_bytes();
    let mut out: Vec<(Tok<'_>, u32)> = Vec::new();
    let (mut i, mut line) = (0, 1u32);
    // Whether a newline here ends the statement.
    let mut ends = false;
    let ident = |c: u8| c == b'_' || c.is_ascii_alphanumeric() || c >= 0x80;
    while i < b.len() {
        let c = b[i];
        let next = b.get(i + 1).copied();
        if c == b'\n' {
            if ends {
                out.push((Tok::Semi, line));
                ends = false;
            }
            line += 1;
            i += 1;
        } else if c.is_ascii_whitespace() {
            i += 1;
        } else if c == b'/' && next == Some(b'/') {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
        } else if c == b'/' && next == Some(b'*') {
            i += 2;
            let mut broke = false;
            while i < b.len() && !(b[i] == b'*' && b.get(i + 1) == Some(&b'/')) {
                if b[i] == b'\n' {
                    broke = true;
                    line += 1;
                }
                i += 1;
            }
            i += 2;
            if broke && ends {
                out.push((Tok::Semi, line));
                ends = false;
            }
        } else if matches!(c, b'"' | b'\'' | b'`') {
            i += 1;
            while i < b.len() && b[i] != c && (c == b'`' || b[i] != b'\n') {
                if b[i] == b'\n' {
                    line += 1;
                }
                i += if b[i] == b'\\' && c != b'`' { 2 } else { 1 };
            }
            i += 1;
            out.push((Tok::Other, line));
            ends = true;
        } else if ident(c) {
            let from = i;
            while i < b.len() && ident(b[i]) {
                i += 1;
            }
            let word = &src[from..i];
            out.push((Tok::Ident(word), line));
            ends = !matches!(
                word,
                "case"
                    | "chan"
                    | "const"
                    | "default"
                    | "defer"
                    | "else"
                    | "for"
                    | "func"
                    | "go"
                    | "goto"
                    | "if"
                    | "import"
                    | "interface"
                    | "map"
                    | "package"
                    | "range"
                    | "select"
                    | "struct"
                    | "switch"
                    | "type"
                    | "var"
            );
        } else if c == b';' {
            out.push((Tok::Semi, line));
            ends = false;
            i += 1;
        } else if (c == b'+' && next == Some(b'+')) || (c == b'-' && next == Some(b'-')) {
            out.push((Tok::Other, line));
            ends = true;
            i += 2;
        } else {
            out.push((Tok::Punct(c), line));
            ends = matches!(c, b')' | b']' | b'}');
            i += 1;
        }
    }
    if ends {
        out.push((Tok::Semi, line));
    }
    out
}

/// What a Go file declares at package level.
#[derive(Debug, Default)]
pub(crate) struct GoFile {
    pub(crate) package: String,
    /// Name (with the receiver for a method) and line.
    pub(crate) names: Vec<(String, u32)>,
}

fn opens(t: &Tok<'_>) -> bool {
    matches!(t, Tok::Punct(b'(' | b'[' | b'{'))
}

fn closes(t: &Tok<'_>) -> bool {
    matches!(t, Tok::Punct(b')' | b']' | b'}'))
}

/// The index of the `;` (or unmatched closer) that ends what starts at `i`.
fn end_of_statement(t: &[(Tok<'_>, u32)], mut i: usize) -> usize {
    let mut depth = 0usize;
    while let Some((tok, _)) = t.get(i) {
        if opens(tok) {
            depth += 1;
        } else if closes(tok) {
            if depth == 0 {
                break;
            }
            depth -= 1;
        } else if depth == 0 && *tok == Tok::Semi {
            break;
        }
        i += 1;
    }
    i
}

fn parse(src: &str) -> GoFile {
    let t = tokens(src);
    let mut file = GoFile::default();
    let add = |file: &mut GoFile, name: &str, line: u32| {
        if name != "_" {
            file.names.push((name.to_string(), line));
        }
    };
    let ident = |i: usize| match t.get(i) {
        Some((Tok::Ident(w), line)) => Some((*w, *line)),
        _ => None,
    };
    let punct = |i: usize, c: u8| matches!(t.get(i), Some((Tok::Punct(p), _)) if *p == c);
    let mut i = 0;
    while i < t.len() {
        match ident(i).map(|(w, _)| w) {
            Some("package") => {
                if let Some((name, _)) = ident(i + 1) {
                    file.package = name.to_string();
                }
            }
            Some("func") => {
                let mut at = i + 1;
                let mut receiver = None;
                if punct(at, b'(') {
                    // The receiver's type is the last word before its type parameters.
                    let (mut depth, mut generics) = (0usize, false);
                    while let Some((tok, _)) = t.get(at) {
                        match tok {
                            Tok::Punct(b'[') => generics = true,
                            Tok::Ident(w) if !generics => receiver = Some(*w),
                            _ => {}
                        }
                        if opens(tok) {
                            depth += 1;
                        } else if closes(tok) {
                            depth -= 1;
                        }
                        at += 1;
                        if depth == 0 {
                            break;
                        }
                    }
                }
                if let Some((name, line)) = ident(at) {
                    match receiver {
                        Some(r) if name != "_" => add(&mut file, &format!("{r}.{name}"), line),
                        Some(_) => {}
                        None if name != "init" => add(&mut file, name, line),
                        None => {}
                    }
                }
            }
            Some(word @ ("type" | "var" | "const")) => {
                let group = punct(i + 1, b'(');
                let mut at = if group { i + 2 } else { i + 1 };
                while let Some((mut name, mut line)) = ident(at) {
                    let mut after = at;
                    loop {
                        add(&mut file, name, line);
                        if word == "type" || !punct(after + 1, b',') {
                            break;
                        }
                        let Some(more) = ident(after + 2) else {
                            break;
                        };
                        (name, line) = more;
                        after += 2;
                    }
                    let end = end_of_statement(&t, at);
                    if !group {
                        break;
                    }
                    at = end + 1;
                }
                if group {
                    i = end_of_statement(&t, i + 1);
                }
            }
            _ => {}
        }
        i = end_of_statement(&t, i);
        // A stray closer of a broken file must not stop the walk.
        i += 1;
    }
    file
}

/// A build constraint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Cond {
    Always,
    Tag(String),
    Not(Box<Cond>),
    And(Box<Cond>, Box<Cond>),
    Or(Box<Cond>, Box<Cond>),
}

const OSES: [&str; 17] = [
    "aix",
    "android",
    "darwin",
    "dragonfly",
    "freebsd",
    "illumos",
    "ios",
    "js",
    "linux",
    "netbsd",
    "openbsd",
    "plan9",
    "solaris",
    "wasip1",
    "windows",
    "hurd",
    "zos",
];
const ARCHES: [&str; 14] = [
    "386", "amd64", "arm", "arm64", "loong64", "mips", "mips64", "mips64le", "mipsle", "ppc64",
    "ppc64le", "riscv64", "s390x", "wasm",
];

fn go_version(tag: &str) -> Option<u32> {
    tag.strip_prefix("go1.")?.parse().ok()
}

fn own_tag(tag: &str) -> bool {
    !(OSES.contains(&tag)
        || ARCHES.contains(&tag)
        || matches!(tag, "unix" | "cgo" | "gc" | "gccgo" | "ignore")
        || go_version(tag).is_some())
}

/// The expression of a `//go:build` line; `None` when it cannot be read.
fn expression(text: &str) -> Option<Cond> {
    fn or(s: &mut &str) -> Option<Cond> {
        let mut left = and(s)?;
        while let Some(rest) = s.trim_start().strip_prefix("||") {
            *s = rest;
            left = Cond::Or(Box::new(left), Box::new(and(s)?));
        }
        Some(left)
    }
    fn and(s: &mut &str) -> Option<Cond> {
        let mut left = unary(s)?;
        while let Some(rest) = s.trim_start().strip_prefix("&&") {
            *s = rest;
            left = Cond::And(Box::new(left), Box::new(unary(s)?));
        }
        Some(left)
    }
    fn unary(s: &mut &str) -> Option<Cond> {
        *s = s.trim_start();
        if let Some(rest) = s.strip_prefix('!') {
            *s = rest;
            return Some(Cond::Not(Box::new(unary(s)?)));
        }
        if let Some(rest) = s.strip_prefix('(') {
            *s = rest;
            let inner = or(s)?;
            *s = s.trim_start().strip_prefix(')')?;
            return Some(inner);
        }
        let end = s
            .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '.'))
            .unwrap_or(s.len());
        let (tag, rest) = s.split_at(end);
        *s = rest;
        (!tag.is_empty()).then(|| Cond::Tag(tag.to_string()))
    }
    let mut rest = text;
    let found = or(&mut rest)?;
    rest.trim().is_empty().then_some(found)
}

/// The condition the header of a file puts on it; `None` when it cannot be told.
fn header(src: &str) -> Option<Cond> {
    let mut header = Cond::Always;
    let mut legacy = false;
    let mut comment = false;
    for line in src.lines() {
        let line = line.trim();
        if comment {
            comment = !line.contains("*/");
        } else if let Some(expr) = line.strip_prefix("//go:build ") {
            header = expression(expr.split("//").next()?)?;
            legacy = false;
            break;
        } else if line.starts_with("// +build ") {
            legacy = true;
        } else if line.starts_with("/*") {
            comment = !line.contains("*/");
        } else if !(line.is_empty() || line.starts_with("//")) {
            break;
        }
    }
    (!legacy).then_some(header)
}

/// The header condition with the one the name of the file adds (`_linux`, `_arm64`).
fn constraint(file_name: &str, header: Cond) -> Option<Cond> {
    let stem = file_name.strip_suffix(".go")?;
    let stem = stem.strip_suffix("_test").unwrap_or(stem);
    // `linux.go` has no constraint: only what follows the first `_` counts.
    let parts: Vec<&str> = stem.split('_').skip(1).collect();
    let n = parts.len();
    let tags: &[&str] = match parts.as_slice() {
        [.., os, arch] if OSES.contains(os) && ARCHES.contains(arch) => &parts[n - 2..],
        [.., last] if OSES.contains(last) || ARCHES.contains(last) => &parts[n - 1..],
        _ => &[],
    };
    Some(tags.iter().fold(header, |c, t| {
        Cond::And(Box::new(c), Box::new(Cond::Tag((*t).to_string())))
    }))
}

fn mentioned(c: &Cond, out: &mut BTreeSet<String>) {
    match c {
        Cond::Always => {}
        Cond::Tag(t) => {
            out.insert(t.clone());
        }
        Cond::Not(a) => mentioned(a, out),
        Cond::And(a, b) | Cond::Or(a, b) => {
            mentioned(a, out);
            mentioned(b, out);
        }
    }
}

fn holds(c: &Cond, set: &dyn Fn(&str) -> bool) -> bool {
    match c {
        Cond::Always => true,
        Cond::Tag(t) => set(t),
        Cond::Not(a) => !holds(a, set),
        Cond::And(a, b) => holds(a, set) && holds(b, set),
        Cond::Or(a, b) => holds(a, set) || holds(b, set),
    }
}

/// Whether two files certainly meet in one build.
pub(crate) fn meet(a: &Cond, b: &Cond) -> bool {
    if *a == Cond::Always && *b == Cond::Always {
        return true;
    }
    let mut tags = BTreeSet::new();
    mentioned(a, &mut tags);
    mentioned(b, &mut tags);
    let own: Vec<&String> = tags.iter().filter(|t| own_tag(t)).collect();
    if own.len() > MAX_TAGS {
        return false;
    }
    let pick = |all: &[&'static str], others: &[&'static str]| -> Vec<&'static str> {
        let mut v: Vec<&'static str> = all.iter().copied().filter(|t| tags.contains(*t)).collect();
        v.extend_from_slice(others);
        v
    };
    // A system nobody mentions, of each family.
    let oses = pick(&OSES, &["linux", "windows", "other-unix", "other"]);
    let arches = pick(&ARCHES, &["other"]);
    let mut versions: Vec<u32> = tags.iter().filter_map(|t| go_version(t)).collect();
    versions.push(0);
    let (mut both, mut both_by_default, mut only_a, mut only_b) = (false, false, false, false);
    for os in &oses {
        for arch in &arches {
            for &version in &versions {
                for bits in 0..(1u32 << (own.len() + 1)) {
                    let set = |t: &str| -> bool {
                        if let Some(v) = go_version(t) {
                            return version >= v;
                        }
                        if let Some(i) = own.iter().position(|o| *o == t) {
                            return bits & (2 << i) != 0;
                        }
                        match t {
                            "cgo" => bits & 1 != 0,
                            "gc" => true,
                            "gccgo" | "ignore" => false,
                            "unix" => {
                                !matches!(*os, "windows" | "plan9" | "js" | "wasip1" | "other")
                            }
                            "linux" => matches!(*os, "linux" | "android"),
                            "darwin" => matches!(*os, "darwin" | "ios"),
                            "solaris" => matches!(*os, "solaris" | "illumos"),
                            _ => t == *os || t == *arch,
                        }
                    };
                    let (x, y) = (holds(a, &set), holds(b, &set));
                    both |= x && y;
                    both_by_default |= x && y && bits >> 1 == 0;
                    only_a |= x && !y;
                    only_b |= y && !x;
                }
            }
        }
    }
    both && (both_by_default || !only_a || !only_b)
}

/// The directory (with its final `/`, empty at the root) and the name of a Go file the build reads.
pub(crate) fn go_path(path: &str) -> Option<(&str, &str)> {
    let at = path.rfind('/').map_or(0, |i| i + 1);
    let (dir, name) = path.split_at(at);
    let skipped = |p: &str| p.starts_with(['_', '.']) || p == "testdata" || p == "vendor";
    (name.ends_with(".go")
        && !name.starts_with(['_', '.'])
        && !dir.split('/').any(|p| !p.is_empty() && skipped(p)))
    .then_some((dir, name))
}

/// What the content of a Go file says, whatever its name.
pub(crate) struct Parsed {
    header: Option<Cond>,
    pub(crate) file: GoFile,
    /// The head of the file says a program wrote it.
    pub(crate) generated: bool,
}

impl Parsed {
    fn of(bytes: &[u8], syntax: Syntax) -> Parsed {
        let src = String::from_utf8_lossy(bytes);
        let (header, file) = match syntax {
            Syntax::Go => (header(&src), parse(&src)),
            Syntax::Rust => {
                let names = crate::rsnames::declarations(&src);
                let file = GoFile {
                    package: String::new(),
                    names,
                };
                (Some(Cond::Always), file)
            }
        };
        Parsed {
            header,
            file,
            generated: crate::looks_generated(bytes),
        }
    }

    /// About what it takes in memory.
    fn weight(&self) -> usize {
        let names = self.file.names.iter().map(|(n, _)| n.len() + 32);
        160 + self.file.package.len() + names.sum::<usize>()
    }
}

/// What was read of files that did not change, by content: the next `land` of a package reads only
/// what is new. Never over its cap: reaching it empties it.
#[derive(Default)]
pub struct NameCache {
    held: Mutex<Held>,
}

/// What was parsed, and the bytes it takes.
type Held = (HashMap<(Hash, Syntax), Arc<Parsed>>, usize);

/// The parser a file is read with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Syntax {
    Go,
    Rust,
}

/// The most a [`NameCache`] holds, in bytes (about four thousand files take one).
pub const CACHE_BYTES: usize = 4 * 1024 * 1024;

impl NameCache {
    /// Gives back what it holds.
    pub fn clear(&self) {
        *self.held.lock().unwrap_or_else(PoisonError::into_inner) = Default::default();
    }

    /// The bytes it holds.
    pub fn bytes(&self) -> usize {
        self.held.lock().unwrap_or_else(PoisonError::into_inner).1
    }

    pub(crate) fn get(
        &self,
        hash: &Hash,
        syntax: Syntax,
        read: &mut dyn FnMut(&Hash) -> Option<Vec<u8>>,
    ) -> Option<Arc<Parsed>> {
        let key = (*hash, syntax);
        let held = |c: &Self| {
            let c = c.held.lock().unwrap_or_else(PoisonError::into_inner);
            c.0.get(&key).cloned()
        };
        if let Some(found) = held(self) {
            return Some(found);
        }
        let parsed = Arc::new(Parsed::of(&read(hash)?, syntax));
        let mut c = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        let weight = parsed.weight();
        if c.1 + weight > CACHE_BYTES {
            *c = Default::default();
        }
        if c.0.insert(key, parsed.clone()).is_none() {
            c.1 += weight;
        }
        Some(parsed)
    }
}

/// One Go file of the package being looked at.
struct Seen<'a> {
    path: &'a str,
    cond: Option<Cond>,
    parsed: Arc<Parsed>,
}

impl<'a> Seen<'a> {
    fn new(path: &'a str, name: &str, parsed: Arc<Parsed>) -> Seen<'a> {
        let cond = parsed.header.clone().and_then(|h| constraint(name, h));
        Seen { path, cond, parsed }
    }
}

pub(crate) fn readable(e: &Entry) -> bool {
    matches!(e.kind, EntryKind::File { .. }) && e.size <= MAX_BYTES
}

/// (package, name) by the changed file that brings it, by directory.
type Brought<'a> = BTreeMap<&'a str, BTreeMap<&'a str, BTreeSet<(String, String)>>>;

/// What one change to a Go file declares that the file did not.
pub(crate) struct BroughtBy<'a> {
    pub(crate) dir: &'a str,
    /// (package, name).
    pub(crate) names: BTreeSet<(String, String)>,
    /// The condition on the file as it is now; `None` when it cannot be told.
    pub(crate) cond: Option<Cond>,
    pub(crate) now: Arc<Parsed>,
}

/// `None` when the change brings no name, or is not of a Go file the build reads.
pub(crate) fn brought<'a>(
    change: &'a Change,
    cache: &NameCache,
    read: &mut dyn FnMut(&Hash) -> Option<Vec<u8>>,
) -> Option<BroughtBy<'a>> {
    let (from, to) = match &change.op {
        ChangeOp::Add(e) => (None, e),
        ChangeOp::Modify { from, to } => (Some(from), to),
        ChangeOp::Delete(_) => return None,
    };
    let (dir, name) = go_path(change.path.as_str())?;
    if !readable(to) || from.is_some_and(|f| f.hash == to.hash) {
        return None;
    }
    let path = change.path.as_str();
    let now = Seen::new(path, name, cache.get(&to.hash, Syntax::Go, read)?);
    let before = from
        .filter(|e| readable(e))
        .and_then(|e| cache.get(&e.hash, Syntax::Go, read))
        .map(|b| Seen::new(path, name, b));
    // A file that changed package or condition brings all its names anew.
    let before =
        before.filter(|b| b.parsed.file.package == now.parsed.file.package && b.cond == now.cond);
    let had: BTreeSet<&str> = before
        .iter()
        .flat_map(|b| b.parsed.file.names.iter().map(|(n, _)| n.as_str()))
        .collect();
    let names: BTreeSet<(String, String)> = (now.parsed.file.names.iter())
        .filter(|(n, _)| !had.contains(n.as_str()))
        .map(|(n, _)| (now.parsed.file.package.clone(), n.clone()))
        .collect();
    (!names.is_empty()).then(|| BroughtBy {
        dir,
        names,
        cond: now.cond.clone(),
        now: now.parsed.clone(),
    })
}

/// The names `changes` declare that `after`, the tree they end in, declares again in the same
/// package. `read` gives the content of a file; the other files of a directory are only asked for
/// when a change declares something its file did not, so editing bodies costs the changed files,
/// and only for what `cache` does not hold.
pub fn repeated_go_names(
    changes: &[Change],
    after: &Manifest,
    cache: &NameCache,
    read: &mut dyn FnMut(&Hash) -> Option<Vec<u8>>,
) -> Vec<Repeated> {
    let mut new = Brought::new();
    for change in changes {
        let Some(found) = brought(change, cache, read) else {
            continue;
        };
        new.entry(found.dir)
            .or_default()
            .insert(change.path.as_str(), found.names);
    }
    let mut out = Vec::new();
    for (dir, by_path) in new {
        let start = RelPath::new(dir.trim_end_matches('/')).ok();
        let files = match &start {
            Some(start) => after.entries.range::<RelPath, _>(start..),
            None => after.entries.range::<RelPath, _>(..),
        };
        let mut seen = Vec::new();
        for (path, entry) in files {
            let path = path.as_str();
            // Names like `dir-x` sort between `dir` and `dir/`.
            if !path.starts_with(dir.trim_end_matches('/')) {
                break;
            }
            let Some((d, name)) = go_path(path) else {
                continue;
            };
            if d != dir || !readable(entry) {
                continue;
            }
            if let Some(parsed) = cache.get(&entry.hash, Syntax::Go, read) {
                seen.push(Seen::new(path, name, parsed));
            }
        }
        let mut told: BTreeSet<&(String, String)> = BTreeSet::new();
        for (path, names) in &by_path {
            let Some(mine) = seen.iter().find(|s| s.path == *path) else {
                continue;
            };
            let Some(cond) = &mine.cond else { continue };
            for key in names {
                let file = &mine.parsed.file;
                if told.contains(key) || file.package != key.0 {
                    continue;
                }
                let Some(line) = line_of(file, &key.1, 0) else {
                    continue;
                };
                // The same file again (a merge of two copies), or another file of the package.
                let other = line_of(file, &key.1, 1)
                    .filter(|_| meet(cond, cond))
                    .map(|l| (mine.path.to_string(), l))
                    .or_else(|| {
                        seen.iter()
                            .filter(|s| s.path != *path && s.parsed.file.package == key.0)
                            .filter(|s| s.cond.as_ref().is_some_and(|c| meet(cond, c)))
                            .find_map(|s| {
                                let line = line_of(&s.parsed.file, &key.1, 0)?;
                                Some((s.path.to_string(), line))
                            })
                    });
                if let Some((other_path, other_line)) = other {
                    told.insert(key);
                    out.push(Repeated {
                        name: key.1.clone(),
                        tests_only: path.ends_with("_test.go") || other_path.ends_with("_test.go"),
                        path: (*path).to_string(),
                        line,
                        other_path,
                        other_line,
                    });
                    if out.len() == MAX_REPEATED {
                        return out;
                    }
                }
            }
        }
    }
    out
}

fn line_of(file: &GoFile, name: &str, nth: usize) -> Option<u32> {
    (file.names.iter())
        .filter(|(n, _)| n == name)
        .nth(nth)
        .map(|(_, l)| *l)
}

#[cfg(test)]
#[path = "gonames_tests.rs"]
mod tests;

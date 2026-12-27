//! Reading a failing test run (contract F7 §3): which tests failed, in which package, and which
//! files and lines the output mentions. Pure text analysis; nothing here runs a command.
//!
//! Every analyzer is best effort: an output it does not understand gives an empty [`Failure`], and
//! the verifier then falls back to the full battery. `go test` (text and `-json`) and `cargo test`
//! are the supported formats; the others are documented best effort.

use jig_types::tr;
use std::collections::BTreeSet;

use regex_automata::meta::Regex;

/// The most failed tests one output may name before the analysis is called incomplete.
pub const MAX_TESTS: usize = 30;
/// The most locations kept per test.
const MAX_LOCATIONS: usize = 12;
/// The longest text kept per test.
const TEXT_BYTES: usize = 2000;
/// The most locations of no test kept.
const MAX_EXTRA: usize = 200;
/// The longest name, package or file kept.
const NAME_CHARS: usize = 300;

/// A name as an output prints it, made fit for one line of a log or a notice: without escape sequences
/// (ANSI) or control characters, and cut.
pub fn clean_name(raw: &str) -> String {
    let mut out = String::new();
    let mut kept = 0;
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            match chars.next() {
                Some('[') => {
                    chars.by_ref().find(|c| ('@'..='~').contains(c));
                }
                Some(']') => {
                    chars.by_ref().find(|c| matches!(c, '\u{7}' | '\u{1b}'));
                    chars.next_if_eq(&'\\');
                }
                _ => {}
            }
            continue;
        }
        if kept == NAME_CHARS {
            break;
        }
        // Line and paragraph separators and the controls that reorder text read as breaks too.
        let breaks = c.is_control()
            || matches!(c, '\u{2028}' | '\u{2029}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
        out.push(if breaks { ' ' } else { c });
        kept += 1;
    }
    out
}

/// A failed test: the package (crate, Go package, spec file) and the name inside it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TestId {
    /// Go import path, crate name, spec file; empty when the format does not say.
    pub package: String,
    /// The test name as the runner prints it.
    pub name: String,
    /// Which target of the package (`--lib`, `--test batch`); empty when it does not apply.
    pub target: String,
}

impl TestId {
    /// The key the history and the panel use: `package::name`, or the name alone.
    pub fn label(&self) -> String {
        if self.package.is_empty() {
            self.name.clone()
        } else {
            format!("{}::{}", self.package, self.name)
        }
    }
}

/// A file and line an output mentions.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Location {
    /// As printed (relative to the package, to the project, or absolute).
    pub file: String,
    /// 1-based.
    pub line: u32,
    /// The package the output said it was in, when it did (it disambiguates a bare file name).
    pub package: String,
}

/// One failed test with what its output says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedTest {
    /// Who.
    pub id: TestId,
    /// Where the output points, most specific first.
    pub locations: Vec<Location>,
    /// The part of the output that belongs to it (cut).
    pub text: String,
}

/// What an output says failed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Failure {
    /// The failed tests, in output order, without repeats.
    pub tests: Vec<FailedTest>,
    /// Files and lines of errors that belong to no test (a compile error).
    pub extra: Vec<Location>,
    /// Packages that failed without naming a test (a build failure, a panic outside a test).
    pub failed_packages: Vec<String>,
    /// More failed tests than [`MAX_TESTS`]: the list is cut and must not be used to narrow a run.
    pub overflow: bool,
}

impl Failure {
    /// Whether the analysis found anything it can name.
    pub fn is_empty(&self) -> bool {
        self.tests.is_empty() && self.failed_packages.is_empty() && self.extra.is_empty()
    }

    /// The labels of the failed tests (and of the packages that failed as a whole).
    pub fn labels(&self) -> Vec<String> {
        let mut out: Vec<String> = self.tests.iter().map(|t| t.id.label()).collect();
        for p in &self.failed_packages {
            let l = format!("{p} [paquete]");
            if !out.contains(&l) {
                out.push(l);
            }
        }
        out
    }

    fn add_test(&mut self, id: TestId) -> usize {
        let id = TestId {
            package: clean_name(&id.package),
            name: clean_name(&id.name),
            target: clean_name(&id.target),
        };
        if let Some(i) = self.tests.iter().position(|t| t.id == id) {
            return i;
        }
        if self.tests.len() >= MAX_TESTS {
            self.overflow = true;
            return self.tests.len() - 1;
        }
        self.tests.push(FailedTest {
            id,
            locations: Vec::new(),
            text: String::new(),
        });
        self.tests.len() - 1
    }

    fn locate(&mut self, test: usize, loc: Location) {
        let t = &mut self.tests[test];
        if t.locations.len() < MAX_LOCATIONS && !t.locations.contains(&loc) {
            t.locations.push(loc);
        }
    }

    fn note(&mut self, test: usize, line: &str) {
        let t = &mut self.tests[test];
        if t.text.len() + line.len() < TEXT_BYTES {
            t.text.push_str(&clean_name(line));
            t.text.push('\n');
        }
    }

    fn add_package(&mut self, package: &str) {
        let package = clean_name(package);
        if package.is_empty() || self.failed_packages.contains(&package) {
        } else if self.failed_packages.len() >= MAX_TESTS {
            self.overflow = true;
        } else {
            self.failed_packages.push(package);
        }
    }
}

/// The analyzer a project chose (`[verify] failure_format`).
#[derive(Debug, Clone)]
pub enum Format {
    /// `go test`, text or `-json`.
    Go,
    /// `cargo test`.
    Cargo,
    /// pytest: the short test summary (`FAILED path::test`).
    Pytest,
    /// Vitest / Jest console reporter.
    Vitest,
    /// Playwright list/line reporter.
    Playwright,
    /// TAP (`not ok`).
    Tap,
    /// JUnit XML.
    Junit,
    /// The project's own pattern, applied to each line (see [`Format::parse`]).
    Pattern(Box<Regex>),
}

impl Format {
    /// Reads a `failure_format` value: a format name, or a pattern with the named groups `test`,
    /// `package`, `file` and `line` (any of them; at least `test` or `file`). A line that matches and
    /// has `test` names a failed test; a `file` (with `line`) is a location of the last test named
    /// before it, or an extra location when none was.
    pub fn parse(spec: &str) -> Result<Format, String> {
        Ok(match spec.trim() {
            "go" => Format::Go,
            "cargo" => Format::Cargo,
            "pytest" => Format::Pytest,
            "vitest" | "jest" => Format::Vitest,
            "playwright" => Format::Playwright,
            "tap" => Format::Tap,
            "junit" => Format::Junit,
            other => {
                let re = Regex::new(other).map_err(|e| {
                    tr!(es: "failure_format no es un nombre conocido ni un patrón válido: {}", en: "failure_format is neither a known name nor a valid pattern: {}",
                        e.to_string().lines().last().unwrap_or("")
                    )
                })?;
                let names: Vec<String> =
                    (0..re.group_info().group_len(regex_automata::PatternID::ZERO))
                        .filter_map(|i| {
                            re.group_info()
                                .to_name(regex_automata::PatternID::ZERO, i)
                                .map(str::to_string)
                        })
                        .collect();
                if !names.iter().any(|n| n == "test" || n == "file") {
                    return Err(
                        tr!(es: "failure_format como patrón necesita un grupo con nombre (?P<test>…) o (?P<file>…)", en: "failure_format as a pattern needs a named group (?P<test>…) or (?P<file>…)"),
                    );
                }
                Format::Pattern(Box::new(re))
            }
        })
    }

    /// Whether `{tests}` of a rerun template names only the top-level test (Go's `-run` splits on `/`).
    pub fn top_level_names(&self) -> bool {
        matches!(self, Format::Go)
    }
}

/// Reads `output` with the analyzer `format`.
pub fn parse_failure(format: &Format, output: &str) -> Failure {
    let mut failure = match format {
        Format::Go => go(output),
        Format::Cargo => cargo(output),
        Format::Pytest => pytest(output),
        Format::Vitest => vitest(output),
        Format::Playwright => playwright(output),
        Format::Tap => tap(output),
        Format::Junit => junit(output),
        Format::Pattern(re) => pattern(re, output),
    };
    failure.extra.truncate(MAX_EXTRA);
    failure
}

// ---------------------------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------------------------

/// `file:line` or `file:line:col` at the start of `text` (after optional spaces); the file must
/// look like a path (no spaces, an extension or a slash).
fn file_line(text: &str) -> Option<(String, u32)> {
    let text = text.trim_start();
    let end = text
        .find(|c: char| c.is_whitespace() || c == '(' || c == ')')
        .unwrap_or(text.len());
    file_line_token(&text[..end])
}

fn file_line_token(token: &str) -> Option<(String, u32)> {
    let token = token.trim_end_matches(':');
    let mut parts: Vec<&str> = token.rsplitn(3, ':').collect();
    parts.reverse();
    let (file, line) = match parts.as_slice() {
        [f, l] => (*f, *l),
        [f, l, c] if c.chars().all(|ch| ch.is_ascii_digit()) && !c.is_empty() => (*f, *l),
        _ => return None,
    };
    let line: u32 = line.parse().ok()?;
    let looks_like_file = !file.is_empty()
        && !file.contains(' ')
        && (file.contains('/')
            || file
                .rsplit_once('.')
                .is_some_and(|(_, e)| e.len() <= 5 && !e.is_empty()));
    (looks_like_file && line > 0).then(|| (file.to_string(), line))
}

fn loc(file: String, line: u32, package: &str) -> Location {
    Location {
        file: clean_name(&file),
        line,
        package: clean_name(package),
    }
}

// ---------------------------------------------------------------------------------------------
// Go
// ---------------------------------------------------------------------------------------------

fn go(output: &str) -> Failure {
    if output
        .lines()
        .any(|l| l.starts_with("{\"") && l.contains("\"Action\""))
    {
        return go_json(output);
    }
    go_text(output)
}

fn go_text(output: &str) -> Failure {
    let mut f = Failure::default();
    // Tests (and compile errors) seen since the last `FAIL<TAB>package` / `ok<TAB>package` line.
    let mut pending: Vec<usize> = Vec::new();
    let mut pending_extra: Vec<(String, u32)> = Vec::new();
    let mut current: Option<usize> = None;
    let mut queued: Vec<(String, u32)> = Vec::new();
    let mut build_pkg = String::new();
    for raw in output.lines() {
        let line = raw.trim_end();
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("--- FAIL: ") {
            let name = rest.split_whitespace().next().unwrap_or("");
            if name.is_empty() {
                continue;
            }
            let i = f.add_test(TestId {
                package: String::new(),
                name: name.to_string(),
                target: String::new(),
            });
            for (file, l) in queued.drain(..) {
                f.locate(i, loc(file, l, ""));
            }
            if !pending.contains(&i) {
                pending.push(i);
            }
            current = Some(i);
            continue;
        }
        if let Some(rest) = line
            .strip_prefix("FAIL\t")
            .or_else(|| line.strip_prefix("FAIL "))
        {
            let mut words = rest.split_whitespace();
            let package = words.next().unwrap_or("");
            if package.is_empty() || package == "FAIL" {
                continue;
            }
            for &i in &pending {
                f.tests[i].id.package = clean_name(package);
                for l in &mut f.tests[i].locations {
                    l.package = clean_name(package);
                }
            }
            if pending.is_empty() {
                f.add_package(package);
                for (file, l) in pending_extra.drain(..) {
                    f.extra.push(loc(file, l, package));
                }
            }
            pending.clear();
            pending_extra.clear();
            current = None;
            queued.clear();
            continue;
        }
        if line.starts_with("ok  \t") || line.starts_with("ok \t") || line.starts_with("? \t") {
            pending.clear();
            current = None;
            queued.clear();
            continue;
        }
        if let Some(rest) = line.strip_prefix("# ") {
            build_pkg = rest.split_whitespace().next().unwrap_or("").to_string();
            continue;
        }
        if let Some((file, l)) = go_location(line) {
            match current {
                Some(i) => {
                    f.locate(i, loc(file, l, ""));
                    f.note(i, trimmed);
                }
                None if line.starts_with("./") || !build_pkg.is_empty() => {
                    pending_extra.push((file.trim_start_matches("./").to_string(), l));
                }
                None => queued.push((file, l)),
            }
            continue;
        }
        if let Some(i) = current {
            f.note(i, trimmed);
        }
    }
    // Output cut before the `FAIL<TAB>pkg` line: keep what was seen.
    for (file, l) in pending_extra {
        f.extra.push(loc(file, l, &build_pkg));
    }
    f
}

/// `    foo_test.go:12: msg`, `./foo.go:12:5: undefined: x`, `\t/abs/foo.go:34 +0x1d`.
fn go_location(line: &str) -> Option<(String, u32)> {
    let t = line.trim_start();
    let (file, l) = file_line(t)?;
    let file = file.trim_end_matches(':').to_string();
    if !file.ends_with(".go") {
        return None;
    }
    // Messages such as `error.go:12: ...` start the line; trace lines have `+0x` after the number.
    Some((file, l))
}

fn go_json(output: &str) -> Failure {
    let mut f = Failure::default();
    let mut texts: Vec<(String, String, String)> = Vec::new(); // (package, test, output line)
    let mut failed: Vec<(String, String)> = Vec::new();
    let mut failed_pkgs: Vec<String> = Vec::new();
    let mut test_pkgs: BTreeSet<String> = BTreeSet::new();
    for raw in output.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(raw) else {
            continue;
        };
        let (package, test) = (
            v["Package"].as_str().unwrap_or("").to_string(),
            v["Test"].as_str().unwrap_or("").to_string(),
        );
        match v["Action"].as_str() {
            Some("output") => {
                if let Some(o) = v["Output"].as_str() {
                    texts.push((package, test, o.trim_end().to_string()));
                }
            }
            Some("fail") if !test.is_empty() => {
                test_pkgs.insert(package.clone());
                failed.push((package, test));
            }
            Some("fail") => failed_pkgs.push(package),
            _ => {}
        }
    }
    // A parent that failed only because a subtest did is redundant for a rerun: keep both names but
    // let the top level carry the package.
    for (package, test) in &failed {
        let i = f.add_test(TestId {
            package: package.clone(),
            name: test.clone(),
            target: String::new(),
        });
        if f.overflow {
            break;
        }
        for (p, t, o) in &texts {
            if p == package && t == test {
                if let Some((file, l)) = go_location(o) {
                    f.locate(i, loc(file, l, package));
                }
                f.note(i, o.trim());
            }
        }
    }
    for package in failed_pkgs {
        if f.failed_packages.len() >= MAX_TESTS {
            f.overflow = true;
            break;
        }
        if !test_pkgs.contains(&package) {
            f.add_package(&package);
            for (p, t, o) in &texts {
                if *p == package
                    && t.is_empty()
                    && let Some((file, l)) = go_location(o)
                {
                    f.extra
                        .push(loc(file.trim_start_matches("./").to_string(), l, &package));
                }
            }
        }
    }
    f
}

// ---------------------------------------------------------------------------------------------
// Cargo
// ---------------------------------------------------------------------------------------------

/// The place of a `cargo fmt --check` line after `Diff in `: `/w/src/x.rs:12:` (older rustfmt:
/// `/w/src/x.rs at line 12:`).
fn diff_place(rest: &str) -> Option<(String, u32)> {
    rest.split_once(" at line ").map_or_else(
        || file_line(rest),
        |(file, l)| {
            l.trim_end_matches(':')
                .parse::<u32>()
                .ok()
                .map(|l| (file.to_string(), l))
        },
    )
}

/// The files a static check rejects: where rustc or clippy put an `error` (the `-->` line under it)
/// and what `cargo fmt --check` says is not formatted. In output order and without repeats. Empty when
/// a test failed while running: that failure may be unstable, a static one is not.
pub fn static_error_files(output: &str) -> Vec<String> {
    if !crate::failing_tests(output).is_empty() {
        return Vec::new();
    }
    let mut files = format_files(output);
    let mut in_error = false;
    for line in output.lines() {
        let t = line.trim_start();
        if t.starts_with("error[") || t.starts_with("error:") {
            in_error = true;
        } else if t.starts_with("warning") {
            in_error = false;
        } else if in_error && let Some(rest) = t.strip_prefix("--> ") {
            if let Some((file, _)) = file_line(rest)
                && !files.contains(&file)
            {
                files.push(file);
            }
            in_error = false;
        }
    }
    files
}

/// The files a formatter check says are not formatted (the `Diff in <path>:<line>` lines), in output
/// order and without repeats.
fn format_files(output: &str) -> Vec<String> {
    let mut files: Vec<String> = Vec::new();
    for line in output.lines() {
        if let Some((file, _)) = line.trim().strip_prefix("Diff in ").and_then(diff_place)
            && !files.contains(&file)
        {
            files.push(file);
        }
    }
    files
}

fn cargo(output: &str) -> Failure {
    let mut f = Failure::default();
    let mut since_marker: Vec<usize> = Vec::new();
    let mut current: Option<usize> = None;
    let mut rust_error = false;
    for raw in output.lines() {
        let line = raw.trim_end();
        let t = line.trim_start();
        if let Some(rest) = t.strip_prefix("test ")
            && let Some(name) = rest.strip_suffix(" ... FAILED")
        {
            let i = f.add_test(TestId {
                package: String::new(),
                name: name.trim().to_string(),
                target: String::new(),
            });
            if !since_marker.contains(&i) {
                since_marker.push(i);
            }
            continue;
        }
        if let Some(rest) = t.strip_prefix("---- ")
            && let Some(name) = rest.strip_suffix(" stdout ----")
        {
            let i = f.add_test(TestId {
                package: String::new(),
                name: name.trim().to_string(),
                target: String::new(),
            });
            if !since_marker.contains(&i) {
                since_marker.push(i);
            }
            current = Some(i);
            continue;
        }
        if let Some(rest) = t.strip_prefix("error: test failed, to rerun pass ") {
            let args = rest.trim().trim_matches('`');
            let (krate, target) = cargo_target(args);
            let (krate, target) = (clean_name(&krate), clean_name(&target));
            for &i in &since_marker {
                f.tests[i].id.package.clone_from(&krate);
                f.tests[i].id.target.clone_from(&target);
                for l in &mut f.tests[i].locations {
                    l.package.clone_from(&krate);
                }
            }
            if since_marker.is_empty() {
                f.add_package(&krate);
            }
            since_marker.clear();
            current = None;
            continue;
        }
        if let Some(rest) = t.strip_prefix("error: could not compile `") {
            let krate = rest.split('`').next().unwrap_or("");
            f.add_package(krate);
            continue;
        }
        if let Some(rest) = t.strip_prefix("Diff in ") {
            if let Some((file, l)) = diff_place(rest) {
                f.extra.push(loc(file, l, ""));
            }
            continue;
        }
        if t.starts_with("error[") || t.starts_with("error:") {
            rust_error = true;
            continue;
        }
        if rust_error && let Some(rest) = t.strip_prefix("--> ") {
            if let Some((file, l)) = file_line(rest) {
                f.extra.push(loc(file, l, ""));
            }
            rust_error = false;
            continue;
        }
        if t.starts_with("thread '")
            && let Some(at) = t.find("panicked at ")
        {
            let after = &t[at + "panicked at ".len()..];
            // `panicked at src/x.rs:1:2:` or the older `panicked at 'msg', src/x.rs:1:2`.
            let place = if after.starts_with('\'') {
                after.rsplit_once("', ").map_or(after, |(_, p)| p)
            } else {
                after
            };
            if let Some((file, l)) = file_line(place)
                && let Some(i) = current
            {
                f.locate(i, loc(file, l, ""));
            }
            if let Some(i) = current {
                f.note(i, t);
            }
            continue;
        }
        if let Some(i) = current {
            if t.is_empty() {
                current = None;
            } else {
                f.note(i, t);
            }
        }
    }
    f
}

/// `-p jig-core --lib` -> (`jig-core`, `--lib`); `-p x --test batch` -> (`x`, `--test batch`).
fn cargo_target(args: &str) -> (String, String) {
    let mut krate = String::new();
    let mut target: Vec<&str> = Vec::new();
    let mut words = args.split_whitespace();
    while let Some(w) = words.next() {
        match w {
            "-p" | "--package" => krate = words.next().unwrap_or("").to_string(),
            "--lib" | "--doc" | "--bins" => target.push(w),
            "--test" | "--bin" | "--example" | "--bench" => {
                target.push(w);
                if let Some(n) = words.next() {
                    target.push(n);
                }
            }
            _ => {}
        }
    }
    (krate, target.join(" "))
}

// ---------------------------------------------------------------------------------------------
// Vitest / Jest, Playwright, TAP, JUnit, custom pattern (best effort)
// ---------------------------------------------------------------------------------------------

/// The node id at the start of a summary line: a parameter may hold spaces.
fn node_id(rest: &str) -> &str {
    let space = rest.find(' ').unwrap_or(rest.len());
    match rest.find('[') {
        Some(open) if open < space => {
            let end = rest
                .find("] - ")
                .map(|i| i + 1)
                .or_else(|| rest.rfind(']').map(|i| i + 1));
            &rest[..end.unwrap_or(space)]
        }
        _ => &rest[..space],
    }
}

fn pytest(output: &str) -> Failure {
    let mut f = Failure::default();
    // The traceback sections of the run: `___ name ___` and the lines it points to.
    let mut sections: Vec<(String, Vec<(String, u32)>)> = Vec::new();
    let mut summary = !output.contains("short test summary info");
    for raw in output.lines() {
        let line = raw.trim_end();
        if line.contains("short test summary info") {
            summary = true;
            continue;
        }
        if line.starts_with("___") && line.ends_with("___") {
            let name = line.trim_matches(['_', ' ']);
            sections.push((name.to_string(), Vec::new()));
            continue;
        }
        if let Some((file, l)) = file_line(line).filter(|(file, _)| file.ends_with(".py")) {
            if let Some((_, at)) = sections.last_mut() {
                at.push((file, l));
            }
            continue;
        }
        if !summary {
            continue;
        }
        let (rest, error) = match line.strip_prefix("FAILED ") {
            Some(rest) => (rest, false),
            None => match line.strip_prefix("ERROR ") {
                Some(rest) => (rest, true),
                None => continue,
            },
        };
        let id = node_id(rest);
        if let Some((_, inside)) = id.split_once("::") {
            let i = f.add_test(TestId {
                package: String::new(),
                name: id.to_string(),
                target: String::new(),
            });
            let title = inside.replace("::", ".");
            for (name, at) in &sections {
                if name.ends_with(&title) {
                    for (file, l) in at {
                        f.locate(i, loc(file.clone(), *l, ""));
                    }
                }
            }
        } else if error && id.ends_with(".py") {
            f.add_package(id);
        }
    }
    f
}

fn vitest(output: &str) -> Failure {
    let mut f = Failure::default();
    let mut current: Option<usize> = None;
    for raw in output.lines() {
        let t = raw.trim();
        // ` FAIL  src/foo.test.ts > suite > name` (vitest) or `FAIL src/foo.test.ts` / `● suite › name` (jest).
        if let Some(rest) = t.strip_prefix("FAIL ") {
            let rest = rest.trim();
            let (file, name) = match rest.split_once(" > ") {
                Some((file, name)) => (file.trim(), name.trim()),
                None => (rest, ""),
            };
            if name.is_empty() {
                f.add_package(file);
                current = None;
            } else {
                current = Some(f.add_test(TestId {
                    package: file.to_string(),
                    name: name.to_string(),
                    target: String::new(),
                }));
            }
            continue;
        }
        if let Some(rest) = t.strip_prefix("● ") {
            current = Some(f.add_test(TestId {
                package: String::new(),
                name: rest.trim().to_string(),
                target: String::new(),
            }));
            continue;
        }
        if let Some(i) = current {
            let candidate = t.trim_start_matches(['❯', '›', '>', ' ']);
            if let Some((file, l)) = file_line(candidate).or_else(|| {
                t.strip_prefix("at ")
                    .and_then(|r| file_line(r.trim_start_matches('(')))
            }) {
                f.locate(i, loc(file, l, ""));
            }
            f.note(i, t);
        }
    }
    f
}

fn playwright(output: &str) -> Failure {
    let mut f = Failure::default();
    let mut current: Option<usize> = None;
    for raw in output.lines() {
        let t = raw.trim();
        // `1) [chromium] › e2e/smoke.spec.ts:12:5 › suite › name ──────`
        if let Some((num, rest)) = t.split_once(") ")
            && !num.is_empty()
            && num.chars().all(|c| c.is_ascii_digit())
            && rest.contains(" › ")
        {
            let rest = rest.trim_end_matches('─').trim();
            let parts: Vec<&str> = rest.split(" › ").map(str::trim).collect();
            let at = parts.iter().position(|p| file_line_token(p).is_some());
            if let Some(a) = at {
                let (file, l) = file_line_token(parts[a]).expect("checked");
                let name = parts[a + 1..].join(" › ");
                let i = f.add_test(TestId {
                    package: file.clone(),
                    name: if name.is_empty() {
                        parts[a].to_string()
                    } else {
                        name
                    },
                    target: String::new(),
                });
                f.locate(i, loc(file, l, ""));
                current = Some(i);
            }
            continue;
        }
        if let Some(i) = current {
            if let Some((file, l)) = t
                .strip_prefix("at ")
                .and_then(|r| file_line(r.trim_start_matches('(')))
            {
                f.locate(i, loc(file, l, ""));
            }
            f.note(i, t);
        }
    }
    f
}

fn tap(output: &str) -> Failure {
    let mut f = Failure::default();
    let mut current: Option<usize> = None;
    for raw in output.lines() {
        let t = raw.trim();
        if let Some(rest) = t.strip_prefix("not ok ") {
            let rest = rest.trim_start_matches(|c: char| c.is_ascii_digit()).trim();
            let name = rest.trim_start_matches('-').trim();
            if !name.is_empty() && !name.contains("# SKIP") && !name.contains("# TODO") {
                current = Some(f.add_test(TestId {
                    package: String::new(),
                    name: name.to_string(),
                    target: String::new(),
                }));
                continue;
            }
        }
        if t.starts_with("ok ") {
            current = None;
            continue;
        }
        if let Some(i) = current {
            // `at: { file: x.js, line: 12 }`, `at: x.js:12:5`, `# at x.js line 12`.
            if let Some(rest) = t.strip_prefix("at:").or_else(|| t.strip_prefix("# at ")) {
                if let Some((file, l)) = file_line(rest.trim_matches(|c| c == '{' || c == ' ')) {
                    f.locate(i, loc(file, l, ""));
                } else if let Some(p) = rest.find("file:")
                    && let Some(q) = rest.find("line:")
                {
                    let file = rest[p + 5..]
                        .split([',', '}'])
                        .next()
                        .unwrap_or("")
                        .trim()
                        .trim_matches('\'')
                        .trim_matches('"');
                    let l: u32 = rest[q + 5..]
                        .trim()
                        .split(|c: char| !c.is_ascii_digit())
                        .next()
                        .unwrap_or("")
                        .parse()
                        .unwrap_or(0);
                    if !file.is_empty() && l > 0 {
                        f.locate(i, loc(file.to_string(), l, ""));
                    }
                }
            } else if let Some((file, l)) = file_line(t.trim_start_matches('#').trim_start()) {
                f.locate(i, loc(file, l, ""));
            }
            f.note(i, t);
        }
    }
    f
}

fn attr(tag: &str, name: &str) -> Option<String> {
    let key = format!(" {name}=\"");
    let at = tag.find(&key)?;
    let rest = &tag[at + key.len()..];
    Some(
        rest[..rest.find('"')?]
            .replace("&quot;", "\"")
            .replace("&amp;", "&")
            .replace("&lt;", "<")
            .replace("&gt;", ">"),
    )
}

fn junit(output: &str) -> Failure {
    let mut f = Failure::default();
    let mut rest = output;
    while let Some(start) = rest.find("<testcase") {
        let after = &rest[start..];
        let Some(tag_end) = after.find('>') else {
            break;
        };
        let tag = &after[..tag_end];
        let self_closing = tag.ends_with('/');
        let body_end = if self_closing {
            tag_end
        } else {
            after.find("</testcase>").unwrap_or(after.len())
        };
        let body = &after[tag_end..body_end.max(tag_end)];
        if !self_closing && (body.contains("<failure") || body.contains("<error")) {
            let i = f.add_test(TestId {
                package: attr(tag, "classname").unwrap_or_default(),
                name: attr(tag, "name").unwrap_or_default(),
                target: String::new(),
            });
            if let (Some(file), Some(l)) = (
                attr(tag, "file"),
                attr(tag, "line").and_then(|l| l.parse::<u32>().ok()),
            ) {
                f.locate(i, loc(file, l, ""));
            }
            for word in body.split_whitespace() {
                let w = word.trim_matches(|c| matches!(c, '(' | ')' | '<' | '>' | ','));
                if let Some((file, l)) =
                    file_line_token(w.rsplit_once(" at ").map_or(w, |(_, r)| r))
                {
                    f.locate(i, loc(file, l, ""));
                }
            }
        }
        rest = &after[body_end.max(tag_end)..];
        if rest.is_empty() {
            break;
        }
    }
    f
}

fn pattern(re: &Regex, output: &str) -> Failure {
    let mut f = Failure::default();
    let mut current: Option<usize> = None;
    let names: Vec<(String, usize)> =
        (0..re.group_info().group_len(regex_automata::PatternID::ZERO))
            .filter_map(|i| {
                re.group_info()
                    .to_name(regex_automata::PatternID::ZERO, i)
                    .map(|n| (n.to_string(), i))
            })
            .collect();
    let group = |name: &str| names.iter().find(|(n, _)| n == name).map(|(_, i)| *i);
    let (g_test, g_pkg, g_file, g_line) = (
        group("test"),
        group("package"),
        group("file"),
        group("line"),
    );
    let mut caps = re.create_captures();
    for raw in output.lines() {
        re.captures(raw.as_bytes(), &mut caps);
        if !caps.is_match() {
            continue;
        }
        let text = |g: Option<usize>| -> String {
            g.and_then(|g| caps.get_group(g))
                .map(|s| raw[s.start..s.end].trim().to_string())
                .unwrap_or_default()
        };
        let (test, package, file) = (text(g_test), text(g_pkg), text(g_file));
        let line: u32 = text(g_line).parse().unwrap_or(0);
        if !test.is_empty() {
            current = Some(f.add_test(TestId {
                package: package.clone(),
                name: test,
                target: String::new(),
            }));
        }
        if !file.is_empty() && line > 0 {
            match current {
                Some(i) => f.locate(i, loc(file, line, &package)),
                None => f.extra.push(loc(file, line, &package)),
            }
        }
    }
    f
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(package: &str, name: &str, target: &str) -> TestId {
        TestId {
            package: package.into(),
            name: name.into(),
            target: target.into(),
        }
    }

    #[test]
    fn go_text_names_tests_packages_and_locations() {
        let out = "\
--- FAIL: TestValidation (0.00s)
    validation_test.go:42: expected 3, got 4
--- FAIL: TestParse/empty (0.00s)
    parse_test.go:10: boom
--- FAIL: TestParse (0.00s)
FAIL
FAIL\tgithub.com/x/example/internal/vin\t0.012s
ok  \tgithub.com/x/example/internal/ids\t0.3s
FAIL\tgithub.com/x/example/internal/other\t0.5s
";
        let f = go(out);
        let names: Vec<_> = f
            .tests
            .iter()
            .map(|t| (t.id.package.as_str(), t.id.name.as_str()))
            .collect();
        assert_eq!(
            names,
            vec![
                ("github.com/x/example/internal/vin", "TestValidation"),
                ("github.com/x/example/internal/vin", "TestParse/empty"),
                ("github.com/x/example/internal/vin", "TestParse"),
            ]
        );
        assert_eq!(f.tests[0].locations[0].file, "validation_test.go");
        assert_eq!(f.tests[0].locations[0].line, 42);
        assert_eq!(
            f.tests[0].locations[0].package,
            "github.com/x/example/internal/vin"
        );
        // `other` printed FAIL without any test: a package-level failure.
        assert_eq!(
            f.failed_packages,
            vec!["github.com/x/example/internal/other"]
        );
    }

    #[test]
    fn go_build_errors_are_locations_of_the_package() {
        let out = "# github.com/x/example/internal/bids\ninternal/bids/engine.go:12:5: undefined: foo\n./engine.go:20:1: syntax error\nFAIL\tgithub.com/x/example/internal/bids [build failed]\n";
        let f = go(out);
        assert!(f.tests.is_empty());
        assert_eq!(
            f.failed_packages,
            vec!["github.com/x/example/internal/bids"]
        );
        assert_eq!(f.extra.len(), 2);
        assert_eq!(f.extra[0].file, "internal/bids/engine.go");
        assert_eq!(f.extra[0].line, 12);
        assert_eq!(f.extra[1].file, "engine.go");
    }

    #[test]
    fn go_json_gives_the_package_of_each_test() {
        let out = "\
{\"Action\":\"run\",\"Package\":\"p/a\",\"Test\":\"TestX\"}
{\"Action\":\"output\",\"Package\":\"p/a\",\"Test\":\"TestX\",\"Output\":\"    x_test.go:7: nope\\n\"}
{\"Action\":\"fail\",\"Package\":\"p/a\",\"Test\":\"TestX\"}
{\"Action\":\"fail\",\"Package\":\"p/a\"}
{\"Action\":\"pass\",\"Package\":\"p/b\",\"Test\":\"TestY\"}
";
        let f = parse_failure(&Format::Go, out);
        assert_eq!(f.tests.len(), 1);
        assert_eq!(f.tests[0].id, id("p/a", "TestX", ""));
        assert_eq!(
            f.tests[0].locations,
            vec![loc("x_test.go".into(), 7, "p/a")]
        );
        assert!(
            f.failed_packages.is_empty(),
            "the package failed because of its test"
        );
    }

    #[test]
    fn cargo_names_the_crate_and_target_from_the_rerun_hint() {
        let out = "\
running 2 tests
test merge::tests::a ... ok
test merge::tests::b ... FAILED

failures:

---- merge::tests::b stdout ----
thread 'merge::tests::b' (123) panicked at crates/jig-core/src/merge.rs:77:9:
boom

failures:
    merge::tests::b

test result: FAILED. 1 passed; 1 failed
error: test failed, to rerun pass `-p jig-core --lib`
     Running tests/batch.rs (target/debug/deps/batch-abc)
test one_broken ... FAILED

---- one_broken stdout ----
thread 'one_broken' panicked at crates/jig-server/tests/batch.rs:31:5:
x
error: test failed, to rerun pass `-p jig-server --test batch`
";
        let f = cargo(out);
        assert_eq!(f.tests.len(), 2, "{f:?}");
        assert_eq!(f.tests[0].id, id("jig-core", "merge::tests::b", "--lib"));
        assert_eq!(f.tests[0].locations[0].file, "crates/jig-core/src/merge.rs");
        assert_eq!(f.tests[0].locations[0].line, 77);
        assert_eq!(
            f.tests[1].id,
            id("jig-server", "one_broken", "--test batch")
        );
    }

    #[test]
    fn cargo_compile_errors_are_extra_locations_and_a_failed_package() {
        let out = "error[E0425]: cannot find value `x` in this scope\n  --> crates/jig-heal/src/search.rs:12:5\n   |\nerror: could not compile `jig-heal` (lib) due to 1 previous error\n";
        let f = cargo(out);
        assert_eq!(
            f.extra,
            vec![loc("crates/jig-heal/src/search.rs".into(), 12, "")]
        );
        assert_eq!(f.failed_packages, vec!["jig-heal"]);
    }

    #[test]
    fn cargo_fmt_diffs_and_clippy_errors_are_locations() {
        let fmt = "Diff in /w/.verify/crates/a/src/x.rs:12:\n-    let a=1;\n+    let a = 1;\nDiff in /w/y.rs at line 3:\n";
        let f = cargo(fmt);
        assert_eq!(
            f.extra,
            vec![
                loc("/w/.verify/crates/a/src/x.rs".into(), 12, ""),
                loc("/w/y.rs".into(), 3, "")
            ]
        );
        assert_eq!(
            format_files(&format!("{fmt}Diff in /w/y.rs:9:\n")),
            ["/w/.verify/crates/a/src/x.rs", "/w/y.rs"]
        );
        let clippy = "error: this could be simplified\n  --> crates/a/src/z.rs:7:9\n   |\nerror: could not compile `a` (lib) due to 1 previous error\n";
        let f = cargo(clippy);
        assert_eq!(f.extra, vec![loc("crates/a/src/z.rs".into(), 7, "")]);
        assert_eq!(f.failed_packages, vec!["a"]);
    }

    #[test]
    fn the_other_formats_find_what_their_reporters_print() {
        let v = vitest(
            " FAIL  src/foo.test.ts > suite > does it\n AssertionError: x\n ❯ src/foo.ts:34:12\n",
        );
        assert_eq!(v.tests[0].id, id("src/foo.test.ts", "suite > does it", ""));
        assert_eq!(v.tests[0].locations[0].line, 34);
        let p = playwright(
            "  1) [chromium] › e2e/smoke.spec.ts:12:5 › phone width ──────\n\n    at /w/e2e/smoke.spec.ts:20:3\n",
        );
        assert_eq!(p.tests[0].id.package, "e2e/smoke.spec.ts");
        assert_eq!(p.tests[0].id.name, "phone width");
        let t = tap("ok 1 - a\nnot ok 2 - b works\n  ---\n  at: { file: x.js, line: 12 }\n  ...\n");
        assert_eq!(t.tests[0].id.name, "b works");
        assert_eq!(t.tests[0].locations[0], loc("x.js".into(), 12, ""));
        let j = junit(
            "<testsuite><testcase classname=\"a.B\" name=\"t1\" file=\"src/B.java\" line=\"9\"><failure>boom</failure></testcase><testcase classname=\"a.B\" name=\"t2\"/></testsuite>",
        );
        assert_eq!(j.tests.len(), 1);
        assert_eq!(j.tests[0].id, id("a.B", "t1", ""));
        assert_eq!(j.tests[0].locations[0].line, 9);
    }

    #[test]
    fn a_project_pattern_names_tests_and_locations() {
        let fmt = Format::parse(
            r"^BAD (?P<package>\S+) (?P<test>\S+) at (?P<file>[\w./]+):(?P<line>\d+)$",
        )
        .unwrap();
        let f = parse_failure(
            &fmt,
            "noise\nBAD pkg/a T1 at a/b.rs:5\nBAD pkg/a T2 at a/c.rs:6\n",
        );
        assert_eq!(f.tests.len(), 2);
        assert_eq!(f.tests[1].id, id("pkg/a", "T2", ""));
        assert_eq!(f.tests[1].locations[0].file, "a/c.rs");
        assert!(Format::parse("(?P<other>x)").is_err());
        assert!(Format::parse("(").is_err());
        assert!(matches!(Format::parse("cargo").unwrap(), Format::Cargo));
    }

    #[test]
    fn nothing_recognisable_is_an_empty_failure_and_a_flood_is_cut() {
        assert!(go("all fine\n").is_empty());
        assert!(cargo("random\n").is_empty());
        let flood: String = (0..60).map(|i| format!("test t{i} ... FAILED\n")).collect();
        let f = cargo(&flood);
        assert_eq!(f.tests.len(), MAX_TESTS);
        assert!(f.overflow);
    }
}

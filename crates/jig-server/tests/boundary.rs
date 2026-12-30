//! The trunk engine is to become a library that another program depends on, so it must not reach into
//! what belongs to a person's `jigd` or to the network server. This reads the sources and fails on a
//! new reference. `KNOWN` holds the ones still to be cut: it only shrinks.

use std::collections::BTreeSet;
use std::path::Path;

/// Modules of this crate that are not the engine, by the first part of their path under `src`.
const OUTSIDE: &[&str] = &[
    "auth",
    "authorship",
    // The automatic photos of a person's work folders.
    "autophoto",
    "batchdir",
    "brake",
    "feed",
    "folder_ops",
    "kit",
    // The `land`s waiting in the folders of a copy.
    "land_queue",
    "local_exec",
    // The folder of the person.
    "main_folder",
    "net",
    "project_exec",
    "repair",
    "repair_run",
    "replica",
    "resolve",
    // Single paths of a snapshot back into a person's work folder.
    "restore",
    "runner_access",
    "runners",
    "subagent",
    "trust",
    "verify_copy",
    // Starts the `jigd` of the copies on a person's machine.
    "wake",
];

/// Crates the engine must do without.
const CRATES: &[&str] = &["jig_agentkit", "jig_dash", "jig_resolver", "jig_scan"];

/// Files that assemble the program, so they name everything.
const ASSEMBLY: &[&str] = &["lib.rs", "main.rs", "rig.rs"];

/// `(file of the engine, what it still reaches)`.
const KNOWN: &[(&str, &str)] = &[
    ("config.rs", "jig_agentkit"),
    ("expect.rs", "net"),
    ("gc.rs", "jig_scan"),
    ("gitbridge.rs", "jig_scan"),
    ("gitupload.rs", "jig_scan"),
    ("history.rs", "jig_scan"),
    ("history_land.rs", "jig_scan"),
    // The rules for links and for what never enters are the scan's: an upload applies the same ones.
    ("history_push.rs", "jig_scan"),
    ("inline_land.rs", "jig_scan"),
    ("land.rs", "jig_scan"),
    ("land.rs", "replica"),
    ("land.rs", "resolve"),
    ("land.rs", "subagent"),
    ("landfilter.rs", "jig_scan"),
    ("project.rs", "jig_scan"),
    // The queue and the main folder of a person's machine are told by the trunk when it moves.
    ("project.rs", "land_queue"),
    ("project.rs", "main_folder"),
    ("project.rs", "resolve"),
    ("read.rs", "jig_scan"),
    ("server.rs", "jig_resolver"),
    ("server.rs", "feed"),
    ("server.rs", "jig_scan"),
    ("server.rs", "main_folder"),
    ("server.rs", "net"),
    ("server.rs", "replica"),
    ("server.rs", "subagent"),
    ("server/approvals.rs", "jig_dash"),
    ("server/approvals.rs", "project_exec"),
    ("server/health.rs", "net"),
    ("server/health.rs", "project_exec"),
    ("token_revoke.rs", "runners"),
    ("verify/mod.rs", "repair"),
    ("verify/ops.rs", "local_exec"),
];

fn is_ident(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn leading_ident(s: &str) -> &str {
    let s = s.trim_start();
    &s[..s.find(|c| !is_ident(c)).unwrap_or(s.len())]
}

/// Where `word` starts in `code` without being the tail or, if `whole`, the head of a longer name.
fn uses<'a>(code: &'a str, word: &'a str, whole: bool) -> impl Iterator<Item = usize> + 'a {
    code.match_indices(word).filter_map(move |(at, _)| {
        let head = code[..at].chars().next_back().is_some_and(is_ident);
        let tail = whole && code[at + word.len()..].chars().next().is_some_and(is_ident);
        (!head && !tail).then_some(at)
    })
}

/// The source without its test module and its line comments.
fn code_of(source: &str) -> String {
    let source = source
        .split("\n#[cfg(test)]\nmod ")
        .next()
        .unwrap_or_default();
    source
        .lines()
        .map(|line| line.split("//").next().unwrap_or_default())
        .collect::<Vec<_>>()
        .join("\n")
}

fn reached(code: &str) -> BTreeSet<&str> {
    let mut found = BTreeSet::new();
    let prefix = "crate::";
    for at in uses(code, prefix, false) {
        let rest = &code[at + prefix.len()..];
        // `use crate::{a::X, b}` names several at once.
        let names: Vec<&str> = match rest.strip_prefix('{') {
            Some(group) => {
                let group = group.split('}').next().unwrap_or_default();
                group.split(',').map(leading_ident).collect()
            }
            None => vec![leading_ident(rest)],
        };
        found.extend(names.into_iter().filter(|n| OUTSIDE.contains(n)));
    }
    for name in CRATES {
        if uses(code, name, true).next().is_some() {
            found.insert(*name);
        }
    }
    found
}

/// The path of `file` under `src`, if it is a source of the engine.
fn engine_file(src: &Path, file: &Path) -> Option<String> {
    let relative = file.strip_prefix(src).expect("under src");
    let relative = relative.to_string_lossy().into_owned();
    let top = relative.split('/').next().unwrap_or_default();
    let top = top.strip_suffix(".rs").unwrap_or(top);
    let test_file = relative.ends_with("/tests.rs") || relative.contains("/tests/");
    let engine = relative.ends_with(".rs")
        && !OUTSIDE.contains(&top)
        && !ASSEMBLY.contains(&relative.as_str())
        && !test_file;
    engine.then_some(relative)
}

fn walk(src: &Path, dir: &Path, found: &mut BTreeSet<(String, String)>) {
    for entry in std::fs::read_dir(dir).expect("src") {
        let path = entry.expect("entry").path();
        if path.is_dir() {
            walk(src, &path, found);
            continue;
        }
        let Some(relative) = engine_file(src, &path) else {
            continue;
        };
        let code = code_of(&std::fs::read_to_string(&path).expect("source"));
        for name in reached(&code) {
            found.insert((relative.clone(), name.to_string()));
        }
    }
}

#[test]
fn the_engine_reaches_no_person_or_server_code_beyond_what_is_known() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut found = BTreeSet::new();
    walk(&src, &src, &mut found);
    let known: BTreeSet<(String, String)> = KNOWN
        .iter()
        .map(|(file, name)| (file.to_string(), name.to_string()))
        .collect();
    let new: Vec<_> = found.difference(&known).collect();
    assert!(
        new.is_empty(),
        "the engine reaches person or server code: {new:?}; put it behind a hook (hooks.rs)"
    );
    let gone: Vec<_> = known.difference(&found).collect();
    assert!(gone.is_empty(), "cut already, take it off KNOWN: {gone:?}");
}

/// The processes the engine launches itself are a closed list: `df` here (`health`) and `git`, which
/// comes from `jig_agentkit`. No command of a project is run from the engine.
#[test]
fn the_engine_launches_nothing_but_git_and_df() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut wrong = Vec::new();
    launches(&src, &src, &mut wrong);
    assert!(wrong.is_empty(), "the engine launches processes: {wrong:?}");
}

fn launches(src: &Path, dir: &Path, wrong: &mut Vec<String>) {
    for entry in std::fs::read_dir(dir).expect("src") {
        let path = entry.expect("entry").path();
        if path.is_dir() {
            launches(src, &path, wrong);
            continue;
        }
        let Some(relative) = engine_file(src, &path) else {
            continue;
        };
        let code = code_of(&std::fs::read_to_string(&path).expect("source"));
        let other = code
            .match_indices("Command::new(")
            .any(|(at, found)| !code[at + found.len()..].starts_with("\"df\")"));
        if other || code.contains("run_shell(") {
            wrong.push(relative);
        }
    }
}

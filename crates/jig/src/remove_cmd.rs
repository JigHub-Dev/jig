// lang:file
//! `jig remove @N`: takes an old change out of the trunk. Without `--prepare` it only reports; with
//! it, it gets a work folder with what can go on its own already undone, and the list of the rest.
//! All of it is done here with what any server answers (`show`, `trunk_tree`, `trunk_blobs`,
//! `trunk_records`, `log`, `start`); the inversion itself is `jig_core::invert`, and who wrote the
//! lines in the way is worked out here as `blame` does. Trees, contents and records are asked for
//! whole, so the requests do not grow with the files.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use jig_core::blame::{Step, brief, owners};
use jig_core::{Kept, Lines, Outcome, Span, is_migration, line_hunks, split_lines, undo_file};
use jig_scan::{RULE_FILES, TreeRules, is_builtin_ignored_name};
use jig_types::lang;
use jig_types::{Change as Op, ChangeOp, EntryKind, Hash, Manifest, RelPath, msg, tr};
use serde_json::{Value, json};

use crate::clash::symbols;
use crate::client::new_request_id;
use crate::style;
use crate::term::{self, err, out};
use crate::{App, EXIT_NOTHING, EXIT_OTHER, EXIT_USAGE, Fail, is_scoped, json_error};

/// The task of the folder that removes changes. It travels with its `land`, which is how a change
/// removed already is told; it is stored, so it is the same in every language.
const TASK: &str = "jig remove";
/// The most changes one removal takes: their task must fit the 200 characters of a task.
const MAX_CHANGES: usize = 20;
/// The most files the changes may touch: a bigger removal is not asked of the server.
const MAX_FILES: usize = 300;
/// The biggest file looked into.
const MAX_BYTES: u64 = 2 << 20;
/// The biggest file searched for the names that go.
const SEARCH_BYTES: u64 = 1 << 20;
/// The most contents named in one `trunk_blobs`.
const BLOBS: usize = 512;
/// Requests in flight.
const WORKERS: usize = 8;
/// How long one request waits for a server that limits reads (a big removal reads many files).
const BUSY_WAIT: Duration = Duration::from_secs(300);
/// The pause between two tries grows up to this, unless the server asks for more.
const BUSY_PAUSE: Duration = Duration::from_secs(8);
/// A command still going after this says so: silence looks like a hang.
const STILL_AFTER: Duration = Duration::from_secs(3);
/// One line at most on stderr while the answer is worked out; it counts against the screen.
static NOTICE: AtomicU8 = AtomicU8::new(QUIET);
const QUIET: u8 = 0;
const SAID: u8 = 1;
const ANSWERING: u8 = 2;
/// The most renames followed for one file, and the most `blame` follows back.
const HOPS: usize = 5;
const BLAME_HOPS: usize = 20;
/// The most entries of a list on screen, and the most lines of the whole answer.
const LIST: usize = 8;
const SCREEN: usize = 30;
/// Above this many later changes on what would go, the person is asked first.
const STACKED: usize = 20;
/// Characters of a reason shown.
const MOTIVE: usize = 44;

/// Names too common to search for.
const GENERIC: &[&str] = &[
    "main", "init", "default", "test", "tests", "create", "handle", "handler", "from", "into",
    "build", "parse", "load", "save", "open", "close", "read", "write", "start", "stop", "send",
    "render", "list", "show", "name", "names", "value", "values", "data", "config", "options",
    "error", "errors", "result", "index", "setup", "check", "find", "make", "next", "done",
    "apply", "format", "string", "clone", "call", "exec", "process", "item", "items", "params",
    "state", "view", "model", "user", "file", "path", "args", "update", "delete", "remove",
    "describe", "expect",
];

/// A change asked to be removed.
struct Change {
    tx: u64,
    parent: u64,
    motive: String,
    revert_of: bool,
    reverted_by: Option<u64>,
    brought_back_by: Option<u64>,
    count: u64,
    files: Vec<Touched>,
}

/// One file of it. `from`: the name it had before, for a rename.
struct Touched {
    path: String,
    from: Option<String>,
    before: bool,
    after: bool,
    size: u64,
    hash: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Odd {
    Link,
    Huge,
    Dir,
}

/// A file as the server holds it at some change.
#[derive(Clone)]
struct Held {
    data: Vec<u8>,
    executable: bool,
    odd: Option<Odd>,
}

type Files = HashMap<(u64, String), Option<Held>>;

/// What was brought from the server, so that nothing is asked twice.
#[derive(Default)]
struct Trunk {
    trees: HashMap<u64, Manifest>,
    blobs: HashMap<Hash, Vec<u8>>,
    /// The changes after the oldest one asked about, oldest first.
    later: Option<Vec<Later>>,
}

/// One change of the trunk, as `trunk_records` tells it.
struct Later {
    tx: u64,
    motive: String,
    changes: Vec<Op>,
}

impl Later {
    fn of(&self, path: &str) -> Option<&ChangeOp> {
        let change = self.changes.iter().find(|c| c.path.as_str() == path)?;
        Some(&change.op)
    }
}

/// One step back in the history of a file: the change, and the version it found if it found one,
/// with the first and last trees that hold it.
struct Wrote {
    tx: u64,
    before: Option<(Hash, u64, u64)>,
}

impl Trunk {
    fn entry(&self, tx: u64, path: &str) -> Option<&jig_types::Entry> {
        self.trees.get(&tx)?.entries.get(&RelPath::new(path).ok()?)
    }

    /// The newest change after `since` that touched `path`, or else something under it.
    fn touched(&self, path: &str, since: u64) -> Option<u64> {
        let later = self.later.as_deref()?;
        let under =
            |c: &Op| (c.path.as_str().strip_prefix(path)).is_some_and(|rest| rest.starts_with('/'));
        let exact = later.iter().any(|l| l.of(path).is_some());
        later
            .iter()
            .rev()
            .take_while(|l| l.tx > since)
            .find(|l| match exact {
                true => l.of(path).is_some(),
                false => l.changes.iter().any(under),
            })
            .map(|l| l.tx)
    }
}

fn motive_of(trunk: &Trunk, tx: u64) -> String {
    let later = trunk.later.as_deref().unwrap_or_default();
    later
        .binary_search_by_key(&tx, |l| l.tx)
        .map_or_else(|_| String::new(), |at| brief(&later[at].motive))
}

/// A page of bytes, as the `trunk_*` answers carry them.
fn page_of(data: &Value) -> Result<Vec<u8>, Fail> {
    STANDARD
        .decode(data.as_str().unwrap_or(""))
        .map_err(|_| unreadable())
}

fn unreadable() -> Fail {
    Fail::Down(
        msg!(es: "el servidor no envió lo que se le pidió", en: "the server did not send what was asked for")
            .get()
            .to_string(),
    )
}

/// Why a file is not touched.
#[derive(Clone, PartialEq, Eq)]
enum Why {
    Migration,
    Generated,
    Binary,
    Link,
    Huge,
    Changed,
    Occupied,
    Renamed,
    Mode,
    Disk,
    /// Its clean hunks alone would leave brackets unmatched.
    Unbalanced,
    /// Not at the tip: deleted, or moved and rewritten, by this change.
    Gone(u64),
}

impl Why {
    fn code(&self) -> &'static str {
        match self {
            Why::Migration => "migration",
            Why::Generated => "generated",
            Why::Binary => "binary",
            Why::Link => "symlink",
            Why::Huge => "too_big",
            Why::Changed => "changed_since",
            Why::Occupied => "path_taken",
            Why::Renamed => "renamed_and_changed",
            Why::Mode => "mode_only",
            Why::Disk => "folder_differs",
            Why::Unbalanced => "unbalanced",
            Why::Gone(_) => "gone",
        }
    }

    fn text(&self) -> String {
        match self {
            Why::Migration => msg!(es: "migración: no se toca", en: "migration: left alone").get().into(),
            Why::Generated => msg!(es: "generado: regenéralo", en: "generated: make it again").get().into(),
            Why::Binary => msg!(es: "binario", en: "binary").get().into(),
            Why::Link => msg!(es: "enlace simbólico", en: "symbolic link").get().into(),
            Why::Huge => msg!(es: "archivo enorme", en: "huge file").get().into(),
            Why::Changed => msg!(es: "lo creó el cambio y se editó después", en: "the change created it and it was edited later").get().into(),
            Why::Occupied => msg!(es: "lo borró el cambio y hoy hay otra cosa ahí", en: "the change deleted it and something else is there now").get().into(),
            Why::Renamed => msg!(es: "lo renombró el cambio y se editó después", en: "the change renamed it and it was edited later").get().into(),
            Why::Mode => msg!(es: "solo cambió el permiso de ejecución", en: "only the executable bit changed").get().into(),
            Why::Disk => msg!(es: "en la carpeta no está como en la punta: no se escribió", en: "in the folder it is not as at the tip: not written").get().into(),
            Why::Unbalanced => msg!(es: "solo con lo limpio quedaban llaves sin cerrar: a mano", en: "only the clean part left brackets unmatched: by hand").get().into(),
            Why::Gone(tx) => tr!(es: "ya no está: lo borró o movió @{tx}", en: "not there any more: @{tx} deleted or moved it"),
        }
    }
}

/// A hunk for somebody to undo, by its lines in the tip.
struct Manual {
    path: String,
    at: Span,
    by: Vec<(u64, String)>,
}

struct Left {
    path: String,
    why: Why,
    by: Vec<(u64, String)>,
}

/// A file to write in the folder: what it must hold now, and what it gets (`None`: deleted).
struct Write {
    path: String,
    held: Option<Vec<u8>>,
    becomes: Option<(Vec<u8>, bool)>,
}

/// A name defined by a line the changes added.
struct Named {
    path: String,
    line: String,
    public: bool,
}

/// What is told.
#[derive(Default)]
struct Report {
    changes: Vec<(u64, String)>,
    tip: u64,
    behind: u64,
    folder: Option<String>,
    removed: usize,
    restored: usize,
    files: usize,
    deleted: usize,
    gone: usize,
    manual: Vec<Manual>,
    left: Vec<Left>,
    uses: Vec<(String, String, usize)>,
    migration: bool,
    generated: bool,
    api: bool,
    later: usize,
    own: usize,
    stacked: usize,
    list_file: Option<String>,
    /// The command that prepares it, and the one that lands it.
    next: String,
    land: String,
}

impl Report {
    /// Whether what would go has grown past what was entered: a person decides.
    fn grown(&self) -> bool {
        self.later > self.own || self.stacked > STACKED
    }

    fn nothing(&self) -> bool {
        self.files == 0 && self.manual.is_empty() && self.left.is_empty()
    }
}

struct Plan {
    report: Report,
    writes: Vec<Write>,
    names: BTreeMap<String, Vec<Named>>,
}

/// What others wrote, on one line and without the marks of jig's color.
fn clean(text: &str) -> String {
    term::line(&text.replace(style::is_mark, ""))
}

fn short(motive: &str) -> String {
    let line = clean(motive);
    match line.char_indices().nth(MOTIVE) {
        Some((at, _)) => format!("{}…", &line[..at]),
        None => line,
    }
}

fn some(n: usize, one: &'static str, many: &'static str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn lines_of(n: usize) -> String {
    some(
        n,
        msg!(es: "línea", en: "line").get(),
        msg!(es: "líneas", en: "lines").get(),
    )
}

fn hunks_of(n: usize) -> String {
    some(
        n,
        msg!(es: "trozo", en: "hunk").get(),
        msg!(es: "trozos", en: "hunks").get(),
    )
}

fn files_of(n: usize) -> String {
    some(
        n,
        msg!(es: "archivo", en: "file").get(),
        msg!(es: "archivos", en: "files").get(),
    )
}

fn changes_of(n: usize) -> String {
    some(
        n,
        msg!(es: "cambio", en: "change").get(),
        msg!(es: "cambios", en: "changes").get(),
    )
}

fn task_of(txs: &[u64]) -> String {
    let mut txs = txs.to_vec();
    txs.sort_unstable();
    txs.iter()
        .fold(TASK.to_string(), |t, n| format!("{t} @{n}"))
}

/// The changes a task says it removes.
fn removed_by(task: &str) -> Vec<u64> {
    task.strip_prefix(TASK)
        .filter(|rest| rest.starts_with(' '))
        .map(|rest| {
            rest.split_whitespace()
                .filter_map(|w| w.strip_prefix('@')?.parse().ok())
                .collect()
        })
        .unwrap_or_default()
}

/// The changes the arguments name: each `@N`, and every one of an `@A..@B`.
fn asked(args: &[String], tip: u64) -> Result<Vec<String>, String> {
    let number = |s: &str| s.trim_start_matches('@').parse::<u64>().ok();
    let mut all = Vec::new();
    for arg in args {
        match arg.split_once("..") {
            None => all.push(arg.clone()),
            Some((a, b)) => {
                let to = if b.is_empty() { Some(tip) } else { number(b) };
                let (Some(from), Some(to)) = (number(a), to) else {
                    return Err(msg!(es: "un rango de jig remove va con números: @A..@B", en: "a range of jig remove takes numbers: @A..@B").get().into());
                };
                let (from, to) = (from.min(to), from.max(to));
                if to - from >= MAX_CHANGES as u64 {
                    return Err(too_many());
                }
                all.extend((from..=to).map(|n| format!("@{n}")));
            }
        }
    }
    if all.len() > MAX_CHANGES {
        return Err(too_many());
    }
    Ok(all)
}

fn too_many() -> String {
    tr!(es: "jig remove quita como mucho {MAX_CHANGES} cambios de una vez: hazlo por partes, de los más nuevos a los más viejos.", en: "jig remove takes out at most {MAX_CHANGES} changes at once: do it in parts, newest first.")
}

/// What an answer is about, which decides its first and last lines.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Status {
    Report,
    /// `--prepare` refused: what would go has grown.
    Grown,
    Prepared,
}

impl Status {
    fn code(self) -> &'static str {
        match self {
            Status::Report => "report",
            Status::Grown => "grown",
            Status::Prepared => "prepared",
        }
    }
}

/// The answer: what it is about, the lists under their headers cut so that everything fits on one
/// screen, and what to do now.
fn render(r: &Report, status: Status, all: bool) -> String {
    let numbers: Vec<String> = r.changes.iter().map(|(tx, _)| format!("@{tx}")).collect();
    let numbers = numbers.join(" ");
    let word = match status {
        Status::Grown => {
            style::bad(&tr!(es: "Sin preparar {numbers}", en: "Not prepared {numbers}"))
        }
        Status::Prepared => style::good(&tr!(es: "Preparado {numbers}", en: "Prepared {numbers}")),
        Status::Report if r.nothing() => {
            style::good(&tr!(es: "Nada que quitar {numbers}", en: "Nothing to remove {numbers}"))
        }
        Status::Report => style::good(&tr!(es: "Quitar {numbers}", en: "Remove {numbers}")),
    };
    let behind = tr!(es: "{} encima", en: "{} on top", changes_of(r.behind as usize));
    let rest = match r.changes.as_slice() {
        [(_, motive)] => tr!(es: "«{}» · {behind}", en: "“{}” · {behind}", short(motive)),
        _ => behind,
    };
    let mut head = vec![style::head(word, &rest)];
    if let Some(folder) = &r.folder {
        head.push(style::plain(&clean(folder)));
    }
    if r.files > 0 {
        let start = match status {
            Status::Prepared => msg!(es: "Ya quitado", en: "Taken out").get(),
            _ => msg!(es: "Se va solo", en: "Goes on its own").get(),
        };
        let mut goes = tr!(es: "{start}: {} en {}", en: "{start}: {} in {}", lines_of(r.removed), files_of(r.files));
        if r.deleted > 0 {
            let whole = some(
                r.deleted,
                msg!(es: "entero", en: "whole").get(),
                msg!(es: "enteros", en: "whole").get(),
            );
            goes.push_str(&format!(" ({whole})"));
        }
        if r.restored > 0 {
            goes.push_str(&tr!(es: "; vuelven {}", en: "; {} come back", lines_of(r.restored)));
        }
        head.push(style::plain(&goes));
    } else if !r.nothing() {
        head.push(style::plain(
            msg!(es: "Nada se va solo", en: "Nothing goes on its own").get(),
        ));
    }
    if r.gone > 0 {
        head.push(style::detail(&tr!(es: "Ya no estaba: {} (nada que hacer)", en: "Gone already: {} (nothing to do)", hunks_of(r.gone))));
    }

    let who = |by: &[(u64, String)]| match by.first() {
        Some((tx, motive)) if by.len() > 1 => {
            tr!(es: "@{tx} «{}» (+{})", en: "@{tx} “{}” (+{})", short(motive), by.len() - 1)
        }
        Some((tx, motive)) => tr!(es: "@{tx} «{}»", en: "@{tx} “{}”", short(motive)),
        None => String::new(),
    };
    let mut lists: Vec<(String, Vec<String>)> = Vec::new();
    if !r.manual.is_empty() {
        let paths: HashSet<&str> = r.manual.iter().map(|m| m.path.as_str()).collect();
        let over: HashSet<u64> = r
            .manual
            .iter()
            .flat_map(|m| m.by.iter().map(|b| b.0))
            .collect();
        lists.push((
            tr!(es: "A mano: {} en {}, escritos encima por {}:", en: "By hand: {} in {}, written over by {}:",
                hunks_of(r.manual.len()),
                files_of(paths.len()),
                changes_of(over.len())
            ),
            r.manual
                .iter()
                .map(|m| {
                    let at = match m.at.count {
                        0 | 1 => m.at.start.to_string(),
                        n => format!("{}-{}", m.at.start, m.at.start + n - 1),
                    };
                    let by = match who(&m.by) {
                        w if w.is_empty() => msg!(es: "(después solo borraron líneas)", en: "(only lines deleted later)").get().into(),
                        w => w,
                    };
                    format!("{}:{at}  {by}", clean(&m.path))
                })
                .collect(),
        ));
    }
    if !r.left.is_empty() {
        lists.push((
            tr!(es: "No se tocan ({}):", en: "Left alone ({}):", r.left.len()),
            r.left
                .iter()
                .map(|l| {
                    format!("{}  {} {}", clean(&l.path), l.why.text(), who(&l.by))
                        .trim_end()
                        .to_string()
                })
                .collect(),
        ));
    }
    if !r.uses.is_empty() {
        lists.push((
            tr!(es: "Nombres que desaparecen y aún se usan ({}):", en: "Names that go and are still used ({}):", r.uses.len()),
            r.uses
                .iter()
                .map(|(name, path, line)| format!("{}  {}:{line}", clean(name), clean(path)))
                .collect(),
        ));
    }

    let mut tail = Vec::new();
    let mut warnings: Vec<&str> = Vec::new();
    if r.migration {
        warnings.push(msg!(es: "hay una migración (no se toca: escribe una nueva)", en: "there is a migration (left alone: write a new one)").get());
    }
    if r.generated {
        warnings.push(msg!(es: "hay archivos generados (regenéralos)", en: "there are generated files (make them again)").get());
    }
    if r.api {
        warnings.push(msg!(es: "cambia la API (desaparecen nombres públicos)", en: "the API changes (public names go)").get());
    }
    for warning in warnings {
        tail.push(style::plain(
            &tr!(es: "Ojo: {warning}", en: "Note: {warning}"),
        ));
    }
    if r.grown() {
        tail.push(style::plain(&tr!(es: "Creció: {} posteriores frente a {} propias, {} encima", en: "It grew: {} written later against {} of its own, {} on top", lines_of(r.later), r.own, changes_of(r.stacked))));
    }
    if let Some(file) = &r.list_file {
        tail.push(style::plain(
            &tr!(es: "Lista completa: {}", en: "Full list: {}", clean(file)),
        ));
    }
    if status == Status::Prepared {
        tail.push(style::next(&match r.manual.is_empty() && r.left.is_empty() && r.uses.is_empty() {
            true => tr!(es: "prueba y {}", en: "test and {}", r.land),
            false => tr!(es: "quita a mano lo que queda, prueba y {}", en: "take out by hand what is left, test and {}", r.land),
        }));
    } else if r.nothing() {
    } else if r.grown() {
        tail.push(style::next(&tr!(es: "pregunta a la persona; si dice que sí: {}", en: "ask the person; if they say yes: {}", r.next)));
    } else {
        tail.push(style::next(&r.next));
    }

    // Each list takes its share of what the screen has left: the longest gives lines first.
    let mut shown: Vec<usize> = lists
        .iter()
        .map(|(_, items)| {
            if all {
                items.len()
            } else {
                items.len().min(LIST)
            }
        })
        .collect();
    if !all {
        // From here on nothing else is said, so the count holds.
        let said = NOTICE.swap(ANSWERING, Ordering::SeqCst) == SAID;
        let screen = SCREEN - usize::from(said);
        let room = screen.saturating_sub(head.len() + tail.len() + lists.len());
        let used = |shown: &[usize]| -> usize {
            shown
                .iter()
                .zip(&lists)
                .map(|(n, (_, items))| n + usize::from(*n < items.len()))
                .sum()
        };
        while used(&shown) > room {
            let Some(longest) = shown.iter_mut().max().filter(|n| **n > 1) else {
                break;
            };
            *longest -= 1;
        }
    }
    let mut text = head.concat();
    for ((header, items), n) in lists.iter().zip(shown) {
        text.push_str(&style::plain(header));
        for item in items.iter().take(n) {
            text.push_str(&style::plain(&format!("  {item}")));
        }
        if items.len() > n {
            text.push_str(&style::detail(
                &tr!(es: "  … y {} más", en: "  … and {} more", items.len() - n),
            ));
        }
    }
    text + &tail.concat()
}

fn to_json(r: &Report, status: Status) -> Value {
    let by = |by: &[(u64, String)]| -> Vec<Value> {
        by.iter()
            .map(|(tx, motive)| json!({"tx": tx, "motive": motive}))
            .collect()
    };
    json!({
        "status": status.code(),
        "changes": r.changes.iter().map(|(tx, motive)| json!({"tx": tx, "motive": motive})).collect::<Vec<_>>(),
        "tip": r.tip, "behind": r.behind, "folder": r.folder,
        "removed_lines": r.removed, "restored_lines": r.restored, "files": r.files,
        "deleted_files": r.deleted, "gone": r.gone,
        "manual": r.manual.iter().map(|m| json!({"path": m.path, "line": m.at.start, "lines": m.at.count, "by": by(&m.by)})).collect::<Vec<_>>(),
        "left": r.left.iter().map(|l| json!({"path": l.path, "reason": l.why.code(), "by": by(&l.by)})).collect::<Vec<_>>(),
        "uses": r.uses.iter().map(|(name, path, line)| json!({"name": name, "path": path, "line": line})).collect::<Vec<_>>(),
        "migration": r.migration, "generated": r.generated, "api": r.api,
        "grown": r.grown(), "later_lines": r.later, "own_lines": r.own, "later_changes": r.stacked,
        "list": r.list_file, "next": r.next, "land": r.land,
    })
}

fn say(line: &str) {
    if NOTICE
        .compare_exchange(QUIET, SAID, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
    {
        err(&format!("{line}\n"));
    }
}

/// Calls `then` once `after` has passed, unless what this returns is dropped first.
fn unless_done(after: Duration, then: impl FnOnce() + Send + 'static) -> mpsc::Sender<()> {
    let (done, waiting) = mpsc::channel();
    std::thread::spawn(move || {
        if waiting.recv_timeout(after) == Err(RecvTimeoutError::Timeout) {
            then();
        }
    });
    done
}

/// The pause a server that limits reads asks for.
fn busy_for(error: &Value) -> Option<Duration> {
    let asked = error["details"]["retry_after_s"].as_u64()?;
    (error["code"] == "Busy").then(|| Duration::from_secs(asked.clamp(1, 60)))
}

/// The added lines of `after` over `before`, as indexes of `after`.
fn added(before: &[u8], after: &[u8]) -> Vec<usize> {
    line_hunks(before, after)
        .iter()
        .flat_map(|h| h.b_start..h.b_end)
        .collect()
}

fn is_public(path: &str, line: &str, name: &str) -> bool {
    line.starts_with("pub ")
        || line.starts_with("export ")
        || (path.ends_with(".go") && name.starts_with(char::is_uppercase))
}

fn is_contract(path: &str) -> bool {
    let file = path.rsplit('/').next().unwrap_or(path);
    file.starts_with("openapi.") || file.ends_with(".proto")
}

/// Code whose names are followed: what `symbols` reads, and Go templates, which call Go.
fn is_searched(path: &str) -> bool {
    symbols::is_code(path) || path.ends_with(".templ")
}

/// Whether the names this file declares are followed: the searched code, and sqlc's queries, which
/// Go calls by their name.
fn declares(path: &str) -> bool {
    is_searched(path) || path.ends_with(".sql")
}

/// The name a line declares, `templ` components and sqlc queries included.
fn declared(path: &str, line: &str) -> Option<String> {
    if path.ends_with(".sql") {
        let query = line.trim_start().strip_prefix("-- name: ")?;
        return query.split_whitespace().next().map(str::to_string);
    }
    match line.trim_start().strip_prefix("templ ") {
        Some(rest) if path.ends_with(".templ") => {
            let name: String = rest
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            (!name.is_empty()).then_some(name)
        }
        _ => symbols::declared(path, line),
    }
}

/// Files that can name each other's definitions.
fn family(path: &str) -> &str {
    match path.rsplit_once('.').map_or("", |(_, e)| e) {
        "go" | "templ" | "sql" => "go",
        "js" | "jsx" | "mjs" | "ts" | "tsx" => "js",
        "c" | "cc" | "cpp" | "h" | "hpp" | "m" | "mm" => "c",
        "java" | "kt" | "scala" => "jvm",
        other => other,
    }
}

/// Whether `user` can use `name` as defined in `home`: a Go name in lower case stays in its
/// package.
fn sees(user: &str, home: &str, name: &str) -> bool {
    family(user) == family(home)
        && (family(home) != "go" || name.starts_with(char::is_uppercase) || dir(user) == dir(home))
}

fn dir(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(d, _)| d)
}

/// The packages a Go file or template imports: each path, and the name it is called by.
fn go_imports(text: &str) -> Vec<(String, String)> {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    imports("any.go", &lines)
        .into_iter()
        .filter_map(|(at, name)| Some((lines[at].split('"').nth(1)?.to_string(), name)))
        .collect()
}

/// Whether `code`, a line of `user`, can mean `word` as the changes defined it. A package-level Go
/// name is used bare in its directory, and elsewhere only qualified by what that file imports the
/// directory as: a field or another package's name of the same word is not it.
fn reaches(user: &str, own: &[Named], word: &str, code: &str, bound: &[(String, String)]) -> bool {
    own.iter().any(|d| {
        let home = dir(&d.path);
        let package_level = (d.path.ends_with(".go") || d.path.ends_with(".templ"))
            && !d.line.starts_with("func (");
        if !package_level || home.is_empty() || dir(user) == home {
            return true;
        }
        bound.iter().any(|(path, name)| {
            (path == home || path.ends_with(&format!("/{home}")))
                && code
                    .match_indices(&format!("{name}.{word}"))
                    .any(|(at, found)| {
                        let ident = |c: char| c.is_alphanumeric() || c == '_';
                        !code[..at].ends_with(ident) && !code[at + found.len()..].starts_with(ident)
                    })
        })
    })
}

/// The name an import line binds: a Go import spec or a Rust `use` of one item.
fn imported(path: &str, line: &str) -> Option<String> {
    let line = line.trim_end_matches(['\n', '\r']);
    let name = if path.ends_with(".go") {
        let spec = line
            .strip_prefix("import ")
            .or_else(|| line.strip_prefix('\t'))?;
        let (alias, quoted) = spec.split_once('"').filter(|(_, q)| q.ends_with('"'))?;
        let alias = alias.trim();
        if alias.is_empty() {
            let mut parts = quoted.trim_end_matches('"').rsplit('/');
            let last = parts.next()?;
            // `example.com/pkg/v3` is `pkg`, and so is `gopkg.in/pkg.v3`.
            let version =
                |v: &str| v.len() > 1 && v.starts_with('v') && v[1..].parse::<u32>().is_ok();
            let last = if version(last) { parts.next()? } else { last };
            match last.rsplit_once('.') {
                Some((name, v)) if version(v) => name,
                _ => last,
            }
        } else {
            alias
        }
    } else if path.ends_with(".rs") {
        let used = line.trim().strip_prefix("use ")?.strip_suffix(';')?;
        let used = used.rsplit_once(" as ").map_or(used, |(_, name)| name);
        used.rsplit("::").next()?
    } else {
        return None;
    };
    let word = !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_');
    (word && name != "_" && name != "self").then(|| name.to_string())
}

/// Whether `code`, without comments and strings, still uses what an import binds as `name`.
fn still_used(path: &str, code: &str, name: &str) -> bool {
    let go = path.ends_with(".go");
    let own = [format!("{name} :="), format!("var {name} ")];
    if go && own.iter().any(|d| code.contains(d.as_str())) {
        return false;
    }
    let ident = |c: char| c.is_alphanumeric() || c == '_';
    code.lines()
        .filter(|l| !l.trim_start().starts_with("use "))
        .any(|l| {
            l.match_indices(name).any(|(at, _)| {
                let (before, after) = (&l[..at], &l[at + name.len()..]);
                !before.ends_with(ident)
                    && if go {
                        !before.ends_with('.') && after.starts_with('.')
                    } else {
                        !after.starts_with(ident)
                    }
            })
        })
}

/// Whether `after` leaves brackets open or over in code that `before` had matched.
fn unbalances(path: &str, before: &[u8], after: &[u8]) -> bool {
    let open = |data: &[u8]| {
        let code = bare_code(path, &String::from_utf8_lossy(data));
        [('{', '}'), ('(', ')'), ('[', ']')]
            .map(|(a, b)| code.matches(a).count() as isize - code.matches(b).count() as isize)
    };
    is_searched(path) && open(before) == [0; 3] && open(after) != [0; 3]
}

/// The import lines of a file, with their place and the name each binds: Go's only inside its
/// import block, where a line that is just a string means nothing else.
fn imports(path: &str, lines: &[&str]) -> Vec<(usize, String)> {
    let go = path.ends_with(".go");
    let mut inside = false;
    let mut found = Vec::new();
    for (at, line) in lines.iter().enumerate() {
        match line.trim_end() {
            "import (" if go => inside = true,
            ")" => inside = false,
            _ if go && !inside && !line.starts_with("import ") => {}
            _ => found.extend(imported(path, line).map(|name| (at, name))),
        }
    }
    found
}

/// Adds the import lines of `from` that `becomes` uses and lacks: after the closest line above each
/// one that is there too. Returns how many.
fn add_imports(path: &str, from: &[u8], becomes: &mut Vec<u8>) -> usize {
    let (Ok(from), Ok(text)) = (std::str::from_utf8(from), std::str::from_utf8(becomes)) else {
        return 0;
    };
    let code = bare_code(path, text);
    let mut lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut bound: HashSet<String> = imports(path, &lines).into_iter().map(|i| i.1).collect();
    let old: Vec<&str> = from.split_inclusive('\n').collect();
    let mut added = 0;
    for (at, name) in imports(path, &old) {
        if bound.contains(&name) || !still_used(path, &code, &name) {
            continue;
        }
        let place = old[..at]
            .iter()
            .rev()
            .filter(|l| !l.trim().is_empty())
            .find_map(|above| lines.iter().position(|l| l == above));
        if let Some(place) = place {
            lines.insert(place + 1, old[at]);
            bound.insert(name);
            added += 1;
        }
    }
    if added > 0 {
        let joined = lines.concat();
        *becomes = joined.into_bytes();
    }
    added
}

/// Takes out the Go imports the removal brought back that nothing uses: Go does not build with
/// one. Returns how many.
fn drop_unused_imports(path: &str, tip: &[u8], becomes: &mut Vec<u8>) -> usize {
    let (true, Ok(tip), Ok(text)) = (
        path.ends_with(".go"),
        std::str::from_utf8(tip),
        std::str::from_utf8(becomes),
    ) else {
        return 0;
    };
    let code = bare_code(path, text);
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let was: HashSet<&str> = tip.split_inclusive('\n').collect();
    let unused: HashSet<usize> = imports(path, &lines)
        .into_iter()
        .filter(|(at, name)| !was.contains(lines[*at]) && !still_used(path, &code, name))
        .map(|i| i.0)
        .collect();
    if !unused.is_empty() {
        let joined: String = lines
            .iter()
            .enumerate()
            .filter(|(at, _)| !unused.contains(at))
            .map(|(_, l)| *l)
            .collect();
        *becomes = joined.into_bytes();
    }
    unused.len()
}

/// Whether a Go name the changes defined is a method: it is then used only after a dot, and a
/// variable of the same word is not it.
fn is_method(own: &[Named]) -> bool {
    own.iter()
        .all(|d| family(&d.path) == "go" && d.line.starts_with("func ("))
}

/// Whether `word` appears in `code` right after a dot.
fn dotted(code: &str, word: &str) -> bool {
    code.match_indices(word).any(|(at, _)| {
        code[..at].ends_with('.')
            && !code[at + word.len()..].starts_with(|c: char| c.is_alphanumeric() || c == '_')
    })
}

/// `text` with its comments and strings blanked: a word there uses nothing. By the line, so that
/// an apostrophe in a template costs no more than its line.
fn bare_code(path: &str, text: &str) -> String {
    let kind = family(path);
    let hash = matches!(kind, "py" | "rb" | "sh" | "ex");
    let slashes = !hash && kind != "lua";
    let mut out = String::with_capacity(text.len());
    // What closes the comment or string the scan is inside of.
    let mut until: Option<&str> = None;
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        if let Some(end) = until {
            if rest.starts_with(end) {
                until = None;
                rest = &rest[end.len()..];
                continue;
            }
            // A backslash keeps the next character inside, except in a Go raw string.
            if c == '\\' && matches!(end, "\"" | "'") {
                rest = &rest[1..];
                if let Some(next) = rest.chars().next().filter(|n| *n != '\n') {
                    rest = &rest[next.len_utf8()..];
                }
                continue;
            }
            // A plain string ends with its line; Rust's go on.
            if c == '\n' {
                out.push(c);
                if matches!(end, "\n" | "'") || (end == "\"" && kind != "rs") {
                    until = None;
                }
            }
            rest = &rest[c.len_utf8()..];
            continue;
        }
        let opened: Option<(usize, &str)> = if slashes && rest.starts_with("//") {
            Some((2, "\n"))
        } else if slashes && rest.starts_with("/*") {
            Some((2, "*/"))
        } else if (hash && c == '#') || (kind == "lua" && rest.starts_with("--")) {
            Some((1, "\n"))
        } else if kind == "py" && rest.starts_with("\"\"\"") {
            Some((3, "\"\"\""))
        } else if c == '"' {
            Some((1, "\""))
        } else if c == '`' && kind == "go" {
            Some((1, "`"))
        } else if c == '\'' && (kind != "rs" || rust_char(rest)) {
            Some((1, "'"))
        } else {
            None
        };
        match opened {
            // The newline that ends a comment is read again, to keep the line.
            Some((len, end)) => {
                until = Some(end);
                rest = &rest[len..];
                if end == "\n" {
                    let at = rest.find('\n').unwrap_or(rest.len());
                    rest = &rest[at..];
                    until = None;
                }
                out.push(' ');
            }
            None => {
                out.push(c);
                rest = &rest[c.len_utf8()..];
            }
        }
    }
    out
}

/// A `'` of Rust that opens a character, not a lifetime.
fn rust_char(rest: &str) -> bool {
    let mut after = rest.chars().skip(1);
    matches!(
        (after.next(), after.next()),
        (Some('\\'), _) | (Some(_), Some('\''))
    )
}

/// The code files of a folder, by their path in it, without what it ignores.
fn code_files(root: &Path) -> Vec<(String, PathBuf)> {
    let mut rules = Vec::new();
    let mut code = Vec::new();
    let mut dirs = vec![(String::new(), root.to_path_buf())];
    while let Some((at, dir)) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = format!("{at}{name}");
            if kind.is_dir() {
                if !is_builtin_ignored_name(&name) && name != "target" && name != "node_modules" {
                    dirs.push((format!("{path}/"), entry.path()));
                }
            } else if kind.is_file() {
                if RULE_FILES.contains(&name.as_str())
                    && let (Ok(rel), Ok(bytes)) = (RelPath::new(&path), std::fs::read(entry.path()))
                {
                    rules.push((rel, bytes));
                }
                if is_searched(&path) {
                    code.push((path, entry.path()));
                }
            }
        }
    }
    if let Ok(mut rules) = TreeRules::new(rules) {
        code.retain(|(path, _)| RelPath::new(path).is_ok_and(|p| !rules.is_ignored(&p)));
    }
    code.sort();
    code
}

/// Where the names the changes defined are still used in the folder, and which of them go: one
/// that is still defined somewhere else is no news.
fn search(
    root: &Path,
    names: &BTreeMap<String, Vec<Named>>,
) -> (Vec<(String, String, usize)>, BTreeSet<String>) {
    let mut uses = Vec::new();
    let mut defined = BTreeSet::new();
    // Files that keep the changes' own definition (a hunk or a file left to do, already listed):
    // what they use of it is part of that.
    let mut stays: HashSet<(String, String)> = HashSet::new();
    if !names.is_empty() {
        for (path, full) in code_files(root) {
            if std::fs::metadata(&full).map_or(true, |m| m.len() > SEARCH_BYTES) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&full) else {
                continue;
            };
            let bare = bare_code(&path, &text);
            let bound = if family(&path) == "go" {
                go_imports(&text)
            } else {
                Vec::new()
            };
            for (n, (line, code)) in text.lines().zip(bare.lines()).enumerate() {
                let mut seen: Vec<&str> = Vec::new();
                for word in code.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$')) {
                    let Some(own) = names.get(word).filter(|own| {
                        !seen.contains(&word) && own.iter().any(|d| sees(&path, &d.path, word))
                    }) else {
                        continue;
                    };
                    seen.push(word);
                    if declared(&path, line).as_deref() != Some(word) {
                        if (!is_method(own) || dotted(code, word))
                            && reaches(&path, own, word, code, &bound)
                        {
                            uses.push((word.to_string(), path.clone(), n + 1));
                        }
                    } else if own.iter().any(|d| d.path == path && d.line == line.trim()) {
                        stays.insert((word.to_string(), path.clone()));
                    } else {
                        defined.insert(word.to_string());
                    }
                }
            }
        }
    }
    uses.retain(|(name, path, _)| {
        !defined.contains(name) && !stays.contains(&(name.clone(), path.clone()))
    });
    uses.sort();
    let gone = names
        .keys()
        .filter(|n| !defined.contains(*n))
        .cloned()
        .collect();
    (uses, gone)
}

/// `path` under `root`, when nothing on the way leads elsewhere.
fn inside(root: &Path, path: &str) -> Option<PathBuf> {
    let rel = RelPath::new(path).ok()?;
    let mut at = root.to_path_buf();
    for part in rel.as_str().split('/') {
        if std::fs::symlink_metadata(&at).is_ok_and(|m| m.file_type().is_symlink()) && at != root {
            return None;
        }
        at.push(part);
    }
    Some(at)
}

/// Whether the folder holds what the change was worked out from.
fn as_expected(root: &Path, write: &Write) -> bool {
    let Some(full) = inside(root, &write.path) else {
        return false;
    };
    match (&write.held, std::fs::symlink_metadata(&full)) {
        (None, Err(e)) => e.kind() == std::io::ErrorKind::NotFound,
        (Some(held), Ok(meta)) => {
            meta.is_file() && std::fs::read(&full).is_ok_and(|now| now == *held)
        }
        _ => false,
    }
}

fn put(root: &Path, write: &Write) -> std::io::Result<()> {
    let full = root.join(&write.path);
    match &write.becomes {
        None => {
            std::fs::remove_file(&full)?;
            // The directories that only held it go too.
            let mut dir = full.parent();
            while let Some(d) = dir.filter(|d| *d != root) {
                if std::fs::remove_dir(d).is_err() {
                    break;
                }
                dir = d.parent();
            }
        }
        Some((data, executable)) => {
            if let Some(parent) = full.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mode = std::fs::metadata(&full)
                .map_or(if *executable { 0o755 } else { 0o644 }, |m| {
                    jig_fs::os::mode_of(&m) & 0o7777
                });
            let options = jig_fs::WriteOptions {
                mode,
                durable: false,
            };
            jig_fs::write_atomic(&full, data, options)?;
            jig_fs::os::set_mode(&full, mode)?;
        }
    }
    Ok(())
}

/// Runs `job` for each of `jobs`, several at a time; the first failure ends it.
fn together<J: Sync, T: Send>(
    jobs: &[J],
    job: impl Fn(&J) -> Result<T, Fail> + Sync,
) -> Result<Vec<T>, Fail> {
    let next = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let done: Vec<Mutex<Option<Result<T, Fail>>>> = jobs.iter().map(|_| Mutex::new(None)).collect();
    let spoken = lang::current();
    std::thread::scope(|scope| {
        for _ in 0..WORKERS.min(jobs.len()) {
            scope.spawn(|| {
                let _lang = lang::enter(Some(spoken));
                while !failed.load(Ordering::SeqCst) {
                    let at = next.fetch_add(1, Ordering::SeqCst);
                    let Some(one) = jobs.get(at) else {
                        break;
                    };
                    let result = job(one);
                    failed.fetch_or(result.is_err(), Ordering::SeqCst);
                    if let Ok(mut slot) = done[at].lock() {
                        *slot = Some(result);
                    }
                }
            });
        }
    });
    // A job never started comes after one that failed, so the failure is met first.
    done.into_iter()
        .filter_map(|slot| slot.into_inner().ok().flatten())
        .collect()
}

/// The command line that names this same project.
fn command(server: Option<&str>, project: Option<&str>) -> String {
    let mut line = "jig".to_string();
    for (flag, value) in [("--server", server), ("--project", project)] {
        if let Some(value) = value {
            line.push_str(&format!(" {flag} {}", clean(value)));
        }
    }
    line
}

impl App {
    pub(crate) fn remove(
        &self,
        project: &str,
        changes: &[String],
        prepare: bool,
        grown: bool,
        all: bool,
    ) -> u8 {
        let still = msg!(es: "sigo trabajando: con muchos archivos esto tarda", en: "still working: many files take a while")
            .get()
            .to_string();
        let _working = unless_done(STILL_AFTER, move || say(&still));
        match self.removal(project, changes, prepare, grown, all) {
            Ok(code) => code,
            Err(fail) => self.report(fail),
        }
    }

    /// One read, as it came: these strings are used as paths and contents, not only shown.
    fn ask(&self, op: &str, mut args: Value) -> Result<Value, Fail> {
        if let Some(trunk) = self.trunk_in_context() {
            args["trunk"] = json!(trunk);
        }
        if let Some(folder) = &self.folder
            && is_scoped(&self.cli.command)
        {
            args["from_folder"] = json!(folder.folder);
            args["folder_root"] = json!(folder.root);
        }
        let started = Instant::now();
        let mut last = Duration::ZERO;
        loop {
            let mut response = self
                .client
                .call(&new_request_id(), op, args.clone())
                .map_err(|u| Fail::Down(u.0))?;
            if response["ok"] == true {
                return Ok(response["result"].take());
            }
            // Further apart each time: many requests in flight must not hammer a server that
            // already said no.
            let pause = busy_for(&response["error"])
                .map(|asked| asked.max(last * 2).min(BUSY_PAUSE.max(asked)))
                .filter(|p| started.elapsed() + *p < BUSY_WAIT);
            let Some(pause) = pause else {
                return Err(Fail::Server {
                    error: response["error"].clone(),
                    response,
                });
            };
            say(msg!(es: "el servidor limita las lecturas: espero y sigo", en: "the server limits reads: waiting and going on").get());
            last = pause;
            std::thread::sleep(pause);
        }
    }

    /// Brings the tree of `@tx`, if it is not here yet.
    fn tree(&self, project: &str, tx: u64, trunk: &mut Trunk) -> Result<(), Fail> {
        if trunk.trees.contains_key(&tx) {
            return Ok(());
        }
        let mut args = json!({"project": project, "tx": tx});
        let mut bytes = Vec::new();
        loop {
            let page = self.ask("trunk_tree", args.clone())?;
            bytes.extend(page_of(&page["data"])?);
            let Some(next) = page["next"].as_u64() else {
                break;
            };
            args["offset"] = json!(next);
        }
        let tree = Manifest::from_bytes(&bytes).map_err(|_| unreadable())?;
        trunk.trees.insert(tx, tree);
        Ok(())
    }

    /// Brings the contents `wanted` of the tree of `@tx`, many in each answer.
    fn contents(
        &self,
        project: &str,
        tx: u64,
        wanted: &[Hash],
        trunk: &mut Trunk,
    ) -> Result<(), Fail> {
        let (mut at, mut offset, mut bytes) = (0, 0, Vec::new());
        while at < wanted.len() {
            let hashes: Vec<String> = wanted[at..].iter().take(BLOBS).map(Hash::to_hex).collect();
            let args = json!({"project": project, "tx": tx, "hashes": hashes, "offset": offset});
            let reply = self.ask("trunk_blobs", args)?;
            let before = (at, offset);
            for blob in reply["blobs"].as_array().into_iter().flatten() {
                bytes.extend(page_of(&blob["data"])?);
                if let Some(next) = blob["next"].as_u64() {
                    offset = next;
                    break;
                }
                let data = std::mem::take(&mut bytes);
                let hash = *wanted.get(at).ok_or_else(unreadable)?;
                if Hash::of(&data) != hash {
                    return Err(unreadable());
                }
                trunk.blobs.insert(hash, data);
                (at, offset) = (at + 1, 0);
            }
            if (at, offset) == before {
                return Err(unreadable());
            }
        }
        Ok(())
    }

    /// Reads the files of `keys` that are not read yet: the tree of each change, then its contents.
    fn fetch(
        &self,
        project: &str,
        keys: BTreeSet<(u64, String)>,
        trunk: &mut Trunk,
        files: &mut Files,
    ) -> Result<(), Fail> {
        let keys: Vec<(u64, String)> = keys
            .into_iter()
            .filter(|k| !files.contains_key(k))
            .collect();
        let mut wanted: BTreeMap<u64, Vec<Hash>> = BTreeMap::new();
        let mut asked = HashSet::new();
        for (tx, path) in &keys {
            self.tree(project, *tx, trunk)?;
            if let Some(e) = trunk.entry(*tx, path)
                && e.kind != EntryKind::Dir
                && e.size <= MAX_BYTES
                && !trunk.blobs.contains_key(&e.hash)
                && asked.insert(e.hash)
            {
                wanted.entry(*tx).or_default().push(e.hash);
            }
        }
        for (tx, hashes) in wanted {
            self.contents(project, tx, &hashes, trunk)?;
        }
        for (tx, path) in keys {
            let held = trunk.entry(tx, &path).map(|e| {
                let odd = match e.kind {
                    EntryKind::Symlink => Some(Odd::Link),
                    EntryKind::Dir => Some(Odd::Dir),
                    EntryKind::File { .. } => (e.size > MAX_BYTES).then_some(Odd::Huge),
                };
                // A huge file is not brought; one byte keeps it from looking empty.
                let data = match trunk.blobs.get(&e.hash) {
                    Some(data) => data.clone(),
                    None => vec![0; usize::from(odd == Some(Odd::Huge))],
                };
                Held {
                    data,
                    executable: matches!(e.kind, EntryKind::File { executable: true }),
                    odd,
                }
            });
            files.insert((tx, path), held);
        }
        Ok(())
    }

    /// Brings the records after `@after`, all of them: which paths each change touched.
    fn later(&self, project: &str, after: u64, trunk: &mut Trunk) -> Result<(), Fail> {
        if trunk.later.is_some() {
            return Ok(());
        }
        let mut args = json!({"project": project, "from": after + 1});
        let mut bytes = Vec::new();
        loop {
            let page = self.ask("trunk_records", args.clone())?;
            bytes.extend(page_of(&page["data"])?);
            if !page["next"].is_object() {
                break;
            }
            args["from"] = page["next"]["from"].clone();
            args["offset"] = page["next"]["offset"].clone();
        }
        let mut later = Vec::new();
        for line in bytes.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
            let mut record: Value = serde_json::from_slice(line).map_err(|_| unreadable())?;
            later.push(Later {
                tx: record["id"].as_u64().ok_or_else(unreadable)?,
                motive: record["motive"].as_str().unwrap_or("").to_string(),
                changes: serde_json::from_value(record["changes"].take())
                    .map_err(|_| unreadable())?,
            });
        }
        trunk.later = Some(later);
        Ok(())
    }

    fn change(&self, project: &str, token: &str) -> Result<Change, Fail> {
        let r = self.ask(
            "show",
            json!({"project": project, "tx": token, "diff": true, "stat": true}),
        )?;
        let renames: HashMap<&str, &str> = r["diff"]["files"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|f| f["op"] == "rename")
            .filter_map(|f| Some((f["path"].as_str()?, f["from"].as_str()?)))
            .collect();
        let renamed: HashSet<&str> = renames.values().copied().collect();
        let files = r["changes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| {
                let path = c["path"].as_str()?;
                let op = c["op"].as_str()?;
                // The old name of a rename is told with the new one.
                if op == "delete" && renamed.contains(path) {
                    return None;
                }
                let from = renames.get(path).map(|f| f.to_string());
                Some(Touched {
                    path: path.to_string(),
                    before: op != "add" || from.is_some(),
                    after: op != "delete",
                    from,
                    size: c["size"].as_u64().unwrap_or(0),
                    hash: c["hash"].as_str().map(str::to_string),
                })
            })
            .collect();
        let brought_back_by = r["links"]["in"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|l| l["kind"] == "reapplies")
            .and_then(|l| l["tx"].as_u64());
        Ok(Change {
            tx: r["tx"].as_u64().unwrap_or(0),
            parent: r["parent"].as_u64().unwrap_or(0),
            motive: r["motive"].as_str().unwrap_or("").to_string(),
            revert_of: r["kind"]["of"].is_u64(),
            reverted_by: r["reverted_by"].as_u64(),
            brought_back_by,
            count: r["files"].as_u64().unwrap_or(0),
            files,
        })
    }

    /// Which of `txs` a later change already took out, by the task it landed with.
    fn removed_already(&self, project: &str, txs: &[u64]) -> Result<Vec<(u64, u64, String)>, Fail> {
        let oldest = txs.iter().copied().min().unwrap_or(0);
        let mut before = None;
        let mut found: Vec<(u64, u64, String)> = Vec::new();
        for _ in 0..5 {
            let mut args = json!({"project": project, "after": oldest, "task": format!("{TASK} @"), "limit": 1000});
            if let Some(before) = before {
                args["before"] = json!(before);
            }
            let r = self.ask("log", args)?;
            for record in r["records"].as_array().into_iter().flatten() {
                // One that was reverted took nothing out in the end.
                if !record["reverted_by"].is_null() || record["kind"]["of"].is_u64() {
                    continue;
                }
                let by = record["tx"].as_u64().unwrap_or(0);
                for tx in removed_by(record["task"].as_str().unwrap_or("")) {
                    if txs.contains(&tx) && by > tx && !found.iter().any(|(t, ..)| *t == tx) {
                        let motive = record["motive"].as_str().unwrap_or("").to_string();
                        found.push((tx, by, motive));
                    }
                }
            }
            before = r["next_before"].as_u64();
            if before.is_none() {
                break;
            }
        }
        Ok(found)
    }

    /// The files of the diff of `@tx`, renames paired; each change is asked for once.
    fn files_of<'a>(
        &self,
        project: &str,
        tx: u64,
        shown: &'a mut HashMap<u64, Value>,
    ) -> Result<&'a [Value], Fail> {
        let shown = match shown.entry(tx) {
            Entry::Occupied(seen) => seen.into_mut(),
            Entry::Vacant(unseen) => {
                let args = json!({"project": project, "tx": tx, "diff": true, "stat": true});
                unseen.insert(self.ask("show", args)?)
            }
        };
        Ok(shown["diff"]["files"].as_array().map_or(&[], Vec::as_slice))
    }

    /// The changes after `oldest` that wrote the file at `path` of the tip, newest first, back
    /// through renames: the walk of `blame`. `None` when the records do not join up (a reader of a
    /// public project is not told of hidden files).
    fn wrote(
        &self,
        project: &str,
        (path, now): (&str, Hash),
        (oldest, tip): (u64, u64),
        trunk: &Trunk,
        shown: &mut HashMap<u64, Value>,
    ) -> Result<Option<Vec<Wrote>>, Fail> {
        let later = trunk.later.as_deref().unwrap_or_default();
        let (mut path, mut now, mut upto) = (path.to_string(), now, tip);
        let mut steps: Vec<Wrote> = Vec::new();
        let mut hops = 0;
        let mut at = later.len();
        while at > 0 {
            at -= 1;
            let record = &later[at];
            let tx = record.tx;
            let Some(op) = record.of(&path).filter(|_| tx <= upto) else {
                continue;
            };
            let (after, before) = match op {
                // A delete between two lives of the file: the live one starts at the next add.
                ChangeOp::Delete(_) => continue,
                ChangeOp::Modify { from, to } => (to.hash, Some(from.hash)),
                ChangeOp::Add(born) => {
                    let gone = record
                        .changes
                        .iter()
                        .any(|c| matches!(c.op, ChangeOp::Delete(_)));
                    let from = match gone && hops < BLAME_HOPS {
                        true => self
                            .files_of(project, tx, shown)?
                            .iter()
                            .find(|f| f["op"] == "rename" && f["path"] == path.as_str())
                            .and_then(|f| f["from"].as_str()),
                        false => None,
                    };
                    let old = from.and_then(|from| match record.of(from) {
                        Some(ChangeOp::Delete(old)) => Some((from.to_string(), old.hash)),
                        _ => None,
                    });
                    (
                        born.hash,
                        old.map(|(from, hash)| {
                            path = from;
                            hops += 1;
                            hash
                        }),
                    )
                }
            };
            if after != now {
                return Ok(None);
            }
            // The version before is in every tree since the change that left it there.
            if let Some(Wrote {
                before: Some((_, first, _)),
                ..
            }) = steps.last_mut()
            {
                *first = tx;
            }
            steps.push(Wrote {
                tx,
                before: before.map(|hash| (hash, oldest, tx - 1)),
            });
            let Some(before) = before else {
                break;
            };
            (now, upto) = (before, tx - 1);
        }
        Ok(Some(steps))
    }

    /// Who wrote every line of the files `paths` of the tip, as far as the changes after `oldest`
    /// go. A file whose history cannot be read is left out. All the versions of all the files are
    /// brought together, from as few trees as hold them.
    fn authors(
        &self,
        project: &str,
        paths: &[String],
        (oldest, tip): (u64, u64),
        trunk: &mut Trunk,
        shown: &mut HashMap<u64, Value>,
    ) -> Result<HashMap<String, Vec<Option<u64>>>, Fail> {
        if paths.is_empty() {
            return Ok(HashMap::new());
        }
        self.later(project, oldest, trunk)?;
        let mut walks = Vec::new();
        for path in paths {
            let Some(entry) = trunk.entry(tip, path).copied() else {
                continue;
            };
            let text = matches!(entry.kind, EntryKind::File { .. })
                && entry.size <= MAX_BYTES
                && trunk
                    .blobs
                    .get(&entry.hash)
                    .is_some_and(|d| !d[..d.len().min(8192)].contains(&0));
            if !text {
                continue;
            }
            if let Some(steps) =
                self.wrote(project, (path, entry.hash), (oldest, tip), trunk, shown)?
            {
                walks.push((path.clone(), entry.hash, steps));
            }
        }
        let mut wanted: Vec<(u64, u64, Hash)> = walks
            .iter()
            .flat_map(|(_, _, steps)| steps.iter().filter_map(|s| s.before))
            .filter(|(hash, ..)| !trunk.blobs.contains_key(hash))
            .map(|(hash, first, last)| (last, first, hash))
            .collect();
        wanted.sort();
        let mut trees: Vec<(u64, Vec<Hash>)> = Vec::new();
        let mut asked = HashSet::new();
        for (last, first, hash) in wanted {
            if !asked.insert(hash) {
                continue;
            }
            match trees.last_mut().filter(|(tx, _)| *tx >= first) {
                Some((_, hashes)) => hashes.push(hash),
                None => trees.push((last, vec![hash])),
            }
        }
        for (tx, hashes) in trees {
            match self.contents(project, tx, &hashes, trunk) {
                // Without them the hunks are still told, only not by whom.
                Ok(()) | Err(Fail::Server { .. }) => {}
                Err(fail) => return Err(fail),
            }
        }
        let mut authors = HashMap::new();
        for (path, now, steps) in walks {
            let read = |step: &Wrote| {
                let before = match step.before {
                    Some((hash, ..)) => Some(trunk.blobs.get(&hash).ok_or(())?.clone()),
                    None => None,
                };
                Ok::<_, ()>(Step {
                    tx: step.tx,
                    before,
                })
            };
            let Some(current) = trunk.blobs.get(&now) else {
                continue;
            };
            if let Ok(lines) = owners(current, steps.iter().map(read)) {
                authors.insert(path, lines);
            }
        }
        Ok(authors)
    }

    /// Where a file that was at `path` after `since` is now: its new name, or the change that left
    /// nothing to follow. `None` when the change that moved it is one of those being removed.
    #[allow(clippy::type_complexity)]
    fn follow(
        &self,
        project: &str,
        (path, since): (&str, u64),
        tip: u64,
        group: &[u64],
        shown: &mut HashMap<u64, Value>,
        trunk: &mut Trunk,
    ) -> Result<Option<Result<String, u64>>, Fail> {
        let (mut path, mut since) = (path.to_string(), since);
        self.later(project, group.iter().copied().min().unwrap_or(tip), trunk)?;
        for _ in 0..HOPS {
            let Some(tx) = trunk.touched(&path, since) else {
                return Ok(Some(Err(since)));
            };
            if group.contains(&tx) {
                return Ok(None);
            }
            let files = self.files_of(project, tx, shown)?;
            let next = files
                .iter()
                .find(|f| f["op"] == "rename" && f["from"] == path.as_str())
                .and_then(|f| f["path"].as_str());
            let Some(next) = next else {
                return Ok(Some(Err(tx)));
            };
            (path, since) = (next.to_string(), tx);
            if trunk.entry(tip, &path).is_some() {
                return Ok(Some(Ok(path)));
            }
        }
        Ok(Some(Err(since)))
    }

    /// What removing `changes` (newest first) from the trunk as it is at `tip` takes.
    fn plan(&self, project: &str, changes: &[Change], tip: u64) -> Result<Plan, Fail> {
        let group: Vec<u64> = changes.iter().map(|c| c.tx).collect();
        let oldest = group.iter().copied().min().unwrap_or(tip);
        let mut report = Report {
            changes: changes
                .iter()
                .rev()
                .map(|c| (c.tx, c.motive.clone()))
                .collect(),
            tip,
            behind: tip.saturating_sub(oldest),
            ..Report::default()
        };
        let mut files = Files::new();
        let mut trunk = Trunk::default();
        let mut keys = BTreeSet::new();
        for c in changes {
            for f in c.files.iter().filter(|f| f.size <= MAX_BYTES) {
                if f.before {
                    keys.insert((c.parent, f.from.clone().unwrap_or_else(|| f.path.clone())));
                }
                keys.insert((tip, f.path.clone()));
                if let Some(from) = &f.from {
                    keys.insert((tip, from.clone()));
                }
            }
        }
        self.fetch(project, keys, &mut trunk, &mut files)?;

        // Files that are not where the change left them: renamed or deleted later.
        let mut moved: HashMap<String, String> = HashMap::new();
        let mut lost: HashMap<String, u64> = HashMap::new();
        let mut shown = HashMap::new();
        for c in changes {
            for f in c.files.iter().filter(|f| f.after && f.size <= MAX_BYTES) {
                if moved.contains_key(&f.path)
                    || lost.contains_key(&f.path)
                    || files
                        .get(&(tip, f.path.clone()))
                        .is_some_and(Option::is_some)
                {
                    continue;
                }
                match self.follow(
                    project,
                    (&f.path, c.tx),
                    tip,
                    &group,
                    &mut shown,
                    &mut trunk,
                )? {
                    Some(Ok(path)) => {
                        moved.insert(f.path.clone(), path);
                    }
                    Some(Err(by)) => {
                        lost.insert(f.path.clone(), by);
                    }
                    None => {}
                }
            }
        }

        // What each change left, where it is not what the tip holds.
        let mut keys = BTreeSet::new();
        for c in changes {
            for f in c.files.iter().filter(|f| f.after && f.size <= MAX_BYTES) {
                let now = moved.get(&f.path).unwrap_or(&f.path);
                keys.insert((tip, now.clone()));
                let at_tip = trunk.entry(tip, now).map(|e| e.hash.to_hex());
                if !lost.contains_key(&f.path) && at_tip != f.hash {
                    keys.insert((c.tx, f.path.clone()));
                }
            }
        }
        self.fetch(project, keys, &mut trunk, &mut files)?;

        let mut state: BTreeMap<String, (Option<Lines>, bool)> = BTreeMap::new();
        let mut names: BTreeMap<String, Vec<Named>> = BTreeMap::new();
        let mut existed: HashSet<String> = HashSet::new();
        let mut clashes: Vec<(String, Span)> = Vec::new();
        let mut left: Vec<(String, Why)> = Vec::new();
        // Lines taken and brought back in each file edited by hunks.
        let mut edited: BTreeMap<String, (usize, usize)> = BTreeMap::new();
        for c in changes {
            for f in &c.files {
                let path = moved.get(&f.path).unwrap_or(&f.path).clone();
                if is_contract(&path) {
                    report.api = true;
                }
                if f.size > MAX_BYTES {
                    left.push((path, Why::Huge));
                    continue;
                }
                let old_name = f.from.clone().unwrap_or_else(|| f.path.clone());
                let before = f
                    .before
                    .then(|| {
                        files
                            .get(&(c.parent, old_name.clone()))
                            .and_then(Option::as_ref)
                    })
                    .flatten();
                let after = f
                    .after
                    .then(|| {
                        files
                            .get(&(c.tx, f.path.clone()))
                            .or_else(|| files.get(&(tip, path.clone())))
                            .and_then(Option::as_ref)
                    })
                    .flatten();
                for name in std::iter::once(&path).chain(f.from.as_ref()) {
                    state.entry(name.clone()).or_insert_with(|| {
                        let at_tip = files.get(&(tip, name.clone())).and_then(Option::as_ref);
                        (
                            at_tip.map(|h| Lines::of_tip(&h.data)),
                            at_tip.is_some_and(|h| h.executable),
                        )
                    });
                }
                let tip_odd = files
                    .get(&(tip, path.clone()))
                    .and_then(Option::as_ref)
                    .and_then(|h| h.odd);
                let odd = before
                    .and_then(|h| h.odd)
                    .or(after.and_then(|h| h.odd))
                    .or(tip_odd);
                match odd {
                    Some(Odd::Dir) => continue,
                    Some(Odd::Link) => {
                        left.push((path, Why::Link));
                        continue;
                    }
                    Some(Odd::Huge) => {
                        left.push((path, Why::Huge));
                        continue;
                    }
                    None => {}
                }
                if f.from.as_deref().is_some_and(is_migration) {
                    left.push((path, Why::Migration));
                    continue;
                }
                if let Some(&by) = lost.get(&f.path)
                    && state[&path].0.is_none()
                {
                    left.push((path, Why::Gone(by)));
                    continue;
                }
                let (data_before, data_after) = (
                    before.map(|h| h.data.as_slice()),
                    after.map(|h| h.data.as_slice()),
                );
                let now = state[&path].0.clone();
                // A rename is taken back as its two halves, and only if the new file is as it was.
                let outcome = match f.from {
                    Some(_) => undo_file(&path, None, data_after, now.as_ref()),
                    None => undo_file(&path, data_before, data_after, now.as_ref()),
                };
                let kept = matches!(outcome, Outcome::Keep(_));
                match outcome {
                    Outcome::Nothing => {}
                    Outcome::Delete(lines) => {
                        match (&f.from, data_before) {
                            (Some(from), Some(was)) => match &state[from].0 {
                                Some(there) if there.bytes() != was => {
                                    left.push((from.clone(), Why::Occupied));
                                    continue;
                                }
                                there => {
                                    if there.is_none() {
                                        let exec = before.is_some_and(|h| h.executable);
                                        state.insert(
                                            from.clone(),
                                            (Some(Lines::brought_back(was)), exec),
                                        );
                                    }
                                    // A file that only moved loses no line.
                                    report.removed +=
                                        if data_after == Some(was) { 0 } else { lines };
                                }
                            },
                            _ => report.removed += lines,
                        }
                        if let Some(s) = state.get_mut(&path) {
                            s.0 = None;
                        }
                    }
                    Outcome::Restore => {
                        let was = data_before.unwrap_or_default();
                        report.restored += split_lines(was).len();
                        let exec = before.is_some_and(|h| h.executable);
                        state.insert(path.clone(), (Some(Lines::brought_back(was)), exec));
                    }
                    Outcome::Edit(inversion) => {
                        report.removed += inversion.removed;
                        report.restored += inversion.restored;
                        report.gone += inversion.gone;
                        let counts = edited.entry(path.clone()).or_default();
                        counts.0 += inversion.removed;
                        counts.1 += inversion.restored;
                        clashes.extend(inversion.clashes.iter().map(|at| (path.clone(), *at)));
                        if data_before == data_after
                            && before.map(|h| h.executable) != after.map(|h| h.executable)
                        {
                            left.push((path.clone(), Why::Mode));
                        }
                        if let Some(s) = state.get_mut(&path) {
                            s.0 = Some(inversion.text);
                        }
                    }
                    Outcome::Keep(reason) => {
                        let why = match reason {
                            Kept::Migration => Why::Migration,
                            Kept::Generated => Why::Generated,
                            Kept::Binary => Why::Binary,
                            Kept::ChangedSince if f.from.is_some() => Why::Renamed,
                            Kept::ChangedSince => Why::Changed,
                            Kept::Occupied => Why::Occupied,
                        };
                        left.push((path.clone(), why));
                    }
                }
                // What the change wrote of its own, and the names it gave. What is not going
                // (a migration, a generated file) does not count.
                let going = !kept
                    || left
                        .last()
                        .is_some_and(|(_, w)| matches!(w, Why::Changed | Why::Renamed));
                if let (true, Some(made)) = (going, data_after) {
                    let was = data_before.unwrap_or_default();
                    let lines = split_lines(made);
                    let new = added(was, made);
                    report.own += new.len();
                    if declares(&path) {
                        for line in split_lines(was) {
                            existed.extend(declared(&path, &String::from_utf8_lossy(line)));
                        }
                        for n in new {
                            let line = String::from_utf8_lossy(lines[n]);
                            let line = line.trim_end();
                            if let Some(name) = declared(&path, line) {
                                let public = is_public(&path, line.trim(), &name);
                                names.entry(name).or_default().push(Named {
                                    path: path.clone(),
                                    line: line.trim().to_string(),
                                    public,
                                });
                            }
                        }
                    }
                }
            }
        }
        // Hunks apply one by one: a closing brace can go while the one it closes waits for a
        // person. Such a file is left as it is, for the folder to go on building.
        for (path, (removed, restored)) in edited {
            let held = files.get(&(tip, path.clone())).and_then(Option::as_ref);
            let (Some(held), Some((now, _))) = (held, state.get_mut(&path)) else {
                continue;
            };
            if now
                .as_ref()
                .is_some_and(|l| unbalances(&path, &held.data, &l.bytes()))
            {
                *now = Some(Lines::of_tip(&held.data));
                report.removed = report.removed.saturating_sub(removed);
                report.restored = report.restored.saturating_sub(restored);
                left.push((path, Why::Unbalanced));
            }
        }
        names.retain(|name, _| {
            name.len() >= 4
                && !GENERIC.contains(&name.to_ascii_lowercase().as_str())
                && !existed.contains(name)
        });
        report.api |= names.values().flatten().any(|d| d.public);
        report.migration = left.iter().any(|(_, w)| *w == Why::Migration);
        report.generated = left.iter().any(|(_, w)| *w == Why::Generated);
        self.attribute(
            project,
            &group,
            clashes,
            left,
            &mut report,
            (&mut trunk, &mut shown),
        )?;

        let mut writes = Vec::new();
        for (path, (now, executable)) in state {
            let held = files
                .get(&(tip, path.clone()))
                .and_then(Option::as_ref)
                .map(|h| h.data.clone());
            let mut becomes = now.map(|l| l.bytes());
            if let (Some(held), Some(data)) = (&held, &mut becomes) {
                // Imports follow what stays: the tip's that is still used, the old file's that
                // the restored lines need, and no restored one that nothing uses.
                report.removed -= add_imports(&path, held, data).min(report.removed);
                let old = changes
                    .last()
                    .and_then(|c| files.get(&(c.parent, path.clone())));
                if let Some(Some(old)) = old {
                    report.restored += add_imports(&path, &old.data, data);
                }
                report.restored -= drop_unused_imports(&path, held, data).min(report.restored);
            }
            if held == becomes {
                continue;
            }
            report.deleted += usize::from(becomes.is_none());
            writes.push(Write {
                path,
                held,
                becomes: becomes.map(|data| (data, executable)),
            });
        }
        report.files = writes.len();
        Ok(Plan {
            report,
            writes,
            names,
        })
    }

    /// Who wrote over what is left to do, in those files only.
    fn attribute(
        &self,
        project: &str,
        group: &[u64],
        clashes: Vec<(String, Span)>,
        left: Vec<(String, Why)>,
        report: &mut Report,
        (trunk, shown): (&mut Trunk, &mut HashMap<u64, Value>),
    ) -> Result<(), Fail> {
        let grown = |why: &Why| matches!(why, Why::Changed | Why::Renamed);
        let paths: BTreeSet<String> = clashes
            .iter()
            .map(|(p, _)| p.clone())
            .chain(
                left.iter()
                    .filter(|(_, w)| grown(w))
                    .map(|(p, _)| p.clone()),
            )
            .collect();
        let paths: Vec<String> = paths.into_iter().collect();
        let oldest = group.iter().copied().min().unwrap_or(0);
        let authors = self.authors(project, &paths, (oldest, report.tip), trunk, shown)?;
        let mut stacked = BTreeSet::new();
        // The later changes in lines `from..=to` of `path`, the one with most lines first.
        let mut later_in = |path: &str, from: u64, to: u64| -> (Vec<(u64, String)>, usize) {
            let mut lines: BTreeMap<u64, (u64, String)> = BTreeMap::new();
            let owners = authors.get(path).map_or(&[][..], Vec::as_slice);
            let skipped = usize::try_from(from.saturating_sub(1)).unwrap_or(usize::MAX);
            let taken = usize::try_from(to.saturating_add(1).saturating_sub(from.max(1)))
                .unwrap_or(usize::MAX);
            for tx in owners.iter().skip(skipped).take(taken).flatten().copied() {
                if tx <= oldest || group.contains(&tx) {
                    continue;
                }
                lines
                    .entry(tx)
                    .or_insert_with(|| (0, motive_of(trunk, tx)))
                    .0 += 1;
            }
            stacked.extend(lines.keys().copied());
            let total: u64 = lines.values().map(|(n, _)| n).sum();
            let mut by: Vec<(u64, (u64, String))> = lines.into_iter().collect();
            by.sort_by_key(|(tx, (n, _))| (std::cmp::Reverse(*n), *tx));
            (
                by.into_iter()
                    .map(|(tx, (_, motive))| (tx, motive))
                    .collect(),
                total as usize,
            )
        };
        for (path, at) in clashes {
            let from = at.start as u64;
            let (by, lines) = later_in(&path, from, from + at.count.saturating_sub(1) as u64);
            report.later += if at.count == 0 { 0 } else { lines };
            report.manual.push(Manual { path, at, by });
        }
        for (path, why) in left {
            let by = if grown(&why) {
                let (by, lines) = later_in(&path, 1, u64::MAX);
                report.later += lines;
                by
            } else {
                Vec::new()
            };
            report.left.push(Left { path, why, by });
        }
        report
            .manual
            .sort_by(|a, b| (&a.path, a.at.start).cmp(&(&b.path, b.at.start)));
        report.stacked = stacked.len();
        Ok(())
    }

    /// A refusal of `jig remove` itself.
    fn refuse(&self, reason: &str, message: &str, details: Value, code: u8) -> u8 {
        if self.cli.json {
            let mut details = details;
            details["reason"] = json!(reason);
            json_error("InvalidArgument", message, details);
        } else {
            let word = if matches!(reason, "folder_exists" | "write_failed" | "no_folder") {
                msg!(es: "Sin preparar", en: "Not prepared")
            } else {
                msg!(es: "Sin quitar", en: "Not removed")
            };
            let word = style::bad(word.get());
            err(&style::head(word, message));
        }
        code
    }

    /// Changes removed already: said first, and nothing is prepared.
    fn already(
        &self,
        done: &[(u64, Value, String)],
        back: &[u64],
        txs: &[u64],
        prepare: bool,
    ) -> u8 {
        if self.cli.json {
            let changes: Vec<&Value> = done.iter().map(|d| &d.1).collect();
            out(&format!(
                "{}\n",
                json!({"ok": true, "result": {"status": "already", "changes": changes}})
            ));
        } else {
            let mut text = String::new();
            for (n, (tx, _, why)) in done.iter().enumerate() {
                let word = tr!(es: "Ya quitado @{tx}", en: "Already removed @{tx}");
                if n == 0 {
                    let word = if prepare {
                        style::bad(&word)
                    } else {
                        style::good(&word)
                    };
                    text.push_str(&style::head(word, why));
                } else {
                    text.push_str(&style::plain(&format!("{word}  {why}")));
                }
            }
            // What is still to remove: the others asked for, and what brought one back.
            let mut rest: Vec<u64> = txs
                .iter()
                .copied()
                .filter(|t| !done.iter().any(|d| d.0 == *t))
                .chain(back.iter().copied())
                .collect();
            rest.sort_unstable();
            rest.dedup();
            if !rest.is_empty() {
                let jig = command(self.cli.server.as_deref(), self.cli.project.as_deref());
                let rest: Vec<String> = rest.iter().map(|t| format!("@{t}")).collect();
                text.push_str(&style::next(&format!("{jig} remove {}", rest.join(" "))));
            }
            out(&text);
        }
        if prepare { EXIT_NOTHING } else { 0 }
    }

    fn removal(
        &self,
        project: &str,
        args: &[String],
        prepare: bool,
        grown: bool,
        all: bool,
    ) -> Result<u8, Fail> {
        // First and alone: it starts `jigd` if it must.
        let log = self.ask("log", json!({"project": project, "limit": 1}))?;
        let tip = log["tip"].as_u64().unwrap_or(0);
        let tokens = match asked(args, tip) {
            Ok(tokens) => tokens,
            Err(message) => return Ok(self.refuse("too_many", &message, json!({}), EXIT_USAGE)),
        };
        let mut changes = together(&tokens, |t| self.change(project, t))?;
        changes.sort_by_key(|c| std::cmp::Reverse(c.tx));
        changes.dedup_by_key(|c| c.tx);
        for c in &changes {
            let tx = c.tx;
            let message = if c.parent == 0 {
                tr!(es: "@{tx} es el primer cambio del tronco: no hay un antes al que volver.", en: "@{tx} is the first change of the trunk: there is no before to go back to.")
            } else if c.revert_of {
                tr!(es: "@{tx} es una reversión: para recuperar lo que deshizo usa jig reapply.", en: "@{tx} is a revert: to get back what it undid use jig reapply.")
            } else {
                continue;
            };
            return Ok(self.refuse("not_removable", &message, json!({"tx": tx}), EXIT_USAGE));
        }
        let count: u64 = changes.iter().map(|c| c.count).sum();
        if count > MAX_FILES as u64 {
            let message = tr!(es: "Esos cambios tocan {count} archivos y jig remove llega a {MAX_FILES}: no sigo. Mira jig show @N y quítalo por partes.", en: "Those changes touch {count} files and jig remove goes up to {MAX_FILES}: stopping. See jig show @N and remove it in parts.");
            return Ok(self.refuse("too_big", &message, json!({"files": count}), EXIT_OTHER));
        }
        let txs: Vec<u64> = changes.iter().map(|c| c.tx).collect();
        let mut done: Vec<(u64, Value, String)> = Vec::new();
        let mut back: Vec<u64> = Vec::new();
        for c in &changes {
            if let Some(by) = c.reverted_by {
                let why = match c.brought_back_by {
                    Some(again) => {
                        tr!(es: "lo revirtió @{by} y volvió con @{again}", en: "@{by} reverted it and it came back with @{again}")
                    }
                    None => tr!(es: "lo revirtió @{by}", en: "@{by} reverted it"),
                };
                back.extend(c.brought_back_by);
                done.push((c.tx, json!({"tx": c.tx, "reverted_by": by}), why));
            }
        }
        if done.is_empty() {
            for (tx, by, motive) in self.removed_already(project, &txs)? {
                let why = tr!(es: "en @{by} «{}»", en: "in @{by} “{}”", short(&motive));
                done.push((tx, json!({"tx": tx, "removed_by": by}), why));
            }
        }
        if !done.is_empty() {
            return Ok(self.already(&done, &back, &txs, prepare));
        }

        let mut plan = self.plan(project, &changes, tip)?;
        self.commands(&mut plan.report, &txs);
        if !prepare {
            self.say(&plan.report, Status::Report, all);
            return Ok(0);
        }
        if plan.report.grown() && !grown {
            return Ok(self.ask_first(&plan.report, all));
        }
        if plan.report.nothing() {
            self.say(&plan.report, Status::Report, all);
            return Ok(EXIT_NOTHING);
        }
        self.prepare(project, &changes, plan, grown, all)
    }

    fn commands(&self, report: &mut Report, txs: &[u64]) {
        let jig = command(self.cli.server.as_deref(), self.cli.project.as_deref());
        let mut oldest = txs.to_vec();
        oldest.sort_unstable();
        let named: Vec<String> = oldest.iter().map(|t| format!("@{t}")).collect();
        let grown = if report.grown() { " --grown" } else { "" };
        report.next = format!("{jig} remove {} --prepare{grown}", named.join(" "));
        let links: Vec<String> = oldest.iter().map(|t| format!("--relates @{t}")).collect();
        let why = msg!(es: "por qué", en: "why").get();
        report.land = format!("jig land \"{why}\" {}", links.join(" "));
    }

    fn say(&self, report: &Report, status: Status, all: bool) {
        if self.cli.json {
            out(&format!(
                "{}\n",
                json!({"ok": true, "result": to_json(report, status)})
            ));
        } else {
            out(&render(report, status, all));
        }
    }

    /// `--prepare` of what has grown, without `--grown`: no folder is made.
    fn ask_first(&self, report: &Report, all: bool) -> u8 {
        if self.cli.json {
            let message = msg!(es: "La función creció: no preparo nada sin --grown. Pregunta a la persona.", en: "The feature grew: nothing is prepared without --grown. Ask the person.").get();
            json_error(
                "InvalidArgument",
                message,
                json!({"reason": "grown", "report": to_json(report, Status::Grown)}),
            );
        } else {
            out(&render(report, Status::Grown, all));
        }
        EXIT_OTHER
    }

    fn prepare(
        &self,
        project: &str,
        changes: &[Change],
        mut plan: Plan,
        grown: bool,
        all: bool,
    ) -> Result<u8, Fail> {
        let txs: Vec<u64> = changes.iter().map(|c| c.tx).collect();
        let (model, human) = (self.declared_model(), self.declared_human());
        let started = self.request(
            "start",
            json!({"project": project, "task": task_of(&txs), "agent": self.start_agent(), "model": model, "human": human, "responsible": self.declared_responsible(), "responsible_kind": self.declared_responsible_kind()}),
        )?;
        let started = &started["result"];
        let (Some(path), Some(base)) = (started["path"].as_str(), started["base_tx"].as_u64())
        else {
            let message = msg!(es: "La respuesta de start no dice qué carpeta es: mira jig folders.", en: "The answer of start does not say which folder it is: see jig folders.").get();
            return Ok(self.refuse("no_folder", message, json!({}), EXIT_OTHER));
        };
        let root = PathBuf::from(path);
        // Nothing is written over work that may be there.
        if started["status"] == "existing" {
            let message = tr!(es: "ya hay una carpeta para esta retirada y no escribo nada en ella\n  {}\n  Si está preparada, termínala; para rehacerla, suéltala y repite:\n  cd {} && jig release --discard", en: "there is a folder for this removal already, nothing is written in it\n  {}\n  If it is prepared, finish it; to redo it, let it go and run this again:\n  cd {} && jig release --discard", clean(path), clean(path));
            return Ok(self.refuse(
                "folder_exists",
                &message,
                json!({"folder": path}),
                EXIT_OTHER,
            ));
        }
        let held = |message: String| tr!(es: "{message}\n  La carpeta quedó, suéltala:\n  cd {} && jig release --discard", en: "{message}\n  The folder stayed, let it go:\n  cd {} && jig release --discard", clean(path));
        // The folder may start at another change than the one reported.
        if base != plan.report.tip {
            plan = match self.plan(project, changes, base) {
                Ok(plan) => plan,
                Err(fail) => {
                    let word = style::bad(msg!(es: "Sin preparar", en: "Not prepared").get());
                    err(&style::head(
                        word,
                        &held(
                            msg!(es: "no se pudo leer el tronco", en: "could not read the trunk")
                                .get()
                                .into(),
                        ),
                    ));
                    return Err(fail);
                }
            };
            self.commands(&mut plan.report, &txs);
            if plan.report.grown() && !grown {
                let code = self.ask_first(&plan.report, all);
                err(&format!("{}\n", held(msg!(es: "El tronco cambió al crear la carpeta", en: "The trunk moved while the folder was made").get().into())));
                return Ok(code);
            }
        }
        let Plan {
            mut report,
            writes,
            names,
        } = plan;
        report.folder = Some(path.to_string());
        let (writes, differ): (Vec<Write>, Vec<Write>) =
            writes.into_iter().partition(|w| as_expected(&root, w));
        for write in &writes {
            if let Err(e) = put(&root, write) {
                let message = tr!(es: "no se pudo escribir {}: {e}", en: "could not write {}: {e}", clean(&write.path));
                let code = self.refuse(
                    "write_failed",
                    &held(message),
                    json!({"folder": path}),
                    EXIT_OTHER,
                );
                return Ok(code);
            }
        }
        for write in differ {
            report.files -= 1;
            report.deleted -= usize::from(write.becomes.is_none());
            report.left.push(Left {
                path: write.path,
                why: Why::Disk,
                by: Vec::new(),
            });
        }
        let (uses, gone) = search(&root, &names);
        report.uses = uses;
        report.api = gone.iter().any(|n| names[n].iter().any(|d| d.public))
            || changes
                .iter()
                .flat_map(|c| &c.files)
                .any(|f| is_contract(&f.path));

        // The whole list, in the folder's own directory: it never enters the trunk.
        let list = root.join(".jig").join("remove.md");
        let mut text = style::paint(
            &render(&report, Status::Prepared, true),
            false,
            str::to_string,
        );
        text.push_str(msg!(es: "\nArchivos cambiados en la carpeta (las líneas de «A mano» son las de la punta):\n", en: "\nFiles changed in the folder (the lines under “By hand” are those of the tip):\n").get());
        for write in &writes {
            let mark = match (&write.held, &write.becomes) {
                (_, None) => "-",
                (None, _) => "+",
                _ => "~",
            };
            text.push_str(&format!("{mark} {}\n", clean(&write.path)));
        }
        match std::fs::write(&list, text) {
            Ok(()) => report.list_file = Some(list.to_string_lossy().into_owned()),
            Err(e) => err(
                &tr!(es: "No se pudo guardar la lista completa: {e}\n", en: "Could not save the full list: {e}\n"),
            ),
        }
        self.say(&report, Status::Prepared, all);
        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jig_types::lang::{Lang, enter};

    fn big() -> Report {
        let by = vec![
            (3350, "Textos de avisos".to_string()),
            (3351, "otro".to_string()),
        ];
        Report {
            changes: vec![(3161, "Marcar varios avisos a la vez".into())],
            behind: 2431,
            folder: Some("/w/p-02".into()),
            removed: 241,
            restored: 3,
            files: 19,
            deleted: 6,
            gone: 2,
            manual: (0..30)
                .map(|n| Manual {
                    path: format!("src/m{n}.rs"),
                    at: Span {
                        start: 88,
                        count: 10,
                    },
                    by: by.clone(),
                })
                .collect(),
            left: (0..30)
                .map(|n| Left {
                    path: format!("db/migrations/{n}.sql"),
                    why: Why::Migration,
                    by: Vec::new(),
                })
                .collect(),
            uses: (0..30)
                .map(|n| ("notify_many".into(), "src/a.rs".into(), n))
                .collect(),
            migration: true,
            generated: true,
            api: true,
            later: 90,
            own: 10,
            stacked: 30,
            list_file: Some("/w/p-02/.jig/remove.md".into()),
            next: "jig remove @3161 --prepare".into(),
            land: "jig land \"por qué\" --relates @3161".into(),
            ..Report::default()
        }
    }

    #[test]
    fn the_screen_has_thirty_lines_at_most_in_both_languages() {
        let plain = |status, all| style::paint(&render(&big(), status, all), false, str::to_string);
        for (spoken, first, more, last) in [
            (
                Lang::Es,
                "Preparado @3161  «",
                "    … y ",
                "  siguiente: quita a mano lo que queda, prueba y jig land",
            ),
            (
                Lang::En,
                "Prepared @3161  “",
                "    … and ",
                "  next: take out by hand what is left, test and jig land",
            ),
        ] {
            let _lang = enter(Some(spoken));
            let text = plain(Status::Prepared, false);
            let lines: Vec<&str> = text.lines().collect();
            assert!(lines.len() <= SCREEN, "{} lines:\n{text}", lines.len());
            assert!(lines.len() > SCREEN - 4, "{text}");
            assert!(lines[0].starts_with(first), "{text}");
            assert!(lines.last().unwrap().starts_with(last), "{text}");
            assert_eq!(
                lines.iter().filter(|l| l.starts_with(more)).count(),
                3,
                "{text}"
            );
            assert!(text.contains("src/m0.rs:88-97  @3350"), "{text}");
            // `--all` cuts nothing.
            assert!(plain(Status::Prepared, true).lines().count() > 90);
        }
    }

    #[test]
    fn the_task_says_what_it_removes() {
        let task = task_of(&[30, 3]);
        assert_eq!(task, "jig remove @3 @30");
        assert_eq!(removed_by(&task), [3, 30]);
        assert!(removed_by("jig remover @3").is_empty());
        assert!(removed_by("quitar @3").is_empty());
    }

    #[test]
    fn ranges_name_every_change_and_are_capped() {
        let args = |a: &str| vec![a.to_string()];
        assert_eq!(asked(&args("@3..@5"), 9).unwrap(), ["@3", "@4", "@5"]);
        assert_eq!(asked(&args("@8.."), 9).unwrap(), ["@8", "@9"]);
        assert!(asked(&args("@1..@99"), 99).is_err());
        assert!(asked(&args("@v1..@5"), 9).is_err());
    }

    #[test]
    fn a_name_in_a_comment_a_string_or_another_package_is_no_use() {
        let dir = tempfile::tempdir().unwrap();
        for (path, text) in [
            (
                "auth/a.go",
                "package auth\n\nfunc b() { viendo(1) } // viendo\n",
            ),
            (
                "web/b.go",
                "package web\nimport \"app/auth\"\n// viendo Guardado\nvar s = `viendo\nGuardado` + \"Guardado\"\nfunc c() { auth.Guardado(); viendo(2) }\n",
            ),
            (
                "web/c.templ",
                "import \"app/auth\"\ntempl C() {\n\t<p>it's here</p>\n\t{ auth.Guardado() }\n}\n",
            ),
            // Imported under another name, and a field and another package of the same word.
            (
                "api/e.go",
                "package api\n\nimport s \"app/auth\"\n\nfunc h() { s.Guardado() }\n",
            ),
            (
                "card/d.go",
                "package card\n\nimport \"app/other\"\n\nfunc f(t T) { _ = t.Guardado; other.Guardado() }\n",
            ),
            ("sdk/x.py", "Guardado = 1  # viendo\n"),
            (
                "auth/m.go",
                "package auth\n\nfunc d() { var propio = 1; _ = propio }\nfunc e(s S) { s.propio() }\n",
            ),
        ] {
            let full = dir.path().join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, text).unwrap();
        }
        let named = |line: &str| {
            vec![Named {
                path: "auth/idioma.go".into(),
                line: line.into(),
                public: false,
            }]
        };
        let names = BTreeMap::from([
            ("viendo".to_string(), named("func viendo() {}")),
            ("Guardado".to_string(), named("func Guardado() {}")),
            // A method: a variable of the same word is not a use of it.
            ("propio".to_string(), named("func (s S) propio() {}")),
        ]);
        let (uses, gone) = search(dir.path(), &names);
        let uses: Vec<(&str, &str, usize)> = uses
            .iter()
            .map(|(n, p, l)| (n.as_str(), p.as_str(), *l))
            .collect();
        assert_eq!(
            uses,
            [
                ("Guardado", "api/e.go", 5),
                ("Guardado", "web/b.go", 6),
                ("Guardado", "web/c.templ", 4),
                ("propio", "auth/m.go", 4),
                ("viendo", "auth/a.go", 3),
            ]
        );
        assert_eq!(gone.len(), 3);
    }

    #[test]
    fn a_command_still_going_says_so_and_one_that_ended_does_not() {
        let (said, heard) = mpsc::channel();
        let ended = said.clone();
        drop(unless_done(Duration::from_secs(60), move || {
            let _ = ended.send("ended");
        }));
        let _going = unless_done(Duration::from_millis(10), move || {
            let _ = said.send("going");
        });
        assert_eq!(heard.recv_timeout(Duration::from_secs(10)), Ok("going"));
        assert!(heard.recv_timeout(Duration::from_secs(10)).is_err());
    }

    #[test]
    fn only_a_limit_of_reads_is_waited_for() {
        let limit = json!({"code": "Busy", "details": {"retry_after_s": 0}});
        assert_eq!(busy_for(&limit), Some(Duration::from_secs(1)));
        assert_eq!(busy_for(&json!({"code": "Busy", "details": {}})), None);
        assert_eq!(
            busy_for(&json!({"code": "Forbidden", "details": {"retry_after_s": 3}})),
            None
        );
    }

    #[test]
    fn a_removed_query_is_a_name_go_calls() {
        let sql = "internal/store/queries/a.sql";
        assert_eq!(
            declared(sql, "-- name: CreateRequestUndo :one").as_deref(),
            Some("CreateRequestUndo")
        );
        assert_eq!(declared(sql, "SELECT name FROM t;"), None);
        assert!(declares(sql) && !is_searched(sql));
        assert!(sees("internal/x/a.go", sql, "CreateRequestUndo"));
        let page = "web/a.templ";
        assert_eq!(
            declared(page, "templ Card(x int) {").as_deref(),
            Some("Card")
        );
    }

    #[test]
    fn a_file_is_not_left_with_brackets_unmatched() {
        let tip = b"func f() {\n\tif a {\n\t\tg(\"}\") // {\n\t}\n}\n";
        let cut = b"func f() {\n\t\tg(\"}\") // {\n\t}\n}\n";
        assert!(unbalances("a.go", tip, cut));
        assert!(!unbalances("a.go", tip, b"func f() {\n}\n"));
        // Nothing to compare with in a text, or in a file that never matched.
        assert!(!unbalances("a.md", tip, cut));
        assert!(!unbalances("a.go", b"{\n", b"{{\n"));
    }

    #[test]
    fn imports_follow_what_stays() {
        let was = "package q\n\nimport (\n\t\"context\"\n\n\t\"x/internal/db\"\n\t\"x/yaml.v3\"\n)\n\nfunc a() {}\n";
        let mut now = b"package q\n\nimport (\n\t\"context\"\n\n)\n\nfunc b(ctx context.Context) { db.Keep(ctx) } // yaml.Old\n".to_vec();
        assert_eq!(add_imports("q/a.go", was.as_bytes(), &mut now), 1);
        let now = String::from_utf8(now).unwrap();
        assert!(
            now.contains("\t\"context\"\n\t\"x/internal/db\"\n"),
            "{now}"
        );
        assert!(!now.contains("yaml.v3"), "{now}");

        let was = "use std::io::Write;\nuse a::Gone;\nfn f() {}\n";
        let mut now = b"fn g() { let _: Write; }\n".to_vec();
        // No line above it stays: nowhere to put it.
        assert_eq!(add_imports("a.rs", was.as_bytes(), &mut now), 0);
        let was = "//! Doc.\nuse std::io::Write;\nuse a::Gone;\n";
        let mut now = b"//! Doc.\nfn g(w: &mut dyn Write) {}\n".to_vec();
        assert_eq!(add_imports("a.rs", was.as_bytes(), &mut now), 1);
        assert_eq!(
            now,
            b"//! Doc.\nuse std::io::Write;\nfn g(w: &mut dyn Write) {}\n"
        );

        // A restored import nothing uses goes; a restored line of a long string stays.
        let tip = "package q\n";
        let mut now = b"package q\nimport (\n\t\"strings\"\n)\nvar s = \"a\" +\n\t\"b\"\n".to_vec();
        assert_eq!(drop_unused_imports("q/a.go", tip.as_bytes(), &mut now), 1);
        assert_eq!(now, b"package q\nimport (\n)\nvar s = \"a\" +\n\t\"b\"\n");
    }
}

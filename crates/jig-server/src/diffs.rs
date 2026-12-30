//! `diff`: unified diffs of a trunk change (`jig diff @N`, `jig show @N --diff`), of a range of the
//! trunk (`jig diff @A..@B`) or of a folder's draft against its base (`jig diff`), per file.
//!
//! The answer always lists every touched file with its line counts; the diff text is capped
//! (`DIFF_CAP_BYTES`) unless the caller asks for `all` (paged: `PAGE_BYTES` of text per answer, `next`
//! says where the following page starts) or for `stat` (no text at all). Renames are paired between
//! deleted and added files: exact by content hash, then by line similarity under a hard budget.

// lang:file

use jig_types::msg;
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

use jig_core::{diff, draft, line_hunks, split_lines};
use jig_types::{Change, ChangeOp, Entry, EntryKind, Hash, JigError, TxId};
use serde_json::{Value, json};

use crate::project::{FolderCtx, Project};
use crate::util::{Args, Result, list_limit, op_name};

/// The most bytes of diff text one answer carries; the rest is counted, not shown.
const DIFF_CAP_BYTES: usize = 120_000;
/// The most bytes of diff text in one page of an `all` answer.
const PAGE_BYTES: usize = 1 << 20;
/// Lines of context around each changed stretch.
const CONTEXT: usize = 3;
/// A file side bigger than this is not diffed line by line.
const FILE_MAX_BYTES: u64 = 2 * 1024 * 1024;
/// Minimum similarity (percent of the bigger file's bytes in common lines) of a rename.
const RENAME_MIN_PCT: u64 = 50;
/// Deleted (and added) files considered for similarity, in path order; the rest stay delete + add.
const RENAME_MAX_SIDE: usize = 1_000;
/// Files bigger than this are paired only when their content is identical.
const RENAME_MAX_FILE: u64 = 256 * 1024;
/// Most bytes read to compare contents for similarity.
const RENAME_MAX_BYTES: u64 = 32 * 1024 * 1024;
/// Most deleted/added pairs compared. The budget counts work, not time: pages stay consistent.
const RENAME_MAX_PAIRS: usize = 250_000;

/// How many whole diffs keep their line totals, so that the pages of an `all` answer count them
/// once. A few numbers each, whatever the size of the diff.
const TOTALS_KEPT: usize = 16;
/// `(the files counted, lines added, lines removed)`, oldest first.
static TOTALS: Mutex<VecDeque<(Hash, u64, u64)>> = Mutex::new(VecDeque::new());

fn kept_totals(key: &Hash) -> Option<(u64, u64)> {
    let kept = TOTALS.lock().unwrap_or_else(|e| e.into_inner());
    kept.iter().find(|t| t.0 == *key).map(|t| (t.1, t.2))
}

fn keep_totals(key: Hash, added: u64, removed: u64) {
    let mut kept = TOTALS.lock().unwrap_or_else(|e| e.into_inner());
    if kept.len() >= TOTALS_KEPT {
        kept.pop_front();
    }
    kept.push_back((key, added, removed));
}

/// What the caller asked of one answer.
#[derive(Debug, Clone, Copy, Default)]
pub struct DiffOpts {
    /// Only the list with counts, no diff text.
    pub stat: bool,
    /// All the text, in pages of `PAGE_BYTES`.
    pub all: bool,
    /// Index of the first file of the page (with `all`).
    pub from: usize,
    /// The most rows of `files` (with `stat`); the totals still count the whole change.
    pub limit: Option<usize>,
    /// Each file brings `hunks` instead of the `diff` text (`show` with `diff: true`).
    pub hunks: bool,
}

/// The `note` of a row and, next to it, what it is in a word that no translation changes.
fn set_note(item: &mut Value, code: &str, note: &str) {
    item["note"] = json!(note);
    item["note_code"] = json!(code);
}

impl DiffOpts {
    pub(crate) fn from_args(args: &Args<'_>) -> Result<DiffOpts> {
        let (stat, all) = (args.flag("stat"), args.flag("all"));
        let limit = match args.opt_u64("limit")? {
            Some(_) if !stat || all => {
                return Err(JigError::invalid(
                    msg!(
                        es: "el argumento 'limit' de diff solo va con stat: true y sin all",
                        en: "the 'limit' argument of diff only goes with stat: true and without all"
                    )
                    .get(),
                ));
            }
            limit => limit.map(list_limit).transpose()?,
        };
        Ok(DiffOpts {
            stat,
            all,
            from: args.opt_u64("from")?.unwrap_or(0) as usize,
            limit,
            hunks: false,
        })
    }
}

fn is_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(8192).any(|b| *b == 0)
}

fn text(line: &[u8]) -> String {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    String::from_utf8_lossy(line.strip_suffix(b"\r").unwrap_or(line)).into_owned()
}

fn push_line(out: &mut String, sign: char, line: &[u8]) {
    out.push(sign);
    out.push_str(&text(line));
    out.push('\n');
    if !line.ends_with(b"\n") {
        out.push_str("\\ No newline at end of file\n");
    }
}

/// The unified diff of one file (`--- a/p`, `+++ b/p`, `@@` stretches with context) and how many
/// lines it adds and removes. `None` when there is no difference.
#[cfg(test)]
pub(crate) fn unified(
    path: &str,
    old: Option<&[u8]>,
    new: Option<&[u8]>,
) -> Option<(String, usize, usize)> {
    unified_named(path, path, old, new)
}

/// [`unified`] for a file that changed its path too.
pub(crate) fn unified_named(
    old_path: &str,
    new_path: &str,
    old: Option<&[u8]>,
    new: Option<&[u8]>,
) -> Option<(String, usize, usize)> {
    let (a, b) = (old.unwrap_or(&[]), new.unwrap_or(&[]));
    let hunks = line_hunks(a, b);
    if hunks.is_empty() {
        return None;
    }
    let (al, bl) = (split_lines(a), split_lines(b));
    let mut out = format!(
        "--- {}\n+++ {}\n",
        if old.is_some() {
            format!("a/{old_path}")
        } else {
            "/dev/null".into()
        },
        if new.is_some() {
            format!("b/{new_path}")
        } else {
            "/dev/null".into()
        },
    );
    let (mut added, mut removed) = (0, 0);
    let mut i = 0;
    while i < hunks.len() {
        // Stretches closer than two contexts share one `@@` block.
        let mut j = i;
        while j + 1 < hunks.len() && hunks[j + 1].a_start - hunks[j].a_end <= 2 * CONTEXT {
            j += 1;
        }
        let (first, last) = (hunks[i], hunks[j]);
        let a_from = first.a_start.saturating_sub(CONTEXT);
        let a_to = (last.a_end + CONTEXT).min(al.len());
        let b_from = first.b_start - (first.a_start - a_from);
        let b_to = last.b_end + (a_to - last.a_end);
        let span = |from: usize, to: usize| {
            if to == from {
                format!("{},0", from)
            } else {
                format!("{},{}", from + 1, to - from)
            }
        };
        out.push_str(&format!(
            "@@ -{} +{} @@\n",
            span(a_from, a_to),
            span(b_from, b_to)
        ));
        let mut at = a_from;
        for h in &hunks[i..=j] {
            for line in &al[at..h.a_start] {
                push_line(&mut out, ' ', line);
            }
            for line in &al[h.a_start..h.a_end] {
                push_line(&mut out, '-', line);
                removed += 1;
            }
            for line in &bl[h.b_start..h.b_end] {
                push_line(&mut out, '+', line);
                added += 1;
            }
            at = h.a_end;
        }
        for line in &al[at..a_to] {
            push_line(&mut out, ' ', line);
        }
        i = j + 1;
    }
    Some((out, added, removed))
}

/// The `@@` stretches of a diff that [`unified_named`] wrote, one object per line.
fn hunks_of(diff: &str) -> Vec<Value> {
    // `-4,3` or `+4,3` as `(4, 3)`.
    let span = |s: &str| {
        let (start, lines) = s.get(1..)?.split_once(',')?;
        Some((start.parse::<u64>().ok()?, lines.parse::<u64>().ok()?))
    };
    let mut hunks: Vec<(Value, Vec<Value>)> = Vec::new();
    // The two first lines name the files.
    for line in diff.split_terminator('\n').skip(2) {
        if let Some(header) = line.strip_prefix("@@ ") {
            let mut parts = header.split(' ');
            let old = parts.next().and_then(span).unwrap_or_default();
            let new = parts.next().and_then(span).unwrap_or_default();
            let head = json!({"old_start": old.0, "old_lines": old.1, "new_start": new.0, "new_lines": new.1});
            hunks.push((head, Vec::new()));
        } else if let Some((_, lines)) = hunks.last_mut() {
            let mut chars = line.chars();
            let kind = match chars.next() {
                Some('+') => "add",
                Some('-') => "del",
                Some('\\') => {
                    if let Some(last) = lines.last_mut() {
                        last["no_newline"] = json!(true);
                    }
                    continue;
                }
                _ => "context",
            };
            lines.push(json!({"kind": kind, "text": chars.as_str()}));
        }
    }
    hunks
        .into_iter()
        .map(|(mut head, lines)| {
            head["lines"] = Value::Array(lines);
            head
        })
        .collect()
}

/// Puts `hunks` in the place of the text of the files that still carry it.
fn structure(files: &mut [Value]) {
    for f in files {
        if let Some(Value::String(diff)) = f.as_object_mut().and_then(|o| o.remove("diff")) {
            f["hunks"] = Value::Array(hunks_of(&diff));
        }
    }
}

fn matches_path(path: &str, filter: Option<&str>) -> bool {
    match filter.map(|f| f.trim_end_matches('/')) {
        None | Some("") => true,
        Some(f) => path == f || path.strip_prefix(f).is_some_and(|r| r.starts_with('/')),
    }
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// One row of a diff: a plain add/modify/delete, or a rename (`old_path` -> `path`).
struct Item<'a> {
    path: &'a str,
    old_path: &'a str,
    old: Option<&'a Entry>,
    new: Option<&'a Entry>,
    op: &'static str,
    /// Percent of likeness, for a rename.
    similarity: Option<u64>,
}

/// The rows of a diff and whether the rename search ran out of budget.
struct Plan<'a> {
    items: Vec<Item<'a>>,
    rename_limited: bool,
}

/// The files of one side that the similarity pass reads: the free and small enough ones, in
/// order, while the budgets of files and bytes last (`limited` says they did not).
fn within_budget(
    side: &[(&str, &Entry)],
    used: &[bool],
    read_bytes: &mut u64,
    limited: &mut bool,
) -> Vec<usize> {
    let free = (0..side.len()).filter(|i| !used[*i] && side[*i].1.size <= RENAME_MAX_FILE);
    let mut out = Vec::new();
    for (n, i) in free.enumerate() {
        if n >= RENAME_MAX_SIDE || *read_bytes + side[i].1.size > RENAME_MAX_BYTES {
            *limited = true;
            break;
        }
        *read_bytes += side[i].1.size;
        out.push(i);
    }
    out
}

/// What the similarity pass would answer about its budgets, when the sizes alone tell: `None` when
/// there could be more pairs than `RENAME_MAX_PAIRS`, which only reading the files settles.
fn limited_by_sizes(
    gone: &[(&str, &Entry)],
    born: &[(&str, &Entry)],
    gone_used: &[bool],
    born_used: &[bool],
) -> Option<bool> {
    let (mut read_bytes, mut limited) = (0, false);
    let g = within_budget(gone, gone_used, &mut read_bytes, &mut limited).len();
    let b = within_budget(born, born_used, &mut read_bytes, &mut limited).len();
    (g * b <= RENAME_MAX_PAIRS).then_some(limited)
}

/// Lines of a text file as `(hash of the line, bytes it adds up to)`, sorted by hash.
struct Signature {
    size: u64,
    lines: Vec<(u64, u64)>,
}

fn signature(bytes: &[u8]) -> Option<Signature> {
    if is_binary(bytes) {
        return None;
    }
    let mut counts: HashMap<u64, u64> = HashMap::new();
    for line in bytes.split_inclusive(|b| *b == b'\n') {
        // FNV-1a: deterministic, so the same pair always gets the same score.
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in line {
            h = (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3);
        }
        *counts.entry(h).or_default() += line.len() as u64;
    }
    let mut lines: Vec<(u64, u64)> = counts.into_iter().collect();
    lines.sort_unstable();
    Some(Signature {
        size: bytes.len() as u64,
        lines,
    })
}

/// Percent of the bigger file's bytes that sit in lines both files have.
fn similarity(a: &Signature, b: &Signature) -> u64 {
    let (mut i, mut j, mut common) = (0, 0, 0u64);
    while i < a.lines.len() && j < b.lines.len() {
        match a.lines[i].0.cmp(&b.lines[j].0) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                common += a.lines[i].1.min(b.lines[j].1);
                i += 1;
                j += 1;
            }
        }
    }
    let bigger = a.size.max(b.size).max(1);
    common * 100 / bigger
}

fn renameable(e: &Entry) -> bool {
    matches!(e.kind, EntryKind::File { .. }) && e.size > 0 && e.size <= FILE_MAX_BYTES
}

/// Whether two files look like one: the same content, or small text files with at least
/// `RENAME_MIN_PCT` of their lines in common.
pub(crate) fn alike(store: &jig_store::Store, a: &Entry, b: &Entry) -> bool {
    if a.hash == b.hash {
        return true;
    }
    if !renameable(a) || !renameable(b) {
        return false;
    }
    let read = |e: &Entry| store.read(&e.hash).ok().and_then(|bytes| signature(&bytes));
    matches!((read(a), read(b)), (Some(x), Some(y)) if similarity(&x, &y) >= RENAME_MIN_PCT)
}

impl Project {
    /// Where the file `path`, born in the change `changes`, came from when that change renamed it
    /// (same rule as `diff`: identical content or at least 50 % of the lines): the old path and
    /// its entry.
    pub(crate) fn rename_source(&self, changes: &[Change], path: &str) -> Option<(String, Entry)> {
        let plan = self.plan(changes, Some(path));
        plan.items
            .iter()
            .find(|i| i.op == "rename" && i.path == path)
            .and_then(|i| i.old.map(|e| (i.old_path.to_string(), *e)))
    }

    /// Pairs deleted with added files. Exact first (same content hash; among equals, the same file
    /// name wins), then by similarity of lines for small text files, within a fixed budget of
    /// files, bytes and pairs. What is not paired stays a plain delete or add.
    ///
    /// With `only`, the rows asked for are those under it: when no added or deleted file is among
    /// them, no rename can be, and the lines of the others are not read unless `rename_limited`
    /// depends on them.
    fn plan<'a>(&self, changes: &'a [Change], only: Option<&str>) -> Plan<'a> {
        let mut items: Vec<Item<'a>> = Vec::new();
        let mut gone: Vec<(&'a str, &'a Entry)> = Vec::new();
        let mut born: Vec<(&'a str, &'a Entry)> = Vec::new();
        for change in changes {
            let path = change.path.as_str();
            match &change.op {
                ChangeOp::Delete(e) if renameable(e) => gone.push((path, e)),
                ChangeOp::Add(e) if renameable(e) => born.push((path, e)),
                op => {
                    let (old, new) = match op {
                        ChangeOp::Add(e) => (None, Some(e)),
                        ChangeOp::Delete(e) => (Some(e), None),
                        ChangeOp::Modify { from, to } => (Some(from), Some(to)),
                    };
                    items.push(Item {
                        path,
                        old_path: path,
                        old,
                        new,
                        op: op_name(op),
                        similarity: None,
                    });
                }
            }
        }
        let mut limited = false;
        let mut gone_used = vec![false; gone.len()];
        let mut born_used = vec![false; born.len()];
        let mut pairs: Vec<(usize, usize, u64)> = Vec::new();
        if !gone.is_empty() && !born.is_empty() {
            let mut by_hash: HashMap<Hash, Vec<usize>> = HashMap::new();
            for (i, (_, e)) in gone.iter().enumerate() {
                by_hash.entry(e.hash).or_default().push(i);
            }
            for (j, (path, e)) in born.iter().enumerate() {
                let Some(candidates) = by_hash.get(&e.hash) else {
                    continue;
                };
                let name = basename(path);
                let pick = candidates
                    .iter()
                    .copied()
                    .filter(|i| !gone_used[*i])
                    .min_by_key(|i| basename(gone[*i].0) != name);
                if let Some(i) = pick {
                    gone_used[i] = true;
                    born_used[j] = true;
                    pairs.push((i, j, 100));
                }
            }
            let could_rename = (gone.iter().chain(&born)).any(|(p, _)| matches_path(p, only));
            let known = (!could_rename)
                .then(|| limited_by_sizes(&gone, &born, &gone_used, &born_used))
                .flatten();
            limited = match known {
                Some(limited) => limited,
                None => {
                    self.similar_pairs(&gone, &born, &mut gone_used, &mut born_used, &mut pairs)
                }
            };
        }
        for (i, j, pct) in pairs {
            items.push(Item {
                path: born[j].0,
                old_path: gone[i].0,
                old: Some(gone[i].1),
                new: Some(born[j].1),
                op: "rename",
                similarity: Some(pct),
            });
        }
        for (path, e) in gone
            .iter()
            .enumerate()
            .filter(|(i, _)| !gone_used[*i])
            .map(|(_, x)| x)
        {
            items.push(Item {
                path,
                old_path: path,
                old: Some(e),
                new: None,
                op: "delete",
                similarity: None,
            });
        }
        for (path, e) in born
            .iter()
            .enumerate()
            .filter(|(j, _)| !born_used[*j])
            .map(|(_, x)| x)
        {
            items.push(Item {
                path,
                old_path: path,
                old: None,
                new: Some(e),
                op: "add",
                similarity: None,
            });
        }
        items.sort_by(|a, b| a.path.cmp(b.path));
        Plan {
            items,
            rename_limited: limited,
        }
    }

    /// The similarity pass of [`Project::plan`]; `true` when the budget cut the search short.
    fn similar_pairs(
        &self,
        gone: &[(&str, &Entry)],
        born: &[(&str, &Entry)],
        gone_used: &mut [bool],
        born_used: &mut [bool],
        pairs: &mut Vec<(usize, usize, u64)>,
    ) -> bool {
        let mut limited = false;
        let mut read_bytes = 0u64;
        let mut sigs = |side: &[(&str, &Entry)], used: &[bool]| -> Vec<(usize, Signature)> {
            let mut out = Vec::new();
            for i in within_budget(side, used, &mut read_bytes, &mut limited) {
                if let Some(sig) = self
                    .store
                    .read(&side[i].1.hash)
                    .ok()
                    .and_then(|b| signature(&b))
                {
                    out.push((i, sig));
                }
            }
            out
        };
        let gs = sigs(gone, gone_used);
        let bs = sigs(born, born_used);
        let mut scored: Vec<(u64, usize, usize)> = Vec::new();
        let mut compared = 0usize;
        'outer: for (i, g) in &gs {
            for (j, b) in &bs {
                let (lo, hi) = (g.size.min(b.size), g.size.max(b.size));
                if lo * 100 < hi * RENAME_MIN_PCT {
                    continue;
                }
                compared += 1;
                if compared > RENAME_MAX_PAIRS {
                    limited = true;
                    break 'outer;
                }
                let pct = similarity(g, b);
                if pct >= RENAME_MIN_PCT {
                    scored.push((pct, *i, *j));
                }
            }
        }
        scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
        for (pct, i, j) in scored {
            if !gone_used[i] && !born_used[j] {
                gone_used[i] = true;
                born_used[j] = true;
                pairs.push((i, j, pct));
            }
        }
        limited
    }

    /// One row as JSON: path, op, line counts and the diff text (the caller may drop the text).
    fn describe(&self, it: &Item<'_>) -> Value {
        let read = |e: &Entry| self.store.read(&e.hash).ok();
        let (old, new) = (it.old, it.new);
        let mut item = json!({"path": it.path, "op": it.op});
        if let Some(pct) = it.similarity {
            item["from"] = json!(it.old_path);
            item["similarity"] = json!(pct);
            if old.zip(new).is_some_and(|(a, b)| a.hash == b.hash) {
                item["added"] = json!(0);
                item["removed"] = json!(0);
                return item;
            }
        }
        if [old, new]
            .into_iter()
            .flatten()
            .any(|e| matches!(e.kind, EntryKind::Dir))
        {
            set_note(
                &mut item,
                "empty_dir",
                msg!(es: "carpeta vacía", en: "empty folder").get(),
            );
            return item;
        }
        let symlink = [old, new]
            .into_iter()
            .flatten()
            .any(|e| matches!(e.kind, EntryKind::Symlink));
        let big = [old, new]
            .into_iter()
            .flatten()
            .any(|e| e.size > FILE_MAX_BYTES);
        let bytes = if symlink || big {
            (None, None)
        } else {
            (old.and_then(read), new.and_then(read))
        };
        let binary =
            bytes.0.as_deref().is_some_and(is_binary) || bytes.1.as_deref().is_some_and(is_binary);
        if symlink {
            set_note(
                &mut item,
                "symlink",
                msg!(
                    es: "enlace simbólico: jig cat muestra el destino",
                    en: "symbolic link: jig cat shows the target"
                )
                .get(),
            );
        } else if big {
            set_note(
                &mut item,
                "too_large",
                msg!(
                    es: "archivo demasiado grande para mostrar su diff",
                    en: "file too large to show its diff"
                )
                .get(),
            );
        } else if binary {
            set_note(
                &mut item,
                "binary",
                msg!(es: "archivo binario", en: "binary file").get(),
            );
        } else if (old.is_some() && bytes.0.is_none()) || (new.is_some() && bytes.1.is_none()) {
            set_note(
                &mut item,
                "unavailable",
                msg!(
                    es: "contenido no disponible en el almacén",
                    en: "content not available in the store"
                )
                .get(),
            );
        } else if let Some((diff, added, removed)) =
            unified_named(it.old_path, it.path, bytes.0.as_deref(), bytes.1.as_deref())
        {
            item["added"] = json!(added);
            item["removed"] = json!(removed);
            item["diff"] = json!(diff);
        } else {
            let mode_changed = old
                .zip(new)
                .is_some_and(|(a, b)| a.hash == b.hash && (a.kind != b.kind || a.mode != b.mode));
            let code = if mode_changed { "mode_only" } else { "no_diff" };
            set_note(
                &mut item,
                code,
                msg!(
                    es: "sin diferencias de contenido (solo cambió el permiso de ejecución)",
                    en: "no content differences (only the executable bit changed)"
                )
                .get(),
            );
        }
        item
    }

    /// Names what the line counts of these rows come from: the contents of both sides.
    fn totals_key(&self, items: &[&Item<'_>]) -> Option<Hash> {
        let sides: Vec<_> = items.iter().map(|i| (i.old, i.new, i.similarity)).collect();
        let bytes = serde_json::to_vec(&(self.store.dir(), sides)).ok()?;
        Some(Hash::of(&bytes))
    }

    pub(crate) fn diff_of(
        &self,
        label: Value,
        changes: &[Change],
        only: Option<&str>,
        opts: DiffOpts,
    ) -> Value {
        let plan = self.plan(changes, only);
        let items: Vec<&Item<'_>> = plan
            .items
            .iter()
            .filter(|i| matches_path(i.path, only) || matches_path(i.old_path, only))
            .collect();
        let matching = items.len();
        let diff_len = |v: &Value| v["diff"].as_str().map_or(0, str::len);
        let mut out = json!({
            "label": label,
            "matching": matching,
            "path": only,
            "cap_bytes": DIFF_CAP_BYTES,
            "rename_limited": plan.rename_limited,
        });
        if opts.all {
            let (mut page, mut used, mut next) = (Vec::new(), 0usize, None);
            for (idx, it) in items.iter().enumerate().skip(opts.from) {
                let d = self.describe(it);
                if used + diff_len(&d) > PAGE_BYTES && !page.is_empty() {
                    next = Some(idx);
                    break;
                }
                used += diff_len(&d);
                page.push(d);
            }
            // Totals of the whole change, not only of this page.
            let whole = opts.from == 0 && page.len() == items.len();
            let key = (!whole).then(|| self.totals_key(&items)).flatten();
            let (added, removed) = key.as_ref().and_then(kept_totals).unwrap_or_else(|| {
                let (mut added, mut removed, mut complete) = (0u64, 0u64, true);
                for (idx, it) in items.iter().enumerate() {
                    let inside = idx >= opts.from && idx < opts.from + page.len();
                    let other;
                    let d = if inside {
                        &page[idx - opts.from]
                    } else {
                        other = self.describe(it);
                        &other
                    };
                    added += d["added"].as_u64().unwrap_or(0);
                    removed += d["removed"].as_u64().unwrap_or(0);
                    // Content that could not be read may be there next time.
                    complete &= d["note_code"] != "unavailable";
                }
                if let Some(key) = key.filter(|_| complete) {
                    keep_totals(key, added, removed);
                }
                (added, removed)
            });
            out["added"] = json!(added);
            out["removed"] = json!(removed);
            out["from"] = json!(opts.from);
            out["shown"] = json!(page.len());
            out["hidden"] = json!(0);
            out["next"] = json!(next);
            if opts.hunks {
                structure(&mut page);
            }
            out["files"] = json!(page);
            return out;
        }
        let (mut used, mut hidden, mut shown_text) = (0usize, 0usize, 0usize);
        let (mut added, mut removed) = (0u64, 0u64);
        let keep = opts.limit.unwrap_or(matching).min(matching);
        let mut files = Vec::with_capacity(keep);
        for it in &items {
            let mut d = self.describe(it);
            added += d["added"].as_u64().unwrap_or(0);
            removed += d["removed"].as_u64().unwrap_or(0);
            let len = diff_len(&d);
            if len > 0 {
                if opts.stat {
                    d.as_object_mut().map(|o| o.remove("diff"));
                } else if used + len > DIFF_CAP_BYTES && shown_text > 0 {
                    d.as_object_mut().map(|o| o.remove("diff"));
                    hidden += 1;
                } else {
                    used += len;
                    shown_text += 1;
                }
            }
            if files.len() < keep {
                files.push(d);
            }
        }
        out["shown"] = json!(files.len() - hidden);
        if opts.limit.is_some() {
            out["files_total"] = json!(matching);
            out["truncated"] = json!(files.len() < matching);
        }
        out["hidden"] = json!(hidden);
        out["stat_only"] = json!(opts.stat);
        out["added"] = json!(added);
        out["removed"] = json!(removed);
        if opts.hunks {
            structure(&mut files);
        }
        out["files"] = json!(files);
        out
    }

    /// `diff(project, tx, path)`: what change `tx` did to each file.
    pub fn diff_tx(
        &self,
        tx: Option<u64>,
        only: Option<&str>,
        opts: DiffOpts,
        public: bool,
    ) -> Result<Value> {
        let mut record = self.store.record(self.tx_id(tx)?)?;
        if public {
            // The old side is the content of the change before: its rules count too.
            let sides: Vec<TxId> = [record.id.0 - 1, record.id.0]
                .into_iter()
                .filter(|t| *t > 0)
                .map(TxId)
                .collect();
            self.hidden(&sides)?.changes(&mut record.changes);
        }
        let label = json!({"kind": "tx", "tx": record.id.0, "motive": record.motive});
        Ok(self.diff_of(label, &record.changes, only, opts))
    }

    /// `diff(project, @A..@B, path)`: the net difference between the trees of two trunk states
    /// (`@0` is the empty tree; no `to` means the tip).
    pub fn diff_range(
        &self,
        from: u64,
        to: Option<u64>,
        only: Option<&str>,
        opts: DiffOpts,
        public: bool,
    ) -> Result<Value> {
        let a = if from == 0 {
            TxId(0)
        } else {
            self.tx_id(Some(from))?
        };
        let b = self.tx_id(to)?;
        let mut changes = diff(&self.store.manifest(a)?, &self.store.manifest(b)?);
        if public {
            let ends: Vec<TxId> = [a, b].into_iter().filter(|t| t.0 > 0).collect();
            self.hidden(&ends)?.changes(&mut changes);
        }
        let label = json!({"kind": "range", "from": a.0, "to": b.0});
        Ok(self.diff_of(label, &changes, only, opts))
    }
}

impl FolderCtx<'_> {
    /// `diff(folder, path)`: the folder's draft against its base. The folder is scanned without
    /// recording a photo (the stat cache keeps unchanged files from being read again). `snapshot`
    /// (the `snapshot` of an earlier answer) diffs that same scan instead of a new one, so the pages
    /// of an `all` answer agree even if the folder moves meanwhile.
    pub fn diff_draft(
        &mut self,
        only: Option<&str>,
        opts: DiffOpts,
        snapshot: Option<&str>,
    ) -> Result<Value> {
        let (manifest, hash) = match snapshot {
            Some(hex) => {
                let hash = Hash::from_hex(hex)?;
                (self.p.store.manifest_shared(&hash)?, hash)
            }
            None => {
                let scan = self.scan_shared()?;
                (scan.manifest, scan.hash)
            }
        };
        let base = self.draft_base_shared()?;
        let label = json!({"kind": "draft", "base_tx": self.card.base_tx});
        let mut out = self.p.diff_of(label, &draft(&base, &manifest), only, opts);
        out["snapshot"] = json!(hash.to_hex());
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jig_types::{Author, Manifest, RelPath, TxKind, TxRecord};

    struct Fx {
        _home: tempfile::TempDir,
        _work: tempfile::TempDir,
        project: Project,
    }

    fn fx() -> Fx {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let store = jig_store::Store::create(home.path(), "p").unwrap();
        let project = Project::from_store(home.path(), work.path(), store);
        Fx {
            _home: home,
            _work: work,
            project,
        }
    }

    fn file(p: &Project, text: &str) -> Entry {
        Entry {
            mode: None,
            kind: EntryKind::File { executable: false },
            hash: p.store.put_bytes(text.as_bytes()).unwrap(),
            size: text.len() as u64,
        }
    }

    /// Appends the trunk record `id` that leaves exactly `files`.
    fn trunk_goes_to(p: &Project, id: u64, files: &[(&str, &str)]) {
        let (_, from) = p.store.tip_manifest().unwrap();
        let mut to = Manifest::new();
        for (path, text) in files {
            to.insert(RelPath::new(path).unwrap(), file(p, text));
        }
        p.store.sync_blobs().unwrap();
        let record = TxRecord {
            by_verifier: false,
            id: TxId(id),
            parent: TxId(id - 1),
            manifest: p.store.put_manifest(&to).unwrap(),
            changes: jig_core::diff(&from, &to),
            kind: if id == 1 {
                TxKind::Import
            } else {
                TxKind::Land
            },
            motive: "m".into(),
            task: String::new(),
            author: Author {
                agent: "other".into(),
                model: None,
                human: None,
                responsible: None,
            },
            folder: None,
            time_unix_ms: 0,
            dossier: Default::default(),
        };
        p.store.append(&record).unwrap();
    }

    /// A folder of `p` and where it is.
    fn start(p: &Project) -> (String, std::path::PathBuf) {
        let started = p.start("task", Some("a1"), None).unwrap();
        (
            started["folder"].as_str().unwrap().to_string(),
            started["path"].as_str().unwrap().into(),
        )
    }

    #[test]
    fn every_page_of_a_diff_carries_the_totals_of_the_whole_change() {
        let fx = fx();
        trunk_goes_to(&fx.project, 1, &[("seed", "s\n")]);
        let (folder, dir) = start(&fx.project);
        for k in 0..3 {
            let text: String = (0..30_000)
                .map(|n| format!("file {k} line {n}\n"))
                .collect();
            std::fs::write(dir.join(format!("f{k}.txt")), text).unwrap();
        }
        let draft = |opts, snapshot: Option<&str>| {
            fx.project
                .diff_draft(&folder, Some("a1"), None, opts, snapshot)
                .unwrap()
        };
        let stat = draft(
            DiffOpts {
                stat: true,
                ..DiffOpts::default()
            },
            None,
        );
        assert_eq!(stat["added"], 90_000);
        let snapshot = stat["snapshot"].as_str().unwrap();
        let (mut from, mut pages, mut shown) = (0, 0, 0);
        loop {
            let opts = DiffOpts {
                all: true,
                from,
                ..DiffOpts::default()
            };
            let page = draft(opts, Some(snapshot));
            assert_eq!(page["added"], stat["added"], "page from {from}");
            assert_eq!(page["removed"], stat["removed"], "page from {from}");
            pages += 1;
            shown += page["files"].as_array().unwrap().len();
            match page["next"].as_u64() {
                Some(next) => from = next as usize,
                None => break,
            }
        }
        assert!(pages > 1, "the change should not fit in one page");
        assert_eq!(shown, 3);
    }

    #[test]
    fn a_diff_of_one_path_says_what_the_whole_diff_says_of_it() {
        let fx = fx();
        let p = &fx.project;
        let body: String = (0..20).map(|n| format!("line {n}\n")).collect();
        let edited = body.replace("line 7\n", "seven\n");
        let path = |s: &str| RelPath::new(s).unwrap();
        let changes = [
            Change {
                path: path("a/old.txt"),
                op: ChangeOp::Delete(file(p, &body)),
            },
            Change {
                path: path("b/new.txt"),
                op: ChangeOp::Add(file(p, &edited)),
            },
            Change {
                path: path("c.txt"),
                op: ChangeOp::Modify {
                    from: file(p, "one\n"),
                    to: file(p, "two\n"),
                },
            },
        ];
        let of = |only| p.diff_of(json!(null), &changes, only, DiffOpts::default());
        let whole = of(None);
        assert_eq!(whole["files"][0]["op"], "rename", "{whole}");
        for (only, row) in [("a/old.txt", 0), ("b", 0), ("c.txt", 1)] {
            let one = of(Some(only));
            assert_eq!(one["files"], json!([whole["files"][row]]), "{only}");
            assert_eq!(one["rename_limited"], whole["rename_limited"], "{only}");
        }
    }

    #[test]
    fn the_sizes_alone_answer_what_the_rename_search_would_say_of_its_budgets() {
        let fx = fx();
        // No content is in the store: only the budgets are compared.
        let entry = |size| Entry {
            mode: None,
            kind: EntryKind::File { executable: false },
            hash: Hash([7; 32]),
            size,
        };
        let cases = [
            (3, 10, 3, false),
            (RENAME_MAX_SIDE + 1, 1, 1, true),
            (200, RENAME_MAX_FILE, 1, true),
            (1, RENAME_MAX_FILE + 1, 1, false),
        ];
        for (gone, size, born, limited) in cases {
            let e = entry(size);
            let gone: Vec<(&str, &Entry)> = vec![("g", &e); gone];
            let born: Vec<(&str, &Entry)> = vec![("b", &e); born];
            let (mut gu, mut bu) = (vec![false; gone.len()], vec![false; born.len()]);
            assert_eq!(limited_by_sizes(&gone, &born, &gu, &bu), Some(limited));
            let searched =
                fx.project
                    .similar_pairs(&gone, &born, &mut gu, &mut bu, &mut Vec::new());
            assert_eq!(searched, limited);
        }
        // More pairs than the budget: only reading the files tells.
        let e = entry(1);
        let many: Vec<(&str, &Entry)> = vec![("g", &e); 600];
        let free = vec![false; 600];
        assert_eq!(limited_by_sizes(&many, &many, &free, &free), None);
    }

    #[test]
    fn status_of_a_clean_folder_at_the_tip_has_nothing_to_join_and_behind_it_does() {
        let fx = fx();
        trunk_goes_to(&fx.project, 1, &[("doc.txt", "one\n")]);
        let (folder, _) = start(&fx.project);
        let status = || fx.project.status(&folder, Some("a1"), true).unwrap();
        let clean = status();
        for key in ["behind", "conflicts", "joined"] {
            assert_eq!(clean[key], json!([]), "{key}: {clean}");
        }
        assert_eq!(clean["behind_total"], 0);
        assert_eq!(clean["draft"]["total"], 0);
        trunk_goes_to(&fx.project, 2, &[("doc.txt", "two\n")]);
        let behind = status();
        assert_eq!(behind["behind_total"], 1, "{behind}");
        assert_eq!(behind["behind"][0]["path"], "doc.txt", "{behind}");
    }

    #[test]
    fn status_of_a_draft_over_a_trunk_that_has_not_moved_joins_nothing() {
        let fx = fx();
        trunk_goes_to(&fx.project, 1, &[("doc.txt", "one\n")]);
        let (folder, dir) = start(&fx.project);
        std::fs::write(dir.join("new.txt"), "mine\n").unwrap();
        let status = || fx.project.status(&folder, Some("a1"), true).unwrap();
        let dirty = status();
        for key in ["behind", "conflicts", "joined"] {
            assert_eq!(dirty[key], json!([]), "{key}: {dirty}");
        }
        assert_eq!(dirty["behind_total"], 0);
        assert_eq!(dirty["draft"]["total"], 1, "{dirty}");
        // Once the trunk moves, the draft is joined with it again.
        trunk_goes_to(&fx.project, 2, &[("doc.txt", "two\n")]);
        let behind = status();
        assert_eq!(behind["behind_total"], 1, "{behind}");
        assert_eq!(behind["draft"]["total"], 1, "{behind}");
    }

    #[test]
    fn hunks_carry_the_numbers_and_the_lines_of_the_diff() {
        let (diff, ..) = unified("a", Some(b"1\n-- x\n3\n"), Some(b"1\n++ y\n3")).unwrap();
        let hunks = hunks_of(&diff);
        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0]["old_start"], 1);
        assert_eq!(hunks[0]["old_lines"], 3);
        assert_eq!(hunks[0]["new_lines"], 3);
        assert_eq!(
            hunks[0]["lines"],
            json!([
                {"kind": "context", "text": "1"},
                {"kind": "del", "text": "-- x"},
                {"kind": "del", "text": "3"},
                {"kind": "add", "text": "++ y"},
                {"kind": "add", "text": "3", "no_newline": true},
            ])
        );
    }

    #[test]
    fn a_modified_file_gets_context_and_hunk_headers() {
        let old = b"1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n";
        let new = b"1\n2\n3\n4\nFIVE\n6\n7\n8\n9\n10\n";
        let (d, added, removed) = unified("f.txt", Some(old), Some(new)).unwrap();
        assert_eq!((added, removed), (1, 1));
        assert_eq!(
            d,
            "--- a/f.txt\n+++ b/f.txt\n@@ -2,7 +2,7 @@\n 2\n 3\n 4\n-5\n+FIVE\n 6\n 7\n 8\n"
        );
    }

    #[test]
    fn added_and_deleted_files_use_dev_null_and_distant_changes_split() {
        let (d, a, r) = unified("n.txt", None, Some(b"x\ny")).unwrap();
        assert!(
            d.starts_with("--- /dev/null\n+++ b/n.txt\n@@ -0,0 +1,2 @@\n+x\n+y\n\\ No newline")
        );
        assert_eq!((a, r), (2, 0));
        let (d, _, _) = unified("g.txt", Some(b"gone\n"), None).unwrap();
        assert!(d.contains("+++ /dev/null") && d.contains("-gone"));
        let long: String = (0..30).map(|i| format!("{i}\n")).collect();
        let changed = long.replace("\n2\n", "\nTWO\n").replace("\n27\n", "\nXX\n");
        let (d, _, _) = unified("l", Some(long.as_bytes()), Some(changed.as_bytes())).unwrap();
        assert_eq!(d.matches("@@ -").count(), 2);
        assert!(unified("same", Some(b"a\n"), Some(b"a\n")).is_none());
    }

    #[test]
    fn similarity_is_the_share_of_bytes_in_common_lines_and_binaries_have_none() {
        let a: String = (0..10).map(|n| format!("linea {n}\n")).collect();
        let sig = |t: &str| signature(t.as_bytes()).unwrap();
        assert_eq!(similarity(&sig(&a), &sig(&a)), 100);
        let edited = a.replace("linea 4\n", "otra cosa\n");
        let pct = similarity(&sig(&a), &sig(&edited));
        assert!((80..100).contains(&pct), "{pct}");
        assert_eq!(similarity(&sig(&a), &sig("nada\nen\ncomun\n")), 0);
        // The bigger file sets the scale: a file inside a much bigger one is not a rename of it.
        assert!(similarity(&sig("linea 0\n"), &sig(&a)) < RENAME_MIN_PCT);
        assert!(signature(b"a\0b").is_none());
    }
}

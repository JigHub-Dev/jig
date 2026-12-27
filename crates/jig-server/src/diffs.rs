//! `diff`: unified diffs of a trunk change (`jig diff @N`, `jig show @N --diff`), of a range of the
//! trunk (`jig diff @A..@B`) or of a folder's draft against its base (`jig diff`), per file.
//!
//! The answer always lists every touched file with its line counts; the diff text is capped
//! (`DIFF_CAP_BYTES`) unless the caller asks for `all` (paged: `PAGE_BYTES` of text per answer, `next`
//! says where the following page starts) or for `stat` (no text at all). Renames are paired between
//! deleted and added files: exact by content hash, then by line similarity under a hard budget.

// lang:file

use jig_types::msg;
use std::collections::HashMap;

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
        let plan = self.plan(changes);
        plan.items
            .iter()
            .find(|i| i.op == "rename" && i.path == path)
            .and_then(|i| i.old.map(|e| (i.old_path.to_string(), *e)))
    }

    /// Pairs deleted with added files. Exact first (same content hash; among equals, the same file
    /// name wins), then by similarity of lines for small text files, within a fixed budget of
    /// files, bytes and pairs. What is not paired stays a plain delete or add.
    fn plan<'a>(&self, changes: &'a [Change]) -> Plan<'a> {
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
            limited = self.similar_pairs(&gone, &born, &mut gone_used, &mut born_used, &mut pairs);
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
            let free = (0..side.len()).filter(|i| !used[*i] && side[*i].1.size <= RENAME_MAX_FILE);
            for (n, i) in free.enumerate() {
                if n >= RENAME_MAX_SIDE || read_bytes + side[i].1.size > RENAME_MAX_BYTES {
                    limited = true;
                    break;
                }
                read_bytes += side[i].1.size;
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

    pub(crate) fn diff_of(
        &self,
        label: Value,
        changes: &[Change],
        only: Option<&str>,
        opts: DiffOpts,
    ) -> Value {
        let plan = self.plan(changes);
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
            let (mut added, mut removed) = (0u64, 0u64);
            for (idx, it) in items.iter().enumerate() {
                let inside = idx >= opts.from && idx < opts.from + page.len();
                let d = if inside {
                    page[idx - opts.from].clone()
                } else {
                    self.describe(it)
                };
                added += d["added"].as_u64().unwrap_or(0);
                removed += d["removed"].as_u64().unwrap_or(0);
            }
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
                (self.p.store.read_manifest(&hash)?, hash)
            }
            None => {
                let scan = self.scan()?;
                (scan.manifest, scan.hash)
            }
        };
        let base = self.base()?;
        let label = json!({"kind": "draft", "base_tx": self.card.base_tx});
        let mut out = self.p.diff_of(label, &draft(&base, &manifest), only, opts);
        out["snapshot"] = json!(hash.to_hex());
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

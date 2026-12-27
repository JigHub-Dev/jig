//! The brake on a likely clobber: a change that replaces most of an existing text file (an agent
//! that "creates" a file whose name was taken). Refused until the path is confirmed (`replace`).
//!
//! What counts is lines with text (a letter or a digit), compared without their whitespace: a line
//! that only moved (inside the file or to another file of the change) or was only reformatted is not
//! removed, and braces and blank lines say nothing. Generated files, binaries and renames are left
//! alone. Settings come from the trunk's `jig.toml`.

// lang:file

use jig_types::{msg, tr};
use std::collections::{BTreeMap, HashMap};

use jig_core::Rule;
use jig_types::{Change, ChangeOp, Entry, EntryKind, ErrorCode, JigError, RelPath};
use serde_json::{Value, json};

use crate::config::ProjectConfig;
use crate::project::Project;
use crate::util::Result;

/// Bytes searched for a NUL.
const SNIFF_BINARY: usize = 8192;
/// How many refused files, and authors of each, are named.
const FILES_NAMED: usize = 20;
const AUTHORS_NAMED: usize = 3;

struct Suspect<'a> {
    path: &'a RelPath,
    /// Lines with text of the file before the change.
    total: usize,
    /// Those the change does not keep: `(line number, key)`.
    removed: Vec<(usize, String)>,
}

/// What a line says, without its whitespace; `None` when it has no letter or digit.
fn key(line: &str) -> Option<String> {
    line.chars()
        .any(char::is_alphanumeric)
        .then(|| line.chars().filter(|c| !c.is_whitespace()).collect())
}

fn counts(text: &str) -> HashMap<String, usize> {
    let mut found = HashMap::new();
    for k in text.lines().filter_map(key) {
        *found.entry(k).or_default() += 1;
    }
    found
}

/// Uses up one of `k`, if there is any left.
fn take(found: &mut HashMap<String, usize>, k: &str) -> bool {
    match found.get_mut(k) {
        Some(n) if *n > 0 => {
            *n -= 1;
            true
        }
        _ => false,
    }
}

fn text_of(project: &Project, entry: &Entry) -> Result<Option<String>> {
    if !matches!(entry.kind, EntryKind::File { .. }) {
        return Ok(None);
    }
    let data = project.store.read(&entry.hash)?;
    if data[..data.len().min(SNIFF_BINARY)].contains(&0) {
        return Ok(None);
    }
    Ok(Some(String::from_utf8_lossy(&data).into_owned()))
}

fn generated(path: &RelPath, old: &str, rules: &jig_core::RuleSet) -> bool {
    let comps: Vec<&str> = path.components().collect();
    matches!(rules.by_path(path.as_str()), Some(Rule::Regenerate(_)))
        || comps[..comps.len().saturating_sub(1)].contains(&"dist")
        || path.file_name().ends_with("_templ.go")
        || jig_core::looks_generated(old.as_bytes())
}

/// Refuses the changes of `mine` (against the tree of `@base_tx`) that look like a clobber and are
/// not named in `replace`.
pub(crate) fn guard(
    project: &Project,
    cfg: &ProjectConfig,
    base_tx: u64,
    mine: &[Change],
    replace: &[String],
) -> Result<()> {
    let settings = &cfg.land;
    if !settings.clobber_on() {
        return Ok(());
    }
    let (keep, limit) = (settings.clobber_keep(), settings.clobber_removed());
    let over = |total: usize, removed: usize| {
        removed > limit && (total - removed).saturating_mul(100) < total.saturating_mul(keep)
    };
    let rules = cfg.rule_set()?;
    let mut suspects = Vec::new();
    for c in mine {
        let ChangeOp::Modify { from, to } = &c.op else {
            continue;
        };
        // A line takes two bytes at least.
        if from.hash == to.hash
            || from.size <= 2 * limit as u64
            || replace
                .iter()
                .any(|p| p.trim_start_matches("./") == c.path.as_str())
            // Another file moved over this one.
            || mine
                .iter()
                .any(|o| matches!(&o.op, ChangeOp::Delete(e) if e.hash == to.hash))
        {
            continue;
        }
        let (Some(old), Some(new)) = (text_of(project, from)?, text_of(project, to)?) else {
            continue;
        };
        if generated(&c.path, &old, &rules) {
            continue;
        }
        let mut kept = counts(&new);
        let mut total = 0;
        let mut removed = Vec::new();
        for (i, line) in old.lines().enumerate() {
            let Some(k) = key(line) else { continue };
            total += 1;
            if !take(&mut kept, &k) {
                removed.push((i + 1, k));
            }
        }
        if over(total, removed.len()) {
            suspects.push(Suspect {
                path: &c.path,
                total,
                removed,
            });
        }
    }
    if suspects.is_empty() {
        return Ok(());
    }
    // Lines that went to another file of the change only moved.
    let mut moved: HashMap<String, usize> = HashMap::new();
    for c in mine {
        let (before, after) = match &c.op {
            ChangeOp::Add(e) => (None, e),
            ChangeOp::Modify { from, to } => (Some(from), to),
            ChangeOp::Delete(_) => continue,
        };
        let Some(after) = text_of(project, after)? else {
            continue;
        };
        let mut before = match before {
            Some(e) => text_of(project, e)?.map(|t| counts(&t)).unwrap_or_default(),
            None => HashMap::new(),
        };
        for k in after.lines().filter_map(key) {
            if !take(&mut before, &k) {
                *moved.entry(k).or_default() += 1;
            }
        }
    }
    for s in &mut suspects {
        s.removed.retain(|(_, k)| !take(&mut moved, k));
    }
    suspects.retain(|s| over(s.total, s.removed.len()));
    if suspects.is_empty() {
        return Ok(());
    }
    Err(refusal(project, base_tx, &suspects, keep, limit))
}

/// Who wrote the removed lines: `(@N, agent, lines)`, the most lines first.
fn authors(project: &Project, base_tx: u64, s: &Suspect<'_>) -> Vec<(u64, String, usize)> {
    // A file too big for `blame` is refused all the same, without names.
    let Ok(blame) = project.blame_file(s.path.as_str(), Some(base_tx), false, false) else {
        return Vec::new();
    };
    let mut by_tx: BTreeMap<u64, (String, usize)> = BTreeMap::new();
    let mut ranges = blame["ranges"].as_array().into_iter().flatten().peekable();
    for (line, _) in &s.removed {
        while ranges
            .next_if(|r| r["to"].as_u64().is_some_and(|to| to < *line as u64))
            .is_some()
        {}
        let Some(r) = ranges.peek() else { break };
        let Some(tx) = r["tx"].as_u64() else { continue };
        let agent = r["agent"].as_str().or(r["human"].as_str()).unwrap_or("?");
        by_tx.entry(tx).or_insert_with(|| (agent.to_string(), 0)).1 += 1;
    }
    let mut found: Vec<(u64, String, usize)> = by_tx
        .into_iter()
        .map(|(tx, (agent, lines))| (tx, agent, lines))
        .collect();
    found.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)));
    found.truncate(AUTHORS_NAMED);
    found
}

fn refusal(
    project: &Project,
    base_tx: u64,
    suspects: &[Suspect<'_>],
    keep: usize,
    limit: usize,
) -> JigError {
    let mut message =
        msg!(
            es: "parece una pisada: el cambio quita casi todo lo que había en un archivo que ya existía:",
            en: "this looks like an overwrite: the change removes almost everything that was in a file that already existed:"
        ).get()
            .to_string();
    let mut files: Vec<Value> = Vec::new();
    for s in suspects.iter().take(FILES_NAMED) {
        let kept = (s.total - s.removed.len()) * 100 / s.total;
        let who = authors(project, base_tx, s);
        message.push_str(&tr!(
                es: "\n- {}: quita {} de {} líneas con texto (conserva el {kept} %)",
                en: "\n- {}: removes {} of {} lines with text (keeps {kept} %)",
            s.path.as_str(),
            s.removed.len(),
            s.total
        ));
        if !who.is_empty() {
            let named: Vec<String> = who
                .iter()
                .map(|(tx, agent, lines)| tr!(es: "{lines} de @{tx} por {agent}", en: "{lines} from @{tx} by {agent}"))
                .collect();
            message.push_str(&tr!(es: "; líneas {}", en: "; lines {}", named.join(", ")));
        }
        files.push(json!({
            "path": s.path.as_str(),
            "removed": s.removed.len(),
            "total": s.total,
            "kept_percent": kept,
            "authors": who
                .iter()
                .map(|(tx, agent, lines)| json!({"tx": tx, "agent": agent, "lines": lines}))
                .collect::<Vec<_>>(),
        }));
    }
    let flags: Vec<String> = suspects
        .iter()
        .take(FILES_NAMED)
        .map(|s| format!("--replace {}", s.path.as_str()))
        .collect();
    message.push_str(&tr!(
            es: "\nSi creaste un archivo sin ver que el nombre ya existía: guarda tu versión con otro nombre y recupera la anterior con jig discard <ruta>. Si de verdad lo reemplazas: jig land \"motivo\" {}",
            en: "\nIf you created a file without seeing the name was taken: save your version under another name and get the old one back with jig discard <path>. If you really mean to replace it: jig land \"reason\" {}",
        flags.join(" ")
    ));
    JigError::new(ErrorCode::Clobber, message)
        .with_details(json!({
            "reason": "likely_clobber",
            "files": files,
            "keep_percent": keep,
            "removed_lines": limit,
        }))
        .with_next("jig discard <ruta>")
}

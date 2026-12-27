// lang:file
//! What the hook's warning about a file is judged against, worked out ahead of time: the names each
//! change of the last hours added and removed, in one small file under `<home>/file-cards/`. A
//! process started apart brings it up to the trunk by asking the local `jigd` about each new change
//! once, so that the hook itself asks nothing and reads neither records nor history.

use jig_fs::os::CommandExt;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::discover::{FolderInfo, find_folder};
use crate::hook_cmd::ask;

/// The most the file takes on disk, and so the most the hook reads of it.
pub const RECENT_BYTES: usize = 96 * 1024;
/// How far back a change still counts.
pub const RECENT_MS: u64 = 2 * 3600 * 1000;
/// Names kept of those one change added or removed in one file.
const NAMES: usize = 24;
/// Changes of one file list that are kept: past this it is an import or a mass rewrite.
const PATHS_PER_CHANGE: usize = 300;
/// Changes looked back over on the first pass, and asked for at a time.
const WINDOW: u64 = 500;
const CHUNK: u64 = 50;
/// The hook starts at most one refresh in this window.
const SPAWN_EVERY: Duration = Duration::from_secs(10);
/// The longest one question to `jigd` may take, off the hook's path.
const ASK_LIMIT: Duration = Duration::from_secs(30);

/// What one change did to the names of one file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Change {
    pub tx: u64,
    pub agent: String,
    pub motive: String,
    pub time: u64,
    pub path: String,
    pub added: Vec<String>,
    pub removed: Vec<String>,
}

fn dir(folder: &FolderInfo) -> PathBuf {
    let mut name = folder.project.clone();
    if let Some(trunk) = &folder.trunk {
        name.push('+');
        name.push_str(&jig_types::trunk::slug(trunk));
    }
    folder.home.join("file-cards").join(name)
}

/// The size of the trunk's log: it grows with every change that reaches this home.
fn log_len(folder: &FolderInfo) -> u64 {
    let mut path = folder.home.join("projects").join(&folder.project);
    if let Some(trunk) = &folder.trunk {
        path = path.join("trunks").join(jig_types::trunk::slug(trunk));
    }
    std::fs::metadata(path.join("log").join("trunk.log")).map_or(0, |m| m.len())
}

/// The last change taken in and the size the log had then.
fn stamp(dir: &Path) -> Option<(u64, u64)> {
    let text = std::fs::read_to_string(dir.join("upto")).ok()?;
    let (tx, len) = text.split_once(' ')?;
    Some((tx.parse().ok()?, len.parse().ok()?))
}

fn read(dir: &Path) -> Vec<Change> {
    use std::io::Read;
    let mut bytes = Vec::new();
    let read = std::fs::File::open(dir.join("recent.json"))
        .and_then(|f| f.take(RECENT_BYTES as u64).read_to_end(&mut bytes));
    match read {
        Ok(_) => serde_json::from_slice(&bytes).unwrap_or_default(),
        Err(_) => Vec::new(),
    }
}

/// The changes of the last hours, newest first.
pub fn recent(folder: &FolderInfo) -> Vec<Change> {
    read(&dir(folder))
}

/// Starts a refresh apart when the trunk moved since the last one. Waits for nothing.
pub fn refresh_if_moved(folder: &FolderInfo) {
    let dir = dir(folder);
    let len = log_len(folder);
    if len == 0 || stamp(&dir).is_some_and(|(_, seen)| seen == len) {
        return;
    }
    let spawned = dir.join("spawned");
    let lately = std::fs::metadata(&spawned)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|at| SystemTime::now().duration_since(at).ok())
        .is_some_and(|ago| ago < SPAWN_EVERY);
    if lately || std::fs::create_dir_all(&dir).is_err() || std::fs::write(&spawned, "").is_err() {
        return;
    }
    if let Ok(exe) = std::env::current_exe() {
        let _ = Command::new(exe)
            .arg("file-card-refresh")
            .arg(&folder.root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn();
    }
}

/// `jig file-card-refresh <folder>`: started by the hooks, apart from them.
pub fn refresh_apart(args: &[String]) -> u8 {
    if let Some(folder) = args
        .first()
        .and_then(|p| find_folder(Path::new(p)))
        .filter(|f| !f.refused)
    {
        refresh(&folder);
    }
    0
}

fn refresh(folder: &FolderInfo) -> Option<()> {
    let dir = dir(folder);
    std::fs::create_dir_all(&dir).ok()?;
    let lock = std::fs::File::create(dir.join("lock")).ok()?;
    if !jig_fs::try_lock_exclusive(&lock).ok()? {
        return None;
    }
    let len = log_len(folder);
    let mut base = json!({"project": folder.project, "folder": folder.folder});
    if let Some(trunk) = &folder.trunk {
        base["trunk"] = json!(trunk);
    }
    let call = |op: &str, more: Value| {
        let mut args = base.clone();
        for (k, v) in more.as_object().into_iter().flatten() {
            args[k] = v.clone();
        }
        ask(folder, op, args, Instant::now() + ASK_LIMIT)
    };
    let tip = call("log", json!({"limit": 1}))?["tip"].as_u64()?;
    let done = stamp(&dir).map_or(0, |(tx, _)| tx).min(tip);
    let mut from = (done + 1).max((tip + 1).saturating_sub(WINDOW));
    while from <= tip {
        let to = (from + CHUNK - 1).min(tip);
        let records = call("log", json!({"from": from, "to": to, "limit": CHUNK}))?;
        let now = now_ms();
        let mut learnt = Vec::new();
        for record in records["records"].as_array()? {
            let time = record["time_unix_ms"].as_u64().unwrap_or(0);
            // Older than what counts, which includes the undated stand-in a copy starts with.
            if now.saturating_sub(time) > RECENT_MS || record["kind"]["type"] == "import" {
                continue;
            }
            let shown = call("show", json!({"tx": record["tx"], "diff": true}))?;
            learnt.extend(entries(record, &shown));
        }
        store(&dir, learnt, now);
        // Short of the tip, the size does not count as seen.
        let seen = if to == tip { len } else { 0 };
        replace(&dir.join("upto"), format!("{to} {seen}").as_bytes())?;
        from = to + 1;
    }
    replace(&dir.join("upto"), format!("{tip} {len}").as_bytes())
}

/// A whole new file or the old one. It is only a cache, so nothing is flushed: what a power cut
/// spoils reads as empty.
fn replace(path: &Path, bytes: &[u8]) -> Option<()> {
    let new = path.with_extension("new");
    std::fs::write(&new, bytes).ok()?;
    std::fs::rename(new, path).ok()
}

/// One entry per path of a change that added or removed some name.
pub fn entries(record: &Value, shown: &Value) -> Vec<Change> {
    let files = shown["diff"]["files"].as_array();
    let Some(files) = files.filter(|f| f.len() <= PATHS_PER_CHANGE) else {
        return Vec::new();
    };
    files
        .iter()
        .filter_map(|file| {
            let path = file["path"].as_str().filter(|p| !generated_name(p))?;
            let (added, removed) = names(file);
            (!added.is_empty() || !removed.is_empty()).then(|| Change {
                tx: record["tx"].as_u64().unwrap_or(0),
                agent: short(record["agent"].as_str().unwrap_or("?"), 32),
                motive: short(record["motive"].as_str().unwrap_or(""), 120),
                time: record["time_unix_ms"].as_u64().unwrap_or(0),
                path: path.to_string(),
                added,
                removed,
            })
        })
        .collect()
}

/// Files a tool writes, told by their name.
pub fn generated_name(path: &str) -> bool {
    ["_gen.", ".gen.", ".pb.go", ".sql.go", "_templ.go", ".md"]
        .iter()
        .any(|m| path.contains(m))
}

fn short(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// Puts what was learnt in front, lets go of what is too old and keeps the file within its size.
pub fn store(dir: &Path, learnt: Vec<Change>, now: u64) {
    let mut held = read(dir);
    for change in learnt {
        held.retain(|c| c.tx != change.tx || c.path != change.path);
        held.push(change);
    }
    held.retain(|c| now.saturating_sub(c.time) <= RECENT_MS);
    held.sort_by_key(|c| std::cmp::Reverse(c.tx));
    let mut size = 2;
    held.retain(|c| {
        size += serde_json::to_vec(c).map_or(0, |b| b.len() + 1);
        size <= RECENT_BYTES
    });
    let bytes = serde_json::to_vec(&held).unwrap_or_default();
    let _ = replace(&dir.join("recent.json"), &bytes);
}

/// The name a line defines, when it defines a function, a type or a constant; a Go method with its
/// type in front.
pub fn defined(line: &str) -> Option<String> {
    let ident = |s: &str| {
        s.find(|c: char| !(c.is_alphanumeric() || c == '_'))
            .unwrap_or(s.len())
    };
    // An entry of a Go `const (…)` or `var (…)` block: one tab, an exported name and its value.
    if let Some(entry) = line.strip_prefix('\t')
        && entry.starts_with(char::is_uppercase)
    {
        let (name, rest) = entry.split_at(ident(entry));
        // `List = append(List, …)` adds to a variable, it does not define it.
        if let Some(value) = rest.trim_start().strip_prefix("= ")
            && !value.starts_with(&format!("append({name}"))
        {
            return Some(name.to_string());
        }
    }
    let mut words = line.split_whitespace().peekable();
    while words.peek().is_some_and(|w| {
        w.starts_with("pub") || matches!(*w, "async" | "export" | "default" | "unsafe")
    }) {
        words.next();
    }
    let mut keyword = words.next()?;
    // `const fn` is a function.
    if keyword == "const" && words.peek() == Some(&"fn") {
        keyword = "fn";
    }
    let constant = matches!(keyword, "const" | "static");
    if !constant
        && !matches!(
            keyword,
            "fn" | "func" | "function" | "def" | "class" | "struct" | "enum" | "trait" | "type"
        )
    {
        return None;
    }
    // Only constants and types of the file, not the ones inside a body: two functions may each have theirs.
    if (constant || matches!(keyword, "type" | "struct" | "enum"))
        && line.starts_with(char::is_whitespace)
    {
        return None;
    }
    let mut rest = line.split_once(keyword)?.1.trim_start();
    let mut receiver = "";
    if keyword == "func" && rest.starts_with('(') {
        let (inside, after) = rest[1..].split_once(')')?;
        let kind = inside.split_whitespace().last()?.trim_start_matches('*');
        receiver = &kind[..ident(kind)];
        rest = after.trim_start();
    }
    let (name, after) = rest.split_at(ident(rest));
    if name.is_empty() || name.len() > 60 || !after.starts_with(['(', '<', '{', ':', ' ', '[', '='])
    {
        return None;
    }
    Some(if receiver.is_empty() {
        name.to_string()
    } else {
        format!("{receiver}.{name}")
    })
}

/// The names one file of a diff added and removed.
fn names(file: &Value) -> (Vec<String>, Vec<String>) {
    let (mut added, mut removed) = (BTreeSet::new(), BTreeSet::new());
    for hunk in file["hunks"].as_array().into_iter().flatten() {
        for line in hunk["lines"].as_array().into_iter().flatten() {
            let side = match line["kind"].as_str() {
                Some("add") => &mut added,
                Some("del") => &mut removed, // lang:data
                _ => continue,
            };
            if let Some(name) = line["text"].as_str().and_then(defined) {
                side.insert(name);
            }
        }
    }
    let only =
        |a: &BTreeSet<String>, b: &BTreeSet<String>| a.difference(b).take(NAMES).cloned().collect();
    (only(&added, &removed), only(&removed, &added))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn functions_types_and_constants_are_recognised() {
        for (line, name) in [
            ("pub(crate) async fn land(x: u8) {", "land"),
            (
                "func (s *Store) Report(ctx context.Context) error {",
                "Store.Report",
            ),
            (
                "\tAccessReviewApplied  = \"access.review.applied\"",
                "AccessReviewApplied",
            ),
            ("const AccessReviewRead = \"x\"", "AccessReviewRead"),
            ("export function quote(a: string) {", "quote"),
        ] {
            assert_eq!(defined(line).as_deref(), Some(name), "{line}");
        }
        assert_eq!(defined("    const x = 1;"), None);
        assert_eq!(defined("\ttotal = 1"), None);
    }

    #[test]
    fn what_one_touch_reads_is_bounded_and_goes_with_time() {
        let dir = tempfile::tempdir().unwrap();
        let change = |tx: u64, time: u64| Change {
            tx,
            agent: "a".into(),
            motive: "m".repeat(120),
            time,
            path: format!("src/f{tx}.rs"),
            added: vec!["some_name".into()],
            removed: Vec::new(),
        };
        let now = 10 * RECENT_MS;
        store(dir.path(), (0..5000).map(|i| change(i, now)).collect(), now);
        let len = std::fs::metadata(dir.path().join("recent.json"))
            .unwrap()
            .len();
        assert!(len <= RECENT_BYTES as u64, "{len}");
        assert_eq!(read(dir.path())[0].tx, 4999);
        store(dir.path(), Vec::new(), now + RECENT_MS + 1);
        assert!(read(dir.path()).is_empty());
    }
}

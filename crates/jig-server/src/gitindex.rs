//! Which Git commit is each `@N` (petition P4.7). The server's bare mirror (`<project dir>/git-mirror/<project>.git`)
//! is linear and deterministic: commit number `n` of `main` is `@n`, so the index `@N -> commit` is the
//! mirror itself, read in pages. `<project>.state.json` beside it remembers how far the mirror got and
//! when, so reading the state never exports anything: a change that entered after the last export is
//! `exported: false` with no commit, never an invented SHA.

// lang:file
use jig_types::tr;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use jig_fs::{WriteOptions, write_atomic};
use jig_store::ByteLru;
use jig_types::{JigError, TxId, TxRecord};
use serde_json::{Value, json};

use crate::project::Project;
use crate::util::{Args, Result, now_ms};
use jig_git::{git, run_git};

/// The most entries `git_index` returns in one page.
const PAGE: u64 = 1000;

/// The SHAs a change came from: its own commit and, for a merge, the ones it brought in.
type Origin = (Option<String>, Vec<String>);

/// The [`Origin`] of the records one `log` request has already read, so that
/// [`Project::annotate_git`] does not read them again. It lives as long as the request.
pub(crate) type Origins = HashMap<u64, Origin>;

fn origin_in(r: &TxRecord) -> Origin {
    match &r.dossier.git {
        Some(g) => (Some(g.commit.clone()), g.merged.clone()),
        None => (r.dossier.snapshot_of.clone(), Vec::new()),
    }
}

/// Keeps what `annotate_git` will want of `r`. The privacy of a public reader changes neither value.
pub(crate) fn note_origin(seen: &mut Origins, r: &TxRecord) {
    seen.insert(r.id.0, origin_in(r));
}

/// The most commits of one mirror kept in memory; a longer history is asked of git page by page.
const MOST_COMMITS: usize = 1_000_000;
/// The most bytes all the kept lines take together: the one asked for longest ago leaves first.
const LINES_BYTES: u64 = 64 << 20;
/// What an entry takes besides its SHAs, roughly: its key and its slot.
const LINE_OVERHEAD: u64 = 256;

/// The first-parent line of `main` of each mirror, by the mirror's directory, so that reading history
/// does not start a `git` per request.
///
/// Bounds: [`MOST_COMMITS`] per mirror and [`LINES_BYTES`] in all. An entry is used only while its last
/// SHA is what `refs/heads/main` says now, and a commit's first-parent line never changes: a mirror
/// that advanced adds what is new, any other change (rewritten, rebuilt, a project born again with the
/// name) reads it all again. Entries of mirrors that are gone leave when any line is next read.
///
/// It shows nobody anything new: it holds only the SHAs `log` gives, and it is asked only after the
/// request was let into the project, whose own mirror and reference are what pick the entry.
static LINES: LazyLock<ByteLru<PathBuf, Line>> = LazyLock::new(|| ByteLru::new(LINES_BYTES));

/// Lets go of the lines nobody asked for in the last `after`: git is asked again. Whether any left.
pub(crate) fn release_unused(after: Duration) -> bool {
    LINES.release_unused(after)
}

/// Bytes of the lines kept.
pub(crate) fn cache_held() -> u64 {
    LINES.held()
}

#[cfg(test)]
thread_local! {
    /// How many `git rev-list` this thread started to answer with SHAs.
    static REV_LISTS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn rev_list(dir: &Path, args: &[&str]) -> Result<String> {
    #[cfg(test)]
    REV_LISTS.set(REV_LISTS.get() + 1);
    let mut cmd = git(Some(dir));
    cmd.arg("rev-list").arg("--first-parent").args(args);
    run_git(cmd, "rev-list")
}

/// What `refs/heads/main` of the bare repository `dir` points to, read from its files. `None` when
/// they do not say it plainly (no branch, a symbolic one, another reference format): git is asked.
fn branch_head(dir: &Path) -> Option<String> {
    let sha = |s: &str| {
        let hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
        (matches!(s.len(), 40 | 64) && s.bytes().all(hex)).then(|| s.to_string())
    };
    match std::fs::read_to_string(dir.join("refs/heads/main")) {
        Ok(loose) => sha(loose.trim_end()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::read_to_string(dir.join("packed-refs"))
                .ok()?
                .lines()
                .find_map(|line| line.strip_suffix(" refs/heads/main").and_then(sha))
        }
        Err(_) => None,
    }
}

/// The SHAs of a first-parent line, oldest first, side by side in one string.
struct Line {
    hex: String,
    /// The length of each SHA; 0 marks a history too long to keep, with nothing in `hex`.
    width: usize,
}

impl Line {
    fn head(&self) -> &str {
        &self.hex[self.hex.len() - self.width..]
    }

    /// The whole line of `head`, or the mark of one over `most` commits.
    fn read(dir: &Path, head: &str, most: usize) -> Result<Line> {
        let out = rev_list(dir, &[&format!("--max-count={}", most + 1), head])?;
        let shas: Vec<&str> = out.lines().collect();
        let kept = !shas.is_empty() && shas.len() <= most;
        let width = if kept { head.len() } else { 0 };
        let mut hex = String::with_capacity(shas.len() * width);
        if width > 0 {
            hex.extend(shas.into_iter().rev());
        }
        Ok(Line { hex, width })
    }

    /// This line with the commits up to `head`, reading only those. `None` when `head` does not come
    /// after it on the first-parent line (or git cannot tell, or it grew over `most`).
    fn grown(&self, dir: &Path, head: &str, most: usize) -> Option<Line> {
        if head.len() != self.width {
            return None;
        }
        let range = format!("{}..{head}", self.head());
        let max = format!("--max-count={}", most + 1);
        let out = rev_list(dir, &["--parents", &max, &range]).ok()?;
        let mut newer = Vec::new();
        let mut expected = head;
        for line in out.lines() {
            let mut words = line.split(' ');
            let sha = words.next().filter(|sha| *sha == expected)?;
            expected = words.next()?;
            newer.push(sha);
        }
        if expected != self.head() || self.hex.len() / self.width + newer.len() > most {
            return None;
        }
        let mut hex = String::with_capacity(self.hex.len() + newer.len() * self.width);
        hex.push_str(&self.hex);
        hex.extend(newer.into_iter().rev());
        Some(Line {
            hex,
            width: self.width,
        })
    }

    /// What `rev-list --skip=up_to-to --max-count=to-from+1` says of this line, numbered from `to` down.
    fn page(&self, from: u64, to: u64, up_to: u64) -> Vec<(u64, String)> {
        let len = (self.hex.len() / self.width) as u64;
        let skip = up_to - to;
        let count = (to - from + 1).min(len.saturating_sub(skip));
        (0..count)
            .map(|i| {
                let at = (len - 1 - skip - i) as usize * self.width;
                (to - i, self.hex[at..at + self.width].to_string())
            })
            .collect()
    }
}

/// The line of `head` in the mirror `dir`, from memory when it has not moved. `None` when it is over
/// `most` commits.
fn mirror_line(dir: &Path, head: &str, most: usize) -> Result<Option<Arc<Line>>> {
    let key = dir.to_path_buf();
    let kept = LINES.get(&key);
    if let Some(line) = &kept {
        if line.width == 0 {
            return Ok(None);
        }
        if line.head() == head {
            return Ok(kept);
        }
    }
    let line = match kept.and_then(|old| old.grown(dir, head, most)) {
        Some(line) => line,
        None => Line::read(dir, head, most)?,
    };
    let line = Arc::new(line);
    LINES.retain(|mirror| mirror.exists());
    LINES.insert(
        key,
        Arc::clone(&line),
        line.hex.len() as u64 + LINE_OVERHEAD,
    );
    Ok((line.width > 0).then_some(line))
}

/// `(tx, sha)` of `@from..=@to` asked of git, `main` of the mirror being `@up_to`.
fn paged_shas(dir: &Path, from: u64, to: u64, up_to: u64) -> Result<Vec<(u64, String)>> {
    let out = rev_list(
        dir,
        &[
            &format!("--skip={}", up_to - to),
            &format!("--max-count={}", to - from + 1),
            "refs/heads/main",
        ],
    )?;
    Ok(out
        .lines()
        .enumerate()
        .map(|(i, sha)| (to - i as u64, sha.to_string()))
        .collect())
}

struct MirrorState {
    head: String,
    tx: u64,
    time_ms: u64,
}

impl Project {
    fn mirror_state_path(&self) -> PathBuf {
        self.mirrors().join(format!("{}.state.json", self.name))
    }

    /// Notes that the mirror now holds `@1..=tx` and ends at commit `head`.
    pub(crate) fn mirror_note(&self, head: &str, tx: u64) {
        let body = json!({"head": head, "tx": tx, "time_ms": now_ms()});
        let _ = write_atomic(
            &self.mirror_state_path(),
            body.to_string().as_bytes(),
            WriteOptions {
                mode: 0o600,
                durable: false,
            },
        );
    }

    fn mirror_state(&self) -> Option<MirrorState> {
        let v: Value =
            serde_json::from_slice(&std::fs::read(self.mirror_state_path()).ok()?).ok()?;
        // A mirror directory that is gone or rebuilt shorter than the note says is not to be trusted.
        if !self.mirror_dir().exists() {
            return None;
        }
        Some(MirrorState {
            head: v["head"].as_str()?.to_string(),
            tx: v["tx"].as_u64()?,
            time_ms: v["time_ms"].as_u64().unwrap_or(0),
        })
    }

    /// `git_mirror(project, sync?)`: where the server's Git mirror of the trunk is and how far it
    /// reaches. With `sync: true` it is first brought up to date (what `git-remote-jig` asks); without
    /// it nothing is exported and `lag` says how many changes are not in it yet.
    pub fn git_mirror(&self, sync: bool) -> Result<Value> {
        if sync {
            self.mirror_sync()?;
        }
        let tip = self.store.tip().0;
        let state = self.mirror_state();
        let up_to = state.as_ref().map_or(0, |s| s.tx);
        Ok(json!({
            "project": self.name,
            "path": state.as_ref().map(|_| self.mirror_dir()),
            "head_commit": state.as_ref().map(|s| s.head.as_str()),
            "exported_up_to": up_to,
            "tip": tip,
            "lag": tip.saturating_sub(up_to),
            "last_export_ms": state.as_ref().map(|s| s.time_ms),
            "branches": if state.is_some() { json!(["main"]) } else { json!([]) },
            "synced": sync,
        }))
    }

    /// The commits of `@from..=@to` (both within the mirror's reach `up_to`), as `(tx, sha)`.
    fn mirror_shas(&self, from: u64, to: u64, up_to: u64) -> Result<Vec<(u64, String)>> {
        if from == 0 || from > to || to > up_to {
            return Ok(Vec::new());
        }
        let dir = self.mirror_dir();
        if let Some(head) = branch_head(&dir)
            && let Some(line) = mirror_line(&dir, &head, MOST_COMMITS)?
        {
            return Ok(line.page(from, to, up_to));
        }
        paged_shas(&dir, from, to, up_to)
    }

    /// The SHAs `@tx` came from in the repository it was imported or pushed from: its own commit and,
    /// for a merge, the ones it brought in.
    fn origin_of(&self, tx: u64) -> Origin {
        match self.store.record(TxId(tx)) {
            Ok(r) => origin_in(&r),
            Err(_) => (None, Vec::new()),
        }
    }

    /// `git_index(project, origin)`: which `@N` holds each original SHA (whole or a prefix of at
    /// least 7 characters).
    fn origin_lookup(&self, wanted: &Value) -> Result<Value> {
        let list: Vec<&Value> = match wanted {
            Value::Array(items) => items.iter().collect(),
            one => vec![one],
        };
        if list.is_empty() || list.len() as u64 > PAGE {
            return Err(JigError::invalid(
                tr!(es: "'origin' admite de 1 a {PAGE} SHA", en: "'origin' takes 1 to {PAGE} SHAs"),
            ));
        }
        let shas = list
            .into_iter()
            .map(|v| {
                v.as_str()
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| (7..=64).contains(&s.len()))
                    .filter(|s| s.bytes().all(|b| b.is_ascii_hexdigit()))
                    .ok_or_else(|| {
                        JigError::invalid(tr!(es: "'origin': cada SHA es de 7 a 64 cifras hexadecimales", en: "'origin': each SHA is 7 to 64 hexadecimal digits"))
                    })
            })
            .collect::<Result<Vec<_>>>()?;
        let tip = self.store.tip().0;
        let mut known: BTreeMap<String, (u64, bool)> = BTreeMap::new();
        if tip > 0 {
            for n in 1..=tip {
                jig_git::check_stop()?;
                let record = self.store.record(TxId(n))?;
                let tx = record.id.0;
                let own = match &record.dossier.git {
                    Some(g) => {
                        for sha in &g.merged {
                            known.entry(sha.clone()).or_insert((tx, true));
                        }
                        Some(g.commit.clone())
                    }
                    None => record.dossier.snapshot_of.clone(),
                };
                if let Some(sha) = own {
                    known.entry(sha).or_insert((tx, false));
                }
            }
        }
        let mut matches = Vec::new();
        let mut missing = Vec::new();
        for sha in shas {
            let mut found = known
                .range(sha.clone()..)
                .take_while(|(full, _)| full.starts_with(&sha));
            match (found.next(), found.next()) {
                (Some((full, (tx, merged))), None) => matches.push(
                    json!({"origin": sha, "origin_commit": full, "tx": tx, "merged": merged}),
                ),
                (Some(_), Some(_)) => {
                    return Err(JigError::invalid(
                        tr!(es: "'origin': {sha} es el comienzo de varios SHA; da más cifras", en: "'origin': {sha} is the start of several SHAs; give more digits"),
                    ));
                }
                (None, _) => missing.push(sha),
            }
        }
        Ok(json!({"project": self.name, "tip": tip, "matches": matches, "missing": missing}))
    }

    /// `git_index(project, from, to?)`: `[{tx, commit, exported}]` for `@from..=@to`, at most 1000 per
    /// page (`more` and `next_from` continue). A change the mirror does not hold yet has
    /// `commit: null, exported: false`.
    pub(crate) fn git_index_op(&self, args: &Args<'_>) -> Result<Value> {
        if let Some(wanted) = args.0.get("origin").filter(|v| !v.is_null()) {
            return self.origin_lookup(wanted);
        }
        let tip = self.store.tip().0;
        let from = args.opt_u64("from")?.unwrap_or(1).max(1);
        let want_to = args.opt_u64("to")?.unwrap_or(tip).min(tip);
        let to = want_to.min(from.saturating_add(PAGE - 1));
        let up_to = self.mirror_state().map_or(0, |s| s.tx);
        let shas: std::collections::HashMap<u64, String> = self
            .mirror_shas(from, to.min(up_to), up_to)?
            .into_iter()
            .collect();
        let entries: Vec<Value> = (from..=to)
            .map(|tx| {
                let sha = shas.get(&tx);
                let (origin, merged) = self.origin_of(tx);
                let mut entry = json!({"tx": tx, "commit": sha, "exported": sha.is_some(), "origin_commit": origin});
                if !merged.is_empty() {
                    entry["origin_merged"] = json!(merged);
                }
                entry
            })
            .collect();
        Ok(json!({
            "project": self.name,
            "from": from,
            "to": to,
            "tip": tip,
            "exported_up_to": up_to,
            "entries": entries,
            "more": to < want_to,
            "next_from": if to < want_to { json!(to + 1) } else { Value::Null },
        }))
    }

    /// Fills `git_commit` (and `git_exported`) in the records of a `log` answer and in a `show`
    /// answer from the mirror, without exporting anything. A change missing from `seen` is read.
    pub(crate) fn annotate_git(&self, result: &mut Value, mut seen: Origins) {
        let up_to = self.mirror_state().map_or(0, |s| s.tx);
        let txs: Vec<u64> = match result.get("records").and_then(Value::as_array) {
            Some(records) => records.iter().filter_map(|r| r["tx"].as_u64()).collect(),
            None => result["tx"].as_u64().into_iter().collect(),
        };
        let (Some(lo), Some(hi)) = (txs.iter().min().copied(), txs.iter().max().copied()) else {
            return;
        };
        let shas: std::collections::HashMap<u64, String> = self
            .mirror_shas(lo, hi.min(up_to), up_to)
            .unwrap_or_default()
            .into_iter()
            .collect();
        let mut fill = |r: &mut Value| {
            let Some(tx) = r["tx"].as_u64() else { return };
            let found = seen.remove(&tx).unwrap_or_else(|| self.origin_of(tx));
            if let (Some(origin), merged) = found {
                r["origin_commit"] = json!(origin);
                if !merged.is_empty() {
                    r["origin_merged"] = json!(merged);
                }
            }
            match shas.get(&tx) {
                Some(sha) => {
                    r["git_commit"] = json!(sha);
                    r["git_exported"] = json!(true);
                }
                None => r["git_exported"] = json!(false),
            }
        };
        if let Some(records) = result.get_mut("records").and_then(Value::as_array_mut) {
            records.iter_mut().for_each(fill);
        } else {
            fill(result);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::Server;

    /// Each form of `log` hands over what it read: annotating its answer reads no record again, and
    /// says the same as when every record is read for it.
    #[test]
    fn annotating_a_log_reads_no_record_again() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let src = tempfile::tempdir().unwrap();
        std::fs::write(src.path().join("a.txt"), "uno\n").unwrap();
        let server = Server::open(home.path(), work.path()).unwrap();
        let ask = |op: &str, args: Value| {
            let line = json!({"id": op, "op": op, "args": args}).to_string();
            server.handle_line(line.as_bytes())
        };
        let imported = ask("import", json!({"project": "demo", "dir": src.path()}));
        assert_eq!(imported["ok"], true, "{imported}");
        let files = json!([{"path": "a.txt", "content": "dos\n"}]);
        let landed = ask(
            "land",
            json!({"project": "demo", "motive": "otro", "agent": "a", "files": files}),
        );
        assert_eq!(landed["result"]["tx"], 2, "{landed}");
        let project = server.project("demo").unwrap();
        for form in ["plain", "query", "filtered"] {
            let mut seen = Origins::new();
            let mut answer = match form {
                "plain" => project.log(None, None, 20, false, &mut seen),
                "query" => project.log_query(&Args(&json!({"order": "asc"})), &mut seen),
                _ => project.log_filtered(Some("a.txt"), None, None, 20, false, None, &mut seen),
            }
            .unwrap();
            assert_eq!(seen.len(), 2, "{form}");
            let mut reread = answer.clone();
            project.annotate_git(&mut reread, Origins::new());
            let before = project.store.record_reads();
            project.annotate_git(&mut answer, seen);
            assert_eq!(project.store.record_reads(), before, "{form}");
            assert_eq!(answer, reread, "{form}");
        }
    }

    /// Every page of the mirror as `project` answers it, against git asked for that page, and how
    /// many `rev-list` answering them all took.
    fn same_as_git(project: &Project, up_to: u64, state: &str) -> u64 {
        let dir = project.mirror_dir();
        let mut asked = 0;
        for up_to in up_to.saturating_sub(2).max(1)..=up_to + 2 {
            for from in 1..=up_to {
                for to in from..=up_to {
                    let before = REV_LISTS.get();
                    let kept = project.mirror_shas(from, to, up_to).unwrap();
                    asked += REV_LISTS.get() - before;
                    let direct = paged_shas(&dir, from, to, up_to).unwrap();
                    assert_eq!(kept, direct, "{state}: {from}..={to} of {up_to}");
                }
            }
        }
        asked
    }

    #[test]
    fn the_shas_kept_in_memory_are_the_ones_git_gives() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let src = tempfile::tempdir().unwrap();
        std::fs::write(src.path().join("a.txt"), "0\n").unwrap();
        let server = Server::open(home.path(), work.path()).unwrap();
        let ask = |op: &str, args: Value| {
            let line = json!({"id": op, "op": op, "args": args}).to_string();
            let answer = server.handle_line(line.as_bytes());
            assert_eq!(answer["ok"], true, "{answer}");
        };
        let land = |text: &str| {
            let files = json!([{"path": "a.txt", "content": text}]);
            ask(
                "land",
                json!({"project": "demo", "motive": "otro", "agent": "a", "files": files}),
            );
        };
        ask("import", json!({"project": "demo", "dir": src.path()}));
        land("1\n");
        land("2\n");
        let project = server.project("demo").unwrap();
        let dir = project.mirror_dir();

        // No mirror yet: no commit, and no git.
        let before = REV_LISTS.get();
        let none = project.git_index_op(&Args(&json!({}))).unwrap();
        assert_eq!(none["exported_up_to"], 0, "{none}");
        assert_eq!(REV_LISTS.get(), before);

        project.git_mirror(true).unwrap();
        assert_eq!(same_as_git(&project, 3, "new"), 1);
        assert_eq!(same_as_git(&project, 3, "unchanged"), 0);

        // The trunk goes ahead and the mirror stays behind, then catches up: only the new are read.
        land("3\n");
        land("4\n");
        assert_eq!(same_as_git(&project, 3, "behind"), 0);
        project.git_mirror(true).unwrap();
        assert_eq!(same_as_git(&project, 5, "advanced"), 1);

        let run = |args: &[&str]| {
            let mut cmd = git(Some(&dir));
            cmd.args(args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t.invalid")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t.invalid");
            run_git(cmd, "test").unwrap().trim().to_string()
        };
        run(&["pack-refs", "--all"]);
        assert!(branch_head(&dir).is_some());
        assert_eq!(same_as_git(&project, 5, "packed"), 0);

        // Moved back, and then to a commit beside the old one: read again from the start.
        run(&["update-ref", "refs/heads/main", "refs/heads/main~2"]);
        assert_eq!(same_as_git(&project, 3, "moved back"), 2);
        let tree = "refs/heads/main^{tree}";
        let other = run(&["commit-tree", tree, "-p", "refs/heads/main~1", "-m", "x"]);
        run(&["update-ref", "refs/heads/main", &other]);
        assert_eq!(same_as_git(&project, 3, "rewritten"), 2);

        std::fs::remove_dir_all(&dir).unwrap();
        project.git_mirror(true).unwrap();
        same_as_git(&project, 5, "rebuilt");
        assert_eq!(same_as_git(&project, 5, "rebuilt, again"), 0);

        // A history over the limit is not kept.
        LINES.remove(&dir);
        let head = branch_head(&dir).unwrap();
        assert!(mirror_line(&dir, &head, 2).unwrap().is_none());
        assert!(same_as_git(&project, 5, "over the limit") > 1);
        LINES.remove(&dir);
    }
}

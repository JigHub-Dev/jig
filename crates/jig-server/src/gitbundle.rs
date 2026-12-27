//! `git_bundle` (petition ES1): the Git history of a trunk for whoever does not share the server's
//! disk, as a `git bundle` of the mirror's `main`, read in pieces.
//!
//! It is an export: it is refused when the history holds a path `[export] private` names (today or
//! when the change entered) or breaks the content rules of `exportscan`. Built bundles stay inside the
//! mirror (`<project>.git/jig-bundles`), so every piece of one download comes from the same bytes and
//! rebuilding the mirror drops them.

// lang:file
use jig_types::tr;
use std::collections::BTreeSet;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant};

use base64::Engine;
use jig_core::Glob;
use jig_git::{git, run_git};
use jig_types::{EntryKind, ErrorCode, Hash, JigError, TxId};
use serde_json::{Value, json};

use crate::answer::{self, Pieces};
use crate::config::ProjectConfig;
use crate::exportscan::ExportScan;
use crate::project::Project;
use crate::util::Result;

/// The most bytes of a bundle one answer carries.
const CHUNK_MAX: u64 = 4 * 1024 * 1024;
/// The most bundles one project keeps.
const KEPT: usize = 4;
/// The name of the reference a bundle carries.
const REF: &str = "refs/heads/main";

/// The longest a request waits for that turn before it is told to come back.
pub(crate) const TURN_WAIT: Duration = Duration::from_secs(10);
const COME_BACK_S: u64 = 5;

/// The most requests waiting for that turn: each holds a thread, also when its caller has gone.
const QUEUE: usize = 8;

/// The turn of one server: one bundle at a time, as two requests for the same one must not write it
/// together. `git_mirror` takes the same turn for what loads every record.
#[derive(Default)]
pub(crate) struct Turn {
    building: Mutex<()>,
    waiting: AtomicUsize,
}

impl Turn {
    /// The turn, which lasts one request: a caller that stops asking for pieces holds nothing.
    pub(crate) fn take(&self, wait: Duration) -> Result<MutexGuard<'_, ()>> {
        let until = Instant::now() + wait;
        let busy = || {
            JigError::new(
                ErrorCode::Busy,
                tr!(es: "el servidor está preparando otra descarga (van de una en una): espera y reintenta", en: "the server is preparing another download (they go one at a time): wait and retry"),
            )
            .with_details(json!({"reason": "bundle_busy", "retry_after_s": COME_BACK_S}))
        };
        let mut queued = None;
        loop {
            jig_git::check_stop()?;
            match self.building.try_lock() {
                Ok(held) => return Ok(held),
                Err(TryLockError::Poisoned(e)) => return Ok(e.into_inner()),
                Err(TryLockError::WouldBlock) if Instant::now() < until => {
                    if queued.is_none() {
                        let place = Queued::take(&self.waiting).ok_or_else(busy)?;
                        queued = Some(place);
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(TryLockError::WouldBlock) => return Err(busy()),
            }
        }
    }

    /// How many wait for the turn now.
    #[cfg(feature = "test-rig")]
    pub(crate) fn waiting(&self) -> usize {
        self.waiting.load(Ordering::SeqCst)
    }
}

/// A place in the line for the turn, until it is dropped.
struct Queued<'a>(&'a AtomicUsize);

impl<'a> Queued<'a> {
    fn take(waiting: &'a AtomicUsize) -> Option<Self> {
        if waiting.fetch_add(1, Ordering::SeqCst) < QUEUE {
            return Some(Queued(waiting));
        }
        waiting.fetch_sub(1, Ordering::SeqCst);
        None
    }
}

impl Drop for Queued<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Project {
    /// `git_bundle(project, base?, tip?, offset?, length?)`: a piece of the bundle of
    /// `@base+1..=@tip` (without `base`, the whole history). Without `tip` it reaches the tip of the
    /// trunk; the next pieces must name the `tip` the first one answered.
    pub(crate) fn git_bundle(
        &self,
        base: Option<u64>,
        tip: Option<u64>,
        offset: u64,
        length: Option<u64>,
        turn: &Turn,
        pieces: &Pieces,
    ) -> Result<Value> {
        let _turn = turn.take(TURN_WAIT)?;
        let synced = match tip {
            Some(_) => None,
            None => Some(self.mirror_sync()?),
        };
        let upto = match &synced {
            Some((_, _, at)) => TxId(*at),
            None => self.tx_id(tip)?,
        };
        let base = base.unwrap_or(0);
        if base > upto.0 {
            return Err(JigError::invalid(
                tr!(es: "'base' (@{base}) va después de 'tip' ({upto})", en: "'base' (@{base}) comes after 'tip' ({upto})"),
            ));
        }
        // The fixed markers, which `git export` writes as tags: their names leave the server too.
        let marks: Vec<(String, u64)> = self
            .markers()
            .state()
            .live
            .values()
            .filter(|m| m.fixed() && m.tx <= upto.0)
            .map(|m| (format!("refs/tags/{}", m.name), m.tx))
            .collect();
        let tags: Vec<Value> = marks
            .iter()
            .map(|(name, tx)| json!({"ref": name, "tx": tx}))
            .collect();
        if base == upto.0 {
            // Nothing to send, and still refused: the receiver may be about to push what it has.
            let (dir, head, at) = match synced {
                Some(s) => s,
                None => self.mirror_sync()?,
            };
            self.refuse_private_history(upto)?;
            self.refuse_history(upto, &marks)?;
            let sha = commit_at(&dir, &head, at.saturating_sub(upto.0))?;
            return Ok(json!({
                "project": self.name, "tip": upto.0, "base": base, "ref": REF,
                "head_commit": sha, "base_commit": sha, "tags": tags, "size": 0, "hash": null,
                "offset": 0, "length": 0, "eof": true, "content_base64": "",
            }));
        }
        let rules = self.bundle_rules(&marks)?;
        let kept = self.mirror_dir().join("jig-bundles");
        let file = kept.join(format!("{base}-{}.bundle", upto.0));
        let note = file.with_extension("json");
        let cached = std::fs::read(&note)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .filter(|n| n["rules"] == rules.as_str() && file.is_file());
        let about = match cached {
            Some(n) => n,
            None => {
                let (dir, head, at) = match synced {
                    Some(s) => s,
                    None => self.mirror_sync()?,
                };
                if at != upto.0 {
                    return Err(JigError::new(
                        ErrorCode::Conflict,
                        tr!(es: "esa descarga ya no está en el servidor: vuelve a pedirla sin 'tip'", en: "that download is no longer on the server: ask for it again without 'tip'"),
                    )
                    .with_details(json!({"reason": "bundle_expired", "tip": at})));
                }
                self.refuse_private_history(upto)?;
                self.refuse_history(upto, &marks)?;
                std::fs::create_dir_all(&kept)?;
                prune(&kept);
                let about = build(&dir, &file, &head, base, upto.0, &rules)?;
                std::fs::write(&note, about.to_string())?;
                about
            }
        };
        let size = std::fs::metadata(&file)?.len();
        let start = offset.min(size);
        let wanted = length.unwrap_or(CHUNK_MAX).min(CHUNK_MAX).min(size - start);
        // Read under the turn and sent after it: so many pieces at once and no more.
        if wanted > 0 {
            answer::hold(pieces.take()?);
        }
        let mut chunk = Vec::new();
        let mut reader = std::fs::File::open(&file)?;
        reader.seek(SeekFrom::Start(start))?;
        reader.take(wanted).read_to_end(&mut chunk)?;
        Ok(json!({
            "project": self.name,
            "tip": upto.0,
            "base": base,
            "ref": REF,
            "head_commit": about["head_commit"],
            "base_commit": about["base_commit"],
            "tags": tags,
            "size": size,
            "hash": about["hash"],
            "offset": start,
            "length": chunk.len(),
            "eof": start + chunk.len() as u64 >= size,
            "content_base64": base64::engine::general_purpose::STANDARD.encode(&chunk),
        }))
    }

    /// What may change whether a built bundle can still be handed out: today's private patterns and
    /// the content rules. The history itself never changes.
    fn bundle_rules(&self, marks: &[(String, u64)]) -> Result<String> {
        let mut text = self.private_today()?.join("\n");
        for (name, tx) in marks {
            text.push_str(&format!("\0{name}@{tx}"));
        }
        if let Some(scan) = ExportScan::load(&self.home, &self.name)? {
            for file in &scan.files {
                text.push('\0');
                text.push_str(&std::fs::read_to_string(file)?);
            }
        }
        Ok(Hash::of(text.as_bytes()).to_hex())
    }

    /// The `[export] private` of this trunk's tip and of the principal trunk's.
    fn private_today(&self) -> Result<Vec<String>> {
        let mut patterns = self.tip_state()?.2.export.private;
        if let Some(first) = self.family.get(jig_types::trunk::PRINCIPAL) {
            patterns.extend(first.tip_state()?.2.export.private);
        }
        Ok(patterns)
    }

    /// Fails when the tree of any change up to `upto` held a path that the `[export] private` of that
    /// change, or today's, names: a Git history carries all of them.
    fn refuse_private_history(&self, upto: TxId) -> Result<()> {
        let today = self.private_today()?;
        let mut then: Vec<String> = Vec::new();
        let mut globs = compile(&today)?;
        let mut found = BTreeSet::new();
        for n in 1..=upto.0 {
            jig_git::check_stop()?;
            let record = self.store.record(TxId(n))?;
            let new_rules = record.changes.iter().any(|c| c.path.as_str() == "jig.toml");
            if new_rules {
                let tree = self.store.manifest(TxId(n))?;
                then = ProjectConfig::from_manifest(&self.store, &tree)?
                    .export
                    .private;
                globs = compile(today.iter().chain(&then))?;
            }
            if globs.is_empty() {
                continue;
            }
            let hidden = |p: &str| globs.iter().any(|g| g.matches(p));
            // New rules may name what was already there.
            if new_rules && !then.is_empty() {
                let tree = self.store.manifest(TxId(n))?;
                found.extend(
                    tree.entries
                        .iter()
                        .filter(|(_, e)| e.kind != EntryKind::Dir)
                        .filter(|(p, _)| hidden(p.as_str()))
                        .map(|(p, _)| p.as_str().to_string()),
                );
            }
            found.extend(
                record
                    .changes
                    .iter()
                    .filter(|c| hidden(c.path.as_str()))
                    .map(|c| c.path.as_str().to_string()),
            );
        }
        if found.is_empty() {
            return Ok(());
        }
        let shown: Vec<&String> = found.iter().take(5).collect();
        Err(JigError::new(
            ErrorCode::Forbidden,
            tr!(es: "la historia lleva {} ruta(s) privadas ([export] private de jig.toml) y no sale por Git", en: "the history carries {} private path(s) ([export] private in jig.toml) and does not leave through Git", found.len()),
        )
        .with_details(json!({"reason": "private_paths", "paths": shown})))
    }
}

fn compile<'a>(patterns: impl IntoIterator<Item = &'a String>) -> Result<Vec<Glob>> {
    patterns
        .into_iter()
        .map(|p| Glob::new(p).map_err(|e| JigError::invalid(format!("[export] private: {e}"))))
        .collect()
}

/// The commit `back` changes before `head`.
fn commit_at(dir: &Path, head: &str, back: u64) -> Result<String> {
    let mut cmd = git(Some(dir));
    cmd.args(["rev-parse", "--verify", &format!("{head}~{back}")]);
    Ok(run_git(cmd, "rev-parse")?.trim().to_string())
}

/// Writes the bundle of `@base+1..=@upto` from the mirror `dir`, whose `main` is at `head` (`@upto`),
/// and returns what is kept beside it.
fn build(dir: &Path, file: &Path, head: &str, base: u64, upto: u64, rules: &str) -> Result<Value> {
    let base_commit = match base {
        0 => None,
        _ => Some(commit_at(dir, head, upto - base)?),
    };
    let part: PathBuf = file.with_extension("part");
    // A test makes the preparation slow by writing the milliseconds beside the bundles.
    #[cfg(debug_assertions)]
    if let Some(ms) = std::fs::read_to_string(file.with_file_name("test-delay-ms"))
        .ok()
        .and_then(|t| t.trim().parse().ok())
    {
        std::thread::sleep(Duration::from_millis(ms));
    }
    let mut cmd = git(Some(dir));
    // One thread: the same history gives the same bytes.
    cmd.args(["-c", "pack.threads=1", "bundle", "create", "--quiet"])
        .arg(&part)
        .arg(REF);
    if let Some(sha) = &base_commit {
        cmd.arg(format!("^{sha}"));
    }
    run_git(cmd, "bundle create")?;
    // `main` may have moved while it was written.
    let mut heads = git(Some(dir));
    heads.args(["bundle", "list-heads"]).arg(&part);
    if !run_git(heads, "bundle list-heads")?.starts_with(head) {
        let _ = std::fs::remove_file(&part);
        return Err(JigError::new(
            ErrorCode::Busy,
            tr!(es: "el tronco avanzó mientras se preparaba la descarga: vuelve a pedirla", en: "the trunk moved while the download was being prepared: ask for it again"),
        ));
    }
    let hash = Hash::of_reader(std::fs::File::open(&part)?)?.to_hex();
    jig_fs::fsync_submit(&std::fs::File::open(&part)?)?;
    std::fs::rename(&part, file)?;
    Ok(json!({"rules": rules, "hash": hash, "head_commit": head, "base_commit": base_commit}))
}

/// Leaves room for one more bundle, dropping the oldest.
fn prune(kept: &Path) {
    let Ok(entries) = std::fs::read_dir(kept) else {
        return;
    };
    let mut old: Vec<(std::time::SystemTime, PathBuf)> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "bundle"))
        .filter_map(|p| Some((std::fs::metadata(&p).ok()?.modified().ok()?, p)))
        .collect();
    old.sort();
    let drop = old.len().saturating_sub(KEPT - 1);
    for (_, path) in old.into_iter().take(drop) {
        let _ = std::fs::remove_file(path.with_extension("json"));
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_export_waits_a_bounded_time_and_is_told_why() {
        let turn = Turn::default();
        let held = turn.take(Duration::from_secs(120)).unwrap();
        let refused = std::thread::scope(|s| {
            s.spawn(|| turn.take(Duration::from_millis(60)).map(|_| ()))
                .join()
                .unwrap()
        })
        .unwrap_err();
        assert_eq!(refused.code, ErrorCode::Busy);
        assert_eq!(refused.details["retry_after_s"], COME_BACK_S);
        assert!(
            refused.message.contains("otra descarga"),
            "{}",
            refused.message
        );
        // Another server of the same process has its own.
        drop(Turn::default().take(Duration::ZERO).unwrap());
        drop(held);
        drop(turn.take(Duration::from_secs(120)).unwrap());
    }
}

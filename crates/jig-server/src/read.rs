//! Read operations over the trunk: `log`, `show`, `cat`, `export`.

use std::collections::hash_map::Entry as Slot;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use jig_core::Glob;
use jig_types::trunk::PRINCIPAL;
use jig_types::{
    Change, ChangeOp, Entry, EntryKind, ErrorCode, Hash, JigError, Manifest, RelPath, TxId,
    TxRecord,
};
use serde_json::{Value, json};

use crate::config::ProjectConfig;
use crate::exportscan::{ExportScan, is_text};
use crate::project::Project;
use crate::util::{Result, op_name};

/// The most paths `show` lists.
const SHOW_CAP: usize = 1000;
/// The most bytes of content one `cat` answer carries inline.
const CAT_INLINE_MAX: u64 = 4 * 1024 * 1024;

/// Standard base64 with padding.
fn base64(data: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        out.push(A[(n >> 18) as usize & 63] as char);
        out.push(A[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            A[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            A[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// The most records one `log` returns.
const LOG_CAP: u64 = 1000;

pub(crate) fn summary(r: &TxRecord) -> Value {
    let mut out = json!({
        "tx": r.id.0,
        "parent": r.parent.0,
        "kind": r.kind,
        "motive": r.motive,
        "task": r.task,
        "agent": r.author.agent,
        "human": r.author.human,
        "responsible": r.author.responsible,
        "merged_by": r.dossier.evidence.as_ref().and_then(|e| e.merged_by.as_deref()),
        "model": r.author.model,
        "folder": r.folder,
        "time_unix_ms": r.time_unix_ms,
        "files": r.changes.len(),
        "has_notes": r.dossier.notes.is_some(),
        "links": r.dossier.links.len(),
        "git_commit": r.dossier.git.as_ref().map(|g| g.commit.as_str()),
        "claimed": r.dossier.git.as_ref().and_then(|g| g.claimed.as_ref()),
        "batch_id": r.dossier.evidence.as_ref().map(|e| e.batch_id).filter(|b| *b > 0),
    });
    // Only on a change that came from another jig server.
    if let Some(origin) = &r.dossier.declared_origin {
        out["declared_origin"] = origin.clone();
    }
    if !r.dossier.omitted.is_empty() {
        out["omitted"] = json!(r.dossier.omitted);
    }
    out
}

/// The paths `[export] private` names, for whoever reads only because the project is public: to them
/// those paths are not there.
#[derive(Default)]
pub struct Hidden(Vec<Glob>);

impl Hidden {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn hides(&self, path: &str) -> bool {
        self.0.iter().any(|g| g.matches(path))
    }

    /// `tree` without the hidden paths.
    pub fn tree(&self, mut tree: Manifest) -> Manifest {
        if !self.is_empty() {
            tree.entries.retain(|p, _| !self.hides(p.as_str()));
            tree.prune_dirs();
        }
        tree
    }

    /// [`Hidden::tree`] of a shared manifest: copied only when something is hidden from it.
    pub fn tree_shared(&self, tree: std::sync::Arc<Manifest>) -> std::sync::Arc<Manifest> {
        if self.is_empty() {
            return tree;
        }
        std::sync::Arc::new(self.tree((*tree).clone()))
    }

    /// Takes the hidden paths out of the changes of a record.
    pub fn changes(&self, changes: &mut Vec<Change>) {
        changes.retain(|c| !self.hides(c.path.as_str()));
    }
}

std::thread_local! {
    static PRIVATE_SHOWN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `read` with no path hidden from a public reader when `shown`: the transport's
/// `[net] public_reads_include_private`. It holds for this thread only and ends with `read`;
/// what exports apply is not touched.
pub fn with_private_paths_shown<T>(shown: bool, read: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            PRIVATE_SHOWN.set(self.0);
        }
    }
    let _restore = Restore(PRIVATE_SHOWN.replace(shown));
    read()
}

fn compile(patterns: &[String]) -> Result<Vec<Glob>> {
    patterns
        .iter()
        .map(|p| Glob::new(p).map_err(|e| JigError::invalid(format!("[export] private: {e}"))))
        .collect()
}

/// What a public reader does not see of many changes: each version of `jig.toml` is read once.
pub(crate) struct Privacy<'a> {
    project: &'a Project,
    /// The rules of today.
    tip: Hidden,
    /// The changes that touched `jig.toml`, oldest first.
    versions: Vec<u64>,
    seen: HashMap<u64, Hidden>,
    /// Nothing is hidden: see [`with_private_paths_shown`].
    all: bool,
}

impl Privacy<'_> {
    /// Whether today's rules hide `path`: then nothing of its history is looked at, so that asking
    /// for it costs what asking for a missing path does.
    pub(crate) fn hidden_today(&self, path: &str) -> bool {
        self.tip.hides(path)
    }

    /// The rules of the change `tx` together with today's.
    pub(crate) fn at(&mut self, tx: TxId) -> Result<&Hidden> {
        let upto = self.versions.partition_point(|t| *t <= tx.0);
        let version = self.versions[..upto].last().copied().unwrap_or(0);
        Ok(match self.seen.entry(version) {
            Slot::Occupied(known) => known.into_mut(),
            Slot::Vacant(slot) => {
                let mut globs = self.tip.0.clone();
                if !self.all {
                    globs.extend(self.project.globs_at(tx)?);
                }
                slot.insert(Hidden(globs))
            }
        })
    }

    pub(crate) fn hides(&mut self, tx: u64, path: &str) -> Result<bool> {
        Ok(self.at(TxId(tx))?.hides(path))
    }

    /// Takes out of `record` what a public reader does not see of it, and says what that was.
    pub(crate) fn strip(&mut self, record: &mut TxRecord) -> Result<&Hidden> {
        let hidden = self.at(record.id)?;
        hidden.changes(&mut record.changes);
        unclaim(record);
        Ok(hidden)
    }
}

/// A public reader is not told who Git says made a change: it names people and their e-mail.
fn unclaim(record: &mut TxRecord) {
    if let Some(git) = record.dossier.git.as_mut() {
        git.claimed = None;
    }
}

impl Project {
    /// The `[export] private` of the principal trunk's tip (and of this one's, when it is another)
    /// and of the `jig.toml` of each change of `at`.
    fn private_globs(&self, at: &[TxId]) -> Result<Vec<Glob>> {
        let mut globs = self.tip_globs()?;
        for tx in at {
            globs.extend(self.globs_at(*tx)?);
        }
        Ok(globs)
    }

    fn tip_globs(&self) -> Result<Vec<Glob>> {
        let mut patterns = self.tip_state()?.2.export.private;
        if self.trunk() != PRINCIPAL
            && let Some(first) = self.family.get(PRINCIPAL)
        {
            patterns.extend(first.tip_state()?.2.export.private);
        }
        compile(&patterns)
    }

    fn globs_at(&self, tx: TxId) -> Result<Vec<Glob>> {
        let tree = self.store.manifest_at(tx)?;
        compile(
            &ProjectConfig::from_manifest(&self.store, &tree)?
                .export
                .private,
        )
    }

    /// The rules for one request that looks at many changes.
    pub(crate) fn privacy(&self) -> Result<Privacy<'_>> {
        let all = PRIVATE_SHOWN.get();
        Ok(Privacy {
            all,
            project: self,
            tip: Hidden(if all { Vec::new() } else { self.tip_globs()? }),
            versions: self.changes_of("jig.toml")?,
            seen: HashMap::new(),
        })
    }

    /// What a public reader of the changes `at` does not see.
    pub fn hidden(&self, at: &[TxId]) -> Result<Hidden> {
        if PRIVATE_SHOWN.get() {
            return Ok(Hidden::default());
        }
        Ok(Hidden(self.private_globs(at)?))
    }

    /// [`Project::hidden`] for a request: nothing is hidden from who is not a public reader. `txs`
    /// are the changes it reads (`None`: the tip).
    pub(crate) fn hidden_from(&self, public: bool, txs: &[Option<u64>]) -> Result<Hidden> {
        if !public {
            return Ok(Hidden::default());
        }
        let at = txs
            .iter()
            .map(|t| self.tx_id(*t))
            .collect::<Result<Vec<_>>>()?;
        self.hidden(&at)
    }

    /// Takes out of `record` what a public reader does not see of it, and says what that was.
    pub(crate) fn strip_record(&self, public: bool, record: &mut TxRecord) -> Result<Hidden> {
        if !public {
            return Ok(Hidden::default());
        }
        let hidden = self.hidden(&[record.id])?;
        hidden.changes(&mut record.changes);
        unclaim(record);
        Ok(hidden)
    }

    /// A transaction id given by the client; `None` means the tip.
    pub fn tx_id(&self, requested: Option<u64>) -> Result<TxId> {
        let tip = self.store.tip();
        let id = requested.map(TxId).unwrap_or(tip);
        if id.0 == 0 || id > tip {
            return Err(JigError::not_found(format!(
                "la transacción {id} no existe; el tronco llega a {tip}"
            )));
        }
        Ok(id)
    }

    /// `log(project, range)`: newest first; without bounds, the last `limit` records.
    pub fn log(
        &self,
        from: Option<u64>,
        to: Option<u64>,
        limit: u64,
        public: bool,
    ) -> Result<Value> {
        let tip = self.store.tip().0;
        let limit = limit.clamp(1, LOG_CAP);
        let hi = to.unwrap_or(tip).min(tip);
        let lo = from
            .unwrap_or_else(|| (hi + 1).saturating_sub(limit))
            .max(1);
        let lo = lo.max((hi + 1).saturating_sub(LOG_CAP));
        let mut records = if lo <= hi {
            self.store.records(lo..=hi)?
        } else {
            Vec::new()
        };
        records.reverse();
        if public {
            let mut privacy = self.privacy()?;
            for record in &mut records {
                privacy.strip(record)?;
            }
        }
        Ok(json!({
            "project": self.name,
            "tip": tip,
            "records": records.iter().map(summary).collect::<Vec<_>>(),
        }))
    }

    /// `show(project, tx)`: one transaction with its changes.
    pub fn show(&self, tx: Option<u64>, public: bool) -> Result<Value> {
        let mut record = self.store.record(self.tx_id(tx)?)?;
        let hidden = self.strip_record(public, &mut record)?;
        let changes: Vec<Value> = record
            .changes
            .iter()
            .take(SHOW_CAP)
            .map(|c| {
                // A deleted entry is not in the tree of this change, so it has no hash to read.
                let (size, hash) = match &c.op {
                    ChangeOp::Add(e) => (e.size, Some(e.hash)),
                    ChangeOp::Modify { to, .. } => (to.size, Some(to.hash)),
                    ChangeOp::Delete(e) => (e.size, None),
                };
                json!({"path": c.path.as_str(), "op": op_name(&c.op), "size": size, "hash": hash})
            })
            .collect();
        let mut out = summary(&record);
        out["changes"] = Value::Array(changes);
        // The one of the tree the reader is shown.
        out["manifest"] = if hidden.is_empty() {
            json!(record.manifest)
        } else {
            json!(hidden.tree(self.store.manifest(record.id)?).hash())
        };
        if let Value::Object(card) = self.show_card(&record)? {
            for (key, value) in card {
                out[key] = value;
            }
        }
        Ok(out)
    }

    /// `cat(project, tx, path)`: where the stored content of one file lives.
    pub fn cat(&self, tx: Option<u64>, path: &str, public: bool) -> Result<Value> {
        let id = self.tx_id(tx)?;
        let path = RelPath::new(path)?;
        let hidden = self.hidden_from(public, &[Some(id.0)])?;
        let manifest = hidden.tree_shared(self.store.manifest_at(id)?);
        let entry = manifest
            .get(&path)
            .ok_or_else(|| JigError::not_found(format!("{path} no existe en {id}")))?;
        self.entry_report(id.0, &path, entry)
    }

    /// The answer of `cat` for `entry`, held at `path` by the tree of change `tx`.
    pub(crate) fn entry_report(&self, tx: u64, path: &RelPath, entry: &Entry) -> Result<Value> {
        let (kind, executable) = match entry.kind {
            EntryKind::File { executable } => ("file", executable),
            EntryKind::Symlink => ("symlink", false),
            EntryKind::Dir => ("dir", false),
        };
        let mut out = json!({
            "tx": tx,
            "path": path.as_str(),
            "kind": kind,
            "executable": executable,
            "mode": entry.file_mode().map(|m| format!("{m:04o}")),
            "size": entry.size,
            "hash": entry.hash,
            "blob": (self.store.readable_path(&entry.hash))
                .map_err(|e| e.in_file(path.as_str()))?,
        });
        if kind == "symlink" {
            out["target"] = json!(String::from_utf8_lossy(&self.store.read(&entry.hash)?));
        }
        Ok(out)
    }

    /// Adds the content of the file `out` describes (an answer of [`Project::cat`]) to `out`: `length`
    /// bytes from `offset` (at most [`CAT_INLINE_MAX`] per call), as `content` when they are UTF-8 text
    /// and as `content_base64` otherwise, with `eof` saying whether the file ends there.
    pub fn cat_content(&self, out: &mut Value, offset: u64, length: Option<u64>) -> Result<()> {
        let bytes: Vec<u8> = if out["kind"] == "symlink" {
            out["target"].as_str().unwrap_or("").as_bytes().to_vec()
        } else if out["kind"] == "file" {
            let hash = out["hash"]
                .as_str()
                .and_then(|h| Hash::from_hex(h).ok())
                .ok_or_else(|| JigError::internal("cat sin hash"))?;
            self.store.read(&hash)?
        } else {
            return Err(JigError::new(
                ErrorCode::Unsupported,
                "una carpeta no tiene contenido; tree la lista",
            ));
        };
        let total = bytes.len() as u64;
        let start = offset.min(total);
        let end = start
            .saturating_add(length.unwrap_or(CAT_INLINE_MAX).min(CAT_INLINE_MAX))
            .min(total);
        let slice = &bytes[start as usize..end as usize];
        match std::str::from_utf8(slice) {
            Ok(text) => {
                out["content"] = json!(text);
                out["encoding"] = json!("utf8");
            }
            Err(_) => {
                out["content_base64"] = json!(base64(slice));
                out["encoding"] = json!("base64");
            }
        }
        out["offset"] = json!(start);
        out["length"] = json!(end - start);
        out["eof"] = json!(end >= total);
        Ok(())
    }

    /// `export(project, tx, dest_dir)`: writes the tree of a transaction into a new or empty directory.
    /// Fails when `paths` (what an export would hand out) holds any that `[export] private` names, in
    /// the trunk's `jig.toml` or in the one of `@upto`.
    fn refuse_private<'a>(
        &self,
        upto: TxId,
        paths: impl Iterator<Item = &'a RelPath>,
    ) -> Result<()> {
        let globs = self.private_globs(&[upto])?;
        let found: BTreeSet<&str> = paths
            .map(RelPath::as_str)
            .filter(|p| globs.iter().any(|g| g.matches(p)))
            .collect();
        if found.is_empty() {
            return Ok(());
        }
        let shown: Vec<&str> = found.iter().take(5).copied().collect();
        Err(JigError::new(
            ErrorCode::Forbidden,
            format!(
                "la exportación lleva {} ruta(s) privadas ([export] private de jig.toml): {}; si el destino no es público, repite con --include-private",
                found.len(),
                shown.join(", ")
            ),
        )
        .with_details(json!({"reason": "private_paths", "paths": shown})))
    }

    /// Fails when a path or a content of `manifest` breaks the project's export rules (see
    /// `exportscan`); a project without a rule file is not checked. Returns what to report of them.
    fn refuse_content(&self, manifest: &Manifest) -> Result<Value> {
        let Some(scan) = ExportScan::load(&self.home, &self.name)? else {
            return Ok(rules_report(&[], false, &BTreeSet::new()));
        };
        let mut found = Vec::new();
        let mut unread = BTreeSet::new();
        for (path, entry) in &manifest.entries {
            let content = match entry.kind {
                EntryKind::Dir => Vec::new(),
                EntryKind::File { .. } | EntryKind::Symlink => self.store.read(&entry.hash)?,
            };
            if !is_text(&content) {
                unread.insert(path.as_str().to_string());
            }
            if let Some(why) = scan.find(path.as_str(), &content) {
                found.push(format!("{} ({why})", path.as_str()));
            }
        }
        refuse_found(&found)?;
        Ok(rules_report(&scan.files, false, &unread))
    }

    /// Like `refuse_content` for what a Git mirror up to `upto` carries: every content that was ever
    /// in the tree, each commit message and identity as written, and the names of `marks`.
    pub(crate) fn refuse_history(&self, upto: TxId, marks: &[(String, u64)]) -> Result<Value> {
        let Some(scan) = ExportScan::load(&self.home, &self.name)? else {
            return Ok(rules_report(&[], false, &BTreeSet::new()));
        };
        let mut found = Vec::new();
        let mut unread = BTreeSet::new();
        let mut read = HashSet::new();
        let mut prev = self.store.manifest(TxId(0))?;
        for n in 1..=upto.0 {
            jig_git::check_stop()?;
            let record = self.store.record(TxId(n))?;
            let head = jig_git::commit_head(&record);
            let in_head = [&head.message, &head.author, &head.committer]
                .into_iter()
                .find_map(|text| scan.find_text(text));
            if let Some(why) = in_head {
                found.push(format!("la confirmación de {} ({why})", record.id));
            }
            // The same difference of trees the mirror writes, not the changes the record lists.
            let cur = self.store.read_manifest(&record.manifest)?;
            for (path, entry) in &cur.entries {
                // Git carries no empty directory.
                if entry.kind == EntryKind::Dir
                    || prev
                        .entries
                        .get(path)
                        .is_some_and(|old| old.hash == entry.hash)
                    || !read.insert((path.clone(), entry.hash))
                {
                    continue;
                }
                let content = self.store.read(&entry.hash)?;
                if !is_text(&content) {
                    unread.insert(path.as_str().to_string());
                }
                if let Some(why) = scan.find(path.as_str(), &content) {
                    found.push(format!("{} en {} ({why})", path.as_str(), record.id));
                }
            }
            prev = cur;
        }
        for (name, tx) in marks {
            if *tx <= upto.0
                && let Some(why) = scan.find_text(name)
            {
                found.push(format!("{name} ({why})"));
            }
        }
        refuse_found(&found)?;
        Ok(rules_report(&scan.files, false, &unread))
    }

    /// The report of an export that was asked not to read its content rules, which the project's log
    /// records.
    fn skip_rules(&self, op: &str, tx: TxId, dest: &str) -> Value {
        self.emit(
            "export_scan_skipped",
            json!({"op": op, "tx": tx.0, "dest": dest}),
        );
        rules_report(&[], true, &BTreeSet::new())
    }

    pub fn export(
        &self,
        tx: Option<u64>,
        dest: &str,
        include_private: bool,
        skip_export_scan: bool,
    ) -> Result<Value> {
        let id = self.tx_id(tx)?;
        let dest_text = dest;
        let dest = Path::new(dest);
        if !dest.is_absolute() {
            return Err(JigError::invalid(
                "el destino del export debe ser una ruta absoluta",
            ));
        }
        let manifest = self.store.manifest_at(id)?;
        if !include_private {
            self.refuse_private(id, manifest.entries.keys())?;
        }
        let rules = if skip_export_scan {
            self.skip_rules("export", id, dest_text)
        } else {
            self.refuse_content(&manifest)?
        };
        let empty = match std::fs::read_dir(dest) {
            Ok(mut entries) => {
                if entries.next().is_some() {
                    if holds_tree(&manifest, dest) {
                        // The same export already finished (its answer may have been lost): same result.
                        return Ok(
                            json!({"tx": id.0, "dest": dest, "files": manifest.len(), "export_rules": rules}),
                        );
                    }
                    return Err(JigError::new(
                        ErrorCode::Conflict,
                        format!("{} no está vacío", dest.display()),
                    )
                    .server_path(dest));
                }
                true
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => return Err(e.into()),
        };
        let beside = dest.parent().unwrap_or(dest);
        std::fs::create_dir_all(beside)?;
        jig_scan::check_writable(beside, &manifest)?;
        // Written beside the destination and renamed into place, so a write cut short (a dead server,
        // a full disk) never leaves a partial tree that would make the retry fail with "not empty".
        let name = dest
            .file_name()
            .ok_or_else(|| JigError::invalid("el destino del export no tiene nombre"))?;
        let mut staging_name = std::ffi::OsString::from(".");
        staging_name.push(name);
        staging_name.push(".jig-export");
        let staging = dest.with_file_name(staging_name);
        match std::fs::remove_dir_all(&staging) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let placed = self.write_tree(&manifest, &staging).and_then(|()| {
            if empty {
                std::fs::remove_dir(dest)?;
            }
            std::fs::rename(&staging, dest).map_err(JigError::from)
        });
        if placed.is_err() {
            let _ = std::fs::remove_dir_all(&staging);
        }
        placed?;
        Ok(json!({"tx": id.0, "dest": dest, "files": manifest.len(), "export_rules": rules}))
    }

    /// `git_export(project, tx, dest, push)`: the outgoing Git mirror (see `gitmirror`).
    ///
    /// Fixed markers become tags (`refs/tags/<name>`); with `markers = "all"` the moving ones also
    /// become branches (`refs/heads/marker/<name>`) at where they point now (petition P2).
    pub fn git_export(
        &self,
        tx: Option<u64>,
        dest: &str,
        push: Option<&str>,
        markers: Option<&str>,
        include_private: bool,
        skip_export_scan: bool,
    ) -> Result<Value> {
        if skip_export_scan && push.is_some() {
            return Err(JigError::invalid("--skip-export-scan no va con --push"));
        }
        let upto = self.tx_id(tx)?;
        if !include_private {
            // The mirror carries the history, so every path that ever entered counts.
            let records = self.store.records(1..=upto.0)?;
            let paths = records.iter().flat_map(|r| &r.changes).map(|c| &c.path);
            self.refuse_private(upto, paths)?;
        }
        let all = match markers {
            None | Some("fixed") => false,
            Some("all") => true,
            Some(other) => {
                return Err(JigError::invalid(format!(
                    "markers {other:?}: usa \"fixed\" (etiquetas, por defecto) o \"all\" (también ramas marker/<nombre> para los móviles)"
                )));
            }
        };
        let marks: Vec<(String, u64)> = self
            .markers()
            .state()
            .live
            .values()
            .filter_map(|m| match (m.fixed(), all) {
                (true, _) => Some((format!("refs/tags/{}", m.name), m.tx)),
                (false, true) => Some((format!("refs/heads/marker/{}", m.name), m.tx)),
                (false, false) => None,
            })
            .collect();
        let rules = if skip_export_scan {
            self.skip_rules("git_export", upto, dest)
        } else {
            self.refuse_history(upto, &marks)?
        };
        let mut out = jig_git::export(
            &self.store,
            Path::new(dest),
            &jig_git::MirrorOpts {
                upto,
                push,
                marks: &marks,
            },
        )?;
        out["project"] = json!(self.name);
        out["export_rules"] = rules;
        Ok(out)
    }

    fn write_tree(&self, manifest: &Manifest, dest: &Path) -> Result<()> {
        match std::fs::read_dir(dest) {
            Ok(mut entries) => {
                if entries.next().is_some() {
                    return Err(JigError::new(
                        ErrorCode::Conflict,
                        format!("{} no está vacío", dest.display()),
                    )
                    .server_path(dest));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => std::fs::create_dir_all(dest)?,
            Err(e) => return Err(e.into()),
        }
        for path in manifest.entries.keys() {
            // Its configuration and hooks would run for whoever uses Git in the exported tree.
            if path.reaches_git() {
                return Err(JigError::invalid(format!(
                    "{path}: no se exporta una ruta que pasa por .git"
                )));
            }
        }
        // Links go last, so that no file is ever written through one.
        let is_link = |entry: &jig_types::Entry| entry.kind == EntryKind::Symlink;
        let ordered = manifest
            .entries
            .iter()
            .filter(|(_, e)| !is_link(e))
            .chain(manifest.entries.iter().filter(|(_, e)| is_link(e)));
        // The tree is new: anything already where an entry goes is another entry, under a name this
        // disk takes for the same.
        let mut names = jig_fs::Names::default();
        for (path, entry) in ordered {
            names.check(dest, path.as_str())?;
            let target = path.to_fs_path(dest);
            if entry.kind != EntryKind::Dir && std::fs::symlink_metadata(&target).is_ok() {
                return Err(JigError::new(
                    ErrorCode::Conflict,
                    format!("{path}: el disco ya tiene ahí otra entrada"),
                ));
            }
            if let Some(parent) = path.parent() {
                make_dirs(dest, &parent)?;
            }
            match entry.kind {
                EntryKind::File { .. } => {
                    (self.store.copy_blob_to(&entry.hash, &target))
                        .map_err(|e| e.in_file(path.as_str()))?;
                    // Never set-user-ID or set-group-ID: the file is the server user's.
                    let mode = entry.file_mode().unwrap_or(0o644) & 0o1777;
                    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(mode))?;
                }
                EntryKind::Dir => make_dirs(dest, path)?,
                EntryKind::Symlink => {
                    let link = self.store.read(&entry.hash)?;
                    std::os::unix::fs::symlink(std::ffi::OsStr::from_bytes(&link), &target)?;
                }
            }
        }
        jig_fs::verify_names(dest, manifest.entries.keys().map(RelPath::as_str))?;
        Ok(())
    }
}

/// The most unread paths an export lists.
const UNREAD_CAP: usize = 50;

/// `export_rules` of an export's answer.
fn rules_report(files: &[PathBuf], skipped: bool, unread: &BTreeSet<String>) -> Value {
    json!({
        "applied": !files.is_empty(),
        "skipped": skipped,
        "files": files,
        "unread": unread.iter().take(UNREAD_CAP).collect::<Vec<_>>(),
        "unread_count": unread.len(),
    })
}

/// The refusal of an export that found `found` against the project's rules; `Ok` when it found nothing.
fn refuse_found(found: &[String]) -> Result<()> {
    if found.is_empty() {
        return Ok(());
    }
    let shown: Vec<&str> = found.iter().take(5).map(String::as_str).collect();
    Err(JigError::new(
        ErrorCode::Forbidden,
        format!(
            "la exportación lleva {} archivo(s) con contenido privado: {}; cámbialo antes de exportar, o pide a quien administra el servidor que revise las reglas",
            found.len(),
            shown.join(", ")
        ),
    )
    .with_details(json!({"reason": "private_content", "paths": shown})))
}

/// Makes `dir` under `root` one level at a time: what is already there must be a real directory.
fn make_dirs(root: &Path, dir: &RelPath) -> Result<()> {
    let mut at = root.to_path_buf();
    for part in dir.components() {
        at.push(part);
        match std::fs::create_dir(&at) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if !std::fs::symlink_metadata(&at)?.is_dir() {
                    return Err(JigError::new(
                        ErrorCode::Conflict,
                        format!("{} no es una carpeta", at.display()),
                    )
                    .server_path(&at));
                }
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// Whether `dir` holds exactly the files, links and permission bits of `manifest`.
fn holds_tree(manifest: &Manifest, dir: &Path) -> bool {
    let mut files = 0usize;
    let mut empty_dirs = 0usize;
    let mut pending = vec![dir.to_path_buf()];
    while let Some(d) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else {
            return false;
        };
        let mut any = false;
        for entry in entries.flatten() {
            any = true;
            match entry.file_type() {
                Ok(t) if t.is_dir() => pending.push(entry.path()),
                Ok(_) => files += 1,
                Err(_) => return false,
            }
        }
        if !any && d != dir {
            empty_dirs += 1;
        }
    }
    files + empty_dirs == manifest.len()
        && manifest.entries.iter().all(|(path, entry)| {
            let target = path.to_fs_path(dir);
            match entry.kind {
                EntryKind::File { .. } => {
                    std::fs::symlink_metadata(&target).is_ok_and(|m| {
                        m.is_file()
                            && Some(m.permissions().mode() & 0o7777)
                                == entry.file_mode().map(|mode| mode & 0o1777)
                    }) && std::fs::read(&target).is_ok_and(|b| Hash::of(&b) == entry.hash)
                }
                EntryKind::Dir => std::fs::symlink_metadata(&target).is_ok_and(|m| m.is_dir()),
                EntryKind::Symlink => std::fs::read_link(&target)
                    .is_ok_and(|l| Hash::of(l.as_os_str().as_bytes()) == entry.hash),
            }
        })
}

#[cfg(test)]
mod base64_tests {
    use super::base64;

    #[test]
    fn it_encodes_like_the_standard() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(&[0, 255, 254, 1]), "AP/+AQ==");
    }
}

#[cfg(test)]
mod export_tests {
    use super::{RelPath, make_dirs};

    #[test]
    fn a_directory_of_an_export_is_never_reached_through_a_link() {
        let tmp = tempfile::tempdir().unwrap();
        let (root, outside) = (tmp.path().join("out"), tmp.path().join("outside"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("a")).unwrap();
        assert!(make_dirs(&root, &RelPath::new("a/b").unwrap()).is_err());
        assert!(!outside.join("b").exists());
    }
}

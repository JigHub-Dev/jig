//! `land` with the content of the files inside the request, for a client that cannot reach a working
//! folder (a web editor on another machine). The server takes a folder for the duration of the
//! request, writes the files into it and runs the ordinary `land`: authorship, zones, approvals,
//! `check`, the queue and the ledger are those of any other change.
//!
//! A server that only hosts (`host_only`) keeps no working folder, not even for a moment: the change
//! is made in the store and enters through the same queue, like a `revert`. So does, in any server,
//! a change that deletes a `.git` or `.jig` path of the trunk, which no folder holds.

// lang:begin

use jig_types::{msg, tr};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::mpsc::channel;
use std::time::Instant;

use base64::Engine;
use jig_core::{diff, merge_files};
use jig_scan::{TreeRules, is_blocked_path};
use jig_store::Store;
use jig_types::{
    Author, Change, ChangeOp, Entry, EntryKind, ErrorCode, Hash, JigError, Link, LinkKind,
    Manifest, RelPath, TxId, TxRecord,
};
use serde_json::{Value, json};

use crate::approval::{NewApproval, change_rows_of};
use crate::batch::{Group, Job, Outcome};
use crate::dossier::{LINKS_MAX, LandExtras};
use crate::landfilter::{MAX_LINK, check_link};
use crate::ledger::{self, LedgerEntry};
use crate::project::Project;
use crate::rulemerge::MergeKit;
use crate::server::{Server, land_extras};
use crate::util::{Args, Result};

/// The most files one request carries. Their content may be named by hash (`blob`, see
/// `blob_put`), so what bounds a change is the request itself and `[intake] land_max_mb`.
const MAX_FILES: usize = 20_000;
/// The most bytes of content, decoded, one request carries. The request as a whole is also bound by
/// the 4 MiB of a line of the socket and of a body of the network.
const MAX_BYTES: usize = 3 * 1024 * 1024;

/// One element of `files`.
pub(crate) struct InlineFile {
    pub(crate) path: RelPath,
    /// `None` deletes the path.
    pub(crate) content: Option<Content>,
    pub(crate) executable: Option<bool>,
    /// The content is the target of a symbolic link.
    pub(crate) symlink: bool,
    /// What the client's edit started from, when it is not what `base` holds for the path: the entry,
    /// or `None` for a path it did not have.
    pub(crate) base: Option<Option<Entry>>,
    pub(crate) unchanged_since: Option<u64>,
    /// Git versions it in a first upload: `.gitignore` does not refuse it.
    pub(crate) versioned: bool,
}

/// What a file is to hold.
pub(crate) struct Content {
    pub(crate) hash: Hash,
    /// Zero until the upload a `blob` names has been looked up.
    size: u64,
    /// The content the request carries; `None` for a `blob`.
    bytes: Option<Vec<u8>>,
}

impl Content {
    fn inline(bytes: Vec<u8>) -> Content {
        Content {
            hash: Hash::of(&bytes),
            size: bytes.len() as u64,
            bytes: Some(bytes),
        }
    }
}

/// Puts in the store what the files name by hash; all that is missing is said at once.
fn take_blobs(
    home: &std::path::Path,
    project: &Project,
    files: &mut [InlineFile],
    keep: bool,
) -> Result<()> {
    let mut missing = Vec::new();
    // Many files may name one content: it is read once.
    let mut sizes: HashMap<Hash, u64> = HashMap::new();
    for content in files.iter_mut().filter_map(|f| f.content.as_mut()) {
        if content.bytes.is_some() {
            continue;
        }
        if let Some(size) = sizes.get(&content.hash) {
            content.size = *size;
            continue;
        }
        match crate::uploads::take(home, project, &content.hash, keep)? {
            Some(size) => {
                content.size = size;
                sizes.insert(content.hash, size);
            }
            None => missing.push(content.hash.to_hex()),
        }
    }
    if missing.is_empty() {
        return Ok(());
    }
    Err(
        JigError::invalid(msg!(es: "faltan contenidos que 'files' nombra: súbelos con blob_put y repite", en: "contents that 'files' names are missing: upload them with blob_put and try again").get())
            .with_details(json!({"reason": "unknown_blob", "missing": missing})),
    )
}

/// The `base` object of one file: `{hash, size, executable?, symlink?}`, or `null` when there was none.
fn base_entry(path: &str, value: &Value) -> Result<Option<Entry>> {
    if value.is_null() {
        return Ok(None);
    }
    let bad = || {
        JigError::invalid(
            tr!(es: "{path}: 'base' es {{hash, size}} o null", en: "{path}: 'base' is {{hash, size}} or null"),
        )
    };
    let hash = Hash::from_hex(value["hash"].as_str().ok_or_else(bad)?)?;
    let kind = if value["symlink"].as_bool() == Some(true) {
        EntryKind::Symlink
    } else {
        EntryKind::File {
            executable: value["executable"].as_bool() == Some(true),
        }
    };
    Ok(Some(Entry {
        kind,
        hash,
        size: value["size"].as_u64().ok_or_else(bad)?,
        mode: None,
    }))
}

/// An `if_unchanged_since` value: a number or `@N`.
pub(crate) fn since_of(value: Option<&Value>) -> Result<Option<u64>> {
    let bad = || {
        JigError::invalid(
            msg!(es: "'if_unchanged_since' es un @N", en: "'if_unchanged_since' is an @N").get(),
        )
    };
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n.as_u64().map(Some).ok_or_else(bad),
        Some(Value::String(s)) => s
            .trim()
            .trim_start_matches('@')
            .parse()
            .map(Some)
            .map_err(|_| bad()),
        Some(_) => Err(bad()),
    }
}

/// `files`; only a `dry_run` may bring none (it asks whether the caller may land at all).
fn parse_files(value: &Value, dry_run: bool) -> Result<Vec<InlineFile>> {
    let items = value
        .as_array()
        .filter(|items| dry_run || !items.is_empty())
        .ok_or_else(|| JigError::invalid(msg!(es: "'files' es una lista con al menos un archivo", en: "'files' is a list with at least one file").get()))?;
    let too_large = |what: String| {
        JigError::invalid(what).with_details(json!({
            "reason": "too_large",
            "max_files": MAX_FILES,
            "max_bytes": MAX_BYTES,
        }))
    };
    if items.len() > MAX_FILES {
        return Err(too_large(
            tr!(es: "'files' admite {MAX_FILES} archivos y trae {}", en: "'files' takes {MAX_FILES} files and has {}",
                items.len()
            ),
        ));
    }
    let mut out: Vec<InlineFile> = Vec::with_capacity(items.len());
    let mut bytes = 0usize;
    let mut seen: HashSet<RelPath> = HashSet::new();
    for item in items {
        let raw = item["path"]
            .as_str()
            .ok_or_else(|| JigError::invalid(msg!(es: "un elemento de 'files' sin 'path'", en: "an item of 'files' has no 'path'").get()))?;
        if raw.chars().any(|c| c.is_control() || c == '\\') {
            return Err(JigError::invalid(
                tr!(es: "{raw:?}: una ruta no lleva '\\' ni caracteres de control", en: "{raw:?}: a path has no '\\' or control characters"
                ),
            ));
        }
        let path = RelPath::new(raw)?;
        let delete = item["delete"].as_bool() == Some(true);
        // Deleting a `.git` or `.jig` stays possible: it is how a tree that already holds one gets rid
        // of it. The names of a rename are refused both ways, like by git push.
        if path.reaches_rename_temp() || (!delete && path.reaches_reserved()) {
            return Err(JigError::invalid(
                tr!(es: "{raw}: en .git y .jig, y en los nombres que jig reserva (.jr-*, .*.jig-rename-*), no se escribe", en: "{raw}: nothing is written in .git or .jig, or to names jig reserves (.jr-*, .*.jig-rename-*)"
                ),
            ));
        }
        let one = || {
            JigError::invalid(
                tr!(es: "{raw}: lleva exactamente uno de 'content', 'content_base64', 'blob' o 'delete': true", en: "{raw}: takes exactly one of 'content', 'content_base64', 'blob' or 'delete': true"
                ),
            )
        };
        let given = (&item["content"], &item["content_base64"], &item["blob"]);
        let content = match (given, delete) {
            ((Value::Null, Value::Null, Value::Null), true) => None,
            ((Value::String(text), Value::Null, Value::Null), false) => {
                Some(Content::inline(text.clone().into_bytes()))
            }
            ((Value::Null, Value::String(encoded), Value::Null), false) => Some(Content::inline(
                base64::engine::general_purpose::STANDARD
                    .decode(encoded)
                    .map_err(|e| {
                        JigError::invalid(format!("{raw}: content_base64 ilegible ({e})"))
                    })?,
            )),
            ((Value::Null, Value::Null, Value::String(hash)), false) => Some(Content {
                hash: Hash::from_hex(hash)?,
                size: 0,
                bytes: None,
            }),
            _ => return Err(one()),
        };
        bytes += content
            .as_ref()
            .and_then(|c| c.bytes.as_ref())
            .map_or(0, Vec::len);
        if bytes > MAX_BYTES {
            return Err(too_large(
                tr!(es: "el contenido de 'files' pasa de {MAX_BYTES} bytes", en: "the content of 'files' is over {MAX_BYTES} bytes"
                ),
            ));
        }
        if !seen.insert(path.clone()) {
            return Err(JigError::invalid(
                tr!(es: "{raw} está dos veces en 'files'", en: "{raw} is in 'files' twice"
                ),
            ));
        }
        out.push(InlineFile {
            path,
            content,
            executable: item["executable"].as_bool(),
            symlink: item["symlink"].as_bool() == Some(true),
            base: item
                .get("base")
                .map(|value| base_entry(raw, value))
                .transpose()?,
            unchanged_since: since_of(item.get("if_unchanged_since"))?,
            versioned: false,
        });
    }
    Ok(out)
}

impl InlineFile {
    /// A file of a commit that is already in the store (`git_bundle_apply`).
    pub(crate) fn stored(path: RelPath, hash: Hash, size: u64, mode: &str) -> InlineFile {
        InlineFile {
            path,
            content: Some(Content {
                hash,
                size,
                bytes: None,
            }),
            executable: Some(mode == "100755"),
            symlink: mode == "120000",
            base: None,
            unchanged_since: None,
            versioned: false,
        }
    }

    pub(crate) fn deleted(path: RelPath) -> InlineFile {
        InlineFile {
            path,
            content: None,
            executable: None,
            symlink: false,
            base: None,
            unchanged_since: None,
            versioned: false,
        }
    }
}

/// `base`, a valid tree, with the files applied: only what they bring is looked at.
pub(crate) fn edited(store: &Store, base: &Manifest, files: &[InlineFile]) -> Result<Manifest> {
    let next = applied(store, base, files)?;
    check_clashes(&next, files)?;
    Ok(next)
}

/// `next` is a valid tree with `files` applied: fails as [`Manifest::validate`] would if one of
/// them left a path both a file and a directory.
pub(crate) fn check_clashes(next: &Manifest, files: &[InlineFile]) -> Result<()> {
    match next.clashes_at(files.iter().map(|f| &f.path)) {
        true => next.validate(),
        false => Ok(()),
    }
}

/// [`edited`] without the check of the whole tree, for who asks it of what changed.
pub(crate) fn applied(store: &Store, base: &Manifest, files: &[InlineFile]) -> Result<Manifest> {
    let mut next = base.clone();
    // Deletions first, so that a file may become a directory (or the other way round).
    for f in files.iter().filter(|f| f.content.is_none()) {
        if base.get(&f.path).is_none_or(|e| e.kind == EntryKind::Dir) {
            return Err(JigError::not_found(
                tr!(es: "no hay archivo {} que borrar", en: "there is no file {} to delete",
                    f.path.as_str()
                ),
            ));
        }
        next.entries.remove(&f.path);
    }
    for f in files {
        let Some(content) = &f.content else { continue };
        let old = base.get(&f.path);
        let executable = f.executable.unwrap_or_else(|| {
            old.is_some_and(|e| matches!(e.kind, EntryKind::File { executable: true }))
        });
        let kind = if f.symlink {
            match &content.bytes {
                Some(bytes) => check_link(&f.path, bytes)?,
                None if content.size > MAX_LINK as u64 => check_link(&f.path, &[])?,
                None => check_link(&f.path, &store.blobs().read_verified(&content.hash)?)?,
            }
            EntryKind::Symlink
        } else {
            EntryKind::File { executable }
        };
        next.insert(
            f.path.clone(),
            Entry {
                kind,
                hash: match &content.bytes {
                    Some(bytes) => store.put_bytes(bytes)?,
                    None => content.hash,
                },
                size: content.size,
                mode: old.filter(|e| e.kind == kind).and_then(|e| e.mode),
            },
        );
    }
    next.prune_dirs();
    Ok(next)
}

/// The trunk with the sent paths as they were where the client's edit started: at `@base`, or what
/// each file says of itself. Joining from there is the three-way union of a folder left behind. It is
/// the trunk's own tree, shared, when none of them changed since.
pub(crate) fn started_from(
    store: &Store,
    tip: &Arc<Manifest>,
    files: &[InlineFile],
    base: u64,
) -> Result<Arc<Manifest>> {
    let then = store.manifest_at(TxId(base))?;
    let mut old = Arc::clone(tip);
    for f in files {
        match f.base.unwrap_or_else(|| then.get(&f.path).copied()) {
            Some(entry) => {
                if !store.has_content(&entry.hash, entry.size) {
                    return Err(JigError::invalid(tr!(es: "{}: el servidor no tiene el contenido del que partió la edición", en: "{}: the server does not have the content the edit started from",
                        f.path.as_str()
                    ))
                    .with_details(json!({"reason": "unknown_base"})));
                }
                if old.get(&f.path) != Some(&entry) {
                    Arc::make_mut(&mut old).insert(f.path.clone(), entry);
                }
            }
            None => {
                if old.get(&f.path).is_some() {
                    Arc::make_mut(&mut old).entries.remove(&f.path);
                }
            }
        }
    }
    if !Arc::ptr_eq(&old, tip) {
        let changed = Arc::make_mut(&mut old);
        changed.prune_dirs();
        check_clashes(changed, files)?;
    }
    Ok(old)
}

/// The name of `tree` when it is the trunk's tree at one of `txs`.
fn trunk_name_of(
    store: &Store,
    tree: &Arc<Manifest>,
    txs: [Option<u64>; 2],
) -> Result<Option<Hash>> {
    for tx in txs.into_iter().flatten().filter(|n| *n > 0) {
        let there = store.manifest_at(TxId(tx))?;
        if Arc::ptr_eq(&there, tree) || there == *tree {
            return Ok(Some(store.record_head(TxId(tx))?.manifest));
        }
    }
    Ok(None)
}

/// A `land` with its files inside, about to take the route through a folder.
pub(crate) struct FolderLand<'a, 'p> {
    pub(crate) request_id: &'a str,
    pub(crate) args: &'a Args<'a>,
    pub(crate) project: &'p std::sync::Arc<Project>,
    pub(crate) files: &'a [InlineFile],
    pub(crate) base: Option<u64>,
    pub(crate) extras: LandExtras,
    /// What `files` names by hash, held until something else names it.
    pub(crate) named: Option<crate::gc::Pinned>,
}

/// What a three-way union was given, to say which contents clashed.
pub(crate) struct Sides {
    pub(crate) old: Arc<Manifest>,
    pub(crate) mine: Arc<Manifest>,
}

/// A clash of a `land` with `base`: `reason: "merge"`, and for each path the contents of the three
/// sides and the changes of the trunk that touched it.
pub(crate) fn merge_refusal(
    project: &Project,
    mut e: JigError,
    sides: &Sides,
    base: u64,
) -> JigError {
    if e.details["reason"] != "file_conflict" {
        return e;
    }
    let Ok((tip, theirs)) = project.store.tip_manifest() else {
        return e;
    };
    let records = project.store.records(base + 1..=tip.0).unwrap_or_default();
    e.details["reason"] = json!("merge");
    for item in e.details["conflicts"].as_array_mut().into_iter().flatten() {
        let Some(path) = item["path"].as_str().and_then(|p| RelPath::new(p).ok()) else {
            continue;
        };
        sides.describe(item, &path, &theirs, &records);
    }
    e
}

impl Sides {
    /// The three contents of a clashing path (`null` where the path is absent) and the changes of
    /// the trunk since `base` that touched it.
    fn describe(&self, item: &mut Value, path: &RelPath, theirs: &Manifest, records: &[TxRecord]) {
        let hash = |m: &Manifest| m.get(path).map(|entry| entry.hash.to_hex());
        item["base_hash"] = json!(hash(&self.old));
        item["mine_hash"] = json!(hash(&self.mine));
        item["theirs_hash"] = json!(hash(theirs));
        item["txs"] = json!(
            records
                .iter()
                .filter(|r| r.changes.iter().any(|c| c.path == *path))
                .map(|r| r.id.0)
                .collect::<Vec<_>>()
        );
    }
}

/// Refuses, before anything is written, the new content that does not fit in the quota.
pub(crate) fn refuse_over_quota(project: &Project, files: &[InlineFile]) -> Result<()> {
    let new_bytes: u64 = files
        .iter()
        .filter_map(|f| f.content.as_ref())
        .filter(|c| c.bytes.is_some() && !project.store.has_content(&c.hash, c.size))
        .map(|c| c.size)
        .sum();
    if new_bytes > 0 {
        project.check_quota_with(new_bytes)?;
    }
    Ok(())
}

/// What the scan of a folder holding `tree` would refuse or leave out of the sent files: a path the
/// security rules block, or one the rules of the project ignore.
pub(crate) fn check_sent(project: &Project, tree: &Manifest, files: &[InlineFile]) -> Result<()> {
    check_sent_keeping(project, tree, files, &mut None)
}

/// [`check_sent`] for one tree after another: the rules are read again only when a sent file is
/// one of them.
pub(crate) fn check_sent_keeping(
    project: &Project,
    tree: &Manifest,
    files: &[InlineFile],
    kept: &mut Option<TreeRules>,
) -> Result<()> {
    // Before any path is matched against a rule.
    for f in files.iter().filter(|f| f.content.is_some()) {
        jig_types::check_path_bounds(f.path.as_str())?;
    }
    if files
        .iter()
        .any(|f| jig_scan::RULE_FILES.contains(&f.path.file_name()))
    {
        *kept = None;
    }
    let rules = match kept {
        Some(rules) => rules,
        None => kept.insert(TreeRules::of_tree(tree, |entry| {
            project.store.blobs().read_verified(&entry.hash)
        })?),
    };
    let stops = project.stops_secret_names();
    let (mut blocked, mut ignored) = (Vec::new(), Vec::new());
    let mut own = None;
    for f in files.iter().filter(|f| f.content.is_some()) {
        let mut out = rules.is_ignored(&f.path);
        if out && f.versioned {
            let own = match &mut own {
                Some(own) => own,
                None => own.insert(crate::landfilter::rules_without_gitignore(tree, |entry| {
                    project.store.blobs().read_verified(&entry.hash)
                })?),
            };
            out = own.is_ignored(&f.path);
        }
        if out {
            ignored.push(f.path.as_str());
        } else if stops && is_blocked_path(&f.path) {
            blocked.push(f.path.as_str());
        }
    }
    if !blocked.is_empty() {
        return Err(
            JigError::new(ErrorCode::BlockedPath, jig_scan::blocked_message(&blocked))
                .with_details(json!({"paths": blocked})),
        );
    }
    if !ignored.is_empty() {
        return Err(JigError::invalid(tr!(es: "{} no puede entrar: el proyecto ignora esa ruta", en: "{} cannot land: the project ignores that path",
            ignored.join(", ")
        ))
        .with_details(json!({"reason": "ignored_path", "paths": ignored})));
    }
    Ok(())
}

/// The change of the trunk after `from` that left one of these paths as `mine` does; else the tip.
fn holding_tx(store: &Store, from: u64, mine: &[Change]) -> Result<u64> {
    let after = |op: &ChangeOp| match op {
        ChangeOp::Add(e) | ChangeOp::Modify { to: e, .. } => Some(*e),
        ChangeOp::Delete(_) => None,
    };
    let wanted: HashMap<&RelPath, Option<Entry>> =
        mine.iter().map(|c| (&c.path, after(&c.op))).collect();
    let tip = store.tip().0;
    let first = (from + 1).max(tip.saturating_sub(2000)).max(1);
    if first > tip {
        return Ok(tip);
    }
    let found = store
        .records(first..=tip)?
        .iter()
        .filter(|r| {
            r.changes
                .iter()
                .any(|c| wanted.get(&c.path) == Some(&after(&c.op)))
        })
        .map(|r| r.id.0)
        .max();
    Ok(found.unwrap_or(tip))
}

/// What a `land` with these files would do, without a folder, a record or a spent request id: the
/// union is made in memory, and every refusal that does not need the disk is raised as usual.
fn preview(
    project: &Project,
    files: &[InlineFile],
    base: Option<u64>,
    extras: &crate::dossier::LandExtras,
    allow_mass_delete: bool,
    motive: &str,
) -> Result<Value> {
    // The union may write joined contents: a collection must not run under it.
    let _gate = project.ext.gate.enter();
    let (tip, tip_manifest, cfg) = project.tip_state()?;
    let store = &project.store;
    // The preview writes the contents too.
    refuse_over_quota(project, files)?;
    let old = match base {
        Some(n) => started_from(store, &tip_manifest, files, n)?,
        None => Arc::clone(&tip_manifest),
    };
    let next = edited(store, &old, files)?;
    next.check_new_names(&old)?;
    let mine = diff(&old, &next);
    let settings = &cfg.land;
    let mut warnings = crate::landfilter::screen(store, settings, project.widens_filter(), &mine)?;
    warnings.extend(crate::landfilter::secret_gate(
        project,
        &cfg,
        &mine,
        &[
            ("motivo", motive),
            ("tarea", extras.record_task.as_deref().unwrap_or("")),
            ("notas", extras.notes.as_deref().unwrap_or("")),
        ],
        &[extras.author.as_deref().unwrap_or("")],
    )?);
    project.check_land_size(&old, &mine)?;
    project.store.check_new_entries(&mine)?;
    if mine.iter().any(|c| !matches!(c.op, ChangeOp::Delete(_))) {
        project.check_quota()?;
    }
    let expect = extras
        .unchanged_paths
        .iter()
        .map(|(path, since)| Ok((RelPath::new(path)?, *since)))
        .collect::<Result<Vec<_>>>()?;
    crate::land::check_unchanged(store, &expect, tip)?;
    crate::land::guard_mass_delete(&mine, old.len(), settings, allow_mass_delete)?;
    if extras.clobber_guard && extras.git.is_none() {
        crate::clobber::guard(project, &cfg, base.unwrap_or(tip.0), &mine, &extras.replace)?;
    }
    let kit = MergeKit::new(store, &cfg)?.following(project);
    let merged = merge_files(&old, &next, &tip_manifest, &kit.merger());
    let since = base.unwrap_or(tip.0);
    let records = store.records(since + 1..=tip.0).unwrap_or_default();
    let sides = Sides {
        old,
        mine: Arc::new(next),
    };
    let listed = project.conflict_list(since, &merged.conflicts);
    let conflicts: Vec<Value> = merged
        .conflicts
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let mut item = json!({"path": c.path.as_str()});
            sides.describe(&mut item, &c.path, &tip_manifest, &records);
            if c.rename.is_some() {
                item["note"] = listed[i]["note"].clone();
            }
            item
        })
        .collect();
    let net = diff(&tip_manifest, &merged.merged);
    let review = extras.review.as_deref();
    let reasons = if conflicts.is_empty() {
        project.hold_reasons(&tip_manifest, &merged.merged, &net, review, "")?
    } else {
        project.hold_reasons(&sides.old, &sides.mine, &mine, review, "")?
    };
    let mut answer = json!({
        "dry_run": true,
        "landed": false,
        "clean": conflicts.is_empty(),
        "tip": tip.0,
        "trunk": project.trunk(),
        "conflicts": conflicts,
        "warnings": warnings,
        "zones": crate::graft::zone_names(&reasons),
    });
    if merged.conflicts.is_empty() && net.is_empty() {
        answer["nothing_to_land"] = json!(true);
    }
    Ok(answer)
}

impl Server {
    /// The answer of an earlier inline `land` with this request id, when its change is in the trunk
    /// or waits for approval. The folder of a retry is another one, so the folder's own replay cannot
    /// tell.
    fn replay_inline(&self, project: &Project, request_id: &str) -> Result<Option<Value>> {
        if request_id.is_empty() {
            return Ok(None);
        }
        let Some(entry) = ledger::lookup(&self.home, request_id)? else {
            return Ok(None);
        };
        if entry.op != "land" {
            return Ok(None);
        }
        let response = entry.response;
        let entered = response["tx"].as_u64().is_some_and(|tx| {
            project.store.record(TxId(tx)).is_ok_and(|r| {
                response["manifest"]
                    .as_str()
                    .and_then(|h| Hash::from_hex(h).ok())
                    == Some(r.manifest)
            })
        });
        Ok((entered || response["pending"] == true).then_some(response))
    }

    /// The `land` of `files` in a server that keeps no folder: what `land_once` asks of a draft,
    /// asked of the tree the files make, which then enters through the queue.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn land_without_folder(
        &self,
        request_id: &str,
        args: &Args<'_>,
        project: &Project,
        files: &[InlineFile],
        base: Option<u64>,
        extras: LandExtras,
        motive: &str,
        mut group: Option<&mut Group>,
    ) -> Result<Value> {
        let responsible = crate::caller::responsible_of(args)?;
        if responsible.is_none() && project.tip_config()?.project.require_responsible {
            return Err(JigError::forbidden(
                msg!(es: "este proyecto exige un responsable del agente ([project] require_responsible) y esta identidad no lo tiene", en: "this project requires someone responsible for the agent ([project] require_responsible) and this identity has none").get(),
                "responsible",
                msg!(es: "declara JIG_RESPONSIBLE=<id> (o --responsible <id>), o entra con un token que lleve la reclamación responsible", en: "set JIG_RESPONSIBLE=<id> (or --responsible <id>), or land with a token that carries the responsible claim").get(),
            ));
        }
        let declared = |key: &str| -> Result<Option<String>> {
            Ok(args
                .opt_str(key)?
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string))
        };
        // The join may write contents: a collection must not take them before they are referenced.
        let gate = project.ext.gate.enter();
        let (tip, tip_manifest, cfg) = project.tip_state()?;
        let store = &project.store;
        refuse_over_quota(project, files)?;
        // In a group, on what the one before leaves.
        let before = group.as_ref().and_then(|g| g.jobs.last());
        let old = match (before, base) {
            (Some((job, _)), _) => Arc::clone(&job.photo),
            (None, Some(n)) => started_from(store, &tip_manifest, files, n)?,
            (None, None) => Arc::clone(&tip_manifest),
        };
        let next = Arc::new(edited(store, &old, files)?);
        check_sent(project, &next, files)?;
        next.check_new_names(&old)?;
        let mine = diff(&old, &next);
        let settings = &cfg.land;
        let mut warnings =
            crate::landfilter::screen(store, settings, project.widens_filter(), &mine)?;
        warnings.extend(crate::landfilter::secret_gate(
            project,
            &cfg,
            &mine,
            &[
                ("motivo", motive),
                ("tarea", extras.record_task.as_deref().unwrap_or("")),
                ("notas", extras.notes.as_deref().unwrap_or("")),
            ],
            &[
                extras.author.as_deref().unwrap_or(""),
                args.opt_str("human")?.unwrap_or(""),
                responsible.as_ref().map_or("", |r| r.id.as_str()),
            ],
        )?);
        project.check_land_size(&old, &mine)?;
        project.store.check_new_entries(&mine)?;
        if mine.iter().any(|c| !matches!(c.op, ChangeOp::Delete(_))) {
            project.check_quota()?;
        }
        let expect = extras
            .unchanged_paths
            .iter()
            .map(|(path, since)| Ok((RelPath::new(path)?, *since)))
            .collect::<Result<Vec<_>>>()?;
        crate::land::check_unchanged(store, &expect, tip)?;
        crate::land::guard_mass_delete(&mine, old.len(), settings, args.flag("allow_mass_delete"))?;
        // A commit sent from Git has no way to confirm, and a person wrote it there.
        if extras.clobber_guard && extras.git.is_none() {
            crate::clobber::guard(project, &cfg, base.unwrap_or(tip.0), &mine, &extras.replace)?;
        }
        let mut dossier = project.prepare_dossier(&extras)?;
        // What a copy says of its change, taken only where the trunk bears it out.
        if let Some(of) = extras.reapplies
            && project.revert_list()?.iter().any(|(_, x)| *x == of)
        {
            dossier.links.push(Link {
                kind: LinkKind::Reapplies,
                to: TxId(of),
            });
        }
        for &other in &extras.resolves_conflict_with {
            if other > 0 && other <= tip.0 && dossier.links.len() < LINKS_MAX {
                dossier.links.push(Link {
                    kind: LinkKind::ResolvesConflictWith,
                    to: TxId(other),
                });
            }
        }
        if let Some(by) = &extras.merged_by {
            dossier
                .evidence
                .get_or_insert_with(Default::default)
                .merged_by = Some(by.clone());
        }
        if !warnings.is_empty() {
            let codes: Vec<String> = (warnings.iter())
                .filter_map(crate::landfilter::ficha_line)
                .collect();
            dossier
                .evidence
                .get_or_insert_with(Default::default)
                .warnings = codes;
        }
        let task = extras.record_task.clone().unwrap_or_default();
        let uploader = Author {
            agent: declared("agent")?.unwrap_or_else(|| "agent".into()),
            model: declared("model")?,
            human: match extras.author.clone() {
                Some(author) => Some(author),
                None => declared("human")?,
            },
            responsible,
        };
        let author = match extras.keep_author {
            true => uploader,
            false => crate::gitbridge::author_for(&dossier, uploader),
        };
        // Each tree is stored once: what the store already keeps goes by the name it has.
        let kept = match group.as_ref().and_then(|g| g.jobs.last()) {
            Some((job, _)) => Some(job.photo_hash),
            None => trunk_name_of(store, &old, [Some(tip.0), base])?,
        };
        let base_hash = match kept {
            Some(hash) => hash,
            None => store.put_manifest(&old)?,
        };
        // `edited` checked it.
        let photo_hash = store.put_manifest_valid(&next)?;
        store.sync_blobs()?;
        let base_tx = base.unwrap_or(tip.0);
        let reasons = project.hold_reasons(&old, &next, &mine, extras.review.as_deref(), motive)?;
        if !reasons.is_empty() {
            if group.is_some() {
                return Err(JigError::new(
                    ErrorCode::Conflict,
                    msg!(es: "toca algo que pide la aprobación de una persona y una subida de historia no puede esperarla: entra ese cambio con jig land", en: "this touches something that needs a person’s approval and a history upload cannot wait for it: land that change with jig land").get(),
                )
                .with_details(json!({"reason": "needs_approval"})).with_next("jig land"));
            }
            let held = project.open_approval(NewApproval {
                request_id,
                folder: "",
                agent: Some(&author.agent),
                model: author.model.as_deref(),
                author: extras.author.as_deref(),
                responsible: author.responsible.clone(),
                task: &task,
                motive,
                base_tx,
                base: base_hash,
                photo: photo_hash,
                reasons,
                mine: &mine,
                expect: &expect,
                dossier: &dossier,
                task_started_ms: None,
            })?;
            let mut response = change_rows_of(&held);
            response["landed"] = json!(false);
            response["pending"] = json!(true);
            response["released"] = json!(true);
            ledger::store(
                &self.home,
                request_id,
                &LedgerEntry {
                    op: "land".into(),
                    response: response.clone(),
                    check: None,
                },
                true,
            )?;
            return Ok(response);
        }
        // Until the queue answers, only this keeps `gc` off what the change names.
        // What both trees list is held once.
        let new = mine.iter().filter_map(|c| match &c.op {
            ChangeOp::Add(e) | ChangeOp::Modify { to: e, .. } => Some(e.hash),
            ChangeOp::Delete(_) => None,
        });
        let pinned = project.pin(
            (old.entries.values().map(|e| e.hash))
                .chain(new)
                .chain([base_hash, photo_hash])
                .chain(dossier.notes),
        );
        drop(gate);
        let (reply, inbox) = channel();
        let job = Job {
            request_id: request_id.to_string(),
            folder: String::new(),
            photo_hash,
            base: Arc::clone(&old),
            photo: Arc::clone(&next),
            base_tx,
            mine: mine.iter().map(|c| c.path.clone()).collect(),
            expect,
            motive: motive.to_string(),
            task,
            author,
            approved_by: None,
            dossier,
            group: group.as_ref().and_then(|g| g.id),
            judge_exact: false,
            writer: crate::writer::Writer::current(),
            lang: jig_types::lang::current(),
            enqueued: Instant::now(),
            reply,
        };
        if let Some(group) = group.as_mut() {
            group.pins.push(pinned);
            group.jobs.push((job, inbox));
            return Ok(json!({"queued": true}));
        }
        match project.submit_held(job, &inbox, Some(&pinned)) {
            Ok(Outcome::Landed(landed)) => {
                warnings.extend(crate::land::repeated_names(
                    store,
                    &cfg,
                    &mine,
                    &landed.after,
                ));
                let mut response = landed.response;
                if !warnings.is_empty() {
                    response["warnings"] = Value::Array(warnings);
                }
                Ok(response)
            }
            Ok(Outcome::Empty) => {
                let mut response = json!({"landed": false, "trunk": project.trunk()});
                if mine.is_empty() {
                    response["nothing_to_land"] = json!(true);
                } else {
                    response["tx"] = json!(holding_tx(&project.store, base_tx, &mine)?);
                    response["already_in_trunk"] = json!(true);
                }
                Ok(response)
            }
            Err(e) => Err(match base {
                Some(n) => merge_refusal(project, e, &Sides { old, mine: next }, n),
                None => e,
            }),
        }
    }

    /// `land(project, files, motive, …)`.
    pub(crate) fn land_inline(&self, request_id: &str, args: &Args<'_>) -> Result<Value> {
        for key in ["folder", "paths", "mine", "notes_file"] {
            if args.0.get(key).is_some_and(|v| !v.is_null()) {
                return Err(JigError::invalid(
                    tr!(es: "'{key}' no va con 'files': el cambio es lo que trae la petición", en: "'{key}' does not go with 'files': the change is what the request carries"
                    ),
                ));
            }
        }
        let project = self.project(args.str("project")?)?;
        let motive = args.str("motive")?;
        if motive.trim().is_empty() {
            return Err(JigError::invalid(msg!(es: "el motivo del land no puede estar vacío", en: "the land reason cannot be empty").get()));
        }
        let _coming = project.batcher.announce();
        let dry_run = args.flag("dry_run");
        let mut files = parse_files(args.0.get("files").unwrap_or(&Value::Null), dry_run)?;
        let base = since_of(args.0.get("base"))?;
        if base.is_none() && files.iter().any(|f| f.base.is_some()) {
            return Err(JigError::invalid(
                msg!(es: "el 'base' de un archivo pide 'base': \"@N\"", en: "a file’s 'base' needs 'base': \"@N\"").get(),
            ));
        }
        if let Some(response) = self.replay_inline(&project, request_id)? {
            return Ok(response);
        }
        // Refused before taking a folder: a delegated author without `act_as`, a malformed link.
        let mut extras = land_extras(args, project.replica().is_some())?;
        let since = extras.unchanged_since.take();
        extras.unchanged_paths = files
            .iter()
            .filter_map(|f| {
                let since = f.unchanged_since.or(since)?;
                Some((f.path.as_str().to_string(), since))
            })
            .collect();
        let label = extras.declared_task.take().unwrap_or_default();
        let label = match label.trim() {
            // Stored as the task of the change: always the same words.
            // lang:end
            "" => "en línea",
            // lang:begin
            declared => declared,
        };
        extras.record_task = Some(label.to_string());

        project.ensure_open()?;
        // What `files` names by hash may be old and unreferenced already: pinned before it is looked
        // for, inside the gate so that no collection is deleting meanwhile.
        let named = {
            let _gate = project.ext.gate.enter();
            Some(
                project.pin(
                    files
                        .iter()
                        .filter_map(|f| f.content.as_ref())
                        .filter(|c| c.bytes.is_none())
                        .map(|c| c.hash),
                ),
            )
        };
        if dry_run {
            // What a look stores stays for `gc` and its grace: taking it back here could remove a
            // content that a `land` at the same time relies on. The upload is kept for that `land`.
            take_blobs(&self.home, &project, &mut files, true)?;
            return preview(
                &project,
                &files,
                base,
                &extras,
                args.flag("allow_mass_delete"),
                args.str("motive")?.trim(),
            );
        }
        take_blobs(&self.home, &project, &mut files, false)?;
        // A folder never holds `.git` or `.jig` (they are ignored), so it cannot carry the deletion
        // of one the trunk already has: that change is made in the store, as under `host_only`.
        let deletes_reserved = files
            .iter()
            .any(|f| f.content.is_none() && f.path.reaches_reserved());
        // A tree that already holds two spellings of a name cannot go to a folder on every disk:
        // the change that takes one out is made in the store.
        let holds_pair = || -> Result<bool> {
            let tip = project.tip_state()?.1;
            Ok(!jig_types::same_key_pairs(tip.entries.keys()).is_empty())
        };
        // Looked for last: it reads every name of the trunk.
        let in_store = project.ext.policy.lands_in_store || deletes_reserved || holds_pair()?;
        let through_folder = project.ext.hooks.land.clone().filter(|_| !in_store);
        let Some(route) = through_folder else {
            return self.land_without_folder(
                request_id,
                args,
                &project,
                &files,
                base,
                extras,
                motive.trim(),
                None,
            );
        };
        route.land_through_folder(
            self,
            FolderLand {
                request_id,
                args,
                project: &project,
                files: &files,
                base,
                extras,
                named,
            },
        )
    }
}
// lang:end

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::path::Path;

    struct Fixture {
        server: Server,
        _home: tempfile::TempDir,
        _work: tempfile::TempDir,
        _src: tempfile::TempDir,
    }

    fn fixture(config: Option<&str>) -> Fixture {
        fixture_under(config, Default::default())
    }

    fn fixture_under(config: Option<&str>, policy: crate::policy::ServerPolicy) -> Fixture {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let src = tempfile::tempdir().unwrap();
        std::fs::write(src.path().join("a.txt"), "uno\n").unwrap();
        std::fs::write(src.path().join("b.txt"), "dos\n").unwrap();
        if let Some(text) = config {
            std::fs::write(src.path().join("jig.toml"), text).unwrap();
        }
        let server = Server::open_with(home.path(), work.path(), policy).unwrap();
        let fx = Fixture {
            server,
            _home: home,
            _work: work,
            _src: src,
        };
        let dir: &Path = fx._src.path();
        fx.ok("import", "i1", json!({"project": "demo", "dir": dir}));
        fx
    }

    impl Fixture {
        fn call(&self, op: &str, id: &str, args: Value) -> Value {
            let line = json!({"id": id, "op": op, "args": args}).to_string();
            self.server.handle_line(line.as_bytes())
        }

        fn ok(&self, op: &str, id: &str, args: Value) -> Value {
            let reply = self.call(op, id, args);
            assert_eq!(reply["ok"], true, "{reply}");
            reply["result"].clone()
        }

        fn text(&self, path: &str) -> Value {
            let args = json!({"project": "demo", "path": path, "inline": true});
            self.call("cat", "c", args)["result"]["content"].clone()
        }

        fn land(&self, id: &str, files: Value, more: Value) -> Value {
            let mut args = json!({"project": "demo", "motive": "desde la web", "agent": "ana", "files": files});
            for (k, v) in more.as_object().unwrap() {
                args[k] = v.clone();
            }
            self.call("land", id, args)
        }
    }

    fn store_only() -> Fixture {
        let policy = crate::policy::ServerPolicy {
            host_only: true,
            ..Default::default()
        };
        fixture_under(None, policy)
    }

    /// [`started_from`] against the answer of a copy of its own for every request.
    #[test]
    fn the_start_of_an_edit_is_the_same_tree_shared_or_not() {
        fn plain(
            store: &Store,
            tip: &Manifest,
            files: &[InlineFile],
            base: u64,
        ) -> Result<Manifest> {
            let then = store.manifest_at(TxId(base))?;
            let mut old = tip.clone();
            for f in files {
                match f.base.unwrap_or_else(|| then.get(&f.path).copied()) {
                    Some(e) if !store.has_content(&e.hash, e.size) => {
                        return Err(JigError::invalid("unknown_base"));
                    }
                    Some(entry) => {
                        old.insert(f.path.clone(), entry);
                    }
                    None => {
                        old.entries.remove(&f.path);
                    }
                }
            }
            old.prune_dirs();
            old.validate()?;
            Ok(old)
        }
        let fx = store_only();
        let paths = ["a.txt", "b.txt", "d/x", "d/y", "d/e/z", "e", "e/w"];
        let mut seed = 7u64;
        let mut roll = |n: usize| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as usize % n
        };
        for i in 0..24 {
            // Some are refused (a file that is a directory too, a deletion of nothing): the rest is
            // the trunk to start from.
            let content = (roll(4) > 0).then(|| format!("{}\n", roll(3)));
            let files = json!([{"path": paths[roll(paths.len())], "content": content}]);
            fx.land(&format!("l{i}"), files, json!({}));
        }
        let project = fx.server.project("demo").unwrap();
        let store = &project.store;
        let (last, tip) = store.tip_manifest_shared().unwrap();
        assert!(last.0 > 8, "{last:?}");
        let mut entries: Vec<Entry> = tip.entries.values().copied().collect();
        entries.push(Entry {
            hash: Hash::of(b"nobody sent it"),
            ..entries[0]
        });
        let (mut shared, mut refused) = (0, 0);
        for _ in 0..4000 {
            let base = 1 + roll(last.0 as usize) as u64;
            let files: Vec<InlineFile> = (0..1 + roll(3))
                .map(|_| InlineFile {
                    path: RelPath::new(paths[roll(paths.len())]).unwrap(),
                    content: None,
                    executable: None,
                    symlink: false,
                    base: match roll(8) {
                        0 => Some(None),
                        1 => Some(Some(entries[roll(entries.len())])),
                        _ => None,
                    },
                    unchanged_since: None,
                    versioned: false,
                })
                .collect();
            let before = Manifest::clone(&tip);
            let got = started_from(store, &tip, &files, base);
            assert_eq!(*tip, before, "the tree of the trunk is never written");
            match (got, plain(store, &tip, &files, base)) {
                (Ok(got), Ok(want)) => {
                    assert_eq!(*got, want);
                    shared += usize::from(Arc::ptr_eq(&got, &tip));
                }
                (Err(got), Err(want)) => {
                    refused += 1;
                    assert_eq!(got.code, want.code);
                }
                (got, want) => panic!("{got:?} and not {want:?}"),
            }
        }
        assert!(shared > 300 && refused > 100, "{shared} {refused}");
    }

    /// [`edited`] against the check of the whole tree, over edits of invented trees.
    #[test]
    fn an_edit_is_refused_like_the_whole_tree_would_be() {
        let fx = store_only();
        let project = fx.server.project("demo").unwrap();
        let store = &project.store;
        let paths = [
            "a", "a/b", "a/b/c", "a/d", "a-b", "a.b", "ab", "ab/c", "b", "b/a", "b/a/c", "c/d/e",
        ];
        let mut seed = 23u64;
        let mut roll = |n: usize| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as usize % n
        };
        let held = Entry {
            kind: EntryKind::File { executable: false },
            hash: Hash::of(b"held"),
            size: 4,
            mode: None,
        };
        let (mut taken, mut clashes) = (0, 0);
        for _ in 0..4000 {
            // What a trunk holds: a valid tree.
            let mut base = Manifest::new();
            for _ in 0..roll(6) {
                let mut next = base.clone();
                let entry = match roll(5) {
                    0 => Entry::empty_dir(),
                    _ => held,
                };
                next.insert(RelPath::new(paths[roll(paths.len())]).unwrap(), entry);
                next.prune_dirs();
                if next.validate().is_ok() {
                    base = next;
                }
            }
            let held_paths: Vec<RelPath> = base.entries.keys().cloned().collect();
            let files: Vec<InlineFile> = (0..1 + roll(4))
                .map(|_| {
                    if !held_paths.is_empty() && roll(4) == 0 {
                        return InlineFile::deleted(held_paths[roll(held_paths.len())].clone());
                    }
                    InlineFile {
                        path: RelPath::new(paths[roll(paths.len())]).unwrap(),
                        content: Some(Content::inline(format!("{}\n", roll(3)).into_bytes())),
                        executable: None,
                        symlink: false,
                        base: None,
                        unchanged_since: None,
                        versioned: false,
                    }
                })
                .collect();
            let want =
                applied(store, &base, &files).and_then(|next| next.validate().map(|()| next));
            match (edited(store, &base, &files), want) {
                (Ok(got), Ok(want)) => {
                    assert_eq!(got, want);
                    taken += 1;
                }
                (Err(got), Err(want)) => {
                    clashes += usize::from(want.message.ends_with("a file and a directory"));
                    assert_eq!((got.code, got.message), (want.code, want.message));
                }
                (got, want) => panic!("{base:?}: {got:?} and not {want:?}"),
            }
        }
        assert!(taken > 500 && clashes > 500, "{taken} {clashes}");
    }

    #[test]
    fn who_reads_while_others_land_never_sees_a_tree_half_changed() {
        let fx = store_only();
        let project = fx.server.project("demo").unwrap();
        let store = &project.store;
        let done = std::sync::atomic::AtomicBool::new(false);
        let landed = |who: usize| {
            for i in 0..12 {
                let files = json!([
                    {"path": format!("d{who}/one"), "content": format!("{i}\n")},
                    {"path": format!("d{who}/two"), "content": format!("{i}\n")},
                ]);
                // From where all started: the trunk moves meanwhile.
                let reply = fx.land(
                    &format!("w{who}-{i}"),
                    files,
                    json!({"agent": format!("w{who}")}),
                );
                assert_eq!(reply["ok"], true, "{reply}");
            }
        };
        let seen = std::thread::scope(|scope| {
            let readers: Vec<_> = (0..2)
                .map(|_| {
                    scope.spawn(|| {
                        let mut seen: BTreeMap<u64, Arc<Manifest>> = BTreeMap::new();
                        while !done.load(std::sync::atomic::Ordering::SeqCst) {
                            let (tip, tree) = store.tip_manifest_shared().unwrap();
                            assert_eq!(tree.hash(), store.record(tip).unwrap().manifest);
                            for who in 0..4 {
                                let of = |name: &str| {
                                    let path = RelPath::new(&format!("d{who}/{name}")).unwrap();
                                    tree.get(&path).map(|e| e.hash)
                                };
                                assert_eq!(of("one"), of("two"), "@{}", tip.0);
                            }
                            seen.insert(tip.0, tree);
                        }
                        seen
                    })
                })
                .collect();
            let writers: Vec<_> = (0..4).map(|who| scope.spawn(move || landed(who))).collect();
            let ended: Vec<_> = writers.into_iter().map(|w| w.join()).collect();
            done.store(true, std::sync::atomic::Ordering::SeqCst);
            assert!(ended.iter().all(|w| w.is_ok()));
            readers
                .into_iter()
                .flat_map(|r| r.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(store.tip().0, 1 + 4 * 12);
        // What a reader kept is still the tree of its change, after all that came later.
        for (tx, tree) in seen {
            assert_eq!(
                tree.hash(),
                store.record(TxId(tx)).unwrap().manifest,
                "@{tx}"
            );
        }
    }

    #[test]
    fn a_land_never_writes_into_the_git_or_jig_directories() {
        let fx = fixture(None);
        for (i, path) in [
            ".git./hooks/x",
            "git~1/config",
            "a/.jig/x",
            "A/.JIG./x",
            "a/b/.G\u{200c}IT /config",
        ]
        .into_iter()
        .enumerate()
        {
            let files = json!([{"path": path, "content": "x\n"}]);
            let reply = fx.land(&format!("r{i}"), files, json!({}));
            assert_eq!(reply["ok"], false, "{path}: {reply}");
            assert_eq!(reply["error"]["code"], "InvalidArgument", "{path}: {reply}");
        }
        let fine = json!([{"path": "a/.jigx", "content": "x\n"}]);
        fx.ok(
            "land",
            "ok",
            json!({"project": "demo", "motive": "desde la web", "agent": "ana", "files": fine}),
        );
    }

    #[test]
    fn a_land_stores_each_tree_once_and_never_rebuilds_what_it_just_stored() {
        let policy = crate::policy::ServerPolicy {
            host_only: true,
            ..Default::default()
        };
        let fx = fixture_under(None, policy);
        let file = |path: &str, text: &str| json!([{"path": path, "content": text}]);
        fx.ok(
            "land",
            "warm",
            json!({"project": "demo", "motive": "m", "agent": "ana",
                "files": file("a.txt", "uno\n2\n3\n4\ncinco\n")}),
        );
        let project = fx.server.project("demo").unwrap();
        let store = &project.store;
        // What `land` leaves, rebuilt from its records on disk and not taken from the cache.
        let check = |reply: &Value| {
            let tx = TxId(reply["result"]["tx"].as_u64().unwrap());
            let hash = store.record(tx).unwrap().manifest;
            let disk = store.read_manifest(&hash).unwrap();
            assert_eq!(disk.hash(), hash, "{reply}");
            assert_eq!(*store.manifest_at(tx).unwrap(), disk);
            assert_eq!(reply["result"]["manifest"], hash.to_hex());
        };
        let counts = || (store.manifest_puts(), store.manifest_reads());

        let (puts, reads) = counts();
        let reply = fx.land("l1", file("a.txt", "UNO\n2\n3\n4\ncinco\n"), json!({}));
        project.cfg_cached().unwrap();
        assert_eq!(counts(), (puts + 1, reads), "{reply}");
        check(&reply);

        // Behind the tip: the base is the tree of its `@N`, and only the edit and the join are new.
        let (puts, reads) = counts();
        let base = json!({"base": "@2"});
        let reply = fx.land("l2", file("a.txt", "uno\n2\n3\n4\nCINCO\n"), base);
        project.cfg_cached().unwrap();
        assert_eq!(counts(), (puts + 2, reads), "{reply}");
        check(&reply);
        assert_eq!(fx.text("a.txt"), "UNO\n2\n3\n4\nCINCO\n");
    }

    #[test]
    fn a_new_project_takes_a_dot_env_sent_with_the_land() {
        let fx = fixture(None);
        let sent = json!([{"path": ".env", "content": "X=1\n"}]);
        let entered = fx.land("l1", sent, json!({}));
        assert_eq!(entered["result"]["tx"], 2, "{entered}");
    }

    #[test]
    fn a_refused_blocked_file_does_not_stay_for_the_next_land() {
        let fx = fixture(Some("[scan]\nenv = \"block\"\n"));
        let file = |path: &str| json!([{"path": path, "content": "x\n"}]);
        let refused = fx.land("l1", file(".env"), json!({}));
        assert_eq!(refused["error"]["code"], "BlockedPath", "{refused}");
        let next = fx.land("l2", file("c.txt"), json!({}));
        assert_eq!(next["result"]["tx"], 2, "{next}");
    }

    #[test]
    fn a_land_with_its_files_inside_creates_edits_and_deletes() {
        let fx = fixture(None);
        let files = json!([
            {"path": "a.txt", "content": "uno y medio\n"},
            {"path": "b.txt", "delete": true},
            {"path": "dir/run.sh", "content_base64": "ZWNobwo=", "executable": true},
        ]);
        let reply = fx.land(
            "l1",
            files.clone(),
            json!({"task": "web", "model": "m1", "human": "Ana"}),
        );
        assert_eq!(reply["result"]["tx"], 2, "{reply}");
        assert_eq!(fx.text("a.txt"), "uno y medio\n");
        assert_eq!(fx.text("dir/run.sh"), "echo\n");
        assert_eq!(
            fx.call("cat", "c", json!({"project": "demo", "path": "b.txt"}))["ok"],
            false
        );
        let record = fx.ok("show", "s", json!({"project": "demo", "tx": 2}));
        for (key, want) in [
            ("agent", "ana"),
            ("human", "Ana"),
            ("model", "m1"),
            ("task", "web"),
        ] {
            assert_eq!(record[key], want, "{record}");
        }
        // The retry of the same request answers the same `@N`, and no folder stays taken.
        let again = fx.land(
            "l1",
            files,
            json!({"task": "web", "model": "m1", "human": "Ana"}),
        );
        assert_eq!(again["result"]["tx"], 2, "{again}");
        let folders = fx.ok("folders", "f", json!({"project": "demo"}));
        let busy = folders["folders"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f["state"] == "busy");
        assert_eq!(busy.count(), 0, "{folders}");
    }

    #[test]
    fn a_land_with_files_refuses_links_that_leave_and_odd_paths() {
        let fx = fixture(None);
        let link =
            |path: &str, target: &str| json!([{"path": path, "content": target, "symlink": true}]);
        for (path, target) in [
            ("l", "/etc/passwd"),
            ("l", "../fuera"),
            ("d/l", "../../fuera"),
            ("d/l", "x/../../.."),
            (".jigignore", "a.txt"),
            ("l", ""),
        ] {
            let refused = fx.land("l1", link(path, target), json!({"dry_run": true}));
            assert_eq!(
                refused["error"]["details"]["reason"], "unsafe_symlink",
                "{path} -> {target}: {refused}"
            );
        }
        let inside = fx.land("l2", link("d/l", "../a.txt"), json!({"dry_run": true}));
        assert_eq!(inside["ok"], true, "{inside}");
        for path in ["a\\..\\b", "a\nb"] {
            let files = json!([{"path": path, "content": "x"}]);
            let refused = fx.land("l3", files, json!({}));
            assert_eq!(refused["error"]["code"], "InvalidArgument", "{refused}");
        }
    }

    #[test]
    fn a_conditional_land_says_which_path_changed_and_where() {
        let fx = fixture(None);
        let edit = |text: &str| json!([{"path": "a.txt", "content": text}]);
        assert_eq!(
            fx.land("l1", edit("de otro\n"), json!({}))["result"]["tx"],
            2
        );
        let refused = fx.land("l2", edit("mío\n"), json!({"if_unchanged_since": "@1"}));
        assert_eq!(refused["error"]["code"], "Conflict", "{refused}");
        let details = &refused["error"]["details"];
        assert_eq!(details["reason"], "changed_since");
        assert_eq!(
            details["changed"],
            json!([{"path": "a.txt", "tx": 2, "since": 1}])
        );
        assert_eq!(fx.text("a.txt"), "de otro\n");
        // Another file did not change since @1, and `a.txt` did not since @2.
        let other = json!([{"path": "b.txt", "content": "tres\n", "if_unchanged_since": 1}]);
        assert_eq!(fx.land("l3", other, json!({}))["result"]["tx"], 3);
        let fresh = fx.land("l4", edit("mío\n"), json!({"if_unchanged_since": 2}));
        assert_eq!(fresh["result"]["tx"], 4, "{fresh}");

        // The same condition on the `land` of a working folder.
        let started = fx.ok(
            "start",
            "s",
            json!({"project": "demo", "task": "t", "agent": "eva"}),
        );
        let path = std::path::PathBuf::from(started["path"].as_str().unwrap());
        std::fs::write(path.join("a.txt"), "de eva\n").unwrap();
        let folder = started["folder"].clone();
        let args =
            json!({"folder": folder, "motive": "m", "agent": "eva", "if_unchanged_since": 3});
        let refused = fx.call("land", "l5", args);
        assert_eq!(
            refused["error"]["details"]["changed"][0]["tx"], 4,
            "{refused}"
        );
    }

    #[test]
    fn the_condition_still_holds_when_a_held_change_is_approved() {
        let fx = fixture(Some(
            "[[approval.zones]]\nname = \"a\"\npaths = [\"a.txt\"]\n",
        ));
        let files = json!([{"path": "a.txt", "content": "pendiente\n"}]);
        let held = fx.land("l1", files.clone(), json!({"if_unchanged_since": 1}));
        assert_eq!(held["result"]["pending"], true, "{held}");
        let other = json!([{"path": "a.txt", "content": "otro\n"}]);
        let first = fx.land("l2", other, json!({"agent": "eva"}));
        assert_eq!(first["result"]["pending"], true, "{first}");
        let approve = |id: &Value| {
            fx.ok(
                "approve",
                "ap",
                json!({"project": "demo", "id": id, "by": "jefa", "human": "jefa"}),
            )
        };
        assert_eq!(approve(&first["result"]["approval"])["state"], "landed");
        let blocked = approve(&held["result"]["approval"]);
        assert_eq!(blocked["state"], "blocked", "{blocked}");
        assert_eq!(blocked["report"]["details"]["reason"], "changed_since");
    }

    #[test]
    fn a_land_refuses_a_path_with_a_control_character() {
        let fx = fixture(None);
        for (i, path) in ["a\u{1}.txt", "a\n.txt", "d\u{7f}/x"]
            .into_iter()
            .enumerate()
        {
            let files = json!([{"path": path, "content": "x\n"}]);
            let reply = fx.land(&format!("c{i}"), files, json!({}));
            assert_eq!(
                reply["error"]["code"], "InvalidArgument",
                "{path:?}: {reply}"
            );
        }
    }

    #[test]
    fn a_stored_git_path_can_be_deleted_but_no_new_one_written() {
        let fx = fixture(None);
        // No door writes one today (the scan of `import` and of a folder ignores it, `land` with
        // files and the git bridge refuse it), so the tree that already holds it is made in the store.
        // The server keeps folders: the deletion must not depend on one holding the path.
        let project = fx.server.project("demo").unwrap();
        let (tip, before) = project.store.tip_manifest().unwrap();
        let path = RelPath::new(".git/config").unwrap();
        let mut after = before.clone();
        after.insert(
            path.clone(),
            Entry {
                kind: EntryKind::File { executable: false },
                hash: project.store.put_bytes(b"x\n").unwrap(),
                size: 2,
                mode: None,
            },
        );
        let mut record = project.store.record(tip).unwrap();
        record.id = tip.next();
        record.parent = tip;
        record.manifest = project.store.put_manifest(&after).unwrap();
        record.changes = diff(&before, &after);
        project.store.sync_blobs().unwrap();
        project.store.append(&record).unwrap();

        // With another file in the same change, which enters too.
        let gone = json!([
            {"path": ".git/config", "delete": true},
            {"path": "c.txt", "content": "tres\n"},
        ]);
        let reply = fx.land("d1", gone, json!({}));
        assert_eq!(reply["ok"], true, "{reply}");
        let (_, now) = project.store.tip_manifest().unwrap();
        assert!(now.get(&path).is_none());
        assert_eq!(fx.text("c.txt"), "tres\n");

        let back = json!([{"path": ".git/config", "content": "x\n"}]);
        let reply = fx.land("w1", back, json!({}));
        assert_eq!(reply["error"]["code"], "InvalidArgument", "{reply}");
    }

    #[test]
    fn inline_files_pass_the_same_filter_and_quota_as_a_folder() {
        let fx = fixture(None);
        // The header of an ELF program: refused by `[land]`, as in a `land` from a folder.
        let binary = json!([{"path": "prog", "content_base64": "f0VMRgIBAQAAAAAAAAAAAA=="}]);
        let refused = fx.land("l1", binary, json!({}));
        assert_eq!(
            refused["error"]["details"]["reason"], "not_source",
            "{refused}"
        );
        fx.ok(
            "project_quota",
            "q",
            json!({"project": "demo", "quota_bytes": 1}),
        );
        let big = json!([{"path": "c.txt", "content": "contenido nuevo\n"}]);
        let full = fx.land("l2", big, json!({}));
        assert_eq!(full["error"]["code"], "QuotaExceeded", "{full}");
        // Neither entered, and neither left a folder taken.
        let log = fx.ok("log", "g", json!({"project": "demo"}));
        assert_eq!(log["tip"], 1, "{log}");
        let folders = fx.ok("folders", "f", json!({"project": "demo"}));
        let busy = folders["folders"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f["state"] == "busy");
        assert_eq!(busy.count(), 0, "{folders}");
    }

    #[test]
    fn a_land_with_a_base_joins_three_ways_and_says_what_clashed() {
        let fx = fixture(None);
        let file = |path: &str, text: &str| json!([{"path": path, "content": text}]);
        assert_eq!(
            fx.land("l1", file("a.txt", "de otro\n"), json!({}))["result"]["tx"],
            2
        );
        // Edited from @1: another file joins, the same line clashes.
        let other = fx.land("l2", file("b.txt", "mío\n"), json!({"base": "@1"}));
        assert_eq!(other["result"]["tx"], 3, "{other}");
        let clash = fx.land("l3", file("a.txt", "mío\n"), json!({"base": "@1"}));
        let details = &clash["error"]["details"];
        assert_eq!(details["reason"], "merge", "{clash}");
        assert_eq!(details["conflicts"][0]["path"], "a.txt");
        assert_eq!(details["conflicts"][0]["txs"], json!([2]));
        for side in ["base_hash", "mine_hash", "theirs_hash"] {
            assert!(details["conflicts"][0][side].is_string(), "{side}: {clash}");
        }
        // The base of one file alone: the edit started from what is now in the trunk.
        let hash = Hash::of(b"de otro\n").to_hex();
        let resolved = json!([{"path": "a.txt", "content": "los dos\n",
            "base": {"hash": hash, "size": 8}}]);
        let entered = fx.land("l4", resolved, json!({"base": "@1"}));
        assert_eq!(entered["result"]["tx"], 4, "{entered}");
        assert_eq!(fx.text("a.txt"), "los dos\n");
        // The same change again, under another id, adds nothing.
        let again = fx.land("l5", file("b.txt", "mío\n"), json!({"base": "@1"}));
        assert_eq!(again["result"]["already_in_trunk"], true, "{again}");
        assert_eq!(again["result"]["landed"], false);
        assert_eq!(fx.ok("log", "g", json!({"project": "demo"}))["tip"], 4);
    }

    #[test]
    fn a_dry_run_of_a_land_answers_like_a_graft_and_takes_nothing() {
        let fx = fixture(None);
        let file = |text: &str| json!([{"path": "a.txt", "content": text}]);
        assert_eq!(
            fx.land("l1", file("de otro\n"), json!({}))["result"]["tx"],
            2
        );
        // No files: whether this caller may land at all.
        let empty = fx.land("d0", json!([]), json!({"dry_run": true}));
        assert_eq!(empty["result"]["clean"], true, "{empty}");
        assert_eq!(empty["result"]["tip"], 2);
        assert_eq!(empty["result"]["conflicts"], json!([]));
        assert_eq!(empty["result"]["zones"], json!([]));
        assert_eq!(empty["result"]["nothing_to_land"], true);
        assert_eq!(fx.land("d1", json!([]), json!({}))["ok"], false);
        let clash = fx.land("d2", file("mío\n"), json!({"base": "@1", "dry_run": true}));
        assert_eq!(clash["result"]["clean"], false, "{clash}");
        assert_eq!(clash["result"]["conflicts"][0]["path"], "a.txt");
        assert_eq!(clash["result"]["conflicts"][0]["txs"], json!([2]));
        // The id of a dry run is not spent.
        let entered = fx.land("d2", file("mío\n"), json!({"base": "@2"}));
        assert_eq!(entered["result"]["tx"], 3, "{entered}");
    }

    #[test]
    fn a_deleted_side_of_a_clash_is_null() {
        let fx = fixture(None);
        let gone = json!([{"path": "a.txt", "delete": true}]);
        assert_eq!(fx.land("l1", gone, json!({}))["result"]["tx"], 2);
        let edit = json!([{"path": "a.txt", "content": "mío\n"}]);
        let clash = fx.land("l2", edit, json!({"base": "@1"}));
        let item = &clash["error"]["details"]["conflicts"][0];
        assert_eq!(item["theirs_hash"], Value::Null, "{clash}");
        assert!(
            item["base_hash"].is_string() && item["mine_hash"].is_string(),
            "{clash}"
        );
    }

    #[test]
    fn content_uploaded_in_parts_lands_by_its_hash() {
        let fx = fixture(None);
        let text = "línea\n".repeat(1000);
        let hash = Hash::of(text.as_bytes()).to_hex();
        let by_hash = json!([{"path": "grande.txt", "blob": hash}]);
        let refused = fx.land("l1", by_hash.clone(), json!({}));
        assert_eq!(
            refused["error"]["details"]["reason"], "unknown_blob",
            "{refused}"
        );
        let missing = fx.ok(
            "blob_missing",
            "m",
            json!({"project": "demo", "hashes": [hash]}),
        );
        assert_eq!(missing["missing"], json!([hash]));
        let (one, two) = text.as_bytes().split_at(1000);
        let part = |offset: usize, bytes: &[u8], last: bool| {
            let data = base64::engine::general_purpose::STANDARD.encode(bytes);
            json!({"project": "demo", "hash": hash, "offset": offset, "data": data, "last": last})
        };
        assert_eq!(fx.ok("blob_put", "p1", part(0, one, false))["next"], 1000);
        // Again, and a part that leaves a hole.
        assert_eq!(fx.ok("blob_put", "p2", part(0, one, false))["next"], 1000);
        let hole = fx.call("blob_put", "p3", part(2000, two, true));
        assert_eq!(hole["error"]["details"]["next"], 1000, "{hole}");
        assert_eq!(
            fx.ok("blob_put", "p4", part(1000, two, true))["stored"],
            true
        );
        assert_eq!(
            fx.ok("blob_put", "p5", part(1000, two, true))["stored"],
            true
        );
        assert_eq!(fx.land("l2", by_hash, json!({}))["result"]["tx"], 2);
        assert_eq!(fx.text("grande.txt"), text);
        let wrong = Hash::of(b"otra cosa").to_hex();
        let bad = fx.call(
            "blob_put",
            "p6",
            json!({"project": "demo", "hash": wrong, "offset": 0, "data": "aG9sYQ==", "last": true}),
        );
        assert_eq!(bad["error"]["details"]["reason"], "hash_mismatch", "{bad}");
    }

    #[test]
    fn a_waiting_upload_counts_against_the_quota() {
        let fx = fixture(None);
        let taken = fx.ok("usage", "u", json!({"project": "demo"}));
        let used = taken["used_bytes"].as_u64().unwrap();
        fx.ok(
            "project_quota",
            "q",
            json!({"project": "demo", "quota_bytes": used + 1500}),
        );
        let put = |id: &str, byte: u8| {
            let bytes = vec![byte; 1000];
            let data = base64::engine::general_purpose::STANDARD.encode(&bytes);
            let args = json!({"project": "demo", "hash": Hash::of(&bytes).to_hex(), "offset": 0, "data": data, "last": true});
            fx.call("blob_put", id, args)
        };
        assert_eq!(put("p1", b'a')["result"]["stored"], true);
        let over = put("p2", b'b');
        assert_eq!(over["error"]["code"], "QuotaExceeded", "{over}");
        let usage = fx.ok("usage", "u2", json!({"project": "demo"}));
        assert_eq!(usage["upload_bytes"], 1000, "{usage}");
    }

    #[test]
    fn inline_files_are_bounded_and_confined() {
        let fx = fixture(None);
        let many: Vec<Value> = (0..=MAX_FILES)
            .map(|i| json!({"path": format!("f{i}"), "content": ""}))
            .collect();
        let refused = fx.land("l1", json!(many), json!({}));
        assert_eq!(
            refused["error"]["details"]["reason"], "too_large",
            "{refused}"
        );
        for (i, path) in ["../x", ".jig/env", ".git/config", "a.txt/y"]
            .iter()
            .enumerate()
        {
            let reply = fx.land(
                &format!("p{i}"),
                json!([{"path": path, "content": ""}]),
                json!({}),
            );
            assert_eq!(reply["ok"], false, "{path}: {reply}");
        }
        let gone = fx.land("l2", json!([{"path": "nada", "delete": true}]), json!({}));
        assert_eq!(gone["error"]["code"], "NotFound", "{gone}");
        // A delegated author needs `act_as`, as in any `land`.
        let author = fx.land(
            "l3",
            json!([{"path": "a.txt", "content": "x"}]),
            json!({"author": "Eva"}),
        );
        assert_eq!(author["error"]["code"], "Forbidden", "{author}");
    }

    /// With `host_only` the change is made in the store: nothing is ever written under `work/`.
    #[test]
    fn a_host_only_server_lands_files_without_any_folder() {
        let mut fx = fixture(Some(
            "[[approval.zones]]\nname = \"z\"\npaths = [\"z/**\"]\n\n[scan]\nenv = \"block\"\n",
        ));
        drop(fx.server);
        fx.server = Server::open_with(
            fx._home.path(),
            fx._work.path(),
            crate::policy::ServerPolicy {
                host_only: true,
                ..Default::default()
            },
        )
        .unwrap();
        let file = |path: &str, text: &str| json!([{"path": path, "content": text}]);
        let entered = fx.land("l1", file("a.txt", "de la web\n"), json!({}));
        assert_eq!(entered["result"]["tx"], 2, "{entered}");
        assert_eq!(fx.text("a.txt"), "de la web\n");
        let again = fx.land("l1", file("a.txt", "de la web\n"), json!({}));
        assert_eq!(again["result"]["tx"], 2, "{again}");
        let same = fx.land("l2", file("a.txt", "de la web\n"), json!({}));
        assert_eq!(same["result"]["landed"], false, "{same}");
        let clash = fx.land("l3", file("a.txt", "mío\n"), json!({"base": "@1"}));
        assert_eq!(clash["error"]["details"]["reason"], "merge", "{clash}");
        let blocked = fx.land("l4", file(".env", "X=1\n"), json!({}));
        assert_eq!(blocked["error"]["code"], "BlockedPath", "{blocked}");
        let held = fx.land("l5", file("z/a.txt", "x\n"), json!({}));
        assert_eq!(held["result"]["pending"], true, "{held}");
        let folders = fx.ok("folders", "f", json!({"project": "demo"}));
        assert_eq!(folders["folders"].as_array().unwrap().len(), 0, "{folders}");
    }

    /// The land waits in the queue, outside the gate, naming content that is stored, old enough and
    /// referenced by nothing: a `gc` meanwhile must leave it.
    #[test]
    fn a_gc_while_a_land_is_queued_keeps_what_it_names() {
        let mut fx = fixture(None);
        drop(fx.server);
        let hosted = || crate::policy::ServerPolicy {
            host_only: true,
            ..Default::default()
        };
        fx.server = Server::open_with(fx._home.path(), fx._work.path(), hosted()).unwrap();
        let project = fx.server.project("demo").unwrap();
        project.batcher.hold();
        project.store.put_bytes(b"encolado\n").unwrap();
        std::thread::scope(|scope| {
            let files = json!([{"path": "a.txt", "content": "encolado\n"}]);
            let landing = scope.spawn(|| fx.land("l1", files, json!({})));
            let deadline = Instant::now() + std::time::Duration::from_secs(3);
            while project.batcher.waiting().is_empty() {
                assert!(
                    Instant::now() < deadline,
                    "the land never reached the queue"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            project
                .gc(&crate::gc::GcOptions {
                    grace: std::time::Duration::ZERO,
                    ..Default::default()
                })
                .unwrap();
            project.batcher.release();
            let entered = landing.join().unwrap();
            assert_eq!(entered["result"]["tx"], 2, "{entered}");
        });
        drop(project);
        drop(fx.server);
        fx.server = Server::open_with(fx._home.path(), fx._work.path(), hosted()).unwrap();
        assert_eq!(fx.text("a.txt"), "encolado\n");
    }

    #[test]
    fn a_server_that_runs_no_commands_does_not_hold_a_land_for_the_check() {
        let mut fx = fixture(Some(
            "[commands]\ncheck = \"true\"\n[batch]\nwindow_ms = 4000\n",
        ));
        drop(fx.server);
        let hosted = crate::policy::ServerPolicy {
            host_only: true,
            ..Default::default()
        };
        fx.server = Server::open_with(fx._home.path(), fx._work.path(), hosted).unwrap();
        // The second comes right after somebody else's, which announces company.
        for (id, agent) in [("l1", "uno"), ("l2", "otro")] {
            let files = json!([{"path": format!("{id}.txt"), "content": "x\n"}]);
            let entered = fx.land(id, files, json!({"agent": agent}));
            let waited = entered["result"]["batch"]["window_ms_waited"].as_u64();
            assert!(waited.is_some_and(|ms| ms < 2000), "{entered}");
        }
    }
}
